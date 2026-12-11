package dev.nexarch.data.files

import dev.nexarch.domain.model.Game
import dev.nexarch.domain.model.PlaySession
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.util.zip.ZipFile

class DiagnosticsStoreTest {

    @get:Rule
    val tmp = TemporaryFolder()

    @Test
    fun `export bundle contains sessions profile logs and device info`() {
        val filesDir = tmp.newFolder("files")
        val gameDir = tmp.newFolder("game")
        val sidecar = File(gameDir, ".nexarch").apply { mkdirs() }
        File(sidecar, "profile.json").writeText("""{"schema":1,"preset":"Medium"}""")
        val logsDir = File(sidecar, "logs").apply { mkdirs() }
        File(logsDir, "session-1000.log").writeText("hello log\n")

        val store = DiagnosticsStore(filesDir) { "test device" }
        val game = Game(
            id = "g1",
            title = "Test Game",
            exeRelPath = "Test.exe",
            folderPath = gameDir.absolutePath,
        )
        val sessions = listOf(
            PlaySession(
                id = "s1",
                gameId = "g1",
                startedAt = 1000,
                endedAt = 2000,
                presented = true,
                framesPresented = 120,
                stepsExecuted = 7_200_000,
                profileSnapshot = "preset=Medium",
            ),
        )

        val out = File(tmp.root, "bundle.zip")
        store.exportBundle(game, sessions, out)

        ZipFile(out).use { zip ->
            val names = zip.entries().toList().map { it.name }.toSet()
            assertTrue("sessions.json" in names)
            assertTrue("profile.json" in names)
            assertTrue("logs/session-1000.log" in names)
            assertTrue("device.txt" in names)
            assertTrue("README.txt" in names)
            val sessionsJson = zip.getInputStream(zip.getEntry("sessions.json"))
                .readBytes().toString(Charsets.UTF_8)
            assertTrue(sessionsJson.contains("\"presented\":true"))
            assertTrue(sessionsJson.contains("\"id\":\"s1\""))
        }
    }

    @Test
    fun `prune deletes old logs but keeps the newest`() {
        val filesDir = tmp.newFolder("files2")
        val gameDir = tmp.newFolder("game2")
        val logsDir = File(File(gameDir, ".nexarch"), "logs").apply { mkdirs() }
        val old = File(logsDir, "session-1.log").apply {
            writeText("old")
            setLastModified(System.currentTimeMillis() - 60L * 86_400_000L)
        }
        val newest = File(logsDir, "session-2.log").apply { writeText("new") }

        val store = DiagnosticsStore(filesDir) { "test" }
        store.pruneOldLogs(listOf(gameDir), keepDays = 30)

        assertFalse(old.exists())
        assertTrue(newest.exists())
        assertEquals(1, logsDir.listFiles()?.size ?: 0)
    }
}
