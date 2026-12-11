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
        onProgress: (doneEntries: Int, totalEntries: Int, bytesDone: Long, bytesTotal: Long) -> Unit,
    ) {
        val parent = destDir.absoluteFile.parentFile
            ?: throw ExtractException(ImportProblem.SourceUnreachable)
        val staging = File(parent, destDir.name + STAGING_SUFFIX)
        staging.deleteRecursively()
        staging.mkdirs()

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
                    val target = File(staging, entry.name)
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
                        archive.getInputStream(entry).use { input ->
                            target.outputStream().use { output ->
                                val buffer = ByteArray(128 * 1024)
                                while (true) {
                                    if (cancelled.get()) throw ExtractCancelled()
                                    val read = input.read(buffer)
                                    if (read <= 0) break
                                    output.write(buffer, 0, read)
                                    bytesDone += read
                                }
                            }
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

    private fun isSymlink(entry: java.util.zip.ZipEntry): Boolean {
        val mode = entry.externalAttributes ushr 16
        return mode and 0xF000 == 0xA000
    }

    companion object {
        const val STAGING_SUFFIX = ".nexarch-tmp"
        private const val SAFETY_MARGIN_BYTES = 64L * 1024 * 1024
    }
}
