package dev.nexarch.domain.import

import dev.nexarch.domain.model.EngineKind
import java.io.File
import java.util.zip.ZipFile

/**
 * Turns a source (folder or zip archive) into an [ImportPlan]
 * (plan §8.2). Pure JVM logic over [java.io.File]; the wizard and
 * the extraction service both consume plans, never raw scans.
 * Walks are bounded (depth and entry caps, §8.2) and breadth-first,
 * so exe detection stays root-biased when a cap kicks in; the plan
 * is then flagged [ImportPlan.approximate].
 */
object ImportPlanner {

    private const val MAX_WALK_ENTRIES = 50_000
    private const val MAX_DEPTH = 12
    private const val MAX_EXE_DEPTH = 6
    private const val MAX_INSPECTED = 32

    fun planFolder(folder: File): ImportPlan {
        if (!folder.isDirectory) {
            return ImportPlan(
                sourceFolder = folder,
                candidates = emptyList(),
                suggestedExeRel = null,
                engineKind = EngineKind.UNKNOWN,
                engineConfidence = 0f,
                totalBytes = 0,
                fileCount = 0,
                suggestedTitle = folder.name,
                problems = listOf(ImportProblem.SourceUnreachable),
            )
        }

        var totalBytes = 0L
        var fileCount = 0
        var entryCount = 0
        var approximate = false
        val exeFiles = mutableListOf<File>()
        // Breadth-first: shallow entries are visited first, so when
        // the entry cap kicks in the exe detection sample is already
        // root-biased (§8.2) instead of an arbitrary deep cutoff.
        val stack = ArrayDeque<Pair<File, Int>>()
        stack.addLast(folder to 0)
        var stop = false
        while (stack.isNotEmpty() && !stop) {
            val (dir, depth) = stack.removeFirst()
            val children = dir.listFiles()
                ?.sortedBy { it.name.lowercase() }
                ?: continue
            for (child in children) {
                entryCount++
                if (entryCount > MAX_WALK_ENTRIES) {
                    approximate = true
                    stop = true
                    break
                }
                if (child.isDirectory) {
                    if (depth < MAX_DEPTH) {
                        stack.addLast(child to depth + 1)
                    } else {
                        approximate = true
                    }
                } else if (child.isFile) {
                    totalBytes += child.length()
                    fileCount++
                    if (child.name.endsWith(".exe", ignoreCase = true) &&
                        depth + 1 <= MAX_EXE_DEPTH
                    ) {
                        exeFiles += child
                    }
                }
            }
        }
        if (stack.isNotEmpty()) approximate = true

        val inspected = exeFiles.mapIndexed { index, file ->
            ImportCandidate(
                file = file,
                relPath = relativePath(folder, file),
                pe = if (index < MAX_INSPECTED) PeInspector.inspect(file) else null,
            )
        }
        val candidates = rankCandidates(folder, inspected)
        val suggested = candidates.firstOrNull()

        val problems = mutableListOf<ImportProblem>()
        if (suggested == null) {
            problems += ImportProblem.NoExecutable
        } else if (candidates.size > 1) {
            // Wizard pre-selects the top-ranked exe but lets the user
            // override (§7.3 step 2).
            problems += ImportProblem.MultipleExecutables(candidates.map { it.relPath })
        }

        val warnings = mutableListOf<String>()
        if (suggested?.pe?.machine == PeMachine.UNKNOWN) {
            warnings += "Executable architecture not recognized — it may not run."
        }
        if (approximate) {
            warnings += "Very large folder: totals are approximate."
        }
        val rootExeCount = candidates.count { relativeDepth(it.relPath) == 1 }
        if (rootExeCount > 1) {
            warnings += "Several executables at the folder root — check the suggested one runs the game."
        }
        val suggestedStem = suggested?.file?.nameWithoutExtension?.lowercase().orEmpty()
        val helperStems = listOf("unins", "setup", "install", "vcredist", "dxsetup", "uninstall")
        if (suggested != null && helperStems.any { suggestedStem.startsWith(it) }) {
            warnings += "Selected executable looks like an installer or helper."
        }

        val detection = EngineDetector.detect(folder)
        if (detection.kind == EngineKind.UNITY &&
            !File(folder, "UnityPlayer.dll").isFile
        ) {
            warnings += "UnityPlayer.dll not found at the root — this may not start."
        }
        // Title chain (§8.8): PE ProductName → FileDescription →
        // folder name (de-spaced) → exe stem.
        val folderLabel = folder.name.replace('_', ' ').trim()
        val title = suggested?.pe?.productName?.takeIf { it.isNotBlank() }
            ?: suggested?.pe?.fileDescription?.takeIf { it.isNotBlank() }
            ?: folderLabel.takeIf { it.isNotBlank() }
            ?: suggested?.file?.nameWithoutExtension?.takeIf { it.isNotBlank() }
            ?: "Game"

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
            approximate = approximate,
            warnings = warnings,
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
            engineKind = EngineKind.UNKNOWN,
            engineConfidence = 0f,
            totalBytes = totalBytes,
            fileCount = entries,
            suggestedTitle = stem,
            problems = problems,
            archiveFile = archive,
        )
    }

    /**
     * Ranking (plan §8.3): root-level first, redist/DirectX and
     * helper/installer names last, folder-name/product matches
     * promoted, then alphabetical.
     */
    private fun rankCandidates(folder: File, candidates: List<ImportCandidate>): List<ImportCandidate> {
        val helpers = setOf("unins", "setup", "install", "vcredist", "dxsetup", "uninstall")
        val folderStem = folder.name.lowercase()
        return candidates.sortedWith(
            compareBy<ImportCandidate> { relativeDepth(it.relPath) }
                .thenBy { candidate ->
                    val rel = candidate.relPath.lowercase()
                    if (rel.startsWith("redist/") || "/redist/" in rel ||
                        rel.startsWith("directx/") || "/directx/" in rel
                    ) {
                        1
                    } else {
                        0
                    }
                }
                .thenBy { candidate ->
                    val stem = candidate.file.nameWithoutExtension.lowercase()
                    if (helpers.any { stem.startsWith(it) }) 1 else 0
                }
                .thenBy { candidate ->
                    val stem = candidate.file.nameWithoutExtension.lowercase()
                    val product = candidate.pe?.productName?.lowercase().orEmpty()
                    if (stem == folderStem || (product.isNotEmpty() && folderStem in product)) 0 else 1
                }
                .thenBy { it.file.name.lowercase() },
        )
    }

    private fun relativeDepth(relPath: String): Int = relPath.count { it == '/' } + 1

    private fun relativePath(root: File, file: File): String =
        file.relativeTo(root).path.replace(File.separatorChar, '/')
}
