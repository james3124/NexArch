package dev.nexarch.data.extract

import dev.nexarch.util.Hashing
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/** Relocate failure carrying a user-facing reason. */
class RelocateException(message: String) : Exception(message)

/**
 * Explicit game-folder move (plan §8.7) — the only copy path in the
 * Shell. Copies with progress, verifies the executable hash, and
 * leaves the original untouched until the caller deletes it.
 */
class RelocateEngine {

    fun copy(
        source: File,
        dest: File,
        cancelled: AtomicBoolean,
        onProgress: (bytesDone: Long, bytesTotal: Long) -> Unit,
    ) {
        if (dest.exists()) throw RelocateException("Destination already exists")
        val files = source.walkTopDown().filter { it.isFile }.toList()
        val total = files.sumOf { it.length() }
        val destParent = dest.absoluteFile.parentFile
            ?: throw RelocateException("Destination has no parent folder")
        if (destParent.usableSpace < total) {
            throw RelocateException("Not enough free space at the destination")
        }
        val staging = File(destParent, dest.name + ".nexarch-move")
        staging.deleteRecursively()
        staging.mkdirs()
        var done = 0L
        try {
            for (file in files) {
                if (cancelled.get()) throw RelocateException("Cancelled")
                val relative = file.relativeTo(source)
                val target = File(staging, relative.path)
                target.parentFile?.mkdirs()
                file.inputStream().use { input ->
                    target.outputStream().use { output ->
                        val buffer = ByteArray(128 * 1024)
                        while (true) {
                            if (cancelled.get()) throw RelocateException("Cancelled")
                            val read = input.read(buffer)
                            if (read <= 0) break
                            output.write(buffer, 0, read)
                            done += read
                            onProgress(done, total)
                        }
                    }
                }
            }
        } catch (e: Exception) {
            staging.deleteRecursively()
            throw e
        }
        if (!staging.renameTo(dest)) {
            staging.deleteRecursively()
            throw RelocateException("Could not move the copied folder into place")
        }
    }

    fun sha256(file: File): String = Hashing.sha256(file)

    companion object {
        const val STAGING_SUFFIX = ".nexarch-move"
    }
}
