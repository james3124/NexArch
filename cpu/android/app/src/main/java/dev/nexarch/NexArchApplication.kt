package dev.nexarch

import android.app.Application
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import java.io.File

/**
 * Shell application class; owns the [AppContainer] singleton.
 * Startup duties (plan §16.5): crash-marker bookkeeping,
 * tombstone handler, dangling-session reconciliation, and
 * log-retention pruning — all off the main thread.
 */
class NexArchApplication : Application() {
    lateinit var container: AppContainer
        private set

    private val startupScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    override fun onCreate() {
        super.onCreate()
        container = AppContainer(this)
        dev.nexarch.util.ShellLog.init(filesDir)
        installCrashTombstone()
        dev.nexarch.util.ShellLog.log("startup", "process started")

        val marker = File(filesDir, "dirty_shutdown")
        if (marker.exists()) {
            container.previousRunCrashed.value = true
        }
        runCatching { marker.writeText("running") }

        startupScope.launch {
            runCatching { container.libraryRepository.closeDanglingSessions() }
            runCatching {
                // Stale extraction/relocate staging from a killed run
                // (plan §5.3): sibling temp folders next to games.
                val parents = container.libraryRepository.gameFolders()
                    .mapNotNull { it.parentFile }
                    .distinct()
                parents.forEach { parent ->
                    parent.listFiles()?.forEach { child ->
                        if (child.isDirectory &&
                            (child.name.endsWith(".nexarch-tmp") ||
                                child.name.endsWith(".nexarch-move"))
                        ) {
                            child.deleteRecursively()
                        }
                    }
                }
            }
            runCatching {
                val keepDays = container.settings.current().logKeepDays
                val folders = container.libraryRepository.gameFolders()
                // Failed sessions newer than 7 days keep their logs
                // regardless of the general retention window (§16.2).
                val protectedNames = container.libraryRepository.recentSessions(200)
                    .filter {
                        it.failureCode != null &&
                            it.startedAt > System.currentTimeMillis() - 7L * 86_400_000L
                    }
                    .map { "session-${it.startedAt}.log" }
                    .toSet()
                container.diagnosticsStore.pruneOldLogs(folders, keepDays, protectedNames)
            }
            // Heartbeat (§16.5): re-arm every 30 s while the process
            // lives; cleared on clean session end via
            // clearCrashMarker(). A death without cleanup re-arms.
            while (true) {
                delay(CLEAN_MARKER_DELAY_MS)
                runCatching { marker.writeText("running") }
            }
        }
    }

    private fun installCrashTombstone() {
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            runCatching {
                val dir = File(filesDir, "diagnostics").apply { mkdirs() }
                val file = File(dir, "crash-${System.currentTimeMillis()}.txt")
                file.writeText(
                    buildString {
                        append("thread: ").append(thread.name).append('\n')
                        append(throwable.stackTraceToString())
                        append("\n--- shell log (tail) ---\n")
                        append(dev.nexarch.util.ShellLog.tailLines(50))
                    },
                )
            }
            if (previous != null) {
                previous.uncaughtException(thread, throwable)
            } else {
                kotlin.system.exitProcess(2)
            }
        }
    }

    /** Clears the crash marker after a clean session end (§16.5). */
    fun clearCrashMarker() {
        runCatching { File(filesDir, "dirty_shutdown").delete() }
    }

    private companion object {
        const val CLEAN_MARKER_DELAY_MS = 30_000L
    }
}
