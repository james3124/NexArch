package dev.nexarch.domain.session

import dev.nexarch.domain.model.Game
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class LaunchFactoryTest {

    private val game = Game(
        id = "g1",
        title = "Moonlight Tavern",
        exeRelPath = "Tavern.exe",
        folderPath = "/storage/emulated/0/Games/Tavern",
        presetName = "High",
    )

    @Test
    fun `wire format carries paths and profile`() {
        val wire = LaunchFactory.build(game, ProfilePreset.High).toWire()
        assertTrue("exe=/storage/emulated/0/Games/Tavern/Tavern.exe" in wire)
        assertTrue("workdir=/storage/emulated/0/Games/Tavern" in wire)
        assertTrue("sandbox=/storage/emulated/0/Games/Tavern" in wire)
        assertTrue("profile.preset=2" in wire)
        assertTrue("profile.steps=120000" in wire)
    }

    @Test
    fun `args expand tokens and env is indexed`() {
        val params = LaunchFactory.build(
            game = game,
            preset = ProfilePreset.Medium,
            args = listOf("--save-dir=%DIR%/saves", "\"%EXE%\""),
            env = mapOf("NG_DEBUG" to "1"),
        )
        val wire = params.toWire()
        assertTrue("arg.0=--save-dir=/storage/emulated/0/Games/Tavern/saves" in wire)
        assertTrue(wire.any { it.startsWith("arg.1=") && it.contains("Tavern.exe") })
        assertTrue("env.NG_DEBUG=1" in wire)
        assertEquals(params.workdir, params.sandbox)
    }
}
