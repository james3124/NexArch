package dev.nexarch.util

import java.io.File

/**
 * The Shell's own persisted event log (plan §16.1): import/play/
 * crash events, capped and rotated by truncation, harvested into
 * crash tombstones and diagnostics exports.
 */
object ShellLog {

    @Volatile
    private var file: File? = null

    fun init(filesDir: File) {
        file = File(filesDir, FILE_NAME)
    }

    @Synchronized
    fun log(section: String, message: String) {
        val target = file ?: return
        runCatching {
            if (target.exists() && target.length() > MAX_BYTES) {
                val tail = target.readBytes().takeLast((MAX_BYTES / 2).toInt()).toByteArray()
                target.writeBytes(tail)
            }
            target.appendText("${System.currentTimeMillis()} [$section] $message\n")
        }
    }

    fun tailLines(count: Int): String = runCatching {
        file?.takeIf { it.isFile }
            ?.readLines()
            ?.takeLast(count)
            ?.joinToString("\n")
            ?: ""
    }.getOrDefault("")

    private const val FILE_NAME = "shell.log"
    private const val MAX_BYTES = 256L * 1024L
}
