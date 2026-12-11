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

/**
 * Session queries shared by the play screen, HUD, log pump, and
 * diagnostics (plan §4.5). Lifecycle itself stays owned by
 * `NexView`; this object only reads state and maps error codes.
 */
object SessionHandle {

    fun telemetry(): SessionTelemetry {
        val values = runCatching { NexBridge.nativeTelemetry() }.getOrNull()
            ?: return SessionTelemetry.EMPTY
        fun at(index: Int): Long = values.getOrElse(index) { 0L }
        return SessionTelemetry(
            steps = at(0),
            apiCalls = at(1),
            framesPresented = at(2),
            presented = at(3) != 0L,
            sessionMs = at(4),
            destroyMs = at(5),
        )
    }

    fun lastError(): Int = runCatching { NexBridge.nativeLastError() }.getOrDefault(0)

    fun guestExitCode(): Int =
        runCatching { NexBridge.nativeGuestExitCode() }.getOrDefault(-1)

    /** User-facing text for a bridge error code (Appendix A.2). */
    fun errorMessage(code: Int): String = when (code) {
        1 -> "This executable can't be loaded."
        2 -> "Invalid launch parameters."
        3 -> "The display surface was lost."
        4 -> "The game exited right away."
        5 -> "Internal engine error."
        else -> "Unknown error ($code)."
    }
}
