package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.junit.Assert.assertTrue
import org.junit.Test

class TouchLayoutTest {

    @Test
    fun `renpy default is tap-forward oriented`() {
        val layout = TouchLayout.defaultsFor(EngineKind.RENPY)
        assertTrue(layout.controls.any { it.kind == TouchControlKind.LEFT_CLICK && it.scale > 1.0f })
        assertTrue(layout.controls.any { it.kind == TouchControlKind.RIGHT_CLICK })
    }

    @Test
    fun `unity and cocos defaults include a stick`() {
        for (engine in listOf(EngineKind.UNITY, EngineKind.COCOS)) {
            val layout = TouchLayout.defaultsFor(engine)
            assertTrue("$engine should have a stick", layout.controls.any { it.kind == TouchControlKind.STICK })
            assertTrue(layout.controls.all { it.x in 0f..1f && it.y in 0f..1f })
        }
    }

    @Test
    fun `clamped keeps fractions and scale in range`() {
        val control = TouchControl(
            kind = TouchControlKind.KEY, x = 2.0f, y = -1.0f, scale = 9.0f,
        ).clamped()
        assertTrue(control.x == 1.0f)
        assertTrue(control.y == 0.0f)
        assertTrue(control.scale == 1.6f)
    }
}
