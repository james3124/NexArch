package dev.nexarch.ui.play

import android.media.AudioManager
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.nexarch.AppContainer
import dev.nexarch.NexView
import dev.nexarch.R
import dev.nexarch.bridge.AudioEngine
import dev.nexarch.bridge.LogPump
import dev.nexarch.bridge.NexBridge
import dev.nexarch.bridge.SessionHandle
import dev.nexarch.data.settings.Settings
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.LaunchFactory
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
fun PlayScreen(container: AppContainer, gameId: String?) {
    val context = LocalContext.current

    val game by produceState<Game?>(initialValue = null, gameId) {
        value = gameId?.let { container.libraryRepository.game(it) }
    }
    val profile by produceState<GameProfile?>(initialValue = null, game?.id) {
        value = game?.let { container.libraryRepository.profileFor(it) }
    }
    val params by produceState<Array<String>?>(initialValue = null, gameId, profile) {
        val currentGame = game
        val currentProfile = profile
        value = when {
            gameId == null -> emptyArray()
            currentGame == null || currentProfile == null -> null
            else -> LaunchFactory.build(currentGame, currentProfile).toWire()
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
        )
    }
}

@Composable
private fun PlaySession(
    container: AppContainer,
    game: Game?,
    profile: GameProfile?,
    params: Array<String>,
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

    val scope = rememberCoroutineScope()
    val audioManager = remember(context) {
        context.getSystemService(AudioManager::class.java)
    }
    val audioEngine = remember(scope, audioManager) { AudioEngine(scope, audioManager) }
    val logPump = remember(scope) { LogPump(scope) }

    DisposableEffect(audioEngine, logPump) {
        onDispose {
            audioEngine.stop()
            logPump.stop()
            if (launchedNow && startedAt > 0L) {
                val snapshot = profileSnapshot()
                val started = startedAt
                val endGameId = game?.id
                val ephemeral = game == null
                // Fire-and-forget on a fresh scope: the composition
                // scope may already be cancelling during dispose.
                CoroutineScope(SupervisorJob() + Dispatchers.IO).launch {
                    val current = SessionHandle.telemetry()
                    container.libraryRepository.recordSessionEnd(
                        PlaySession(
                            id = sessionId,
                            gameId = endGameId,
                            startedAt = started,
                            endedAt = System.currentTimeMillis(),
                            exitCode = SessionHandle.guestExitCode().takeIf { it >= 0 },
                            presented = current.presented,
                            framesPresented = current.framesPresented,
                            stepsExecuted = current.steps,
                            apiCalls = current.apiCalls,
                            profileSnapshot = snapshot,
                            failureCode = SessionHandle.lastError().takeIf { it != 0 },
                            ephemeral = ephemeral,
                        ),
                    )
                }
            }
        }
    }

    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(nexView, lifecycleOwner, launched) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_RESUME -> if (launched) nexView.onResumed()
                Lifecycle.Event.ON_PAUSE -> nexView.onPaused()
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
        while (currentCoroutineContext().isActive) {
            delay(1_000)
            val next = SessionHandle.telemetry()
            telemetry = next
            if (!next.presented && next.sessionMs > 10_000 && !warnedNoFrame) {
                errorText =
                    "The game is running but nothing has been drawn yet. " +
                        "Open Diagnostics after exiting for details."
                warnedNoFrame = true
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
        }
    }

    fun startLogPump() {
        val now = System.currentTimeMillis()
        val file = if (game != null) {
            File(File(File(game.folderPath, ".nexarch"), "logs"), "session-$now.log")
        } else {
            File(File(context.filesDir, "ephemeral-logs"), "session-$now.log")
        }
        logPump.start(file)
    }

    Box(modifier = Modifier.fillMaxSize()) {
        AndroidView(factory = { nexView }, modifier = Modifier.fillMaxSize())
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
                androidx.compose.material3.TextButton(
                    onClick = { hudOn = !hudOn },
                ) {
                    Text("HUD: ${if (hudOn) "On" else "Off"}")
                }
                Button(
                    onClick = {
                        nexView.setProfile(preset.code)
                        NexBridge.nativeSetStepBudget(preset.stepsPerFrame)
                        launched = true
                        errorText = null
                        startedAt = System.currentTimeMillis()
                        scope.launch(Dispatchers.IO) {
                            container.libraryRepository.recordSessionStart(
                                PlaySession(
                                    id = sessionId,
                                    gameId = game?.id,
                                    startedAt = startedAt,
                                    profileSnapshot = profileSnapshot(),
                                    ephemeral = game == null,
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
