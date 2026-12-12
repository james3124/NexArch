package dev.nexarch.bridge

/** Decoded session telemetry (plan §11.2, §16.3). */
data class SessionTelemetry(
    val steps: Long,
    val apiCalls: Long,
    val framesPresented: Long,
    val presented: Boolean,
    val sessionMs: Long,
    val destroyMs: Long = 0,
) {
    companion object {
        val EMPTY = SessionTelemetry(0, 0, 0, false, 0)
    }
}

/** Audio counters from `nativeAudioStats` (plan §13.2). */
data class AudioStats(
    val underruns: Long,
    val framesRead: Long,
    val framesDropped: Long,
) {
    companion object {
        val EMPTY = AudioStats(0, 0, 0)
    }
}

/** Bridge failure taxonomy (plan §11.6, Appendix A.2). Raw codes are
 *  always preserved alongside the user-facing text. */
sealed class SessionError(val bridgeCode: Int, val userMessage: String) {
    /** 1 — bad exe path/machine; attach the PE readout (§16.3). */
    class LoadFailed : SessionError(1, "This executable can't be loaded.")
    /** 2 — missing/invalid bundle keys; internal error card. */
    class BadParams : SessionError(2, "Invalid launch parameters (internal).")
    /** 3 — surface invalid/lost; recreate once, then error card. */
    class SurfaceInvalid : SessionError(3, "The display surface was lost.")
    /** 4 — guest exited immediately after create. */
    class GuestExitedEarly(val exitCode: Int) :
        SessionError(4, "The game exited right away (code $exitCode).")
    /** 5 — generic/internal failure. */
    class Internal : SessionError(5, "Internal engine error.")
    class Unknown(code: Int) : SessionError(code, "Unknown error ($code).")

    companion object {
        fun fromCode(code: Int, guestExitCode: Int = -1): SessionError = when (code) {
            1 -> LoadFailed()
            2 -> BadParams()
            3 -> SurfaceInvalid()
            4 -> GuestExitedEarly(guestExitCode)
            5 -> Internal()
            else -> Unknown(code)
        }
    }
}

/**
 * Session queries shared by the play screen, HUD, log pump, and
 * diagnostics (plan §4.5). Lifecycle itself stays owned by
 * `NexView`; this object only reads state and maps error codes.
 */
object SessionHandle {

    fun telemetry(): SessionTelemetry {
        val values = runCatching { NexBridge.nativeTelemetry() }.getOrNull()
            ?: return SessionTelemetry.EMPTY
        fun at(index: Int): Long = values.getOrElse(index) { 0 }.toLong()
        return SessionTelemetry(
            steps = at(0),
            apiCalls = at(1),
            framesPresented = at(2),
            presented = at(3) != 0L,
            sessionMs = at(4),
            destroyMs = at(5),
        )
    }

    fun audioStats(): AudioStats {
        val values = runCatching { NexBridge.nativeAudioStats() }.getOrNull()
            ?: return AudioStats.EMPTY
        fun at(index: Int): Long = values.getOrElse(index) { 0 }.toLong()
        return AudioStats(underruns = at(0), framesRead = at(1), framesDropped = at(2))
    }

    fun lastError(): Int = runCatching { NexBridge.nativeLastError() }.getOrDefault(0)

    fun guestExitCode(): Int =
        runCatching { NexBridge.nativeGuestExitCode() }.getOrDefault(-1)

    fun error(): SessionError =
        if (!NexBridge.available) {
            SessionError.Internal()
        } else {
            SessionError.fromCode(lastError(), guestExitCode())
        }

    /** User-facing text for a bridge error code (Appendix A.2). */
    fun errorMessage(code: Int): String = SessionError.fromCode(code).userMessage
}
