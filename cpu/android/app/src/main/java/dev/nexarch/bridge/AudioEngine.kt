package dev.nexarch.bridge

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull

/**
 * AudioTrack consumer for the bridge mixer ring (plan §13).
 * One instance per play session: started with the session,
 * drained on its own thread, torn down on destroy. The guest
 * mixer runs at 48 kHz stereo; underruns are counted here
 * (read-empty while the ring reports samples) and surfaced via
 * [underruns] into telemetry/HUD.
 */
class AudioEngine(
    private val scope: CoroutineScope,
    private val audioManager: AudioManager,
    bufferMultiplier: Int = 2,
) {

    /** Buffer sizing multiplier applied at [start] (latency class). */
    @Volatile
    var bufferMultiplier: Int = bufferMultiplier

    @Volatile
    var underruns: Long = 0
        private set

    @Volatile
    private var track: AudioTrack? = null

    @Volatile
    private var job: Job? = null

    private var focusRequest: android.media.AudioFocusRequest? = null

    @Volatile
    private var enabledState: Boolean = true

    @Volatile
    private var lifecyclePaused: Boolean = false

    @Volatile
    private var focusPaused: Boolean = false

    /** Single source of truth for audibility; the drain loop owns
     *  every track play/pause transition from this flag. */
    private fun wantedPlaying(): Boolean =
        enabledState && !lifecyclePaused && !focusPaused

    private val focusChangeListener =
        AudioManager.OnAudioFocusChangeListener { change ->
            when (change) {
                AudioManager.AUDIOFOCUS_LOSS,
                AudioManager.AUDIOFOCUS_LOSS_TRANSIENT -> focusPaused = true
                AudioManager.AUDIOFOCUS_GAIN -> focusPaused = false
                // CAN_DUCK: keep playing (game/music content type).
            }
        }

    fun start() {
        if (job?.isActive == true) return
        if (!NexBridge.available) return
        // Restart after a dead loop: drop stale track/focus first so
        // a completed job never blocks re-start (bridge-audit #4).
        job = null
        runCatching { track?.release() }
        track = null
        abandonFocus()
        focusPaused = false

        val sampleRate = 48_000
        val minBuffer = AudioTrack.getMinBufferSize(
            sampleRate,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        val created = runCatching {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_GAME)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .build(),
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setSampleRate(sampleRate)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                        .build(),
                )
                .setBufferSizeInBytes(minBuffer.coerceAtLeast(4096) * bufferMultiplier)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .build()
        }.getOrNull() ?: return
        track = created
        when (requestFocus()) {
            AudioManager.AUDIOFOCUS_REQUEST_GRANTED -> focusPaused = false
            AudioManager.AUDIOFOCUS_REQUEST_DELAYED -> focusPaused = true
            else -> {
                // Focus denied: don't play into another app's stream.
                runCatching { created.release() }
                track = null
                abandonFocus()
                return
            }
        }
        // No initial play(): the drain loop owns play/pause (§13.1).
        job = scope.launch(Dispatchers.IO) { drainLoop(created) }
    }

    fun setEnabled(enabled: Boolean) {
        enabledState = enabled
        if (NexBridge.available) NexBridge.nativeSetAudioEnabled(enabled)
        // Track transitions happen in the drain loop from wantedPlaying().
    }

    /** Master output volume 0..1 (settings §7.7 Audio group). */
    fun setVolume(volume: Float) {
        val clamped = volume.coerceIn(0f, 1f)
        runCatching { track?.setVolume(clamped) }
    }

    /** Pause playback without tearing down (activity backgrounded). */
    fun pauseTrack() {
        lifecyclePaused = true
    }

    /** Resume playback after [pauseTrack] when still enabled. */
    fun resumeTrack() {
        lifecyclePaused = false
    }

    fun stop() {
        val running = job
        job = null
        running?.cancel()
        // Join (bounded) BEFORE releasing the track: the drain loop
        // may be inside WRITE_BLOCKING, which cancellation cannot
        // interrupt; releasing under it raced the write (bridge
        // audit #1). The write itself is runCatching-guarded, so a
        // timeout here still cannot crash — it only bounds teardown.
        if (running != null) {
            runBlocking {
                withTimeoutOrNull(STOP_JOIN_TIMEOUT_MS) { running.join() }
            }
        }
        runCatching { track?.pause() }
        runCatching { track?.flush() }
        runCatching { track?.release() }
        track = null
        abandonFocus()
    }

    /**
     * Drain loop (plan §13.1): pauses the track when the ring is
     * empty (no busy-poll, no stale audio after underruns) and
     * resumes/flushes on fresh samples. The guard is this job's
     * own context, so a cancelled job blocked in WRITE_BLOCKING
     * never loops against a released track.
     */
    private suspend fun drainLoop(track: AudioTrack) {
        val chunk = ShortArray(8_192)
        var playing = false
        while (currentCoroutineContext().isActive) {
            currentCoroutineContext().ensureActive()
            if (!wantedPlaying()) {
                if (playing) {
                    runCatching { track.pause(); track.flush() }
                    playing = false
                }
                delay(10)
                continue
            }
            val available = runCatching { NexBridge.nativeAudioAvailable() }.getOrDefault(0)
            if (available <= 0) {
                if (playing) {
                    runCatching { track.pause(); track.flush() }
                    playing = false
                }
                delay(5)
                continue
            }
            val copied = runCatching { NexBridge.nativeReadAudio(chunk) }.getOrDefault(0)
            if (copied > 0) {
                if (!playing) {
                    val ok = runCatching { track.play() }.isSuccess
                    playing = ok
                    if (!ok) {
                        delay(10)
                        continue
                    }
                }
                // Guarded write + result check (bridge-audit #1/#4):
                // a released-track write must never escape the loop,
                // and a negative result backs off instead of spinning.
                val written = runCatching {
                    track.write(chunk, 0, copied, AudioTrack.WRITE_BLOCKING)
                }.getOrDefault(-1)
                if (written < 0) {
                    delay(10)
                }
            } else {
                underruns++
                delay(2)
            }
        }
    }

    private fun requestFocus(): Int {
        val request = android.media.AudioFocusRequest.Builder(
            AudioManager.AUDIOFOCUS_GAIN_TRANSIENT,
        )
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build(),
            )
            .setOnAudioFocusChangeListener(focusChangeListener)
            .build()
        focusRequest = request
        return audioManager.requestAudioFocus(request)
    }

    private companion object {
        const val STOP_JOIN_TIMEOUT_MS = 1_000L
    }

    private fun abandonFocus() {
        focusRequest?.let { audioManager.abandonAudioFocusRequest(it) }
        focusRequest = null
    }
}
