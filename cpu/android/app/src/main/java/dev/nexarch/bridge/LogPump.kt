package dev.nexarch.bridge

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.joinAll
import kotlinx.coroutines.launch
import java.io.File

/**
 * Drains the bridge log ring into a session log file (plan §16.2).
 * Polls every 500 ms while running; writes are flushed per chunk
 * so a process death loses at most half a second of log. Lines are
 * tagged with a `game=`/`session=` header (§16.2).
 */
class LogPump(private val scope: CoroutineScope) {

    private var job: Job? = null

    fun start(logFile: File, tag: String? = null) {
        if (!NexBridge.available) return
        stop()
        job = scope.launch(Dispatchers.IO) {
            logFile.parentFile?.mkdirs()
            logFile.bufferedWriter().use { writer ->
                if (tag != null) {
                    writer.write("# $tag\n")
                    writer.flush()
                }
                while (isActive) {
                    val chunk = runCatching { NexBridge.nativeDrainLog(MAX_CHUNK_BYTES) }
                        .getOrNull()
                    if (!chunk.isNullOrEmpty()) {
                        writer.write(chunk)
                        writer.flush()
                    } else {
                        delay(POLL_MS)
                    }
                }
            }
        }
    }

    fun stop() {
        job?.cancel()
        job = null
    }

    /**
     * Cancel and wait for the writer to flush/close before callers
     * copy the log (e.g. `last-session.log`, §16.2) — avoids racing
     * a half-flushed file.
     */
    suspend fun finish() {
        val current = job ?: return
        job = null
        current.cancel()
        joinAll(current)
    }

    private companion object {
        const val MAX_CHUNK_BYTES = 64 * 1024
        const val POLL_MS = 500L
    }
}
