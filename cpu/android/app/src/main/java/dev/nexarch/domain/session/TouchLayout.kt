package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** On-screen touch control kinds (plan §7.6). */
enum class TouchControlKind { STICK, LEFT_CLICK, RIGHT_CLICK, KEY }

/** One positioned touch control. [x]/[y] are fractions of the
 *  surface (0..1); [scanCode] is the PC scan code for KEY controls. */
data class TouchControl(
    val id: String = UUID.randomUUID().toString(),
    val kind: TouchControlKind,
    val x: Float,
    val y: Float,
    val scale: Float = 1.0f,
    val scanCode: Int = 0x1C, // Enter
) {
    fun clamped(): TouchControl = copy(
        // NaN guard (guard-audit domain #3): NaN.coerceIn stays NaN
        // and JSONObject.put throws on serialization.
        x = if (x.isFinite()) x.coerceIn(0f, 1f) else 0.5f,
        y = if (y.isFinite()) y.coerceIn(0f, 1f) else 0.5f,
        scale = if (scale.isFinite()) scale.coerceIn(0.6f, 1.6f) else 1.0f,
        scanCode = scanCode.coerceIn(0, 0xFF),
    )

    fun toJson(): JSONObject = JSONObject().apply {
        put("id", id)
        put("kind", kind.name)
        put("x", x.toDouble())
        put("y", y.toDouble())
        put("scale", scale.toDouble())
        put("scan_code", scanCode)
    }

    companion object {
        fun fromJson(json: JSONObject): TouchControl = TouchControl(
            id = json.optString("id").ifEmpty { UUID.randomUUID().toString() },
            kind = runCatching {
                TouchControlKind.valueOf(json.optString("kind"))
            }.getOrDefault(TouchControlKind.LEFT_CLICK),
            x = json.optDouble("x", 0.5).toFloat(),
            y = json.optDouble("y", 0.5).toFloat(),
            scale = json.optDouble("scale", 1.0).toFloat(),
            scanCode = json.optInt("scan_code", 0x1C),
        ).clamped()
    }
}

/**
 * Per-game touch layout, stored as the `touch_layout` string in
 * the sidecar profile (plan §15.2). Defaults are engine-aware.
 */
data class TouchLayout(val controls: List<TouchControl> = emptyList()) {

    fun toJson(): String {
        val root = JSONObject()
        val array = JSONArray()
        controls.forEach { array.put(it.toJson()) }
        root.put("controls", array)
        return root.toString()
    }

    companion object {
        fun fromJson(text: String): TouchLayout = runCatching {
            val array = JSONObject(text).optJSONArray("controls") ?: JSONArray()
            // Per-element salvage (guard-audit domain #9): one
            // malformed element must not discard the whole layout.
            val controls = List(array.length()) { index ->
                runCatching { TouchControl.fromJson(array.getJSONObject(index)) }
                    .getOrNull()
            }.filterNotNull()
            TouchLayout(controls)
        }.getOrDefault(TouchLayout())

        fun defaultsFor(engine: EngineKind): TouchLayout = when (engine) {
            EngineKind.RENPY -> TouchLayout(
                listOf(
                    TouchControl(kind = TouchControlKind.LEFT_CLICK, x = 0.86f, y = 0.80f, scale = 1.6f),
                    TouchControl(kind = TouchControlKind.RIGHT_CLICK, x = 0.86f, y = 0.58f, scale = 1.2f),
                ),
            )
            EngineKind.COCOS, EngineKind.UNITY -> TouchLayout(
                listOf(
                    TouchControl(kind = TouchControlKind.STICK, x = 0.16f, y = 0.78f, scale = 1.3f),
                    TouchControl(kind = TouchControlKind.LEFT_CLICK, x = 0.86f, y = 0.80f, scale = 1.3f),
                    TouchControl(kind = TouchControlKind.RIGHT_CLICK, x = 0.86f, y = 0.58f, scale = 1.1f),
                ),
            )
            else -> TouchLayout(
                listOf(
                    TouchControl(kind = TouchControlKind.STICK, x = 0.16f, y = 0.78f, scale = 1.2f),
                    TouchControl(kind = TouchControlKind.LEFT_CLICK, x = 0.86f, y = 0.82f),
                    TouchControl(kind = TouchControlKind.RIGHT_CLICK, x = 0.86f, y = 0.62f),
                ),
            )
        }
    }
}
