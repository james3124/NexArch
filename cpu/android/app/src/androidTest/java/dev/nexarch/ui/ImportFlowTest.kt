package dev.nexarch.ui

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.nexarch.AppContainer
import dev.nexarch.data.extract.ArchiveExtractor
import dev.nexarch.domain.import.ImportPlanner
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.BufferedOutputStream
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.atomic.AtomicBoolean
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/**
 * End-to-end import (plan §19.3): fixture zip in cacheDir ->
 * in-place extraction -> folder plan -> library registration ->
 * sidecar `profile.json` on disk. Instrumented only (device/emulator,
 * arm64); compiled in CI via `assembleDebugAndroidTest`.
 *
 * Uses a freshly built [AppContainer] over the test application so
 * the Room row lands in the app database and can be removed again;
 * the extracted folder and zip are deleted in `finally`.
 */
@RunWith(AndroidJUnit4::class)
class ImportFlowTest {

    @Test
    fun tinyZipImportsIntoLibraryWithSidecar() {
        val app: Application = ApplicationProvider.getApplicationContext<Application>()
        val context = app
        val repository = AppContainer(app).libraryRepository

        val workDir = File(context.cacheDir, "import-flow-test").apply {
            deleteRecursively()
            mkdirs()
        }
        val zip = File(workDir, "tiny_game.zip")
        ZipOutputStream(BufferedOutputStream(zip.outputStream())).use { out ->
            out.putNextEntry(ZipEntry("Game.exe"))
            out.write(minimalPeBytes())
            out.closeEntry()
            out.putNextEntry(ZipEntry("data.txt"))
            out.write("tiny fixture".toByteArray(Charsets.UTF_8))
            out.closeEntry()
        }

        var registeredId: String? = null
        try {
            runBlocking {
                val archivePlan = ImportPlanner.planArchive(zip)
                assertTrue(archivePlan.problems.isEmpty())
                val dest = archivePlan.sourceFolder
                assertEquals(File(workDir, "tiny_game"), dest)

                ArchiveExtractor().extract(zip, dest, AtomicBoolean(false)) { _, _, _, _ -> }

                val plan = ImportPlanner.planFolder(dest)
                assertEquals("Game.exe", plan.suggestedExeRel)
                assertTrue(plan.problems.isEmpty())

                val game = repository.registerPlanned(
                    folder = plan.sourceFolder,
                    exeRelPath = checkNotNull(plan.suggestedExeRel),
                    title = plan.suggestedTitle,
                    presetName = "Medium",
                    engineKind = plan.engineKind,
                    confidence = plan.engineConfidence,
                    sizeBytes = plan.totalBytes,
                )
                registeredId = game.id

                assertNotNull(repository.game(game.id))
                assertTrue(
                    "sidecar profile must exist after registration",
                    File(dest, ".nexarch/profile.json").isFile,
                )
            }
        } finally {
            registeredId?.let { id ->
                runBlocking { repository.remove(id) }
            }
            workDir.deleteRecursively()
        }
    }

    /**
     * Minimal synthetic PE (x64, console subsystem) — same header
     * layout as the unit-test fixture in `PeInspectorTest`, inlined
     * because androidTest cannot see `src/test` classes.
     */
    private fun minimalPeBytes(): ByteArray {
        val bytes = ByteArray(0x200)
        val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
        buffer.putShort(0, 0x5A4D)
        buffer.putInt(0x3C, 0x80)
        buffer.put(0x80, 'P'.code.toByte())
        buffer.put(0x81, 'E'.code.toByte())
        buffer.putShort(0x84, 0x8664.toShort())
        buffer.putShort(0x84 + 18, 0x0022.toShort())
        val optional = 0x84 + 20
        buffer.putShort(optional, 0x20B)
        buffer.putShort(optional + 68, 2.toShort())
        return bytes
    }
}
