package dev.nexarch.util

import kotlinx.coroutines.CancellationException
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean

/** Streaming file hashing for dedupe identity (plan §4.7, §8.4),
 *  with progress + cooperative cancellation for large exes. */
object Hashing {

    fun sha256(file: File): String = sha256(file, onProgress = null, cancelled = null)

    fun sha256(
        file: File,
        onProgress: ((doneBytes: Long, totalBytes: Long) -> Unit)?,
        cancelled: AtomicBoolean?,
    ): String {
        val digest = MessageDigest.getInstance("SHA-256")
        val total = file.length()
        var done = 0L
        file.inputStream().use { input ->
            val buffer = ByteArray(64 * 1024)
            while (true) {
                if (cancelled?.get() == true) throw CancellationException("hashing cancelled")
                val read = input.read(buffer)
                if (read <= 0) break
                digest.update(buffer, 0, read)
                done += read
                onProgress?.invoke(done, total)
            }
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }
}
