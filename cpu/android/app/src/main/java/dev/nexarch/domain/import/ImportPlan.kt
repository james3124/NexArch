package dev.nexarch.domain.import

import dev.nexarch.domain.model.EngineKind
import java.io.File

/** Everything that can stop an import, as data (plan §4.3). */
sealed interface ImportProblem {
    data object SourceUnreachable : ImportProblem
    data object NoExecutable : ImportProblem
    data class MultipleExecutables(val candidates: List<String>) : ImportProblem
    data object UnsupportedArchive : ImportProblem
    data object NotEnoughSpace : ImportProblem
    /**
     * The chosen executable hashes to an existing library entry
     * (§8.4). [extractedFolder] is set for archive imports whose
     * extraction already landed in place — the folder is kept so
     * the user can register anyway or discard it deliberately.
     */
    data class DuplicateHash(
        val existingId: String,
        val extractedFolder: String? = null,
    ) : ImportProblem
    data object ExtractionUnsafe : ImportProblem
    data object DestinationExists : ImportProblem
}

/** One executable candidate found by the planner. */
data class ImportCandidate(
    val file: File,
    /** Path relative to the residing folder, '/'-separated. */
    val relPath: String,
    val pe: PeInfo?,
)

/**
 * The planner's complete output for one source (plan §8.2).
 * For archives, [sourceFolder] is the extraction destination and
 * [archiveFile] the zip to extract from (in place, §8.5).
 */
data class ImportPlan(
    val sourceFolder: File,
    val candidates: List<ImportCandidate>,
    val suggestedExeRel: String?,
    val engineKind: EngineKind,
    val engineConfidence: Float,
    val totalBytes: Long,
    val fileCount: Int,
    val suggestedTitle: String,
    val problems: List<ImportProblem>,
    val archiveFile: File? = null,
    /** True when walk caps kicked in and totals are partial (§8.2). */
    val approximate: Boolean = false,
    /** Non-fatal planner warnings shown in the wizard (§7.3). */
    val warnings: List<String> = emptyList(),
)
