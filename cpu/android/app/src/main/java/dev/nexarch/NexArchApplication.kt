package dev.nexarch

import android.app.Application
import dev.nexarch.data.db.NexDatabase
import dev.nexarch.data.files.GameProfileStore
import dev.nexarch.data.library.LibraryRepositoryImpl
import dev.nexarch.data.settings.SettingsRepository
import dev.nexarch.domain.library.LibraryRepository
import kotlinx.coroutines.flow.MutableStateFlow

/**
 * Manual dependency graph (plan §3.6). Built once in
 * [NexArchApplication]; screens pull repositories from here.
 */
class AppContainer(context: Application) {
    val database: NexDatabase = NexDatabase.get(context)
    val profileStore = GameProfileStore()
    val libraryRepository: LibraryRepository = LibraryRepositoryImpl(database.gameDao(), profileStore)
    val settings: SettingsRepository = SettingsRepository(context)

    /** Game id a notification/completion wants opened; consumed by
     *  the NavHost (plan §17.2). */
    val pendingOpenGame = MutableStateFlow<String?>(null)
}

/** Shell application class; owns the [AppContainer] singleton. */
class NexArchApplication : Application() {
    lateinit var container: AppContainer
        private set

    override fun onCreate() {
        super.onCreate()
        container = AppContainer(this)
    }
}
