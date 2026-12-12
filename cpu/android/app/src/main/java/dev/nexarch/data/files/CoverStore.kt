package dev.nexarch.data.files

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import dev.nexarch.util.PeIcon
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Cover artwork (plan §8.8): sidecar `cover.png` from PE icons or
 * first-frame captures. Capture bytes carry an 8-byte little-endian
 * `[width][height]` prefix followed by top-down RGBA8888 pixels.
 */
class CoverStore {

    fun coverFile(folder: File): File =
        File(File(folder, GameProfileStore.SIDECAR_DIR), COVER_FILE)

    fun hasCover(folder: File): Boolean = coverFile(folder).isFile

    fun loadCover(folder: File): Bitmap? {
        val file = coverFile(folder)
        if (!file.isFile) return null
        return runCatching { BitmapFactory.decodeFile(file.absolutePath) }.getOrNull()
    }

    fun ensureCoverFromIcon(folder: File, exeRelPath: String): Boolean {
        if (hasCover(folder)) return true
        val bitmap = PeIcon.extract(File(folder, exeRelPath)) ?: return false
        return saveBitmap(folder, bitmap)
    }

    fun saveCapture(folder: File, capture: ByteArray): Boolean {
        if (capture.size < 8) return false
        val header = ByteBuffer.wrap(capture, 0, 8).order(ByteOrder.LITTLE_ENDIAN)
        val width = header.int
        val height = header.int
        if (width <= 0 || height <= 0 || width > 4096 || height > 4096) return false
        val needed = 8L + width.toLong() * height.toLong() * 4L
        if (capture.size.toLong() < needed) return false
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(capture, 8, capture.size - 8))
        val toSave = if (width > 512) {
            Bitmap.createScaledBitmap(bitmap, 512, (512 * height / width).coerceAtLeast(1), true)
        } else {
            bitmap
        }
        return saveBitmap(folder, toSave)
    }

    fun saveBitmap(folder: File, bitmap: Bitmap): Boolean = runCatching {
        val dir = File(folder, GameProfileStore.SIDECAR_DIR)
        dir.mkdirs()
        val target = coverFile(folder)
        val tmp = File(dir, "$COVER_FILE.${java.util.UUID.randomUUID()}.tmp")
        tmp.outputStream().use { out ->
            check(bitmap.compress(Bitmap.CompressFormat.PNG, 100, out))
        }
        if (!tmp.renameTo(target)) {
            tmp.copyTo(target, overwrite = true)
            tmp.delete()
        }
        true
    }.getOrDefault(false)

    companion object {
        const val COVER_FILE = "cover.png"
    }
}
