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
 * so a process death loses at most half a second of log.
 */
class LogPump(private val scope: CoroutineScope) {

    private var job: Job? = null

    fun start(logFile: File) {
        stop()
        job = scope.launch(Dispatchers.IO) {
            logFile.parentFile?.mkdirs()
            logFile.bufferedWriter().use { writer ->
                while (isActive) {
                    val chunk = NexBridge.nativeDrainLog(MAX_CHUNK_BYTES)
                    if (chunk.isNotEmpty()) {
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

    private companion object {
        const val MAX_CHUNK_BYTES = 64 * 1024
        const val POLL_MS = 500L
    }
}
