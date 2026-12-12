package dev.nexarch.data.extract

import dev.nexarch.domain.import.ImportProblem
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.ZipFile

/** Extraction failure carrying the user-facing [ImportProblem]. */
class ExtractException(val problem: ImportProblem) : Exception(problem.toString())

/** Cooperative cancellation (notification action / wizard back). */
class ExtractCancelled : Exception("cancelled")

/**
 * In-place archive extraction (plan §8.5): streaming copy into a
 * sibling staging folder (`<dest>.nexarch-tmp`), Zip-Slip guarded,
 * then an atomic rename onto the destination. A cancelled or
 * crashed run leaves the destination untouched; stale staging
 * folders are cleaned up by the caller on next launch.
 */
class ArchiveExtractor {

    fun extract(
        zip: File,
        destDir: File,
        cancelled: AtomicBoolean,
        allowOverwrite: Boolean = false,
        onProgress: (doneEntries: Int, totalEntries: Int, bytesDone: Long, bytesTotal: Long) -> Unit,
    ) {
        val parent = destDir.absoluteFile.parentFile
            ?: throw ExtractException(ImportProblem.SourceUnreachable)
        val staging = File(parent, destDir.name + STAGING_SUFFIX)
        staging.deleteRecursively()
        staging.mkdirs()

        // Overwrite gate (§8.5): a non-empty destination is only ever
        // touched after the user's explicit confirm.
        val destNonEmpty = destDir.isDirectory &&
            (destDir.listFiles()?.isNotEmpty() == true)
        if (destNonEmpty && !allowOverwrite) {
            staging.deleteRecursively()
            throw ExtractException(ImportProblem.DestinationExists)
        }

        ZipFile(zip).use { archive ->
            val entries = archive.entries().toList()
            val totalBytes = entries.sumOf { it.size.coerceAtLeast(0L) }
            if (parent.usableSpace < totalBytes + SAFETY_MARGIN_BYTES) {
                staging.deleteRecursively()
                throw ExtractException(ImportProblem.NotEnoughSpace)
            }
            val stagingCanonical = staging.canonicalPath
            var doneEntries = 0
            var bytesDone = 0L
            try {
                for (entry in entries) {
                    if (cancelled.get()) throw ExtractCancelled()
                    // Strip absolute-path prefixes (§8.5), then the
                    // canonical Zip-Slip guard below still applies.
                    val safeName = entry.name
                        .replace('\\', '/')
                        .trimStart('/')
                        .replace(Regex("^[A-Za-z]:"), "")
                        .trimStart('/')
                    if (safeName.isBlank()) continue
                    val target = File(staging, safeName)
                    val targetCanonical = target.canonicalPath
                    if (targetCanonical != stagingCanonical &&
                        !targetCanonical.startsWith(stagingCanonical + File.separator)
                    ) {
                        throw ExtractException(ImportProblem.ExtractionUnsafe)
                    }
                    if (isSymlink(entry)) {
                        throw ExtractException(ImportProblem.ExtractionUnsafe)
                    }
                    if (entry.size < 0 ||
                        (entry.compressedSize > 0 &&
                            entry.size > entry.compressedSize * 1000 &&
                            entry.size > 10 * 1024 * 1024)
                    ) {
                        throw ExtractException(ImportProblem.ExtractionUnsafe)
                    }
                    if (entry.isDirectory) {
                        target.mkdirs()
                    } else {
                        target.parentFile?.mkdirs()
                        var entryBytes = 0L
                        archive.getInputStream(entry).use { input ->
                            target.outputStream().use { output ->
                                val buffer = ByteArray(128 * 1024)
                                while (true) {
                                    if (cancelled.get()) throw ExtractCancelled()
                                    val read = input.read(buffer)
                                    if (read <= 0) break
                                    output.write(buffer, 0, read)
                                    bytesDone += read
                                    entryBytes += read
                                    // Mid-stream cap (data-review #5): a
                                    // header understating entry size must
                                    // not fill the volume before the
                                    // end-of-entry check can fire.
                                    if (entry.size >= 0 && entryBytes > entry.size) {
                                        throw ExtractException(
                                            ImportProblem.ExtractionUnsafe,
                                        )
                                    }
                                }
                            }
                        }
                        if (entry.size >= 0 && entryBytes != entry.size) {
                            throw ExtractException(ImportProblem.ExtractionUnsafe)
                        }
                    }
                    doneEntries++
                    onProgress(doneEntries, entries.size, bytesDone, totalBytes)
                }
            } catch (e: Exception) {
                staging.deleteRecursively()
                throw e
            }
        }

        if (destNonEmpty) {
            // Confirmed overwrite (§8.5): merge the staged tree over
            // the destination — colliding entries are replaced, files
            // the archive doesn't mention are preserved, never
            // silently deleted.
            try {
                mergeInto(staging, destDir, cancelled)
            } finally {
                staging.deleteRecursively()
            }
            return
        }

        // Atomic publish: swap the staging tree into place, keeping
        // the previous destination restorable until the swap lands.
        val backup = File(parent, destDir.name + ".nexarch-old")
        backup.deleteRecursively()
        val hadDest = destDir.exists()
        if (hadDest && !destDir.renameTo(backup)) {
            staging.deleteRecursively()
            throw ExtractException(ImportProblem.ExtractionUnsafe)
        }
        if (!staging.renameTo(destDir)) {
            if (hadDest) backup.renameTo(destDir)
            staging.deleteRecursively()
            throw ExtractException(ImportProblem.ExtractionUnsafe)
        }
        if (hadDest) backup.deleteRecursively()
    }

