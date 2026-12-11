package dev.nexarch.util

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * PE icon extraction for cover art (plan §8.8): walks the `.rsrc`
 * directory for the RT_GROUP_ICON / RT_ICON pair, picks the largest
 * icon, and decodes PNG-compressed or raw DIB icon data. Returns
 * null on any structural problem — callers fall back to captures
 * or placeholders.
 */
object PeIcon {

    fun extract(exe: File): Bitmap? {
        val bytes = runCatching { exe.readBytes() }.getOrNull() ?: return null
        return extract(bytes)
    }

    fun extract(bytes: ByteArray): Bitmap? = runCatching {
        decode(bytes)
    }.getOrNull()

    private fun decode(bytes: ByteArray): Bitmap? {
        val buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
        if (bytes.size < 0x200 || buf.getShort(0) != 0x5A4D.toShort()) return null
        val peOffset = buf.getInt(0x3C)
        if (peOffset < 0 || peOffset + 24 > bytes.size) return null
        if (!(bytes[peOffset] == 'P'.code.toByte() && bytes[peOffset + 1] == 'E'.code.toByte())) {
            return null
        }
        val coff = peOffset + 4
        val optionalSize = buf.getShort(coff + 16).toInt() and 0xFFFF
        val optional = coff + 20
        if (optional + optionalSize > bytes.size) return null
        val magic = buf.getShort(optional).toInt() and 0xFFFF
        val dirBase = optional + if (magic == 0x20B) 112 else 96
        if (dirBase + 24 > bytes.size) return null
        val rsrcRva = buf.getInt(dirBase + 16)
        if (rsrcRva == 0) return null

        val sectionCount = buf.getShort(coff + 2).toInt() and 0xFFFF
        val sectionOffset = optional + optionalSize
        data class Section(val virtualSize: Int, val virtualAddress: Int, val rawSize: Int, val rawPointer: Int)
        val sections = List(sectionCount) { index ->
            val at = sectionOffset + index * 40
            Section(
                virtualSize = buf.getInt(at + 8),
                virtualAddress = buf.getInt(at + 12),
                rawSize = buf.getInt(at + 16),
                rawPointer = buf.getInt(at + 20),
            )
        }

        fun rvaToOffset(rva: Int): Int? = sections.firstOrNull { section ->
            rva >= section.virtualAddress &&
                rva < section.virtualAddress + maxOf(section.virtualSize, section.rawSize)
        }?.let { it.rawPointer + (rva - it.virtualAddress) }

        // Resource directory entry: (id, dataOffset with subdirectory flag).
        fun dirEntries(dirRva: Int): List<Pair<Int, Int>> {
            val off = rvaToOffset(dirRva) ?: return emptyList()
            if (off + 16 > bytes.size) return emptyList()
            val named = buf.getShort(off + 12).toInt() and 0xFFFF
            val ids = buf.getShort(off + 14).toInt() and 0xFFFF
            return List(named + ids) { index ->
                val at = off + 16 + index * 8
                if (at + 8 > bytes.size) return@List -1 to 0
                val nameOrId = buf.getInt(at)
                val dataOffset = buf.getInt(at + 4)
                (nameOrId and 0xFFFF) to dataOffset
            }.filter { it.first >= 0 }
        }

        fun dataEntryBytes(dataOffsetField: Int): ByteArray? {
            val off = rvaToOffset(dataOffsetField and 0x7FFFFFFF) ?: return null
            if (off + 16 > bytes.size) return null
            val dataRva = buf.getInt(off)
            val size = buf.getInt(off + 4)
            val start = rvaToOffset(dataRva) ?: return null
            if (size <= 0 || start + size > bytes.size) return null
            return bytes.copyOfRange(start, start + size)
        }

        // RT_GROUP_ICON = 14, RT_ICON = 3.
        val groupDirOffset = dirEntries(rsrcRva)
            .firstOrNull { it.first == 14 }?.second ?: return null
        val groupDataOffset = dirEntries(groupDirOffset and 0x7FFFFFFF)
            .firstOrNull()?.second ?: return null
        val groupBytes = dataEntryBytes(groupDataOffset) ?: return null
        if (groupBytes.size < 6) return null
        val group = ByteBuffer.wrap(groupBytes).order(ByteOrder.LITTLE_ENDIAN)
        val count = group.getShort(4).toInt() and 0xFFFF
        data class IconRef(val width: Int, val height: Int, val id: Int)
        val refs = List(count) { index ->
            val at = 6 + index * 14
            if (at + 14 > groupBytes.size) return@List null
            val w = group.get(at).toInt() and 0xFF
            val h = group.get(at + 1).toInt() and 0xFF
            val id = group.getShort(at + 12).toInt() and 0xFFFF
            IconRef(if (w == 0) 256 else w, if (h == 0) 256 else h, id)
        }.filterNotNull()
        val chosen = refs.maxByOrNull { it.width * it.height } ?: return null

        val iconDirOffset = dirEntries(rsrcRva)
            .firstOrNull { it.first == 3 }?.second ?: return null
        val iconData = dirEntries(iconDirOffset and 0x7FFFFFFF)
            .firstOrNull { it.first == chosen.id }?.second
            ?: return null
        val iconBytes = dataEntryBytes(iconData) ?: return null
        return decodeIcon(iconBytes)
    }

    private fun decodeIcon(bytes: ByteArray): Bitmap? {
        // PNG-compressed icon.
        if (bytes.size > 8 &&
            bytes[0] == 0x89.toByte() && bytes[1] == 'P'.code.toByte() &&
            bytes[2] == 'N'.code.toByte() && bytes[3] == 'G'.code.toByte()
        ) {
            return BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
        }
        // Raw DIB (BITMAPINFOHEADER + pixels, height doubled for XOR+AND masks).
        if (bytes.size < 40) return null
        val buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
        val headerSize = buf.getInt(0)
        if (headerSize < 40) return null
        var width = buf.getInt(4)
        var height = buf.getInt(8)
        val planes = buf.getShort(12).toInt() and 0xFFFF
        val bpp = buf.getShort(14).toInt() and 0xFFFF
        if (width <= 0 || height == 0 || planes == 0) return null
        height = kotlin.math.abs(height) / 2
        if (height <= 0 || bpp != 32 && bpp != 24) return null
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        val bytesPerPixel = bpp / 8
        val rowBytes = width * bytesPerPixel
        val pixels = IntArray(width * height)
        for (row in 0 until height) {
            val sourceRow = height - 1 - row // DIB is bottom-up
            val rowOffset = headerSize + sourceRow * rowBytes
            if (rowOffset + rowBytes > bytes.size) return null
            for (x in 0 until width) {
                val at = rowOffset + x * bytesPerPixel
                val b = bytes[at].toInt() and 0xFF
                val g = bytes[at + 1].toInt() and 0xFF
                val r = bytes[at + 2].toInt() and 0xFF
                val a = if (bpp == 32) bytes[at + 3].toInt() and 0xFF else 0xFF
                pixels[row * width + x] = Color.argb(a, r, g, b)
            }
        }
        bitmap.setPixels(pixels, 0, width, 0, 0, width, height)
        return bitmap
    }
}
