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
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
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
import dev.nexarch.bridge.AudioStats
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
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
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
            Text(stringResource(R.string.play_loading_game), style = MaterialTheme.typography.titleMedium)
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

@OptIn(ExperimentalMaterial3Api::class)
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
    // Bumped on in-screen restart: re-arms the watchdog effect's
    // locals (warnedFlat/warnedNoFrame/...) for the new guest session.
    var restartTick by remember { mutableIntStateOf(0) }
    var preset by remember(profile?.preset) {
        mutableStateOf(profile?.preset ?: ProfilePreset.Medium)
    }
    var errorText by remember { mutableStateOf<String?>(null) }
    var lastBridgeError by remember { mutableIntStateOf(0) }
    var sessionFailureCode by remember { mutableStateOf<Int?>(null) }
    var audioStats by remember { mutableStateOf(AudioStats.EMPTY) }
    var stepsPerSecond by remember { mutableLongStateOf(0L) }
    var audioSuggestion by remember { mutableStateOf<String?>(null) }
    var showPausedChip by remember { mutableStateOf(false) }
    var wasPaused by remember { mutableStateOf(false) }
    val sessionId = remember { UUID.randomUUID().toString() }
    var startedAt by remember { mutableLongStateOf(0L) }
    val launchedNow by rememberUpdatedState(launched)

    var telemetry by remember { mutableStateOf(dev.nexarch.bridge.SessionTelemetry.EMPTY) }

    fun profileSnapshot(): String {
        val current = profile
        // Record the SELECTED preset (play-audit): the preset buttons
        // mutate `preset`, not the profile — using current.preset here
        // misrecorded every mid-session quality change.
        val base = if (current == null) {
            "preset=${preset.label}"
        } else {
            "preset=${preset.label} steps=${current.stepBudget} " +
                "scale=${current.resolutionScale} input=${current.inputMode.name}"
        }
        // §13.2: audio underruns are recorded on the session row.
        return "$base audioUnderruns=${audioStats.underruns} " +
            "audioFramesRead=${audioStats.framesRead} destroyMs=${telemetry.destroyMs}"
    }

    // Bridge create failures surface as verdict cards (§16.3), never
    // a silent black surface.
    LaunchedEffect(nexView) {
        nexView.onSessionError = { code ->
            lastBridgeError = code
            // Persist the code so the session row carries the failure
            // even if later telemetry polls read 0 (guard-audit #2).
            sessionFailureCode = code
            if (errorText == null) {
                errorText = if (!NexBridge.available) {
                    "Engine library failed to load: " +
                        (NexBridge.loadFailureMessage() ?: "unknown error")
                } else {
                    SessionHandle.errorMessage(code)
                }
            }
        }
    }

    val hudDefault by produceState(initialValue = false, container) {
        value = container.settings.current().hudDefault
    }
    var hudOn by remember(hudDefault) { mutableStateOf(hudDefault) }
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

    /** Clear per-guest verdict state before an in-screen restart so
     *  the old session's "exited"/failure card doesn't contradict (or
     *  suppress watchdog verdicts for) the new session. */
    fun resetForRestart() {
        errorText = null
        endedText = null
        sessionFailureCode = null
        lastBridgeError = 0
        lastExitCode = -1
        restartTick++
    }

    // --- input mode state (M5, plan §12) ----------------------------------
    var inputMode by remember(profile?.inputMode) {
        mutableStateOf(profile?.inputMode ?: InputMode.Direct)
    }
    // Ephemeral runs have no profile row to save to: remember the
    // editor's result in-memory so closing the editor doesn't
    // silently discard the user's layout (play-audit).
    var editedTouchLayout by remember { mutableStateOf<TouchLayout?>(null) }
    val touchLayout = remember(profile?.touchLayout, game?.engineKind, editedTouchLayout) {
        // Legacy sidecars may carry "{}" (no seeded layout): fall
        // back to the engine defaults rather than an empty overlay.
        editedTouchLayout
            ?: profile?.touchLayout?.let { TouchLayout.fromJson(it) }
                ?.takeIf { it.controls.isNotEmpty() }
            ?: TouchLayout.defaultsFor(
                game?.engineKind ?: dev.nexarch.domain.model.EngineKind.UNKNOWN,
            )
    }
    var menuOpen by remember { mutableStateOf(false) }
    var editing by remember { mutableStateOf(false) }
    // Touch forwarding only while no overlay captures input (§12.4).
    LaunchedEffect(menuOpen, editing) {
        nexView.touchForwardingEnabled = !menuOpen && !editing
    }
    val menuOpenNow by rememberUpdatedState(menuOpen)
    val editingNow by rememberUpdatedState(editing)
    LaunchedEffect(showPausedChip) {
        if (showPausedChip) {
            delay(2_000)
            showPausedChip = false
        }
    }
    var keyboardShown by remember { mutableStateOf(false) }
    // Starts at (0,0) until first layout: onSizeChanged centers it
    // (play-audit: hardcoded 400,225 was off-center/clamped on most
    // aspect ratios before the first real size landed).
    var cursor by remember { mutableStateOf(Offset.Zero) }
    var cursorInitialized by remember { mutableStateOf(false) }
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
        if (!NexBridge.available) return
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
    val audioEngineNow by rememberUpdatedState(audioEngine)

    // Engine-scoped teardown ONLY (play-audit High): this effect used
    // to also record the session end on dispose. audioEngine is
    // recreated when latencyClass resolves (Balanced -> actual),
    // which fired that dispose MID-SESSION — writing an end row,
    // finishing the log pump, and copying last-session.log while the
    // game kept running.
    DisposableEffect(audioEngine) {
        onDispose { audioEngine.stop() }
    }

    // A recreated engine must actually be started/reconfigured:
    // start() is idempotent, setEnabled/setVolume reapply the
    // session's mute + persisted volume to the fresh instance.
    LaunchedEffect(audioEngine, launched, audioMuted) {
        if (launched) {
            audioEngine.start()
            audioEngine.setEnabled(!audioMuted && (profile?.audioEnabled ?: true))
            audioEngine.setVolume(settingsForRotation.audioVolume)
        }
    }

    DisposableEffect(Unit) {
        onDispose {
            audioEngineNow.stop()
            if (launchedNow && startedAt > 0L) {
                val snapshot = profileSnapshot()
                val started = startedAt
                val endGameId = if (ephemeral) null else game?.id
                val failureOverride = sessionFailureCode
                // Fire-and-forget on a fresh scope: the composition
                // scope may already be cancelling during dispose.
                CoroutineScope(SupervisorJob() + Dispatchers.IO).launch {
                    // Flush/close the log writer before copying it to
                    // last-session.log (§16.2) — no half-flushed file.
                    runCatching { logPump.finish() }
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
                            failureCode = failureOverride
                                ?: SessionHandle.lastError().takeIf { it != 0 },
                            ephemeral = ephemeral,
                        ),
                    )
                    endGameId?.let { gameId ->
                        val folder = game?.folderPath?.let(::File)
                        if (folder != null) {
                            container.diagnosticsStore.markLastSession(folder, started)
                        }
                    }
                    runCatching {
                        dev.nexarch.util.ShellLog.log(
                            "session",
                            "destroyMs=${SessionHandle.telemetry().destroyMs}",
                        )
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
    // Keyed WITHOUT `launched` (play-audit): with it as a key, the
    // false->true transition disposed the old effect AFTER the Launch
    // tap had called nexView.onResumed(), and onDispose's onPaused()
    // silently re-paused the just-started session. The observer reads
    // launchedNow instead; registration happens once.
    DisposableEffect(nexView, lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> if (launchedNow) {
                    nexView.onResumed()
                    audioEngine.resumeTrack()
                    if (wasPaused) {
                        // §7.5 Paused state: brief chip on return.
                        showPausedChip = true
                        wasPaused = false
                    }
                }
                Lifecycle.Event.ON_PAUSE -> {
                    nexView.onPaused()
                    audioEngine.pauseTrack()
                    if (launchedNow) wasPaused = true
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

    LaunchedEffect(launched, restartTick) {
        if (!launched) return@LaunchedEffect
        var lastSteps = -1L
        var lastStepsAtMs = 0L
        var flatSinceMs = 0L
        var warnedFlat = false
        var warnedNoFrame = false
        var warnedAudio = false
        var lastUnderruns = 0L
        var storageCheckAtMs = 0L
        // First verdict wins (§16.3): later watchdogs never overwrite
        // an earlier, more specific explanation.
        fun verdict(message: String) {
            if (errorText == null) errorText = message
        }
        while (currentCoroutineContext().isActive) {
            delay(settingsForRotation.hudRefreshMs.toLong().coerceIn(100, 1_000))
            val next = SessionHandle.telemetry()
            telemetry = next
            audioStats = SessionHandle.audioStats()
            // Don't overwrite a create-failure code with the 0
            // default SessionHandle returns when unavailable (#2).
            if (NexBridge.available) {
                lastBridgeError = SessionHandle.lastError()
            }
            if (lastStepsAtMs > 0 && next.sessionMs > lastStepsAtMs) {
                stepsPerSecond =
                    (next.steps - lastSteps) * 1000 / (next.sessionMs - lastStepsAtMs)
            }
            val exit = SessionHandle.guestExitCode()
            if (exit >= 0) lastExitCode = exit
            if (exit >= 0 && endedText == null) {
                endedText = buildString {
                    append("Game exited (code $exit).")
                    audioSuggestion?.let { append(" ").append(it) }
                }
            }
            // Storage-vanished verdict (§16.3): SD ejected / folder
            // deleted mid-play, checked ~1×/s.
            val currentGame = game
            if (currentGame != null && next.sessionMs - storageCheckAtMs > 1_000) {
                storageCheckAtMs = next.sessionMs
                val gone = withContext(Dispatchers.IO) {
                    !File(currentGame.folderPath).isDirectory
                }
                if (gone) {
                    sessionFailureCode = -3
                    verdict(
                        "Storage went away mid-game — the game folder is no longer reachable.",
                    )
                }
            }
            if (!next.presented && next.sessionMs > 10_000 && !warnedNoFrame) {
                verdict(
                    "The game is running but nothing has been drawn yet. " +
                        "Try a different profile if this persists.",
                )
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
                    verdict("The game appears stuck (no progress for 5 seconds).")
                    warnedFlat = true
                }
            } else {
                flatSinceMs = 0L
            }
            lastSteps = next.steps
            lastStepsAtMs = next.sessionMs
            // Sustained underruns (§13.2): bridge counters, verdict
            // card now, profile suggestion on exit when High.
            val underrunsNow = audioStats.underruns
            if (underrunsNow - lastUnderruns >= 5 && !warnedAudio) {
                verdict("Audio is stuttering at this quality.")
                if (preset == ProfilePreset.High) {
                    audioSuggestion =
                        "Quality drops audio fidelity — Medium profile may run smoother."
                }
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
            // Input forwarding is gated while a menu/editor captures
            // the screen (§12.4).
            if (!menuOpenNow && !editingNow) GamepadInput.flush()
            delay(16)
        }
    }
    LaunchedEffect(audioEngine, settingsForRotation.audioVolume) {
        audioEngine.setVolume(settingsForRotation.audioVolume)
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

    // Back priority: hide IME keyboard -> close editor -> open menu.
    // The menu handler is disabled while the sheet is open so the
    // sheet's own back handling (dismiss) can win instead of this
    // handler re-setting menuOpen = true forever (play-audit).
    BackHandler(enabled = keyboardShown) {
        keyboardShown = false
        keyboardController?.hide()
    }
    BackHandler(enabled = launched && !editing && !menuOpen) { menuOpen = true }
    BackHandler(enabled = editing) {
        editing = false
        if (launched) nexView.onResumed()
    }

    // Split-screen (§12.4): pause in a multi-window tile instead of
    // running in a sub-480p window; resume on leaving it.
    DisposableEffect(launched) {
        if (launched) {
            PlayInputRouter.multiWindowHandler = { inMultiWindow ->
                if (inMultiWindow) {
                    nexView.onPaused()
                    audioEngine.pauseTrack()
                    showPausedChip = true
                } else {
                    nexView.onResumed()
                    audioEngine.resumeTrack()
                }
            }
            PlayInputRouter.keyHandler = { event ->
                if (menuOpenNow || editingNow || !NexBridge.available) {
                    false
                } else if (GamepadInput.onKey(event)) {
                    true
                } else {
                    NexBridge.nativeKey(
                        event.scanCode,
                        event.action == KeyEvent.ACTION_DOWN,
                    )
                    true
                }
            }
            PlayInputRouter.motionHandler = { event ->
                if (!menuOpenNow && !editingNow) GamepadInput.onMotion(event)
            }
        }
        onDispose {
            PlayInputRouter.keyHandler = null
            PlayInputRouter.motionHandler = null
            PlayInputRouter.multiWindowHandler = null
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
        logPump.start(file, "game=${game?.id ?: "ephemeral"} session=$sessionId")
    }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .onSizeChanged { size ->
                viewSize = size
                if (!cursorInitialized && size.width > 0 && size.height > 0) {
                    cursor = Offset(size.width / 2f, size.height / 2f)
                    cursorInitialized = true
                }
            },
    ) {
        AndroidView(factory = { nexView }, modifier = Modifier.fillMaxSize())

        if (keyboardShown) {
            // Invisible IME target: committed text streams to the
            // guest as key events via nativeTextInput (plan §12.3).
            androidx.compose.foundation.text.BasicTextField(
                value = imeText,
                onValueChange = { raw ->
                    // Cap BEFORE diffing (play-audit): the old code sent
                    // the full text to the guest, then reset imeText to
                    // "" — guest and field desynced permanently and the
                    // next keystroke re-sent everything as backspaces.
                    val new = raw.take(32)
                    if (!NexBridge.available) {
                        imeText = new
                        return@BasicTextField
                    }
                    fun backspace(count: Int) {
                        // PC scan code 0x0E = Backspace (§12.3 soft keys
                        // are key events, not committed text).
                        repeat(count) {
                            NexBridge.nativeKey(0x0E, true)
                            NexBridge.nativeKey(0x0E, false)
                        }
                    }
                    when {
                        new.startsWith(imeText) -> {
                            val added = new.substring(imeText.length)
                            if (added.isNotEmpty()) NexBridge.nativeTextInput(added)
                        }
                        imeText.startsWith(new) -> {
                            backspace(imeText.length - new.length)
                        }
                        else -> {
                            backspace(imeText.length)
                            if (new.isNotEmpty()) NexBridge.nativeTextInput(new)
                        }
                    }
                    imeText = new
                },
                modifier = Modifier.size(1.dp).focusRequester(imeFocusRequester),
                textStyle = TextStyle(color = androidx.compose.ui.graphics.Color.Transparent),
                cursorBrush = androidx.compose.ui.graphics.SolidColor(
                    androidx.compose.ui.graphics.Color.Transparent,
                ),
            )
        }

        if (launched && !editing && !menuOpen && inputMode == InputMode.Relative) {
            Box(
                Modifier
                    .fillMaxSize()
                    .pointerInput(launched) {
                        detectDragGestures(
                            onDragStart = { sendTouch(0, 0) },
                            onDragEnd = { sendTouch(1, 0) },
                            onDragCancel = { sendTouch(1, 0) },
                            onDrag = { change, dragAmount ->
                                val sensitivity = profile?.touchSensitivity ?: 1.5f
                                cursor = clampCursor(
                                    Offset(
                                        cursor.x + dragAmount.x * sensitivity,
                                        cursor.y + dragAmount.y * sensitivity,
                                    ),
                                )
                                sendTouch(2, 0)
                                change.consume()
                            },
                        )
                    }
                    .pointerInput(launched) {
                        // Tap = click; long-press hold = mouse-down
                        // hold on pointer 0 (§12.1). detectTapGestures
                        // has no release callback and
                        // waitForUpOrCancellation is restricted-scope
                        // only in this Compose version, so drive it
                        // from the raw stream with uptime checks:
                        // release <500 ms = tap click; held >=500 ms
                        // = mouse down at threshold, up at release.
                        awaitPointerEventScope {
                            while (true) {
                                val first = awaitPointerEvent()
                                val downChange = first.changes
                                    .firstOrNull { it.changedToDown() } ?: continue
                                downChange.consume()
                                val downTime = downChange.uptimeMillis
                                val downPosition = downChange.position
                                var held = false
                                var finished = false
                                while (!finished) {
                                    val event = awaitPointerEvent()
                                    val change = event.changes
                                        .firstOrNull { it.id == downChange.id } ?: continue
                                    // Long-press hold only counts while
                                    // (nearly) stationary; a drag past
                                    // touch slop belongs to the drag
                                    // detector — firing a second
                                    // mouse-down here double-drove the
                                    // guest cursor (play-audit).
                                    val moved = (change.position - downPosition)
                                        .getDistance() > viewConfiguration.touchSlop
                                    if (!held && !moved &&
                                        event.changes.firstOrNull()?.uptimeMillis
                                            ?.let { it - downTime >= 500L } == true
                                    ) {
                                        held = true
                                        sendTouch(0, 0)
                                    }
                                    if (!change.pressed) {
                                        if (held) {
                                            sendTouch(1, 0)
                                        } else {
                                            sendTouch(0, 0)
                                            sendTouch(1, 0)
                                        }
                                        finished = true
                                    } else {
                                        change.consume()
                                    }
                                }
                            }
                        }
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

        if (launched && !editing && !menuOpen && inputMode == InputMode.Overlay) {
            TouchControlsOverlay(
                layout = touchLayout,
                onStickActive = { active -> sendTouch(if (active) 0 else 1, 0) },
                onStickDelta = { dx, dy ->
                    val sensitivity = profile?.touchSensitivity ?: 1.5f
                    cursor = clampCursor(
                        Offset(cursor.x + dx * sensitivity, cursor.y + dy * sensitivity),
                    )
                    sendTouch(2, 0)
                },
                onButton = { kind, down ->
                    val pointer = if (kind == dev.nexarch.domain.session.TouchControlKind.RIGHT_CLICK) 1 else 0
                    sendTouch(if (down) 0 else 1, pointer)
                },
                onKeyButton = { scanCode, down ->
                    if (NexBridge.available) NexBridge.nativeKey(scanCode, down)
                },
            )
        }

        if (editing) {
            TouchControlsEditor(
                initial = touchLayout,
                onSave = { newLayout ->
                    editedTouchLayout = newLayout
                    val currentGame = game
                    val currentProfile = profile
                    if (currentGame != null && currentProfile != null) {
                        // Close only after the write lands
                        // (play-audit): the old code resumed the game
                        // immediately and dropped save failures on
                        // the floor via an unguarded launch.
                        scope.launch(Dispatchers.IO) {
                            val result = runCatching {
                                container.libraryRepository.saveProfile(
                                    currentGame,
                                    currentProfile.copy(touchLayout = newLayout.toJson()),
                                )
                            }
                            withContext(Dispatchers.Main) {
                                val failure = result.exceptionOrNull()
                                if (failure != null) {
                                    dev.nexarch.util.ShellLog.log(
                                        "play",
                                        "touch layout save failed: ${failure.message}",
                                    )
                                    errorText =
                                        "Couldn't save the touch layout: ${failure.message}"
                                }
                                editing = false
                                if (launched) nexView.onResumed()
                            }
                        }
                    } else {
                        // Ephemeral/no-profile run: in-memory override
                        // above keeps the layout for this session —
                        // don't silently discard it (play-audit).
                        editing = false
                        if (launched) nexView.onResumed()
                    }
                },
                onClose = {
                    editing = false
                    if (launched) nexView.onResumed()
                },
            )
        }

        if (menuOpen) {
            ModalBottomSheet(onDismissRequest = { menuOpen = false }) {
                    Column(
                        Modifier.padding(Dimens.screenPadding),
                        verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
                    ) {
                        Text(
                            game?.title ?: "Game",
                            style = MaterialTheme.typography.titleMedium,
                        )
                        Button(onClick = { menuOpen = false }) { Text(stringResource(R.string.play_resume)) }
                        TextButton(
                            onClick = {
                                menuOpen = false
                                resetForRestart()
                                nexView.restartSession()
                            },
                        ) { Text(stringResource(R.string.play_restart_session)) }
                        TextButton(
                            onClick = { hudOn = !hudOn; lastInteractionAt = System.currentTimeMillis() },
                        ) { Text(stringResource(R.string.play_hud_toggle, stringResource(if (hudOn) R.string.play_on else R.string.play_off))) }
                        Text(
                            stringResource(R.string.play_input_mode_line, inputMode.name),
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
                        ) { Text(stringResource(R.string.play_keyboard)) }
                        TextButton(
                            onClick = {
                                menuOpen = false
                                inputMode = InputMode.Overlay
                                editing = true
                                nexView.onPaused()
                            },
                        ) { Text(stringResource(R.string.play_edit_touch_controls)) }
                        TextButton(
                            onClick = {
                                menuOpen = false
                                val diagGameId = game?.takeIf { !ephemeral }?.id
                                if (diagGameId != null) {
                                    navController.navigate("diagnostics?gameId=$diagGameId")
                                } else {
                                    navController.navigate("diagnostics")
                                }
                            },
                        ) { Text(stringResource(R.string.details_diagnostics)) }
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

        // Top-left pause/menu button + HUD column (§7.5).
        if (launched && !menuOpen && !editing) {
            Column(
                modifier = Modifier
                    .align(Alignment.TopStart)
                    .padding(Dimens.screenPadding),
                verticalArrangement = Arrangement.spacedBy(Dimens.spacingSm),
            ) {
                Surface(color = MaterialTheme.colorScheme.surfaceVariant) {
                    TextButton(onClick = { menuOpen = true }) {
                        androidx.compose.foundation.Image(
                            painter = androidx.compose.ui.res.painterResource(R.drawable.ic_pause),
                            contentDescription = "Pause menu",
                            modifier = Modifier.size(18.dp),
                        )
                        Text(stringResource(R.string.play_menu))
                    }
                }
                if (hudOn) {
                    Surface(color = MaterialTheme.colorScheme.surfaceVariant) {
                        Column(modifier = Modifier.padding(Dimens.spacingSm)) {
                            val fps = if (telemetry.sessionMs > 0) {
                                telemetry.framesPresented * 1000 / telemetry.sessionMs
                            } else {
                                0
                            }
                            val sessionSeconds = telemetry.sessionMs / 1000
                            val mm = sessionSeconds / 60
                            val ss = sessionSeconds % 60
                            Text(stringResource(R.string.play_hud_fps, fps), style = MaterialTheme.typography.bodySmall)
                            Text(
                                stringResource(R.string.play_hud_steps_profile, stepsPerSecond, preset.label),
                                style = MaterialTheme.typography.bodySmall,
                            )
                            Text(stringResource(R.string.play_session_d_02d).format(mm, ss),
                                style = MaterialTheme.typography.bodySmall,
                            )
                            Text(
                                stringResource(if (telemetry.presented) R.string.play_hud_presented else R.string.play_hud_no_frame),
                                style = MaterialTheme.typography.bodySmall,
                            )
                            Text(
                                stringResource(R.string.play_audio_underruns, audioStats.underruns) +
                                    if (audioMuted) stringResource(R.string.play_audio_muted_suffix) else "",
                                style = MaterialTheme.typography.bodySmall,
                                color = if (audioStats.underruns > 0) {
                                    MaterialTheme.colorScheme.error
                                } else {
                                    MaterialTheme.colorScheme.onSurfaceVariant
                                },
                            )
                        }
                    }
                }
            }
        }
        if (showPausedChip && launched) {
            Surface(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = Dimens.spacingLg),
                color = MaterialTheme.colorScheme.surfaceVariant,
            ) {
                Text(stringResource(R.string.play_paused),
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.padding(
                        horizontal = Dimens.screenPadding,
                        vertical = Dimens.spacingSm,
                    ),
                )
            }
        }
        if (launched && !telemetry.presented && errorText == null && endedText == null) {
            // Starting state (§7.5): black surface + spinner until
            // the first presented frame (or the 10 s watchdog card).
            Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    CircularProgressIndicator()
                    Text(
                        stringResource(R.string.play_starting, game?.exeRelPath?.substringAfterLast('/') ?: "game"),
                        style = MaterialTheme.typography.bodyMedium,
                        modifier = Modifier.padding(top = Dimens.spacingSm),
                    )
                }
            }
        }
        errorText?.takeIf { launched && endedText == null }?.let { message ->
            // Verdict card (§16.3) with evidence + next action. This
            // renders regardless of sheet visibility, so watchdogs
            // firing after the sheet auto-hides are still seen.
            Surface(
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = Dimens.spacingLg)
                    .padding(horizontal = Dimens.screenPadding),
                color = MaterialTheme.colorScheme.surface,
            ) {
                Column(modifier = Modifier.padding(Dimens.screenPadding)) {
                    Text(
                        message,
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.error,
                    )
                    Text(
                        stringResource(
                            R.string.play_verdict_evidence,
                            lastBridgeError,
                            telemetry.steps,
                            telemetry.framesPresented,
                            telemetry.sessionMs / 1000,
                            telemetry.apiCalls,
                        ),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(Dimens.spacingSm)) {
                        Button(
                            onClick = {
                                val diagGameId = game?.takeIf { !ephemeral }?.id
                                if (diagGameId != null) {
                                    navController.navigate("diagnostics?gameId=$diagGameId")
                                } else {
                                    navController.navigate("diagnostics")
                                }
                            },
                        ) { Text(stringResource(R.string.nav_view_diagnostics)) }
                        TextButton(onClick = { errorText = null }) { Text(stringResource(R.string.nav_dismiss)) }
                    }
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
                                resetForRestart()
                                nexView.restartSession()
                            },
                        ) { Text(stringResource(R.string.play_play_again)) }
                        if (ephemeral && game != null) {
                            // §9.2: an ephemeral run can be registered
                            // from the ended-session card.
                            TextButton(
                                onClick = {
                                    container.pendingImportFolder.value = game.folderPath
                                    navController.navigate("import")
                                },
                            ) { Text(stringResource(R.string.browse_add_to_library)) }
                        }
                        TextButton(onClick = { navController.popBackStack() }) {
                            Text(stringResource(R.string.play_back))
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
                                    val bytes = if (NexBridge.available) {
                                        runCatching { NexBridge.nativeCaptureFrame(512, 512) }
                                            .getOrNull()
                                    } else {
                                        null
                                    }
                                    if (bytes != null && bytes.isNotEmpty()) {
                                        container.coverStore.saveCapture(
                                            File(currentGame.folderPath),
                                            bytes,
                                        )
                                    }
                                }
                            }
                        },
                    ) { Text(stringResource(R.string.play_use_this_frame_as_cover)) }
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
                                if (launched && NexBridge.available) {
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
                        Text(stringResource(R.string.play_menu_2))
                    }
                }
                androidx.compose.material3.TextButton(
                    onClick = { hudOn = !hudOn; lastInteractionAt = System.currentTimeMillis() },
                ) {
                    Text(stringResource(R.string.play_hud_toggle, stringResource(if (hudOn) R.string.play_on else R.string.play_off)))
                }
                Button(
                    onClick = {
                        // Bridge-missing dead-end guard (guard-audit #1):
                        // never enter launched state without a session —
                        // the Starting spinner could never resolve.
                        if (!NexBridge.available) {
                            sessionFailureCode = 5
                            lastBridgeError = 5
                            errorText =
                                "Engine library failed to load: " +
                                    (NexBridge.loadFailureMessage() ?: "unknown error")
                            return@Button
                        }
                        nexView.setProfile(preset.code)
                        if (NexBridge.available) {
                            NexBridge.nativeSetStepBudget(preset.stepsPerFrame)
                        }
                        launched = true
                        lastInteractionAt = System.currentTimeMillis()
                        errorText = null
                        startedAt = System.currentTimeMillis()
                        scope.launch(Dispatchers.IO) {
                            // Guarded (play-audit): an unguarded failure
                            // here (FK violation, IO error) crashed the
                            // composition scope — taking the just-launched
                            // game with it. Log and continue playing.
                            runCatching {
                                container.libraryRepository.recordSessionStart(
                                    PlaySession(
                                        id = sessionId,
                                        // Ephemeral runs have no library row;
                                        // the FK requires NULL, not "ephemeral".
                                        gameId = if (ephemeral) null else game?.id,
                                        startedAt = startedAt,
                                        profileSnapshot = profileSnapshot(),
                                        ephemeral = ephemeral,
                                    ),
                                )
                            }.onFailure { error ->
                                dev.nexarch.util.ShellLog.log(
                                    "play",
                                    "recordSessionStart failed: ${error.message}",
                                )
                            }
                            runCatching {
                                game?.let { currentGame ->
                                    if (currentGame.exeRelPath.isNotEmpty()) {
                                        container.settings.recordRecentExe(
                                            File(currentGame.folderPath, currentGame.exeRelPath)
                                                .absolutePath,
                                        )
                                    }
                                }
                            }.onFailure { error ->
                                dev.nexarch.util.ShellLog.log(
                                    "play",
                                    "recordRecentExe failed: ${error.message}",
                                )
                            }
                        }
                        nexView.onResumed()
                        audioEngine.start()
                        audioEngine.setEnabled(profile?.audioEnabled ?: true)
                        audioEngine.setVolume(settingsForRotation.audioVolume)
                        startLogPump()
                        scope.launch {
                            delay(900)
                            val code = SessionHandle.lastError()
                            if (code != 0) {
                                lastBridgeError = code
                                if (errorText == null) {
                                    errorText = SessionHandle.errorMessage(code)
                                }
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
