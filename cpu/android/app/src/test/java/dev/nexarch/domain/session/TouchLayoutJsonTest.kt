package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/**
 * TouchLayout JSON persistence (plan §15.2). `org.json` is a stub
 * that throws on a plain JVM, so this runs under Robolectric where
 * the real framework implementation is present. Complements the
 * pure-JVM `TouchLayoutTest` (defaults/clamping only).
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class TouchLayoutJsonTest {

    @Test
    fun twoControlsRoundTripWithIdsPreserved() {
        val layout = TouchLayout(
            listOf(
                TouchControl(
                    id = "stick-1",
                    kind = TouchControlKind.STICK,
                    x = 0.16f,
                    y = 0.78f,
                    scale = 1.3f,
                ),
                TouchControl(
                    id = "key-enter",
                    kind = TouchControlKind.KEY,
                    x = 0.86f,
                    y = 0.42f,
                    scale = 1.1f,
                    scanCode = 0x1C,
                ),
            ),
        )

        val restored = TouchLayout.fromJson(layout.toJson())

        assertEquals(layout, restored)
        assertEquals(listOf("stick-1", "key-enter"), restored.controls.map { it.id })
    }

    @Test
    fun singleControlRoundTrips() {
        val control = TouchControl(
            id = "fixed-id",
            kind = TouchControlKind.RIGHT_CLICK,
            x = 0.86f,
            y = 0.58f,
            scale = 1.2f,
            scanCode = 0x39,
        )
        assertEquals(control, TouchControl.fromJson(control.toJson()))
    }

    @Test
    fun engineDefaultsSurviveRoundTrip() {
        for (engine in EngineKind.entries) {
            val layout = TouchLayout.defaultsFor(engine)
            assertEquals("$engine", layout, TouchLayout.fromJson(layout.toJson()))
        }
    }

    @Test
    fun malformedJsonDegradesToEmptyLayout() {
        assertEquals(TouchLayout(), TouchLayout.fromJson(""))
        assertEquals(TouchLayout(), TouchLayout.fromJson("not json"))
        assertEquals(TouchLayout(), TouchLayout.fromJson("{}"))
        assertEquals(TouchLayout(), TouchLayout.fromJson("""{"controls":null}"""))
    }

    @Test
    fun unknownKindAndOutOfRangeValuesAreSanitized() {
        val restored = TouchLayout.fromJson(
            """{"controls":[{"id":"wild","kind":"BOGUS","x":2.0,"y":-1.0,"scale":9.0}]}""",
        )
        assertEquals(1, restored.controls.size)
        val control = restored.controls.single()
        assertEquals(TouchControlKind.LEFT_CLICK, control.kind)
        assertEquals("wild", control.id)
        assertEquals(1.0f, control.x)
        assertEquals(0.0f, control.y)
        assertEquals(1.6f, control.scale)
        assertEquals(0x1C, control.scanCode)
    }

    @Test
    fun missingFieldsUseDefaultsAndGenerateId() {
        val restored = TouchLayout.fromJson("""{"controls":[{"kind":"KEY"}]}""")
        val control = restored.controls.single()
        assertEquals(TouchControlKind.KEY, control.kind)
        assertEquals(0.5f, control.x)
        assertEquals(0.5f, control.y)
        assertEquals(1.0f, control.scale)
        assertEquals(0x1C, control.scanCode)
        assertTrue(control.id.isNotBlank())
    }

    @Test
    fun toJsonWritesKindAndScanCodeKeys() {
        val control = TouchControl(
            id = "k",
            kind = TouchControlKind.KEY,
            x = 0.25f,
            y = 0.75f,
            scale = 1.0f,
            scanCode = 0x39,
        )
        val json: JSONObject = control.toJson()
        assertEquals("KEY", json.optString("kind"))
        assertEquals(0x39, json.optInt("scan_code"))
    }
}
