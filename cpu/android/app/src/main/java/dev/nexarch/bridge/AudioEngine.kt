package dev.nexarch.bridge

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioTrack
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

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
    private val bufferMultiplier: Int = 2,
) {

    @Volatile
    var underruns: Long = 0
        private set

    private var track: AudioTrack? = null
    private var job: Job? = null
    private var focusRequest: android.media.AudioFocusRequest? = null

    @Volatile
    private var enabledState: Boolean = true

    fun start() {
        if (job != null) return
        val sampleRate = 48_000
        val minBuffer = AudioTrack.getMinBufferSize(
            sampleRate,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        val created = AudioTrack.Builder()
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
        track = created
        requestFocus()
        created.play()
        job = scope.launch(Dispatchers.IO) { drainLoop(created) }
    }

    fun setEnabled(enabled: Boolean) {
        enabledState = enabled
        NexBridge.nativeSetAudioEnabled(enabled)
        if (enabled) {
            track?.play()
        } else {
            track?.pause()
            track?.flush()
        }
    }

    /** Pause playback without tearing down (activity backgrounded). */
    fun pauseTrack() {
        track?.pause()
    }

    /** Resume playback after [pauseTrack] when still enabled. */
    fun resumeTrack() {
        if (enabledState) track?.play()
    }

    fun stop() {
        job?.cancel()
        job = null
        track?.pause()
        track?.flush()
        track?.release()
        track = null
        abandonFocus()
    }

    private suspend fun drainLoop(track: AudioTrack) {
        val chunk = ShortArray(8_192)
        while (scope.isActive) {
            val available = NexBridge.nativeAudioAvailable()
            if (available <= 0) {
                delay(5)
                continue
            }
            val copied = NexBridge.nativeReadAudio(chunk)
            if (copied > 0) {
                track.write(chunk, 0, copied, AudioTrack.WRITE_BLOCKING)
            } else {
                underruns++
                delay(2)
            }
        }
    }

    private fun requestFocus() {
        val request = android.media.AudioFocusRequest.Builder(
            AudioManager.AUDIOFOCUS_GAIN_TRANSIENT,
        )
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build(),
            )
            .build()
        focusRequest = request
        audioManager.requestAudioFocus(request)
    }

    private fun abandonFocus() {
        focusRequest?.let { audioManager.abandonAudioFocusRequest(it) }
        focusRequest = null
    }
}
