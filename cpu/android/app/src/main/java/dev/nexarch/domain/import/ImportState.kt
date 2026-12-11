package dev.nexarch.domain.import

/** Import pipeline state machine (Appendix F.3). The wizard UI and
 *  the extraction service both publish/observe these states. */
sealed interface ImportState {
    data object Idle : ImportState

    data class Scanning(val done: Int, val total: Int) : ImportState

    data class AwaitingConfirm(val plan: ImportPlan) : ImportState

    data class Extracting(
        val doneEntries: Int,
        val totalEntries: Int,
        val bytesDone: Long,
        val bytesTotal: Long,
    ) : ImportState

    data object Registering : ImportState

    data class Done(val gameId: String) : ImportState

    data class Failed(val problem: ImportProblem) : ImportState

    data object Cancelled : ImportState
}
