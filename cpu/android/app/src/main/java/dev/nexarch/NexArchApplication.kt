package dev.nexarch

import android.app.Application
import android.app.Application.ActivityLifecycleCallbacks
import android.os.Bundle
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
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

    /** True while at least one activity is started (foreground). */
    @Volatile
    var isForeground: Boolean = false
        private set

    private var startedActivities = 0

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

        // Foreground tracking for the §16.5 heartbeat: the marker is
        // cleared while foreground-visible and re-armed when the app
        // backgrounds, so a kill from the recents screen still reads
        // as an unclean end while a clean in-app exit does not.
        registerActivityLifecycleCallbacks(object : ActivityLifecycleCallbacks {
            override fun onActivityCreated(activity: android.app.Activity, savedInstanceState: android.os.Bundle?) {}
            override fun onActivityStarted(activity: android.app.Activity) {
                startedActivities++
                isForeground = true
            }
            override fun onActivityResumed(activity: android.app.Activity) {}
            override fun onActivityPaused(activity: android.app.Activity) {}
            override fun onActivityStopped(activity: android.app.Activity) {
                startedActivities--
                if (startedActivities <= 0) {
                    startedActivities = 0
                    isForeground = false
                    runCatching { File(filesDir, "dirty_shutdown").writeText("running") }
                }
            }
            override fun onActivitySaveInstanceState(activity: android.app.Activity, outState: android.os.Bundle) {}
            override fun onActivityDestroyed(activity: android.app.Activity) {}
        })

        startupScope.launch {
            runCatching { container.libraryRepository.closeDanglingSessions() }
            runCatching { container.libraryRepository.ensureSidecars() }
            runCatching {
                // Stale extraction/relocate staging from a killed run
                // (plan §5.3): sibling temp folders next to games,
                // next to user-picked library roots, and in Downloads
                // (archives are usually extracted there first).
                val roots = container.settings.libraryRoots.first()
                val parents = (container.libraryRepository.gameFolders().mapNotNull { it.parentFile } +
                    roots.map { File(it) } +
                    listOfNotNull(
                        runCatching {
                            android.os.Environment.getExternalStoragePublicDirectory(
                                android.os.Environment.DIRECTORY_DOWNLOADS,
                            )
                        }.getOrNull(),
                    )).distinct()
                parents.forEach { parent ->
                    parent.listFiles()?.forEach { child ->
                        if (!child.isDirectory) return@forEach
                        when {
                            child.name.endsWith(".nexarch-old") -> {
                                // Publish-swap backup (data-review #3):
                                // if the destination is missing, the
                                // backup is the ONLY copy of the previous
                                // game folder — restore it, never delete.
                                val dest = File(parent, child.name.removeSuffix(".nexarch-old"))
                                if (!dest.exists()) {
                                    runCatching { child.renameTo(dest) }
                                } else {
                                    child.deleteRecursively()
                                }
                            }
                            child.name.endsWith(".nexarch-tmp") ||
                                child.name.endsWith(".nexarch-move") -> {
                                child.deleteRecursively()
                            }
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
            // Foreground heartbeat (§16.5): while the process is
            // foreground-visible the run counts as clean, so the
            // marker is cleared periodically; it is re-written when
            // the app backgrounds (see onTrimMemory-style hook in
            // [markBackgrounded]) so a background kill is detected
            // at next start. NOTE: an unconditional re-arm loop here
            // would resurrect the marker after every clean session
            // end and produce false "closed unexpectedly" dialogs.
            while (true) {
                delay(CLEAN_MARKER_DELAY_MS)
                if (isForeground) runCatching { marker.delete() }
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
