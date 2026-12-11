package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.junit.Assert.assertEquals
import org.junit.Test

class GameProfileTest {

    @Test
    fun `cocos defaults to low preset, others to medium`() {
        assertEquals(ProfilePreset.Low, GameProfile.defaultsFor(EngineKind.COCOS).preset)
        assertEquals(ProfilePreset.Medium, GameProfile.defaultsFor(EngineKind.RENPY).preset)
        assertEquals(ProfilePreset.Medium, GameProfile.defaultsFor(EngineKind.UNITY).preset)
        assertEquals(ProfilePreset.Medium, GameProfile.defaultsFor(EngineKind.GENERIC_WIN32).preset)
    }

    @Test
    fun `unity defaults to relative input`() {
        assertEquals(InputMode.Relative, GameProfile.defaultsFor(EngineKind.UNITY).inputMode)
        assertEquals(InputMode.Direct, GameProfile.defaultsFor(EngineKind.RENPY).inputMode)
    }

    @Test
    fun `sanitized clamps budget and scale`() {
        val wild = GameProfile(stepBudget = 5, resolutionScale = 9.0f).sanitized()
        assertEquals(1_000, wild.stepBudget)
        assertEquals(1.0f, wild.resolutionScale)
    }
}
