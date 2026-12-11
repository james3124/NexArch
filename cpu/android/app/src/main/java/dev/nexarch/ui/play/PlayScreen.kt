package dev.nexarch.ui.play

import android.app.Activity
import android.content.pm.ActivityInfo
import android.media.AudioManager
import android.view.KeyEvent
import android.view.WindowManager
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.pointer.changedToDown
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.nexarch.AppContainer
import dev.nexarch.R
import dev.nexarch.bridge.AudioEngine
import dev.nexarch.bridge.GamepadInput
import dev.nexarch.bridge.LogPump
import dev.nexarch.bridge.NexBridge
import dev.nexarch.bridge.PlayInputRouter
import dev.nexarch.bridge.SessionHandle
import dev.nexarch.data.settings.LatencyClass
import dev.nexarch.data.settings.Settings
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.LaunchFactory
import dev.nexarch.domain.session.TouchLayout
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.ui.theme.Dimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.io.File
import java.util.UUID

/**
 * Play destination (plan §7.5): loads the game's `SessionParams`
 * via [LaunchFactory], hosts the retained `NexView` surface, starts
 * audio + log drain on Launch, and surfaces bridge load failures
 * as a titled card instead of a silent black screen.
 */
@Composable
fun PlayScreen(
    container: AppContainer,
    gameId: String?,
    exePath: String?,
    navController: androidx.navigation.NavController,
) {
    val context = LocalContext.current

    val game by produceState<Game?>(initialValue = null, gameId, exePath) {
        value = when {
            gameId != null -> container.libraryRepository.game(gameId)
            exePath != null -> {
                val file = File(exePath)
                Game(
                    id = "ephemeral",
                    title = file.nameWithoutExtension.ifBlank { "Game" },
                    exeRelPath = file.name,
                    folderPath = file.parentFile?.absolutePath ?: ".",
                )
            }
            else -> null
        }
    }
    val profile by produceState<GameProfile?>(initialValue = null, game?.id, gameId, exePath) {
        val current = game
        value = when {
            current == null -> null
            gameId == null && exePath != null -> {
                val globals = container.settings.current()
                GameProfile(
                    preset = globals.defaultPreset,
                    stepBudget = globals.defaultStepBudget,
                    resolutionScale = globals.resolutionScale,
                    inputMode = globals.inputModeDefault,
                    audioEnabled = globals.audioEnabled,
                )
            }
            else -> container.libraryRepository.profileFor(current)
        }
    }
    val params by produceState<Array<String>?>(initialValue = null, gameId, exePath, profile) {
        val currentGame = game
        val currentProfile = profile
        val globals = container.settings.current()
        value = when {
            gameId == null && exePath == null -> emptyArray()
            currentGame == null || currentProfile == null -> null
            else -> LaunchFactory.build(
                currentGame,
                currentProfile,
                globalEnv = globals.envOverrides,
                logLevel = globals.logLevel.name,
            ).toWire()
        }
    }

    val currentParams = params
    if (currentParams == null) {
        Box(modifier = Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
            Text("Loading game…", style = MaterialTheme.typography.titleMedium)
        }
        return
    }

    key(currentParams.contentHashCode()) {
        PlaySession(
            container = container,
            game = game,
            profile = profile,
            params = currentParams,
            ephemeral = gameId == null,
            navController = navController,
        )
    }
}

