package dev.nexarch.data.settings

import android.content.Context
import androidx.datastore.core.DataStore
import androidx.datastore.core.handlers.ReplaceFileCorruptionHandler
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.booleanPreferencesKey
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.emptyPreferences
import androidx.datastore.preferences.core.floatPreferencesKey
import androidx.datastore.preferences.core.intPreferencesKey
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.core.stringSetPreferencesKey
import androidx.datastore.preferences.preferencesDataStore
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map

// Corruption handler (data-review #13): a corrupt prefs file must
// degrade to defaults, not throw on every read until clear-data.
private val Context.dataStore: DataStore<Preferences> by preferencesDataStore(
    name = "shell_settings",
    corruptionHandler = ReplaceFileCorruptionHandler { emptyPreferences() },
)

/**
 * Global Shell preferences (plan §15.1), DataStore-backed.
 * [settings] is the clamped snapshot; [update] is the single
 * write path used by the settings screens.
 */
class SettingsRepository(context: Context) {
    private val appContext = context.applicationContext
    private val store = appContext.dataStore

    /** Live all-files-access truth (plan §14.2: re-checked on resume,
     *  never assumed from the cached flag alone). */
    fun hasAllFilesAccessNow(): Boolean = dev.nexarch.util.Paths.hasAllFilesAccess(appContext)

    val onboardingDone: Flow<Boolean> =
        store.data.map { it[KEY_ONBOARDING_DONE] ?: false }

    val storageAccessGranted: Flow<Boolean> =
        store.data.map { it[KEY_STORAGE_GRANTED] ?: false }

    /** User-picked library root folders (plan §14.6), as paths. */
    val libraryRoots: Flow<List<String>> =
        store.data.map { prefs ->
            prefs[KEY_LIBRARY_ROOTS].orEmpty().sorted()
        }

    suspend fun addLibraryRoot(path: String) {
        store.edit { prefs ->
            val current = prefs[KEY_LIBRARY_ROOTS].orEmpty()
            prefs[KEY_LIBRARY_ROOTS] = current + path
        }
    }

    suspend fun removeLibraryRoot(path: String) {
        store.edit { prefs ->
            val current = prefs[KEY_LIBRARY_ROOTS].orEmpty()
            prefs[KEY_LIBRARY_ROOTS] = current - path
        }
    }

    private fun Preferences.toSettings(): Settings = Settings(
        defaultPreset = this[KEY_DEFAULT_PRESET]?.let { name ->
            runCatching { ProfilePreset.valueOf(name) }.getOrDefault(ProfilePreset.Medium)
        } ?: ProfilePreset.Medium,
        defaultStepBudget = this[KEY_DEFAULT_STEP_BUDGET] ?: 60_000,
        resolutionScale = this[KEY_RESOLUTION_SCALE] ?: 1.0f,
        inputModeDefault = this[KEY_INPUT_MODE]?.let { name ->
            runCatching { InputMode.valueOf(name) }.getOrDefault(InputMode.Direct)
        } ?: InputMode.Direct,
        gamepadEnabled = this[KEY_GAMEPAD_ENABLED] ?: true,
        audioEnabled = this[KEY_AUDIO_ENABLED] ?: true,
        audioVolume = this[KEY_AUDIO_VOLUME] ?: 1.0f,
        audioLatencyClass = this[KEY_AUDIO_LATENCY]?.let { name ->
            runCatching { LatencyClass.valueOf(name) }.getOrDefault(LatencyClass.Balanced)
        } ?: LatencyClass.Balanced,
        hudDefault = this[KEY_HUD_DEFAULT] ?: false,
        hudRefreshMs = this[KEY_HUD_REFRESH_MS] ?: 250,
        logLevel = this[KEY_LOG_LEVEL]?.let { name ->
            runCatching { LogLevel.valueOf(name) }.getOrDefault(LogLevel.Info)
        } ?: LogLevel.Info,
        logKeepDays = this[KEY_LOG_KEEP_DAYS] ?: 30,
        allowRotationInPlay = this[KEY_ALLOW_ROTATION] ?: false,
        keepScreenOn = this[KEY_KEEP_SCREEN_ON] ?: true,
        envOverrides = this[KEY_ENV_OVERRIDES].orEmpty().mapNotNull { entry ->
            val parts = entry.split("=", limit = 2)
            if (parts.size == 2 && parts[0].isNotBlank()) parts[0] to parts[1] else null
        }.toMap(),
        checkLibraryOnLaunch = this[KEY_CHECK_LIBRARY] ?: true,
        confirmBeforeDeleteFiles = this[KEY_CONFIRM_DELETE] ?: true,
        autoCoverFromFirstFrame = this[KEY_AUTO_COVER] ?: true,
    ).sanitized()

    val settings: Flow<Settings> = store.data.map { it.toSettings() }

    suspend fun current(): Settings = settings.first()

