package dev.nexarch.domain.import

import java.io.File
import java.util.zip.ZipFile

/**
 * Turns a source (folder or zip archive) into an [ImportPlan]
 * (plan §8.2). Pure JVM logic over [java.io.File]; the wizard and
 * the extraction service both consume plans, never raw scans.
 */
object ImportPlanner {

    private const val MAX_WALK_ENTRIES = 50_000
    private const val MAX_EXE_DEPTH = 3
    private const val MAX_INSPECTED = 32

    fun planFolder(folder: File): ImportPlan {
        val problems = mutableListOf<ImportProblem>()
        if (!folder.isDirectory) {
            return ImportPlan(
                sourceFolder = folder,
                candidates = emptyList(),
                suggestedExeRel = null,
                engineKind = dev.nexarch.domain.model.EngineKind.UNKNOWN,
                engineConfidence = 0f,
                totalBytes = 0,
                fileCount = 0,
                suggestedTitle = folder.name,
                problems = listOf(ImportProblem.SourceUnreachable),
            )
        }

        var totalBytes = 0L
        var fileCount = 0
        val exeFiles = mutableListOf<File>()
        folder.walkTopDown().forEach { file ->
            if (fileCount + exeFiles.size > MAX_WALK_ENTRIES) return@forEach
            if (file.isFile) {
                totalBytes += file.length()
                fileCount++
                val depth = relativeDepth(folder, file)
                if (depth <= MAX_EXE_DEPTH &&
                    file.name.endsWith(".exe", ignoreCase = true)
                ) {
                    exeFiles += file
                }
            }
        }

        val ranked = rankExecutables(folder, exeFiles)
        val candidates = ranked.take(MAX_INSPECTED).map { file ->
            ImportCandidate(
                file = file,
                relPath = relativePath(folder, file),
                pe = PeInspector.inspect(file),
            )
        } + ranked.drop(MAX_INSPECTED).map { file ->
            ImportCandidate(file, relativePath(folder, file), pe = null)
        }

        val suggested = candidates.firstOrNull()
        if (suggested == null) {
            problems += ImportProblem.NoExecutable
        } else if (candidates.size > 1) {
            // Wizard pre-selects the top-ranked exe but lets the user
            // override (§7.3 step 2).
            problems += ImportProblem.MultipleExecutables(candidates.map { it.relPath })
        }

        val detection = EngineDetector.detect(folder)
        val title = suggested?.pe?.productName
            ?: suggested?.pe?.fileDescription
            ?: folder.name.ifBlank { "Game" }

        return ImportPlan(
            sourceFolder = folder,
            candidates = candidates,
            suggestedExeRel = suggested?.relPath,
            engineKind = detection.kind,
            engineConfidence = detection.confidence,
            totalBytes = totalBytes,
            fileCount = fileCount,
            suggestedTitle = title,
            problems = problems,
        )
    }

    /**
     * Validate a zip and compute its in-place destination
     * (`<archive dir>/<stem>/`, plan §8.5). The folder scan happens
     * after extraction via [planFolder].
     */
    fun planArchive(archive: File): ImportPlan {
        val stem = archive.nameWithoutExtension.ifBlank { "game" }
        val dest = File(archive.parentFile ?: archive.absoluteFile.parentFile, stem)
        val problems = mutableListOf<ImportProblem>()
        var entries = 0
        var totalBytes = 0L
        try {
            ZipFile(archive).use { zip ->
                entries = zip.size()
                totalBytes = zip.entries().asSequence().sumOf { it.size }
            }
        } catch (e: Exception) {
            problems += ImportProblem.UnsupportedArchive
        }
        if (dest.exists() && (dest.listFiles()?.isNotEmpty() == true)) {
            problems += ImportProblem.DestinationExists
        }
        return ImportPlan(
            sourceFolder = dest,
            candidates = emptyList(),
            suggestedExeRel = null,
            engineKind = dev.nexarch.domain.model.EngineKind.UNKNOWN,
            engineConfidence = 0f,
            totalBytes = totalBytes,
            fileCount = entries,
            suggestedTitle = stem,
            problems = problems,
            archiveFile = archive,
        )
    }

    /** Root-level first, helper/installer names last (plan §8.3). */
    private fun rankExecutables(folder: File, exes: List<File>): List<File> {
        val helpers = setOf("unins", "setup", "install", "vcredist", "dxsetup", "uninstall")
        return exes.sortedWith(
            compareBy<File> { relativeDepth(folder, it) }
                .thenBy { file ->
                    val stem = file.nameWithoutExtension.lowercase()
                    if (helpers.any { stem.startsWith(it) }) 1 else 0
                }
                .thenBy { it.name.lowercase() },
        )
    }

    private fun relativeDepth(root: File, file: File): Int =
        relativePath(root, file).count { it == '/' } + 1

    private fun relativePath(root: File, file: File): String =
        file.relativeTo(root).path.replace(File.separatorChar, '/')
}
