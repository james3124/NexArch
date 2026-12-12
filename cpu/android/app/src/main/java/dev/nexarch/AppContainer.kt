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
import kotlinx.coroutines.flow.MutableStateFlow

/**
 * Manual dependency graph (plan §3.6). Built once in
 * [NexArchApplication]; screens pull repositories from here.
 */
class AppContainer(context: Application) {
    /** Process-lifetime scope for fire-and-forget completions that
     *  must survive destination pops (recents recording, library-root
     *  adds) — composition scopes cancel those mid-flight. */
    val appScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    val database: NexDatabase = NexDatabase.get(context)
    val profileStore = GameProfileStore()
    val coverStore = CoverStore()
    val diagnosticsStore = DiagnosticsStore(context)
    val settings: SettingsRepository = SettingsRepository(context)
    val libraryRepository: LibraryRepository =
        LibraryRepositoryImpl(database.gameDao(), database.playSessionDao(), profileStore, coverStore, settings)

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

    /** Exe file name pre-selected from the browser's Add action. */
    val pendingImportExe = MutableStateFlow<String?>(null)

    /** True when the previous run died uncleanly (§16.5); the
     *  NavHost shows a one-time recovery dialog and clears it. */
    val previousRunCrashed = MutableStateFlow(false)
}
