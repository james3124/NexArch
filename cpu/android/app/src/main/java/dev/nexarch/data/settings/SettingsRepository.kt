package dev.nexarch.data.settings

import android.content.Context
import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.booleanPreferencesKey
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.preferencesDataStore
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.map

private val Context.dataStore: DataStore<Preferences> by preferencesDataStore(name = "shell_settings")

/**
 * Global Shell preferences (plan §15.1). M1 carries the two keys
 * the skeleton needs (onboarding + storage grant cache); the full
 * catalogue lands with the settings milestone (M3).
 */
class SettingsRepository(context: Context) {
    private val store = context.applicationContext.dataStore

    val onboardingDone: Flow<Boolean> =
        store.data.map { it[KEY_ONBOARDING_DONE] ?: false }

    val storageAccessGranted: Flow<Boolean> =
        store.data.map { it[KEY_STORAGE_GRANTED] ?: false }

    suspend fun setOnboardingDone(done: Boolean) {
        store.edit { it[KEY_ONBOARDING_DONE] = done }
    }

    suspend fun setStorageAccessGranted(granted: Boolean) {
        store.edit { it[KEY_STORAGE_GRANTED] = granted }
    }

    companion object {
        private val KEY_ONBOARDING_DONE = booleanPreferencesKey("onboarding_done")
        private val KEY_STORAGE_GRANTED = booleanPreferencesKey("storage_access_granted")
    }
}
