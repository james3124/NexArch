package dev.nexarch.data.files

import android.content.Context
import android.os.Build
import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/**
 * Diagnostics storage + export bundles (plan §16.2, §16.4).
 * Bundles are plain zips built by hand (sessions JSON written
 * manually so the store stays JVM-testable without org.json):
 * `sessions.json`, `profile.json`, `logs/…`, `device.txt`,
 * `README.txt`, plus any crash tombstones. Game payloads are
 * never included.
 */
class DiagnosticsStore(
    private val baseFilesDir: File,
    private val deviceInfoProvider: () -> String,
) {
    constructor(context: Context) : this(
        context.applicationContext.filesDir,
        { deviceInfo(context) },
    )

    fun tombstoneDir(): File =
        File(baseFilesDir, "diagnostics").apply { mkdirs() }

    fun ephemeralLogsDir(): File =
        File(baseFilesDir, "ephemeral-logs").apply { mkdirs() }

    fun sessionLogFile(folder: File?, startedAt: Long): File {
        val dir = if (folder != null) {
            File(File(folder, GameProfileStore.SIDECAR_DIR), "logs")
        } else {
            ephemeralLogsDir()
        }
        dir.mkdirs()
        return File(dir, "session-$startedAt.log")
    }

    /** Copy a session log to `last-session.log` for quick access (§16.2).
     *  Atomic via temp+rename: a crash mid-copy must not truncate it. */
    fun markLastSession(folder: File, startedAt: Long) {
        runCatching {
            val source = sessionLogFile(folder, startedAt)
            if (source.isFile) {
                val target = File(source.parentFile, "last-session.log")
                val tmp = File(source.parentFile, "last-session.log.tmp")
                source.copyTo(tmp, overwrite = true)
                if (!tmp.renameTo(target)) {
                    source.copyTo(target, overwrite = true)
                    tmp.delete()
                }
            }
        }
    }

    /** Delete session logs older than [keepDays] in each game
     *  folder (newest log per folder is always kept). */
    fun pruneOldLogs(
        gameFolders: List<File>,
        keepDays: Int,
        protectedNames: Set<String> = emptySet(),
    ) {
        val cutoff = System.currentTimeMillis() - keepDays.toLong() * 86_400_000L
        for (folder in gameFolders) {
            val logsDir = File(File(folder, GameProfileStore.SIDECAR_DIR), "logs")
            val logs = logsDir.listFiles()?.filter { it.isFile && it.name.endsWith(".log") }
                ?.sortedByDescending { it.lastModified() } ?: continue
            logs.drop(1).forEach { log ->
                if (log.name !in protectedNames && log.lastModified() < cutoff) log.delete()
            }
        }
    }

    fun exportBundle(
        game: Game?,
        sessions: List<PlaySession>,
        outFile: File,
    ): File {
        outFile.parentFile?.mkdirs()
        // Atomic publish (data-review #11): build beside the target
        // and rename on success, so a mid-export failure never leaves
        // a partial bundle (or destroys a previous good one).
        val tmpFile = File(outFile.parentFile, outFile.name + ".tmp")
        tmpFile.delete()
        ZipOutputStream(tmpFile.outputStream().buffered()).use { zip ->
            zip.putNextEntry(ZipEntry("sessions.json"))
            zip.write(sessionsJson(sessions).toByteArray(Charsets.UTF_8))
            zip.closeEntry()

            val profileFile = game?.folderPath?.let { File(File(it, GameProfileStore.SIDECAR_DIR), GameProfileStore.PROFILE_FILE) }
            if (profileFile != null && profileFile.isFile && profileFile.length() <= MAX_PROFILE_BYTES) {
                zip.putNextEntry(ZipEntry("profile.json"))
                profileFile.inputStream().use { it.copyTo(zip) }
                zip.closeEntry()
            }

            var logBytes = 0L
            val candidates = mutableListOf<File>()
            game?.folderPath?.let { folder ->
                val dir = File(File(folder, GameProfileStore.SIDECAR_DIR), "logs")
                candidates += dir.listFiles()?.filter { it.isFile } ?: emptyList()
            }
            candidates += tombstoneDir().listFiles()?.filter { it.isFile } ?: emptyList()
            candidates.sortedByDescending { it.lastModified() }.forEach { file ->
                if (logBytes >= MAX_LOG_BYTES) return@forEach
                zip.putNextEntry(ZipEntry("logs/${file.name}"))
                // Keep the TAIL of an oversized log (§16.4): the end
                // of a failed session is where the evidence is; the
                // head is startup noise.
                val budget = MAX_LOG_BYTES - logBytes
                val length = file.length()
                val startAt = if (length > budget) length - budget else 0L
                java.io.RandomAccessFile(file, "r").use { raf ->
                    raf.seek(startAt)
                    val buffer = ByteArray(64 * 1024)
                    var remaining = length - startAt
                    while (remaining > 0) {
                        val read = raf.read(buffer, 0, minOf(buffer.size.toLong(), remaining).toInt())
                        if (read <= 0) break
                        zip.write(buffer, 0, read)
                        remaining -= read
                        logBytes += read
                    }
                }
                zip.closeEntry()
            }

            zip.putNextEntry(ZipEntry("device.txt"))
            zip.write(deviceInfoProvider().toByteArray(Charsets.UTF_8))
            zip.closeEntry()

            zip.putNextEntry(ZipEntry("README.txt"))
            zip.write(README_TEXT.toByteArray(Charsets.UTF_8))
            zip.closeEntry()
        }
        if (!tmpFile.renameTo(outFile)) {
            tmpFile.copyTo(outFile, overwrite = true)
            tmpFile.delete()
        }
        return outFile
    }

    companion object {
        private const val MAX_LOG_BYTES = 10L * 1024 * 1024
        private const val MAX_PROFILE_BYTES = 1024L * 1024L

        internal fun deviceInfo(context: Context): String {
            val versionName = runCatching {
                context.packageManager.getPackageInfo(context.packageName, 0).versionName
            }.getOrNull() ?: "unknown"
            val stamp = SimpleDateFormat("yyyy-MM-dd HH:mm:ssZ", Locale.US).format(Date())
            return """
                NexArch Shell diagnostics bundle
                exported: $stamp
                app version: $versionName
                device: ${Build.MANUFACTURER} ${Build.MODEL}
                android: ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})
                abi: ${Build.SUPPORTED_ABIS.firstOrNull() ?: "unknown"}
                storage volumes: ${runCatching {
                File("/storage").listFiles()?.joinToString(", ") { it.name }
            }.getOrNull() ?: "unknown"}
                engine: ${runCatching {
                dev.nexarch.bridge.NexBridge.nativeEngineVersion()
            }.getOrNull() ?: "unavailable"}
                """.trimIndent() + "\n"
        }

        private const val README_TEXT =
            "NexArch Shell diagnostics bundle\n" +
                "==============================\n\n" +
                "sessions.json - one object per launch (presented verdict, exit code, steps, profile snapshot)\n" +
                "profile.json  - the game's sidecar profile at export time (if present)\n" +
                "logs/         - per-session engine logs, newest first, capped at 10 MB total\n" +
                "device.txt    - device and app version information\n\n" +
                "No game files are included in this bundle.\n"

        internal fun sessionsJson(sessions: List<PlaySession>): String {
            val rows = sessions.joinToString(",") { session ->
                buildString {
                    append('{')
                    append("\"id\":").append(jsonString(session.id)).append(',')
                    append("\"gameId\":").append(session.gameId?.let(::jsonString) ?: "null").append(',')
                    append("\"startedAt\":").append(session.startedAt).append(',')
                    append("\"endedAt\":").append(session.endedAt ?: "null").append(',')
                    append("\"exitCode\":").append(session.exitCode ?: "null").append(',')
                    append("\"presented\":").append(session.presented).append(',')
                    append("\"framesPresented\":").append(session.framesPresented).append(',')
                    append("\"stepsExecuted\":").append(session.stepsExecuted).append(',')
                    append("\"apiCalls\":").append(session.apiCalls).append(',')
                    append("\"profileSnapshot\":").append(jsonString(session.profileSnapshot)).append(',')
                    append("\"failureCode\":").append(session.failureCode ?: "null").append(',')
                    append("\"ephemeral\":").append(session.ephemeral)
                    append('}')
                }
            }
            return "[$rows]\n"
        }

        private fun jsonString(value: String): String = buildString {
            append('"')
            for (ch in value) {
                when (ch) {
                    '"' -> append("\\\"")
                    '\\' -> append("\\\\")
                    '\n' -> append("\\n")
                    '\r' -> append("\\r")
                    '\t' -> append("\\t")
                    else -> if (ch.code < 0x20) append("\\u%04x".format(ch.code)) else append(ch)
                }
            }
            append('"')
        }
    }
}