@Composable
private fun PlaySession(
    container: AppContainer,
    game: Game?,
    profile: GameProfile?,
    params: Array<String>,
    ephemeral: Boolean,
    navController: androidx.navigation.NavController,
) {
    val context = LocalContext.current
    val nexView = remember { NexView(context).apply { launchParams = params } }
    var launched by remember { mutableStateOf(false) }
    var preset by remember { mutableStateOf(ProfilePreset.Medium) }
    var errorText by remember { mutableStateOf<String?>(null) }
    val sessionId = remember { UUID.randomUUID().toString() }
    var startedAt by remember { mutableLongStateOf(0L) }
    val launchedNow by rememberUpdatedState(launched)

    fun profileSnapshot(): String {
        val current = profile
        return if (current == null) {
            "preset=${preset.label}"
        } else {
            "preset=${current.preset.label} steps=${current.stepBudget} " +
                "scale=${current.resolutionScale} input=${current.inputMode.name}"
        }
    }

    val hudDefault by produceState(initialValue = false, container) {
        value = container.settings.current().hudDefault
    }
    var hudOn by remember(hudDefault) { mutableStateOf(hudDefault) }
    var telemetry by remember { mutableStateOf(dev.nexarch.bridge.SessionTelemetry.EMPTY) }
    var endedText by remember { mutableStateOf<String?>(null) }
    var audioMuted by remember(profile?.audioEnabled) {
        mutableStateOf(profile?.audioEnabled == false)
    }
    var lastInteractionAt by remember { mutableLongStateOf(0L) }
    var sheetVisible by remember { mutableStateOf(true) }
    var exitArmed by remember { mutableStateOf(false) }
    var lastExitCode by remember { mutableIntStateOf(-1) }
    var coverOffer by remember { mutableStateOf(false) }
    var coverDone by remember { mutableStateOf(false) }
    val coverExists by produceState(initialValue = false, game?.id) {
        value = withContext(Dispatchers.IO) {
            game?.let { container.coverStore.hasCover(File(it.folderPath)) } ?: false
        }
    }

    // --- input mode state (M5, plan §12) ----------------------------------
    var inputMode by remember(profile?.inputMode) {
        mutableStateOf(profile?.inputMode ?: InputMode.Direct)
    }
    val touchLayout = remember(profile?.touchLayout, game?.engineKind) {
        profile?.touchLayout?.let { TouchLayout.fromJson(it) }
            ?: TouchLayout.defaultsFor(
                game?.engineKind ?: dev.nexarch.domain.model.EngineKind.UNKNOWN,
            )
    }
    var menuOpen by remember { mutableStateOf(false) }
    var editing by remember { mutableStateOf(false) }
    var keyboardShown by remember { mutableStateOf(false) }
    var cursor by remember { mutableStateOf(Offset(400f, 225f)) }
    var imeText by remember { mutableStateOf("") }
    val imeFocusRequester = remember { androidx.compose.ui.focus.FocusRequester() }
    LaunchedEffect(keyboardShown) {
        if (keyboardShown) runCatching { imeFocusRequester.requestFocus() }
    }
    var viewSize by remember { mutableStateOf(IntSize(800, 450)) }
    val keyboardController = LocalSoftwareKeyboardController.current
    val activity = context as? Activity
    val settingsForRotation by container.settings.settings.collectAsState(
        initial = Settings.DEFAULT,
    )
    val allowRotation = (profile?.allowRotation ?: false) ||
        settingsForRotation.allowRotationInPlay

    fun clampCursor(value: Offset): Offset = Offset(
        value.x.coerceIn(0f, viewSize.width.toFloat().coerceAtLeast(1f)),
        value.y.coerceIn(0f, viewSize.height.toFloat().coerceAtLeast(1f)),
    )

    fun sendTouch(action: Int, pointer: Int) {
        NexBridge.nativeTouch(action, pointer, cursor.x, cursor.y)
    }

    val scope = rememberCoroutineScope()
    val audioManager = remember(context) {
        context.getSystemService(AudioManager::class.java)
    }
    val latencyClass by produceState(initialValue = LatencyClass.Balanced, container) {
        value = container.settings.current().audioLatencyClass
    }
    val audioEngine = remember(scope, audioManager, latencyClass) {
        AudioEngine(scope, audioManager, if (latencyClass == LatencyClass.Balanced) 2 else 1)
    }
    val logPump = remember(scope) { LogPump(scope) }

    DisposableEffect(audioEngine, logPump) {
        onDispose {
            audioEngine.stop()
            logPump.stop()
            if (launchedNow && startedAt > 0L) {
                val snapshot = profileSnapshot()
                val started = startedAt
                val endGameId = if (ephemeral) null else game?.id
                // Fire-and-forget on a fresh scope: the composition
                // scope may already be cancelling during dispose.
                CoroutineScope(SupervisorJob() + Dispatchers.IO).launch {
                    // Cached telemetry/exit: the bridge session may
                    // already be destroyed by the time dispose runs.
                    val current = telemetry
                    container.libraryRepository.recordSessionEnd(
                        PlaySession(
                            id = sessionId,
                            gameId = endGameId,
                            startedAt = started,
                            endedAt = System.currentTimeMillis(),
                            exitCode = lastExitCode.takeIf { it >= 0 }
                                ?: SessionHandle.guestExitCode().takeIf { it >= 0 },
                            presented = current.presented,
                            framesPresented = current.framesPresented,
                            stepsExecuted = current.steps,
                            apiCalls = current.apiCalls,
                            profileSnapshot = snapshot,
                            failureCode = SessionHandle.lastError().takeIf { it != 0 },
                            ephemeral = ephemeral,
                        ),
                    )
                    endGameId?.let { gameId ->
                        val folder = game?.folderPath?.let(::File)
                        if (folder != null) {
                            container.diagnosticsStore.markLastSession(folder, started)
                        }
                    }
                    (context.applicationContext as? dev.nexarch.NexArchApplication)
                        ?.clearCrashMarker()
                    dev.nexarch.util.ShellLog.log(
                        "session",
                        "ended game=${game?.title ?: "ephemeral"} " +
                            "presented=${current.presented} steps=${current.steps}",
                    )
                }
            }
        }
    }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(nexView, lifecycleOwner, launched) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> if (launched) {
                    nexView.onResumed()
                    audioEngine.resumeTrack()
                }
                Lifecycle.Event.ON_PAUSE -> {
                    nexView.onPaused()
                    audioEngine.pauseTrack()
                }
                else -> Unit
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose {
            lifecycleOwner.lifecycle.removeObserver(observer)
            nexView.onPaused()
        }
    }

    LaunchedEffect(launched) {
        if (!launched) return@LaunchedEffect
        var lastSteps = -1L
        var flatSinceMs = 0L
        var warnedFlat = false
        var warnedNoFrame = false
        var warnedAudio = false
        var lastUnderruns = 0L
        while (currentCoroutineContext().isActive) {
            delay(settingsForRotation.hudRefreshMs.toLong().coerceIn(100, 1_000))
            val next = SessionHandle.telemetry()
            telemetry = next
            val exit = SessionHandle.guestExitCode()
            if (exit >= 0) lastExitCode = exit
            if (exit >= 0 && endedText == null) {
                endedText = "Game exited (code $exit)."
            }
            if (!next.presented && next.sessionMs > 10_000 && !warnedNoFrame) {
                errorText =
                    "The game is running but nothing has been drawn yet. " +
                        "Open Diagnostics after exiting for details."
                warnedNoFrame = true
            }
            if (next.presented && !coverOffer && !coverDone && !coverExists &&
                game != null && settingsForRotation.autoCoverFromFirstFrame
            ) {
                coverOffer = true
            }
            if (next.steps == lastSteps && next.steps > 0) {
                if (flatSinceMs == 0L) flatSinceMs = next.sessionMs
                if (next.sessionMs - flatSinceMs > 5_000 && !warnedFlat) {
                    errorText = "The game appears stuck (no progress for 5 seconds)."
                    warnedFlat = true
                }
            } else {
                flatSinceMs = 0L
            }
            lastSteps = next.steps
            val underrunsNow = audioEngine.underruns
            if (underrunsNow - lastUnderruns >= 5 && !warnedAudio) {
                errorText =
                    "Audio is stuttering at this quality — a lower profile may run smoother."
                warnedAudio = true
            }
            lastUnderruns = underrunsNow
        }
    }

    LaunchedEffect(launched, menuOpen, editing, lastInteractionAt) {
        sheetVisible = true
        if (launched && !menuOpen && !editing) {
            delay(2_500)
            sheetVisible = false
        }
    }
    LaunchedEffect(exitArmed) {
        if (exitArmed) {
            delay(3_000)
            exitArmed = false
        }
    }
    LaunchedEffect(launched) {
        if (!launched) return@LaunchedEffect
        while (currentCoroutineContext().isActive) {
            GamepadInput.flush()
            delay(16)
        }
    }
    DisposableEffect(launched) {
        val manager = context.getSystemService(
            android.hardware.input.InputManager::class.java,
        )
        val listener = object : android.hardware.input.InputManager.InputDeviceListener {
            override fun onInputDeviceAdded(deviceId: Int) {}
            override fun onInputDeviceChanged(deviceId: Int) {}
            override fun onInputDeviceRemoved(deviceId: Int) {
                GamepadInput.onDeviceRemoved(deviceId)
            }
        }
        if (launched) manager?.registerInputDeviceListener(listener, null)
        onDispose { manager?.unregisterInputDeviceListener(listener) }
    }

    DisposableEffect(allowRotation, activity) {
        val previous = activity?.requestedOrientation
        activity?.requestedOrientation = if (allowRotation) {
            ActivityInfo.SCREEN_ORIENTATION_USER
        } else {
            ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE
        }
        onDispose {
            activity?.requestedOrientation =
                previous ?: ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
        }
    }

    LaunchedEffect(settingsForRotation.gamepadEnabled) {
        GamepadInput.enabled = settingsForRotation.gamepadEnabled
    }

    DisposableEffect(settingsForRotation.keepScreenOn) {
        val window = activity?.window
        if (settingsForRotation.keepScreenOn) {
            window?.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            nexView.keepScreenOn = true
        } else {
            window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            nexView.keepScreenOn = false
        }
        onDispose {
            window?.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    BackHandler(enabled = launched && !editing) { menuOpen = true }
    BackHandler(enabled = editing) {
        editing = false
        if (launched) nexView.onResumed()
    }

    DisposableEffect(launched) {
        if (launched) {
            PlayInputRouter.keyHandler = { event ->
                if (GamepadInput.onKey(event)) {
                    true
                } else {
                    NexBridge.nativeKey(
                        event.scanCode,
                        event.action == KeyEvent.ACTION_DOWN,
                    )
                    true
                }
            }
            PlayInputRouter.motionHandler = { event -> GamepadInput.onMotion(event) }
        }
        onDispose {
            PlayInputRouter.keyHandler = null
            PlayInputRouter.motionHandler = null
        }
    }

    fun startLogPump() {
        // Filename must match DiagnosticsStore.sessionLogFile(folder,
        // startedAt) lookup — use the recorded session start, not a
        // fresh timestamp (audit P0).
        val now = startedAt.takeIf { it > 0L } ?: System.currentTimeMillis()
        val file = if (game != null && !ephemeral) {
            File(File(File(game.folderPath, ".nexarch"), "logs"), "session-$now.log")
        } else {
            File(File(context.filesDir, "ephemeral-logs"), "session-$now.log")
        }
        logPump.start(file)
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .onSizeChanged { viewSize = it },
    ) {
        AndroidView(factory = { nexView }, modifier = Modifier.fillMaxSize())

        if (keyboardShown) {
            // Invisible IME target: committed text streams to the
            // guest as key events via nativeTextInput (plan §12.3).
            androidx.compose.foundation.text.BasicTextField(
                value = imeText,
                onValueChange = { new ->
                    val added = if (new.startsWith(imeText)) {
                        new.substring(imeText.length)
                    } else {
                        new
                    }
                    if (added.isNotEmpty()) NexBridge.nativeTextInput(added)
                    imeText = if (new.length > 32) "" else new
                },
                modifier = Modifier.size(1.dp).focusRequester(imeFocusRequester),
                textStyle = TextStyle(color = androidx.compose.ui.graphics.Color.Transparent),
                cursorBrush = androidx.compose.ui.graphics.SolidColor(
                    androidx.compose.ui.graphics.Color.Transparent,
                ),
            )
        }

        if (launched && !editing && inputMode == InputMode.Relative) {
            Box(
                Modifier
                    .fillMaxSize()
                    .pointerInput(launched) {
                        detectDragGestures(
                            onDragStart = { sendTouch(0, 0) },
                            onDragEnd = { sendTouch(1, 0) },
                            onDragCancel = { sendTouch(1, 0) },
                            onDrag = { change, dragAmount ->
                                cursor = clampCursor(
                                    Offset(
                                        cursor.x + dragAmount.x * 1.5f,
                                        cursor.y + dragAmount.y * 1.5f,
                                    ),
                                )
                                sendTouch(2, 0)
                                change.consume()
                            },
                        )
                    }
                    .pointerInput(launched) {
                        detectTapGestures(
                            onTap = {
                                sendTouch(0, 0)
                                sendTouch(1, 0)
                            },
                            onLongPressStart = { sendTouch(0, 1) },
                            onLongPressEnd = { sendTouch(1, 1) },
                            onLongPressCancel = { sendTouch(1, 1) },
                        )
                    }
                    .pointerInput(launched) {
                        // Two-finger tap = right click (§12.1).
                        awaitPointerEventScope {
                            while (true) {
                                val event = awaitPointerEvent()
                                val pressedCount = event.changes.count { it.pressed }
                                val anyDown = event.changes.any { it.changedToDown() }
                                if (pressedCount >= 2 && anyDown) {
                                    sendTouch(0, 1)
                                    sendTouch(1, 1)
                                }
                            }
                        }
                    },
            )
        }

        if (launched && !editing && inputMode == InputMode.Overlay) {
            TouchControlsOverlay(
                layout = touchLayout,
                onStickActive = { active -> sendTouch(if (active) 0 else 1, 0) },
                onStickDelta = { dx, dy ->
                    cursor = clampCursor(
                        Offset(cursor.x + dx * 1.5f, cursor.y + dy * 1.5f),
                    )
                    sendTouch(2, 0)
                },
                onButton = { kind, down ->
                    val pointer = if (kind == dev.nexarch.domain.session.TouchControlKind.RIGHT_CLICK) 1 else 0
                    sendTouch(if (down) 0 else 1, pointer)
                },
                onKeyButton = { scanCode, down -> NexBridge.nativeKey(scanCode, down) },
            )
        }

        if (editing) {
            TouchControlsEditor(
                initial = touchLayout,
                onSave = { newLayout ->
                    val currentGame = game
                    val currentProfile = profile
                    if (currentGame != null && currentProfile != null) {
                        scope.launch(Dispatchers.IO) {
                            container.libraryRepository.saveProfile(
                                currentGame,
                                currentProfile.copy(touchLayout = newLayout.toJson()),
                            )
                        }
                    }
                    editing = false
                    if (launched) nexView.onResumed()
                },
                onClose = {
                    editing = false
                    if (launched) nexView.onResumed()
                },
            )
        }

        if (menuOpen) {
            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                Surface(color = MaterialTheme.colorScheme.surface) {
                    Column(
                        Modifier.padding(Dimens.screenPadding),
                        verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
                    ) {
                        Text(
                            game?.title ?: "Game",
                            style = MaterialTheme.typography.titleMedium,
                        )
                        Button(onClick = { menuOpen = false }) { Text("Resume") }
                        TextButton(
                            onClick = {
                                menuOpen = false
                                nexView.restartSession()
                            },
                        ) { Text("Restart session") }
                        TextButton(
                            onClick = { hudOn = !hudOn; lastInteractionAt = System.currentTimeMillis() },
                        ) { Text("HUD: ${if (hudOn) "On" else "Off"}") }
                        Text(
                            "Input mode: ${inputMode.name}",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                            InputMode.entries.forEach { mode ->
                                TextButton(
                                    onClick = { inputMode = mode },
                                    enabled = inputMode != mode,
                                ) { Text(mode.name) }
                            }
                        }
                        TextButton(
                            onClick = {
                                audioMuted = !audioMuted
                                audioEngine.setEnabled(!audioMuted)
                            },
                        ) { Text(if (audioMuted) "Unmute audio" else "Mute audio") }
                        TextButton(
                            onClick = {
                                if (keyboardShown) {
                                    keyboardController?.hide()
                                } else {
                                    keyboardController?.show()
                                }
                                keyboardShown = !keyboardShown
                            },
                        ) { Text("Keyboard") }
                        if (inputMode == InputMode.Overlay) {
                            TextButton(
                                onClick = {
                                    menuOpen = false
                                    editing = true
                                    nexView.onPaused()
                                },
                            ) { Text("Edit touch controls") }
                        }
                        if (game != null) {
                            TextButton(
                                onClick = {
                                    menuOpen = false
                                    navController.navigate("diagnostics?gameId=${game.id}")
                                },
                            ) { Text("Diagnostics") }
                        }
                        TextButton(
                            onClick = {
                                if (exitArmed) {
                                    menuOpen = false
                                    navController.popBackStack()
                                } else {
                                    exitArmed = true
                                }
                            },
                        ) { Text(if (exitArmed) "Tap again to exit" else "Exit game") }
                    }
                }
            }
        }

        if (hudOn && launched) {
            Surface(
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .padding(Dimens.screenPadding),
                color = MaterialTheme.colorScheme.surfaceVariant,
            ) {
                Column(modifier = Modifier.padding(Dimens.spacingSm)) {
                    val fps = if (telemetry.sessionMs > 0) {
                        telemetry.framesPresented * 1000 / telemetry.sessionMs
                    } else {
                        0
                    }
                    Text("FPS $fps", style = MaterialTheme.typography.bodySmall)
                    Text("Steps ${telemetry.steps}", style = MaterialTheme.typography.bodySmall)
                    Text(
                        if (telemetry.presented) "● Presented" else "○ No frame yet",
                        style = MaterialTheme.typography.bodySmall,
                    )
                    Text(
                        "Audio underruns ${audioEngine.underruns}",
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
        }
        if (launched && !sheetVisible && !menuOpen) {
            Surface(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .padding(Dimens.screenPadding),
                color = MaterialTheme.colorScheme.surfaceVariant,
            ) {
                TextButton(
                    onClick = { lastInteractionAt = System.currentTimeMillis() },
                ) {
                    Text("⋯")
                }
            }
        }
        endedText?.let { message ->
            Surface(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = Dimens.spacingLg),
                color = MaterialTheme.colorScheme.surface,
            ) {
                Column(modifier = Modifier.padding(Dimens.screenPadding)) {
                    Text(message, style = MaterialTheme.typography.titleMedium)
                    Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                        Button(
                            onClick = {
                                endedText = null
                                lastExitCode = -1
                                nexView.restartSession()
                            },
                        ) { Text("Play again") }
                        TextButton(onClick = { navController.popBackStack() }) {
                            Text("Back")
                        }
                    }
                }
            }
        }
        if (sheetVisible || !launched) {
        Surface(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth(),
            color = MaterialTheme.colorScheme.surface,
        ) {
            Column(
                modifier = Modifier.padding(Dimens.screenPadding),
                verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
            ) {
                game?.title?.let {
                    Text(it, style = MaterialTheme.typography.titleMedium)
                }
                errorText?.let { message ->
                    Text(
                        text = message,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                if (coverOffer) {
                    Button(
                        onClick = {
                            coverOffer = false
                            coverDone = true
                            val currentGame = game
                            if (currentGame != null) {
                                scope.launch(Dispatchers.IO) {
                                    val bytes = NexBridge.nativeCaptureFrame(512, 512)
                                    if (bytes.isNotEmpty()) {
                                        container.coverStore.saveCapture(
                                            File(currentGame.folderPath),
                                            bytes,
                                        )
                                    }
                                }
                            }
                        },
                    ) { Text("Use this frame as cover") }
                }
                Text(
                    text = stringResource(R.string.play_stub_note),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                    ProfilePreset.entries.forEach { option ->
                        Button(
                            onClick = {
                                preset = option
                                lastInteractionAt = System.currentTimeMillis()
                                if (launched) {
                                    NexBridge.nativeSetProfileCode(option.code)
                                    NexBridge.nativeSetStepBudget(option.stepsPerFrame)
                                }
                            },
                            enabled = preset != option,
                        ) {
                            Text(option.label)
                        }
                    }
                }
                if (launched) {
                    androidx.compose.material3.TextButton(
                        onClick = { menuOpen = true; lastInteractionAt = System.currentTimeMillis() },
                    ) {
                        Text("Menu")
                    }
                }
                androidx.compose.material3.TextButton(
                    onClick = { hudOn = !hudOn; lastInteractionAt = System.currentTimeMillis() },
                ) {
                    Text("HUD: ${if (hudOn) "On" else "Off"}")
                }
                Button(
                    onClick = {
                        nexView.setProfile(preset.code)
                        NexBridge.nativeSetStepBudget(preset.stepsPerFrame)
                        launched = true
                        lastInteractionAt = System.currentTimeMillis()
                        errorText = null
                        startedAt = System.currentTimeMillis()
                        scope.launch(Dispatchers.IO) {
                            container.libraryRepository.recordSessionStart(
                                PlaySession(
                                    id = sessionId,
                                    gameId = game?.id,
                                    startedAt = startedAt,
                                    profileSnapshot = profileSnapshot(),
                                    ephemeral = ephemeral,
                                ),
                            )
                        }
                        nexView.onResumed()
                        audioEngine.start()
                        audioEngine.setEnabled(profile?.audioEnabled ?: true)
                        startLogPump()
                        scope.launch {
                            delay(900)
                            val code = SessionHandle.lastError()
                            if (code != 0) {
                                errorText = SessionHandle.errorMessage(code)
                            }
                        }
                    },
                ) {
                    Text(stringResource(R.string.launch))
                }
            }
        }
        }
    }
}
