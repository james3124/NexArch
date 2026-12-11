package dev.nexarch.domain.import

import dev.nexarch.data.extract.ArchiveExtractor
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.BufferedOutputStream
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

class ImportPlannerTest {

    @get:Rule
    val tmp = TemporaryFolder()

    @Test
    fun `ranks root exe first and demotes helpers`() {
        val root = tmp.newFolder("MyGame")
        File(root, "setup.exe").writeBytes(PeInspectorTest.minimalPe(0x8664, 2))
        File(root, "MyGame.exe").writeBytes(
            PeInspectorTest.minimalPe(
                0x8664, 2,
                versionStrings = mapOf("ProductName" to "My Game"),
            ),
        )
        File(root, "redist").mkdirs()
        File(root, "redist/vcredist.exe").writeBytes(PeInspectorTest.minimalPe(0x8664, 2))

        val plan = ImportPlanner.planFolder(root)

        assertEquals("MyGame.exe", plan.suggestedExeRel)
        assertEquals("My Game", plan.suggestedTitle)
        assertTrue(plan.candidates.size >= 3)
        assertTrue(ImportProblem.MultipleExecutables::class.java.isInstance(
            plan.problems.firstOrNull { it is ImportProblem.MultipleExecutables },
        ))
        assertNotNull(plan.candidates.first().pe)
    }

    @Test
    fun `no executable is a problem not a crash`() {
        val root = tmp.newFolder("empty")
        File(root, "readme.txt").writeText("hello")
        val plan = ImportPlanner.planFolder(root)
        assertTrue(ImportProblem.NoExecutable in plan.problems)
        assertEquals(null, plan.suggestedExeRel)
    }

    @Test
    fun `missing folder is source unreachable`() {
        val plan = ImportPlanner.planFolder(File(tmp.root, "does-not-exist"))
        assertTrue(ImportProblem.SourceUnreachable in plan.problems)
    }

    private fun writeZip(name: String, entries: List<Pair<String, ByteArray>>): File {
        val zip = File(tmp.root, name)
        ZipOutputStream(BufferedOutputStream(zip.outputStream())).use { out ->
            entries.forEach { (entryName, bytes) ->
                out.putNextEntry(ZipEntry(entryName))
                out.write(bytes)
                out.closeEntry()
            }
        }
        return zip
    }

    @Test
    fun `planArchive describes a real zip and its in-place destination`() {
        val entries = listOf(
            "Tavern.exe" to "exe-bytes".toByteArray(Charsets.UTF_8),
            "data/readme.txt" to "hello".toByteArray(Charsets.UTF_8),
        )
        val zip = writeZip("tiny_game.zip", entries)

        val plan = ImportPlanner.planArchive(zip)

        assertEquals(File(tmp.root, "tiny_game"), plan.sourceFolder)
        assertEquals(zip, plan.archiveFile)
        assertEquals("tiny_game", plan.suggestedTitle)
        assertEquals(entries.size, plan.fileCount)
        assertEquals(entries.sumOf { it.second.size.toLong() }, plan.totalBytes)
        assertTrue(plan.candidates.isEmpty())
        assertEquals(null, plan.suggestedExeRel)
        assertTrue(plan.problems.isEmpty())
    }

    @Test
    fun `planArchive flags a non-empty destination`() {
        val zip = writeZip(
            "tiny_game.zip",
            listOf("Tavern.exe" to "exe-bytes".toByteArray(Charsets.UTF_8)),
        )
        val dest = File(tmp.root, "tiny_game").apply { mkdirs() }
        File(dest, "already.txt").writeText("here")

        val plan = ImportPlanner.planArchive(zip)

        assertTrue(ImportProblem.DestinationExists in plan.problems)
        assertEquals(1, plan.fileCount)
        assertEquals(zip, plan.archiveFile)
    }

    @Test
    fun `planArchive tolerates an existing empty destination folder`() {
        val zip = writeZip(
            "tiny_game.zip",
            listOf("Tavern.exe" to "exe-bytes".toByteArray(Charsets.UTF_8)),
        )
        File(tmp.root, "tiny_game").mkdirs()

        val plan = ImportPlanner.planArchive(zip)

        assertTrue(plan.problems.isEmpty())
    }

    @Test
    fun `planArchive reports a non-zip file as unsupported`() {
        val broken = File(tmp.root, "broken.zip").apply { writeText("not a zip") }

        val plan = ImportPlanner.planArchive(broken)

        assertTrue(ImportProblem.UnsupportedArchive in plan.problems)
        assertEquals(0, plan.fileCount)
        assertEquals(0L, plan.totalBytes)
        assertEquals(File(tmp.root, "broken"), plan.sourceFolder)
        assertEquals(broken, plan.archiveFile)
    }

    @Test
    fun `archive round trip extracts then plans as a folder`() {
        val zip = writeZip(
            "tiny_game.zip",
            listOf(
                "Game.exe" to PeInspectorTest.minimalPe(
                    0x8664, 2,
                    versionStrings = mapOf("ProductName" to "Tiny Game"),
                ),
                "readme.txt" to "hello".toByteArray(Charsets.UTF_8),
            ),
        )
        val archivePlan = ImportPlanner.planArchive(zip)
        ArchiveExtractor().extract(zip, archivePlan.sourceFolder, AtomicBoolean(false)) { _, _, _, _ -> }

        val folderPlan = ImportPlanner.planFolder(archivePlan.sourceFolder)

        assertEquals("Game.exe", folderPlan.suggestedExeRel)
        assertEquals("Tiny Game", folderPlan.suggestedTitle)
        assertTrue(folderPlan.problems.isEmpty())
        assertEquals(null, folderPlan.archiveFile)
    }
}
