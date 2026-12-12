package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.json.JSONObject

/** Touch-to-guest input mapping (plan §12.1). */
enum class InputMode { Direct, Relative, Overlay }

/**
 * Per-game profile (plan §15.2), persisted as sidecar
 * `profile.json` in the game folder. [sanitized] clamps into the
 * valid ranges; [fromJson] is fully tolerant of missing/renamed
 * keys (older or hand-edited files degrade to defaults).
 */
data class GameProfile(
    val preset: ProfilePreset = ProfilePreset.Medium,
    val stepBudget: Int = preset.stepsPerFrame,
    val resolutionScale: Float = 1.0f,
    val inputMode: InputMode = InputMode.Direct,
    val touchLayout: String = "{}",
    /** Relative-drag sensitivity multiplier (§12.1); 1.5 = stock. */
    val touchSensitivity: Float = 1.5f,
    val audioEnabled: Boolean = true,
    val args: List<String> = emptyList(),
    val env: Map<String, String> = emptyMap(),
    val allowRotation: Boolean = false,
    val schema: Int = CURRENT_SCHEMA,
) {
    fun sanitized(): GameProfile = copy(
        // NaN guard (guard-audit domain #3): Float.NaN.coerceIn returns
        // NaN, and JSONObject.put then throws on serialization.
        stepBudget = stepBudget.coerceIn(1_000, 500_000),
        resolutionScale = if (resolutionScale.isFinite()) {
            (resolutionScale.coerceIn(0.25f, 1.0f) * 20).let {
                (kotlin.math.round(it) / 20f).coerceIn(0.25f, 1.0f)
            }
        } else {
            1.0f
        },
        touchSensitivity = if (touchSensitivity.isFinite()) {
            touchSensitivity.coerceIn(0.5f, 3.0f)
        } else {
            1.5f
        },
        env = env.filterKeys { key ->
            key.matches(Regex("^[A-Za-z_][A-Za-z0-9_]*$"))
        },
        schema = CURRENT_SCHEMA,
    )

    fun toJson(): JSONObject = JSONObject().apply {
        put("schema", schema)
        put("preset", preset.label)
        put("step_budget", stepBudget)
        put("resolution_scale", resolutionScale.toDouble())
        put("input_mode", inputMode.name)
        put("touch_layout", touchLayout)
        put("touch_sensitivity", touchSensitivity.toDouble())
        put("audio_enabled", audioEnabled)
        put("args", org.json.JSONArray(args))
        val envObject = JSONObject()
        env.forEach { (key, value) -> envObject.put(key, value) }
        put("env", envObject)
        put("allow_rotation", allowRotation)
    }

    companion object {
        const val CURRENT_SCHEMA = 1

        /** Engine-aware registration defaults (plan §15.2). */
        fun defaultsFor(engine: EngineKind): GameProfile {
            val preset = when (engine) {
                EngineKind.COCOS -> ProfilePreset.Low
                else -> ProfilePreset.Medium
            }
            // NOTE: touch_layout is seeded at registration time in
            // the data layer (LibraryRepositoryImpl.writeSidecarProfile),
            // not here — defaultsFor must stay pure-JVM testable
            // (TouchLayout.toJson needs org.json, a stub off-device).
            return GameProfile(
                preset = preset,
                stepBudget = preset.stepsPerFrame,
                inputMode = if (engine == EngineKind.UNITY) InputMode.Relative else InputMode.Direct,
            )
        }

        fun fromJson(json: JSONObject): GameProfile {
            val preset = ProfilePreset.entries.firstOrNull {
                it.label.equals(json.optString("preset"), ignoreCase = true)
            } ?: ProfilePreset.Medium
            val argsArray = json.optJSONArray("args")
            val args = if (argsArray == null) {
                emptyList()
            } else {
                List(argsArray.length()) { argsArray.optString(it) }
            }
            val envObject = json.optJSONObject("env")
            val env = if (envObject == null) {
                emptyMap()
            } else {
                envObject.keys().asSequence().associateWith { envObject.optString(it) }
            }
            return GameProfile(
                preset = preset,
                stepBudget = json.optInt("step_budget", preset.stepsPerFrame),
                resolutionScale = json.optDouble("resolution_scale", 1.0).toFloat(),
                inputMode = runCatching {
                    InputMode.valueOf(json.optString("input_mode", InputMode.Direct.name))
                }.getOrDefault(InputMode.Direct),
                touchLayout = json.optString("touch_layout", "{}"),
                touchSensitivity = json.optDouble("touch_sensitivity", 1.5).toFloat(),
                audioEnabled = json.optBoolean("audio_enabled", true),
                args = args,
                env = env,
                allowRotation = json.optBoolean("allow_rotation", false),
            ).sanitized()
        }
    }
}
