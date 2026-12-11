package dev.nexarch.domain.import

import dev.nexarch.domain.model.EngineKind
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File

class EngineDetectorTest {

    @get:Rule
    val tmp = TemporaryFolder()

    @Test
    fun `renpy from librenpython and rpyc files`() {
        val root = tmp.newFolder("game")
        File(root, "lib/windows-x86_64").mkdirs()
        File(root, "lib/windows-x86_64/librenpython3.dll").createNewFile()
        File(root, "game").mkdirs()
        repeat(3) { n -> File(root, "game/script$n.rpyc").createNewFile() }
        val detection = EngineDetector.detect(root)
        assertEquals(EngineKind.RENPY, detection.kind)
        assertTrue(detection.confidence > 0.9f)
    }

    @Test
    fun `cocos from libcocos2d`() {
        val root = tmp.newFolder("cocos")
        File(root, "libcocos2d.dll").createNewFile()
        assertEquals(EngineKind.COCOS, EngineDetector.detect(root).kind)
    }

    @Test
    fun `unity from player and data dir`() {
        val root = tmp.newFolder("unity")
        File(root, "UnityPlayer.dll").createNewFile()
        File(root, "MyGame_Data").mkdirs()
        assertEquals(EngineKind.UNITY, EngineDetector.detect(root).kind)
    }

    @Test
    fun `generic fallback for plain folder`() {
        val root = tmp.newFolder("plain")
        File(root, "app.exe").createNewFile()
        assertEquals(EngineKind.GENERIC_WIN32, EngineDetector.detect(root).kind)
    }
}
