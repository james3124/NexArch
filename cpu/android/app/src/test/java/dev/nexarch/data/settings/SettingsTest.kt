package dev.nexarch.data.settings

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class SettingsTest {

    @Test
    fun `out-of-range values clamp into valid ranges`() {
        val wild = Settings(
            defaultStepBudget = 10_000_000,
            resolutionScale = 4.0f,
            hudRefreshMs = 5,
            logKeepDays = 0,
            envOverrides = mapOf("" to "x", "KEEP" to "1"),
        ).sanitized()
        assertEquals(500_000, wild.defaultStepBudget)
        assertEquals(1.0f, wild.resolutionScale)
        assertEquals(100, wild.hudRefreshMs)
        assertEquals(1, wild.logKeepDays)
        assertEquals(mapOf("KEEP" to "1"), wild.envOverrides)
    }

    @Test
    fun `defaults are already valid`() {
        assertEquals(Settings.DEFAULT, Settings.DEFAULT.sanitized())
        assertTrue(Settings.DEFAULT.gamepadEnabled)
    }

    @Test
    fun `confirm-before-delete cannot be turned off`() {
        assertTrue(Settings(confirmBeforeDeleteFiles = false).sanitized().confirmBeforeDeleteFiles)
    }
}