    private fun mergeInto(staging: File, destDir: File, cancelled: AtomicBoolean) {
        // Per-file atomic merge (data-review #2/#6): each file is
        // written to a sibling temp and renamed over the target, so
        // a cancel/crash mid-merge never truncates the destination
        // file it was replacing. Canonical containment is re-checked
        // per target (a pre-existing symlinked dir in dest must not
        // redirect writes outside it).
        val destCanonical = destDir.canonicalPath
        staging.walkTopDown().forEach { staged ->
            if (cancelled.get()) throw ExtractCancelled()
            val relative = staged.relativeTo(staging)
            if (relative.path.isEmpty()) return@forEach
            val target = File(destDir, relative.path)
            val targetCanonical = target.canonicalPath
            if (targetCanonical != destCanonical &&
                !targetCanonical.startsWith(destCanonical + File.separator)
            ) {
                throw ExtractException(ImportProblem.ExtractionUnsafe)
            }
            if (staged.isDirectory) {
                if (target.exists() && !target.isDirectory) {
                    throw ExtractException(ImportProblem.ExtractionUnsafe)
                }
                target.mkdirs()
            } else if (staged.isFile) {
                if (target.isDirectory) {
                    throw ExtractException(ImportProblem.ExtractionUnsafe)
                }
                target.parentFile?.mkdirs()
                val tmp = File(target.parentFile, target.name + ".nexarch-part")
                tmp.delete()
                staged.inputStream().use { input ->
                    tmp.outputStream().use { output ->
                        val buffer = ByteArray(128 * 1024)
                        while (true) {
                            if (cancelled.get()) {
                                tmp.delete()
                                throw ExtractCancelled()
                            }
                            val read = input.read(buffer)
                            if (read <= 0) break
                            output.write(buffer, 0, read)
                        }
                    }
                }
                if (!tmp.renameTo(target)) {
                    tmp.delete()
                    throw ExtractException(ImportProblem.ExtractionUnsafe)
                }
            }
        }
    }

    private fun isSymlink(entry: java.util.zip.ZipEntry): Boolean {
        // `externalAttributes` is not in the Android ZipEntry stub
        // surface, so read it reflectively when present (getExternalAttributes
        // on newer runtimes, the field on libcore). Absent = no mode
        // info = treat as a plain file. Note this extractor never
        // creates symlinks, so a symlink entry lands as a regular
        // file containing the link text; the mode check is defense
        // in depth on top of the canonical-path guard.
        val mode = unixMode(entry)
        // Symlink (0xA000) and any other exotic type (fifo/device/
        // socket/hardlink payloads) are rejected; regular files,
        // directories, and archives with no unix mode (0) pass.
        val type = mode and 0xF000
        return type == 0xA000 ||
            (type != 0 && type != 0x8000 && type != 0x4000)
    }

    private fun unixMode(entry: java.util.zip.ZipEntry): Int {
        val attrs: Int = try {
            entry.javaClass.getMethod("getExternalAttributes").invoke(entry) as Int
        } catch (e: Exception) {
            try {
                entry.javaClass.getField("externalAttributes").getInt(entry)
            } catch (e2: Exception) {
                0
            }
        }
        return attrs ushr 16
    }

    companion object {
        const val STAGING_SUFFIX = ".nexarch-tmp"
        private const val SAFETY_MARGIN_BYTES = 64L * 1024 * 1024
    }
}
