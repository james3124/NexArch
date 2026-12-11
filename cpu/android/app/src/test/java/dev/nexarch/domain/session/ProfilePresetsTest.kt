package dev.nexarch.domain.session

import dev.nexarch.domain.model.EngineKind
import org.junit.Assert.assertEquals
import org.junit.Test

/** ProfilePresetsTest (plan §19.1): preset codes/budgets and the
 *  per-engine defaults that seed from them. */
class ProfilePresetsTest {

    @Test
    fun `preset codes and budgets match the plan table`() {
        assertEquals(0, ProfilePreset.Low.code)
        assertEquals(20_000, ProfilePreset.Low.stepsPerFrame)
        assertEquals(1, ProfilePreset.Medium.code)
        assertEquals(60_000, ProfilePreset.Medium.stepsPerFrame)
        assertEquals(2, ProfilePreset.High.code)
        assertEquals(120_000, ProfilePreset.High.stepsPerFrame)
    }

    @Test
    fun `fromCode round trips every preset`() {
        for (preset in ProfilePreset.entries) {
            assertEquals(preset, ProfilePreset.fromCode(preset.code))
        }
    }

    @Test
    fun `unknown codes fall back to Medium`() {
        // -1 is Custom's code (see round-trip test above), not unknown.
        assertEquals(ProfilePreset.Custom, ProfilePreset.fromCode(-1))
        assertEquals(ProfilePreset.Medium, ProfilePreset.fromCode(-2))
        assertEquals(ProfilePreset.Medium, ProfilePreset.fromCode(3))
        assertEquals(ProfilePreset.Medium, ProfilePreset.fromCode(Int.MAX_VALUE))
    }

    @Test
    fun `engine defaults seed step budget from the preset`() {
        val cocos = GameProfile.defaultsFor(EngineKind.COCOS)
        assertEquals(ProfilePreset.Low, cocos.preset)
        assertEquals(ProfilePreset.Low.stepsPerFrame, cocos.stepBudget)

        val renpy = GameProfile.defaultsFor(EngineKind.RENPY)
        assertEquals(ProfilePreset.Medium, renpy.preset)
        assertEquals(ProfilePreset.Medium.stepsPerFrame, renpy.stepBudget)
    }
}
