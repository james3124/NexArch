package dev.nexarch.data.settings

import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset

/** Audio buffering class (plan §15.1). */
enum class LatencyClass { Low, Balanced }

/** Engine log verbosity (plan §15.1). */
enum class LogLevel { Error, Warn, Info, Debug, Trace }

/**
 * Global Shell preferences snapshot (plan §15.1). Onboarding and
 * the storage-grant cache live as separate keys in
 * [SettingsRepository]; everything else is in this snapshot.
 * [sanitized] clamps every value into its valid range.
 */
data class Settings(
    val defaultPreset: ProfilePreset = ProfilePreset.Medium,
    val defaultStepBudget: Int = 60_000,
    val resolutionScale: Float = 1.0f,
    val inputModeDefault: InputMode = InputMode.Direct,
    val gamepadEnabled: Boolean = true,
    val audioEnabled: Boolean = true,
    /** Master output volume 0..1 applied to the AudioTrack (§7.7). */
    val audioVolume: Float = 1.0f,
    val audioLatencyClass: LatencyClass = LatencyClass.Balanced,
    val hudDefault: Boolean = false,
    val hudRefreshMs: Int = 250,
    val logLevel: LogLevel = LogLevel.Info,
    val logKeepDays: Int = 30,
    val allowRotationInPlay: Boolean = false,
    val keepScreenOn: Boolean = true,
    val envOverrides: Map<String, String> = emptyMap(),
    /** Always true in the UI; deleting game files always double-confirms (§10.4). */
    val confirmBeforeDeleteFiles: Boolean = true,
    val checkLibraryOnLaunch: Boolean = true,
    val autoCoverFromFirstFrame: Boolean = true,
) {
    fun sanitized(): Settings = copy(
        defaultStepBudget = defaultStepBudget.coerceIn(1_000, 500_000),
        // §15.1: resolution scale moves in 0.05 steps.
        // NaN guard: Float.NaN.coerceIn returns NaN unchanged.
        resolutionScale = if (resolutionScale.isFinite()) {
            (resolutionScale.coerceIn(0.25f, 1.0f) * 20).let {
                (kotlin.math.round(it) / 20f).coerceIn(0.25f, 1.0f)
            }
        } else {
            1.0f
        },
        audioVolume = if (audioVolume.isFinite()) audioVolume.coerceIn(0f, 1f) else 1.0f,
        hudRefreshMs = hudRefreshMs.coerceIn(100, 1_000),
        logKeepDays = logKeepDays.coerceIn(1, 365),
        confirmBeforeDeleteFiles = true,
        envOverrides = envOverrides.filterKeys { ENV_KEY_REGEX.matches(it) },
    )

    companion object {
        private val ENV_KEY_REGEX = Regex("^[A-Za-z_][A-Za-z0-9_]*$")
        val DEFAULT = Settings()
    }
}
