package dev.nexarch.ui.settings

import dev.nexarch.data.settings.Settings
import dev.nexarch.data.settings.SettingsRepository
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

/** Settings screen state (plan §3.5). Plain remembered class in
 *  M3; converts to a lifecycle ViewModel with a factory later. */
class SettingsViewModel(private val repo: SettingsRepository) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)

    private val _settings = MutableStateFlow(Settings.DEFAULT)
    val settings: StateFlow<Settings> = _settings

    init {
        scope.launch {
            repo.settings.collect { _settings.value = it }
        }
    }

    fun update(transform: (Settings) -> Settings) {
        scope.launch { repo.update(transform) }
    }

    fun clear() = scope.cancel()
}
