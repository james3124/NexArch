package dev.nexarch.domain.import

import dev.nexarch.data.extract.ArchiveExtractor
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Plan §4.8 fixture contract: the synthetic PE headers and the
 * hand-built 3-file game zip under `src/test/resources` load and
 * round-trip through the planner/extractor exactly as a real
 * import would.
 */
class FixtureGamesTest {

    @get:Rule
    val tmp = TemporaryFolder()

    private fun resourceBytes(path: String): ByteArray {
        val stream = javaClass.getResourceAsStream(path)
        assertNotNull("fixture $path must be on the test classpath", stream)
        return stream!!.readBytes()
    }

    @Test
    fun `x86 fixture parses as PE32 x86`() {
        val info = PeInspector.inspect(resourceBytes("/pe/x86_minimal.exe"))
        assertNotNull(info)
        assertEquals(PeMachine.X86, info!!.machine)
        assertEquals(3, info.subsystem)
        assertEquals(false, info.isDll)
    }

    @Test
    fun `x64 fixture carries version strings`() {
        val info = PeInspector.inspect(resourceBytes("/pe/x64_versioninfo.exe"))
        assertNotNull(info)
        assertEquals(PeMachine.X64, info!!.machine)
        assertEquals("Moonlight Tavern", info.productName)
        assertEquals("Moonlight Tavern game client", info.fileDescription)
    }

    @Test
    fun `tiny game zip extracts and plans as a folder`() {
        val zipFile = File(tmp.root, "tiny_game.zip")
        zipFile.writeBytes(resourceBytes("/archives/tiny_game.zip"))

        val archivePlan = ImportPlanner.planArchive(zipFile)
        assertTrue(archivePlan.problems.isEmpty())
        assertEquals(3, archivePlan.fileCount)

        ArchiveExtractor().extract(
            zipFile,
            archivePlan.sourceFolder,
            AtomicBoolean(false),
        ) { _, _, _, _ -> }

        val folderPlan = ImportPlanner.planFolder(archivePlan.sourceFolder)
        assertEquals("TinyGame.exe", folderPlan.suggestedExeRel)
        assertEquals("Tiny Game", folderPlan.suggestedTitle)
        assertTrue(File(archivePlan.sourceFolder, "readme.txt").isFile)
        assertTrue(File(archivePlan.sourceFolder, "data/notes.txt").isFile)
    }
}
