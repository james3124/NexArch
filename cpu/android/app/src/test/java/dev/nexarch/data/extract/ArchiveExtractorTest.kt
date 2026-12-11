package dev.nexarch.data.extract

import dev.nexarch.domain.import.ImportProblem
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.BufferedOutputStream
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/** ArchiveExtractor (plan §8.5/§19.1): real zips built in a temp
 *  dir, pure JVM — no Android types involved. */
class ArchiveExtractorTest {

    @get:Rule
    val tmp = TemporaryFolder()

    private fun zipWith(name: String, entries: List<Pair<String, ByteArray>>): File {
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

    private fun stagingFor(dest: File): File =
        File(tmp.root, dest.name + ArchiveExtractor.STAGING_SUFFIX)

    @Test
    fun `extracts nested entries byte for byte and removes staging`() {
        val exeBytes = "MZ fake exe".toByteArray(Charsets.UTF_8)
        val saveBytes = ByteArray(256) { it.toByte() }
        val zip = zipWith(
            "tiny_game.zip",
            listOf(
                "data/" to ByteArray(0),
                "Game.exe" to exeBytes,
                "data/save.dat" to saveBytes,
                "readme.txt" to "hello".toByteArray(Charsets.UTF_8),
            ),
        )
        val dest = File(tmp.root, "tiny_game")

        ArchiveExtractor().extract(zip, dest, AtomicBoolean(false)) { _, _, _, _ -> }

        assertTrue(dest.isDirectory)
        assertArrayEquals(exeBytes, File(dest, "Game.exe").readBytes())
        assertArrayEquals(saveBytes, File(dest, "data/save.dat").readBytes())
        assertEquals("hello", File(dest, "readme.txt").readText())
        assertTrue(File(dest, "data").isDirectory)
        assertFalse("staging must be renamed away", stagingFor(dest).exists())
    }

    @Test
    fun `progress reports every entry and finishes at totals`() {
        val entries = listOf(
            "a.exe" to ByteArray(10) { 1 },
            "b.dat" to ByteArray(20) { 2 },
            "c.txt" to ByteArray(30) { 3 },
        )
        val zip = zipWith("game.zip", entries)
        val dest = File(tmp.root, "game")
        val done = mutableListOf<Int>()
        val totals = mutableListOf<Int>()
        val bytesDone = mutableListOf<Long>()
        val bytesTotal = mutableListOf<Long>()

        ArchiveExtractor().extract(zip, dest, AtomicBoolean(false)) { d, t, b, bt ->
            done += d
            totals += t
            bytesDone += b
            bytesTotal += bt
        }

        assertEquals(listOf(1, 2, 3), done)
        assertTrue(totals.all { it == 3 })
        val totalBytes = entries.sumOf { it.second.size.toLong() }
        assertTrue(bytesTotal.all { it == totalBytes })
        assertEquals(totalBytes, bytesDone.last())
        assertTrue(zipWithNextNonDecreasing(bytesDone))
    }

    @Test
    fun `zip slip entry is rejected and leaves no trace`() {
        val zip = zipWith(
            "evil.zip",
            listOf(
                "ok.txt" to "fine".toByteArray(Charsets.UTF_8),
                "../evil.txt" to "pwned".toByteArray(Charsets.UTF_8),
            ),
        )
        val dest = File(tmp.root, "evil")

        val ex = assertThrows(ExtractException::class.java) {
            ArchiveExtractor().extract(zip, dest, AtomicBoolean(false)) { _, _, _, _ -> }
        }

        assertEquals(ImportProblem.ExtractionUnsafe, ex.problem)
        assertFalse("destination must not be published", dest.exists())
        assertFalse("staging must be cleaned up", stagingFor(dest).exists())
        assertFalse("slipped file must not land next to staging", File(tmp.root, "evil.txt").exists())
    }

    @Test
    fun `cancel mid extraction leaves destination untouched`() {
        val zip = zipWith(
            "game.zip",
            listOf(
                "one.txt" to "one".toByteArray(Charsets.UTF_8),
                "two.txt" to "two".toByteArray(Charsets.UTF_8),
                "three.txt" to "three".toByteArray(Charsets.UTF_8),
            ),
        )
        val dest = File(tmp.root, "game")
        val cancelled = AtomicBoolean(false)

        assertThrows(ExtractCancelled::class.java) {
            ArchiveExtractor().extract(zip, dest, cancelled) { done, _, _, _ ->
                if (done == 1) cancelled.set(true)
            }
        }

        assertFalse(dest.exists())
        assertFalse(stagingFor(dest).exists())
    }

    @Test
    fun `pre existing destination survives a cancelled extraction`() {
        val zip = zipWith(
            "game.zip",
            listOf("Game.exe" to "exe".toByteArray(Charsets.UTF_8)),
        )
        val dest = File(tmp.root, "game").apply { mkdirs() }
        File(dest, "sentinel.txt").writeText("keep me")

        // Confirmed-overwrite path (the production flow): the cancel
        // lands during extraction, staging is wiped, and the
        // pre-existing destination survives untouched.
        assertThrows(ExtractCancelled::class.java) {
            ArchiveExtractor().extract(
                zip, dest, AtomicBoolean(true), allowOverwrite = true,
            ) { _, _, _, _ -> }
        }

        assertEquals("keep me", File(dest, "sentinel.txt").readText())
        assertFalse(File(dest, "Game.exe").exists())
        assertFalse(stagingFor(dest).exists())
    }

    @Test
    fun `empty archive publishes an empty destination`() {
        val zip = zipWith("empty.zip", emptyList())
        val dest = File(tmp.root, "empty")
        var progressCalls = 0

        ArchiveExtractor().extract(zip, dest, AtomicBoolean(false)) { _, _, _, _ ->
            progressCalls++
        }

        assertTrue(dest.isDirectory)
        assertEquals(0, dest.listFiles()?.size ?: 0)
        assertEquals(0, progressCalls)
        assertFalse(stagingFor(dest).exists())
    }

    private fun zipWithNextNonDecreasing(values: List<Long>): Boolean =
        values.zipWithNext().all { (a, b) -> a <= b }
}
