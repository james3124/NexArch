package dev.nexarch.bridge

import android.view.Surface

/**
 * The only file allowed to declare JNI methods (plan §4.5, §11.2).
 * Every function here has a matching `Java_dev_nexarch_bridge_NexBridge_*`
 * export in `crates/android-bridge`.
 */
object NexBridge {

    /**
     * True only when the native library loaded successfully.
     * Guarded load (2026-12-12 tombstone): an unguarded
     * `System.loadLibrary` in `<clinit>` poisoned the class on any
     * dlopen failure, crashing every later touch (play surface,
     * diagnostics export) with NoClassDefFoundError. Callers must
     * check [available] before invoking natives; SessionHandle
     * already degrades via runCatching.
     */
    @Volatile
    var available: Boolean = false
        private set

    @Volatile
    private var loadError: Throwable? = null

    init {
        try {
            System.loadLibrary("nexarch_android_bridge")
            available = true
        } catch (t: Throwable) {
            loadError = t
            available = false
            dev.nexarch.util.ShellLog.log("bridge", "loadLibrary failed: ${t.message}")
        }
    }

    /** Why the native library failed to load, if it did. */
    fun loadFailureMessage(): String? = loadError?.message

    // --- lifecycle ---------------------------------------------------
    @JvmStatic
    external fun nativeCreate(
        surface: Surface,
        params: Array<String>,
        width: Int,
        height: Int,
        refreshHz: Float,
    ): Long

    @JvmStatic
    external fun nativeFrame(frameTimeNanos: Long)

    @JvmStatic
    external fun nativePause()

    @JvmStatic
    external fun nativeResume()

    @JvmStatic
    external fun nativeDestroy()

    @JvmStatic
    external fun nativeResize(width: Int, height: Int, refreshHz: Float)

    // --- content / errors ---------------------------------------------
    /** Latest presented frame as `[width][height]`-prefixed RGBA
     *  bytes; null when no session exists or readback failed,
     *  empty when nothing has been presented yet (Rust-side). */
    @JvmStatic
    external fun nativeCaptureFrame(maxWidth: Int, maxHeight: Int): ByteArray?

    @JvmStatic
    external fun nativeLastError(): Int // codes: plan Appendix A.2

    /** Guest process exit code, or -1 while running/unknown. */
    @JvmStatic
    external fun nativeGuestExitCode(): Int

    // --- input ----------------------------------------------------------
    @JvmStatic
    external fun nativeTouch(action: Int, pointerId: Int, x: Float, y: Float)

    @JvmStatic
    external fun nativeKey(scanCode: Int, down: Boolean)

    /** IME-committed text to inject as guest key events. */
    @JvmStatic
    external fun nativeTextInput(text: String)

    /** Physical gamepad snapshot: `[slot, lx, ly, rx, ry, lt, rt, buttons]`
     *  with Android axis conventions (Y down-positive). */
    @JvmStatic
    external fun nativeGamepad(packed: FloatArray)

    // --- audio ------------------------------------------------------------
    /** Drains interleaved i16 PCM (48 kHz stereo) into [samples]. */
    @JvmStatic
    external fun nativeReadAudio(samples: ShortArray): Int

    @JvmStatic
    external fun nativeAudioAvailable(): Int

    @JvmStatic
    external fun nativeSetAudioEnabled(enabled: Boolean)

    /** `[underruns, framesRead, framesDropped]` (bridge counters). */
    @JvmStatic
    external fun nativeAudioStats(): IntArray

    // --- tuning / telemetry ----------------------------------------------
    @JvmStatic
    external fun nativeSetProfileCode(code: Int)

    @JvmStatic
    external fun nativeSetStepBudget(stepsPerFrame: Int)

    /** Queue an env override for the next session create. */
    @JvmStatic
    external fun nativeSetEnv(key: String, value: String)

    /** Drop all queued env overrides. */
    @JvmStatic
    external fun nativeClearEnv()

    /** Bridge/engine version string for diagnostics; null on failure. */
    @JvmStatic
    external fun nativeEngineVersion(): String?

    /** `[steps, apiCalls, framesPresented, presented(0/1), sessionMs, destroyMs]` */
    @JvmStatic
    external fun nativeTelemetry(): IntArray

    /** Pops up to [maxBytes] of buffered engine log text; null on failure. */
    @JvmStatic
    external fun nativeDrainLog(maxBytes: Int): String?
}
