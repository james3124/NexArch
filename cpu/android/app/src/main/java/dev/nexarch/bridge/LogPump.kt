package dev.nexarch.bridge

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.io.File

/**
 * Drains the bridge log ring into a session log file (plan §16.2).
 * Polls every 500 ms while running; writes are flushed per chunk
 * so a process death loses at most half a second of log. Lines are
 * tagged with a `game=`/`session=` header (§16.2).
 *
 * Hardening (bridge-audit #3/#6): file-I/O failures are contained
 * (pump stops, ShellLog notes it — storage-full must never crash
 * the session it is diagnosing), restart joins the previous writer
 * before truncating the target, and [finish] drains the ring tail
 * before closing so the final <500 ms of log is not lost.
 */
class LogPump(private val scope: CoroutineScope) {

    @Volatile
    private var job: Job? = null

    @Volatile
    private var finishing: Boolean = false

    fun start(logFile: File, tag: String? = null) {
        if (!NexBridge.available) return
        val previous = job
        finishing = false
        job = scope.launch(Dispatchers.IO) {
            // Join the previous writer before truncating the target:
            // cancel-without-join allowed two writers on one file.
            previous?.cancel()
            previous?.join()
            val ok = runCatching {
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
                        } else if (finishing) {
                            break
                        } else {
                            delay(POLL_MS)
                        }
                    }
                }
                true
            }
            ok.onFailure { error ->
                dev.nexarch.util.ShellLog.log("logpump", "writer stopped: ${error.message}")
            }
        }
    }

    fun stop() {
        job?.cancel()
        job = null
    }

    /**
     * Drain the ring tail, then wait for the writer to flush/close
     * before callers copy the log (e.g. `last-session.log`, §16.2).
     */
    suspend fun finish() {
        val current = synchronized(this) {
            val taken = job
            job = null
            taken
        } ?: return
        finishing = true
        current.join()
    }

    private companion object {
        const val MAX_CHUNK_BYTES = 64 * 1024
        const val POLL_MS = 500L
    }
}
