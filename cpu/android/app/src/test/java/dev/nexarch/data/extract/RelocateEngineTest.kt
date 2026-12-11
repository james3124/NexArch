package dev.nexarch.data.extract

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/** RelocateEngine (plan §8.7/§19.1; §4.8's old "CopyEngine"): the
 *  only copy path in the Shell, pure JVM over temp dirs. Hash
 *  verification itself is the repository layer's job
 *  (`LibraryRepositoryImpl.relocateGame`); here we pin the copy,
 *  progress, cancel, and hash primitives it builds on. */
class RelocateEngineTest {

    @get:Rule
    val tmp = TemporaryFolder()

    private fun sourceTree(): File {
        val source = tmp.newFolder("source-game")
        File(source, "Game.exe").writeText("exe-bytes")
        val data = File(source, "data").apply { mkdirs() }
        File(data, "save.dat").writeBytes(ByteArray(64) { (it * 3).toByte() })
        return source
    }

    private fun stagingFor(dest: File): File =
        File(tmp.root, dest.name + RelocateEngine.STAGING_SUFFIX)

    @Test
    fun `copy preserves the tree, reports totals and leaves source intact`() {
        val source = sourceTree()
        val dest = File(tmp.root, "moved-game")
        val events = mutableListOf<Pair<Long, Long>>()

        RelocateEngine().copy(source, dest, AtomicBoolean(false)) { done, total ->
            events += done to total
        }

        assertTrue(dest.isDirectory)
        assertEquals(
            File(source, "Game.exe").readText(),
            File(dest, "Game.exe").readText(),
        )
        assertArrayEquals(
            File(source, "data/save.dat").readBytes(),
            File(dest, "data/save.dat").readBytes(),
        )
        // Hash identity: the check relocateGame performs after a copy.
        val engine = RelocateEngine()
        assertEquals(
            engine.sha256(File(source, "Game.exe")),
            engine.sha256(File(dest, "Game.exe")),
        )
        // Original stays put until the caller deletes it (§8.7).
        assertTrue(File(source, "Game.exe").isFile)
        assertEquals("exe-bytes", File(source, "Game.exe").readText())

        val totalBytes = source.walkTopDown().filter { it.isFile }.sumOf { it.length() }
        assertTrue(events.isNotEmpty())
        assertTrue(events.all { (_, total) -> total == totalBytes })
        assertEquals(totalBytes to totalBytes, events.last())
        assertTrue(events.zipWithNext().all { (a, b) -> a.first <= b.first })
        assertTrue(events.all { it.first in 1L..totalBytes })
        assertFalse("staging must be renamed away", stagingFor(dest).exists())
    }

    @Test
    fun `existing destination is refused without touching either side`() {
        val source = sourceTree()
        val dest = File(tmp.root, "moved-game").apply { mkdirs() }
        File(dest, "existing.txt").writeText("mine")

        val ex = assertThrows(RelocateException::class.java) {
            RelocateEngine().copy(source, dest, AtomicBoolean(false)) { _, _ -> }
        }

        assertEquals("Destination already exists", ex.message)
        assertEquals("mine", File(dest, "existing.txt").readText())
        assertFalse(File(dest, "Game.exe").exists())
        assertTrue(File(source, "Game.exe").isFile)
        assertFalse(stagingFor(dest).exists())
    }

    @Test
    fun `cancel leaves no destination and no staging`() {
        val source = sourceTree()
        val dest = File(tmp.root, "moved-game")

        val ex = assertThrows(RelocateException::class.java) {
            RelocateEngine().copy(source, dest, AtomicBoolean(true)) { _, _ -> }
        }

        assertEquals("Cancelled", ex.message)
        assertFalse(dest.exists())
        assertFalse(stagingFor(dest).exists())
        assertTrue(File(source, "Game.exe").isFile)
        assertEquals("exe-bytes", File(source, "Game.exe").readText())
    }

    @Test
    fun `empty folder publishes an empty destination`() {
        val source = tmp.newFolder("empty-source")
        val dest = File(tmp.root, "empty-dest")
        val events = mutableListOf<Pair<Long, Long>>()

        RelocateEngine().copy(source, dest, AtomicBoolean(false)) { done, total ->
            events += done to total
        }

        assertTrue(dest.isDirectory)
        assertEquals(0, dest.listFiles()?.size ?: 0)
        assertTrue(events.isEmpty())
        assertFalse(stagingFor(dest).exists())
    }

    @Test
    fun `sha256 matches known digests`() {
        val engine = RelocateEngine()
        val abc = File(tmp.root, "abc.bin").apply { writeText("abc") }
        val empty = File(tmp.root, "empty.bin").apply { writeBytes(ByteArray(0)) }

        // FIPS 180-4 examples.
        assertEquals(
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            engine.sha256(abc),
        )
        assertEquals(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            engine.sha256(empty),
        )
    }
}
