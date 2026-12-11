package dev.nexarch.data.files

import dev.nexarch.domain.model.EngineKind
import dev.nexarch.domain.session.GameProfile
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset
import dev.nexarch.domain.session.TouchLayout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.junit.rules.TemporaryFolder
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File

/**
 * Sidecar `.nexarch/profile.json` writes (plan §10.3/§19.2).
 * Uses org.json, hence Robolectric; the folder itself is a plain
 * temp dir on the test host.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class GameProfileStoreTest {

    @get:Rule
    val tmp = TemporaryFolder()

    private val store = GameProfileStore()

    @Test
    fun writeThenReadRoundTrips() {
        val folder = tmp.newFolder("game")
        val profile = GameProfile(
            preset = ProfilePreset.High,
            stepBudget = 99_999,
            resolutionScale = 0.75f,
            inputMode = InputMode.Relative,
            touchLayout = TouchLayout.defaultsFor(EngineKind.UNITY).toJson(),
            audioEnabled = false,
            args = listOf("--windowed"),
            env = mapOf("NG_DEBUG" to "1"),
            allowRotation = true,
        )

        store.write(folder, profile)

        val profileFile = File(folder, ".nexarch/profile.json")
        assertTrue(profileFile.isFile)
        assertFalse("temp file must be renamed away", File(folder, ".nexarch/profile.json.tmp").exists())
        assertEquals(profile.sanitized(), store.read(folder, EngineKind.GENERIC_WIN32))
    }

    @Test
    fun secondWriteReplacesFirst() {
        val folder = tmp.newFolder("game")
        store.write(folder, GameProfile(preset = ProfilePreset.Low, stepBudget = 20_000))
        store.write(folder, GameProfile(preset = ProfilePreset.High, stepBudget = 120_000))

        val read = store.read(folder, EngineKind.GENERIC_WIN32)
        assertEquals(ProfilePreset.High, read.preset)
        assertEquals(120_000, read.stepBudget)
    }

    @Test
    fun missingProfileDegradesToEngineDefaults() {
        val folder = tmp.newFolder("game")
        assertEquals(
            GameProfile.defaultsFor(EngineKind.COCOS),
            store.read(folder, EngineKind.COCOS),
        )
        assertEquals(
            GameProfile.defaultsFor(EngineKind.RENPY),
            store.read(folder, EngineKind.RENPY),
        )
    }

    @Test
    fun corruptProfileDegradesToEngineDefaults() {
        val folder = tmp.newFolder("game")
        val sidecar = File(folder, ".nexarch").apply { mkdirs() }
        File(sidecar, "profile.json").writeText("{not json")

        assertEquals(
            GameProfile.defaultsFor(EngineKind.UNITY),
            store.read(folder, EngineKind.UNITY),
        )
    }

    @Test
    fun sidecarLayoutIsPinned() {
        val folder = File(tmp.root, "game")
        assertEquals(File(folder, ".nexarch"), store.sidecarDir(folder))
        assertEquals(File(folder, ".nexarch/profile.json"), store.profileFile(folder))
        assertEquals(".nexarch", GameProfileStore.SIDECAR_DIR)
        assertEquals("profile.json", GameProfileStore.PROFILE_FILE)
    }
}
