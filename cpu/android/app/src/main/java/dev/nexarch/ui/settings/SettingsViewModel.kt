package dev.nexarch.ui.settings

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope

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
class SettingsViewModel(private val repo: SettingsRepository) : ViewModel() {

    private val _settings = MutableStateFlow(Settings.DEFAULT)
    val settings: StateFlow<Settings> = _settings

    init {
        viewModelScope.launch {
            // Contained (guard-audit M2): a DataStore failure must not
            // kill the collector silently or crash via viewModelScope.
            runCatching {
                repo.settings.collect { _settings.value = it }
            }.onFailure { error ->
                dev.nexarch.util.ShellLog.log("settings", "collect failed: ${error.message}")
            }
        }
    }

    fun update(transform: (Settings) -> Settings) {
        viewModelScope.launch {
            runCatching { repo.update(transform) }.onFailure { error ->
                dev.nexarch.util.ShellLog.log("settings", "update failed: ${error.message}")
            }
        }
    }

}
