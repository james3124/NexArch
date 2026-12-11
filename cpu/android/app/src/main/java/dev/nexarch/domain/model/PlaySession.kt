package dev.nexarch.domain.model

/**
 * One launch's record (plan §10.2). Written at session start,
 * completed at session end; a null [endedAt] after process death
 * is reconciled at next startup (see §5.3).
 */
data class PlaySession(
    val id: String,
    val gameId: String?,
    val startedAt: Long,
    val endedAt: Long? = null,
    val exitCode: Int? = null,
    val presented: Boolean = false,
    val framesPresented: Long = 0,
    val stepsExecuted: Long = 0,
    val apiCalls: Long = 0,
    val profileSnapshot: String = "",
    val failureCode: Int? = null,
    val ephemeral: Boolean = false,
) {
    val durationMs: Long? get() = endedAt?.minus(startedAt)
}

/** Failure code recorded when the previous process died mid-session. */
const val FAILURE_PROCESS_DIED = -2