    suspend fun update(transform: (Settings) -> Settings) {
        // Transform INSIDE the edit transaction (guard-audit H4):
        // reading current() outside and writing a full snapshot
        // after let concurrent updates clobber each other.
        store.edit { prefs ->
            val next = transform(prefs.toSettings()).sanitized()
            prefs[KEY_DEFAULT_PRESET] = next.defaultPreset.name
            prefs[KEY_DEFAULT_STEP_BUDGET] = next.defaultStepBudget
            prefs[KEY_RESOLUTION_SCALE] = next.resolutionScale
            prefs[KEY_INPUT_MODE] = next.inputModeDefault.name
            prefs[KEY_GAMEPAD_ENABLED] = next.gamepadEnabled
            prefs[KEY_AUDIO_ENABLED] = next.audioEnabled
            prefs[KEY_AUDIO_VOLUME] = next.audioVolume
            prefs[KEY_AUDIO_LATENCY] = next.audioLatencyClass.name
            prefs[KEY_HUD_DEFAULT] = next.hudDefault
            prefs[KEY_HUD_REFRESH_MS] = next.hudRefreshMs
            prefs[KEY_LOG_LEVEL] = next.logLevel.name
            prefs[KEY_LOG_KEEP_DAYS] = next.logKeepDays
            prefs[KEY_ALLOW_ROTATION] = next.allowRotationInPlay
            prefs[KEY_KEEP_SCREEN_ON] = next.keepScreenOn
            prefs[KEY_ENV_OVERRIDES] =
                next.envOverrides.entries.map { "${it.key}=${it.value}" }.toSet()
            prefs[KEY_CHECK_LIBRARY] = next.checkLibraryOnLaunch
            prefs[KEY_CONFIRM_DELETE] = next.confirmBeforeDeleteFiles
            prefs[KEY_AUTO_COVER] = next.autoCoverFromFirstFrame
        }
    }

    suspend fun setOnboardingDone(done: Boolean) {
        store.edit { it[KEY_ONBOARDING_DONE] = done }
    }

    suspend fun setStorageAccessGranted(granted: Boolean) {
        store.edit { it[KEY_STORAGE_GRANTED] = granted }
    }

    /**
     * Recently opened/run executables (plan §9.3): last 90 days,
     * newest first, capped at 50. Vanished files are pruned lazily
     * by readers (the browser checks existence on display).
     */
    val recentExes: Flow<List<RecentExe>> =
        store.data.map { prefs ->
            val cutoff = System.currentTimeMillis() - RECENT_WINDOW_MS
            prefs[KEY_RECENT_EXES].orEmpty().mapNotNull { entry ->
                // Separator is the FIRST '|' (epoch prefix never
                // contains it); paths may legitimately contain '|'.
                val sep = entry.indexOf('|')
                if (sep <= 0) null
                else {
                    val at = entry.substring(0, sep).toLongOrNull() ?: return@mapNotNull null
                    RecentExe(path = entry.substring(sep + 1), openedAt = at)
                }
            }.filter { it.openedAt >= cutoff }
                .distinctBy { it.path }
                .sortedByDescending { it.openedAt }
                .take(MAX_RECENTS)
        }

    suspend fun recordRecentExe(path: String) {
        if (path.isBlank()) return
        val now = System.currentTimeMillis()
        val cutoff = now - RECENT_WINDOW_MS
        store.edit { prefs ->
            val kept = prefs[KEY_RECENT_EXES].orEmpty().mapNotNull { entry ->
                val sep = entry.indexOf('|')
                if (sep <= 0) null else entry.substring(sep + 1) to
                    (entry.substring(0, sep).toLongOrNull() ?: 0L)
            }.filter { it.second >= cutoff && it.first != path }
                .sortedByDescending { it.second }
                .take(MAX_RECENTS - 1)
            prefs[KEY_RECENT_EXES] = (listOf("$now|$path") + kept.map { "${it.second}|${it.first}" }).toSet()
        }
    }

    companion object {
        private val KEY_ONBOARDING_DONE = booleanPreferencesKey("onboarding_done")
        private val KEY_STORAGE_GRANTED = booleanPreferencesKey("storage_access_granted")
        private val KEY_DEFAULT_PRESET = stringPreferencesKey("default_profile_preset")
        private val KEY_DEFAULT_STEP_BUDGET = intPreferencesKey("default_step_budget")
        private val KEY_RESOLUTION_SCALE = floatPreferencesKey("resolution_scale")
        private val KEY_INPUT_MODE = stringPreferencesKey("input_mode_default")
        private val KEY_GAMEPAD_ENABLED = booleanPreferencesKey("gamepad_enabled")
        private val KEY_AUDIO_ENABLED = booleanPreferencesKey("audio_enabled")
        private val KEY_AUDIO_LATENCY = stringPreferencesKey("audio_latency_class")
        private val KEY_HUD_DEFAULT = booleanPreferencesKey("hud_default")
        private val KEY_HUD_REFRESH_MS = intPreferencesKey("hud_refresh_ms")
        private val KEY_LOG_LEVEL = stringPreferencesKey("log_level")
        private val KEY_LOG_KEEP_DAYS = intPreferencesKey("log_keep_days")
        private val KEY_ALLOW_ROTATION = booleanPreferencesKey("allow_rotation_in_play")
        private val KEY_KEEP_SCREEN_ON = booleanPreferencesKey("keep_screen_on")
        private val KEY_ENV_OVERRIDES = stringSetPreferencesKey("env_overrides")
        private val KEY_CHECK_LIBRARY = booleanPreferencesKey("check_library_on_launch")
        private val KEY_AUTO_COVER = booleanPreferencesKey("auto_cover_from_first_frame")
        private val KEY_CONFIRM_DELETE = booleanPreferencesKey("confirm_before_delete_files")
        private val KEY_LIBRARY_ROOTS = stringSetPreferencesKey("library_roots")
        private val KEY_AUDIO_VOLUME = floatPreferencesKey("audio_volume")
        private val KEY_RECENT_EXES = stringSetPreferencesKey("recent_exes")

        private const val MAX_RECENTS = 50
        private const val RECENT_WINDOW_MS = 90L * 86_400_000L
    }
}

/** One browser-opened executable (plan §9.3). */
data class RecentExe(val path: String, val openedAt: Long)
