package dev.nexarch

import android.app.Application
import dev.nexarch.data.db.NexDatabase
import dev.nexarch.data.files.CoverStore
import dev.nexarch.data.files.DiagnosticsStore
import dev.nexarch.data.files.GameProfileStore
import dev.nexarch.data.library.LibraryRepositoryImpl
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.domain.library.LibraryRepository
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import java.io.File

/**
 * Manual dependency graph (plan §3.6). Built once in
 * [NexArchApplication]; screens pull repositories from here.
 */
class AppContainer(context: Application) {
    val database: NexDatabase = NexDatabase.get(context)
    val profileStore = GameProfileStore()
    val coverStore = CoverStore()
    val diagnosticsStore = DiagnosticsStore(context)
    val libraryRepository: LibraryRepository =
        LibraryRepositoryImpl(database.gameDao(), database.playSessionDao(), profileStore, coverStore)
    val settings: SettingsRepository = SettingsRepository(context)

    /** Game id a notification/completion wants opened; consumed by
     *  the NavHost (plan §17.2). */
    val pendingOpenGame = MutableStateFlow<String?>(null)

    /** Deep-link / VIEW-intent URI awaiting routing (§9.1, A.4). */
    val pendingDeepLink = MutableStateFlow<String?>(null)

    /** File URI handed in by a VIEW intent, for the wizard (§9.1). */
    val pendingImportUri = MutableStateFlow<android.net.Uri?>(null)

    /** Folder picked in the browser's "Add to library" action; the
     *  import wizard consumes and clears it (§9.2). */
    val pendingImportFolder = MutableStateFlow<String?>(null)

    /** True when the previous run died uncleanly (§16.5); the
     *  NavHost shows a one-time recovery dialog and clears it. */
    val previousRunCrashed = MutableStateFlow(false)
}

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
        installCrashTombstone()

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
                container.diagnosticsStore.pruneOldLogs(folders, keepDays)
            }
            // Surviving the first seconds marks this run clean; a
            // death before that (or without cleanup) re-arms the flag.
            delay(CLEAN_MARKER_DELAY_MS)
            runCatching { marker.delete() }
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

    private companion object {
        const val CLEAN_MARKER_DELAY_MS = 10_000L
    }
}
