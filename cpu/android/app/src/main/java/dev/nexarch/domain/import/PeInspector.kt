package dev.nexarch.domain.import

import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** Guest architecture from a PE COFF header. */
enum class PeMachine { X86, X64, UNKNOWN }

/** The metadata the import flow needs from an executable. */
data class PeInfo(
    val machine: PeMachine,
    val isDll: Boolean,
    val subsystem: Int,
    val productName: String?,
    val fileDescription: String?,
    /** Export directory present (plan §4.3 header readout). */
    val hasExports: Boolean = false,
)

/**
 * Pure-Kotlin PE header inspector (plan §8.2): machine type,
 * DLL flag, subsystem, and the version-info ProductName /
 * FileDescription strings. No Android types — JVM-testable.
 */
object PeInspector {

    fun inspect(file: File): PeInfo? {
        // Headers live at the head of the file; version strings live
        // in .rsrc, often near EOF in large exes. Read the head for
        // machine/subsystem/exports, then seek to the .rsrc section
        // (bounded) for the version scan — never the whole file.
        val head = runCatching {
            java.io.RandomAccessFile(file, "r").use { raf ->
                val size = minOf(raf.length(), MAX_HEAD_BYTES).toInt()
                if (size <= 0) return@use null
                ByteArray(size).also { raf.readFully(it) }
            }
        }.getOrNull() ?: return null
        val base = inspect(head) ?: return null
        if (base.productName != null && base.fileDescription != null) return base
        val resourceBytes = runCatching { readResourceSection(file, head) }.getOrNull()
            ?: return base
        return base.copy(
            productName = base.productName ?: findVersionString(resourceBytes, "ProductName"),
            fileDescription = base.fileDescription
                ?: findVersionString(resourceBytes, "FileDescription"),
        )
    }

    private fun readResourceSection(file: File, head: ByteArray): ByteArray? {
        val buffer = ByteBuffer.wrap(head).order(ByteOrder.LITTLE_ENDIAN)
        val peOffset = buffer.getInt(0x3C)
        val coff = peOffset + 4
        val optionalSize = buffer.getShort(coff + 16).toInt() and 0xFFFF
        val optional = coff + 20
        val magic = buffer.getShort(optional).toInt() and 0xFFFF
        val dirBase = optional + if (magic == 0x20B) 112 else 96
        if (dirBase + 24 > head.size) return null
        val rsrcRva = buffer.getInt(dirBase + 16)
        if (rsrcRva == 0) return null
        val sectionCount = buffer.getShort(coff + 2).toInt() and 0xFFFF
        val sectionOffset = optional + optionalSize
        for (index in 0 until sectionCount) {
            val at = sectionOffset + index * 40
            if (at + 40 > head.size) return null
            val virtualSize = buffer.getInt(at + 8)
            val virtualAddress = buffer.getInt(at + 12)
            val rawSize = buffer.getInt(at + 16)
            val rawPointer = buffer.getInt(at + 20)
            if (rsrcRva >= virtualAddress &&
                rsrcRva < virtualAddress + maxOf(virtualSize, rawSize) &&
                rawSize in 1..MAX_RESOURCE_SCAN_BYTES
            ) {
                return java.io.RandomAccessFile(file, "r").use { raf ->
                    if (rawPointer.toLong() + rawSize > raf.length()) return@use null
                    ByteArray(rawSize).also {
                        raf.seek(rawPointer.toLong())
                        raf.readFully(it)
                    }
                }
            }
        }
        return null
    }

    fun inspect(bytes: ByteArray): PeInfo? {
        if (bytes.size < 0x40) return null
        val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
        if (buffer.getShort(0) != 0x5A4D.toShort()) return null // "MZ"
        val peOffset = buffer.getInt(0x3C).toLong().toInt()
        if (peOffset < 0 || peOffset + 24 > bytes.size) return null
        // "PE\0\0"
        if (!(bytes[peOffset] == 'P'.code.toByte() && bytes[peOffset + 1] == 'E'.code.toByte() &&
                bytes[peOffset + 2] == 0.toByte() && bytes[peOffset + 3] == 0.toByte())
        ) {
            return null
        }
        val coff = peOffset + 4
        val machine = when (buffer.getShort(coff).toInt() and 0xFFFF) {
            0x8664 -> PeMachine.X64
            0x014C -> PeMachine.X86
            else -> PeMachine.UNKNOWN
        }
        val characteristics = buffer.getShort(coff + 18).toInt() and 0xFFFF
        val optional = coff + 20
        val subsystem = if (optional + 70 <= bytes.size) {
            buffer.getShort(optional + 68).toInt() and 0xFFFF
        } else {
            0
        }
        // Data directories: entry 0 = exports, entry 2 = resources.
        val magic = if (optional + 2 <= bytes.size) {
            buffer.getShort(optional).toInt() and 0xFFFF
        } else {
            0
        }
        val dirBase = optional + if (magic == 0x20B) 112 else 96
        val hasExports = dirBase + 8 <= bytes.size && buffer.getInt(dirBase) != 0
        return PeInfo(
            machine = machine,
            isDll = characteristics and 0x2000 != 0,
            subsystem = subsystem,
            productName = findVersionString(bytes, "ProductName"),
            fileDescription = findVersionString(bytes, "FileDescription"),
            hasExports = hasExports,
        )
    }

    /**
     * Heuristic version-string extraction: locate the UTF-16LE key,
     * then read the UTF-16LE value that follows its terminator.
     * Version resources store `key\0 value\0` (4-byte aligned);
     * padding words of zeros between them are skipped.
     */
    private fun findVersionString(bytes: ByteArray, key: String): String? {
        val keyBytes = key.toByteArray(Charsets.UTF_16LE)
        val at = indexOf(bytes, keyBytes)
        if (at < 0) return null
        var cursor = at + keyBytes.size
        // Skip the key terminator and alignment padding (zero words).
        var skipped = 0
        while (cursor + 1 < bytes.size && skipped < 6) {
            val word = bytes[cursor].toInt() and 0xFF or
                ((bytes[cursor + 1].toInt() and 0xFF) shl 8)
            if (word != 0) break
            cursor += 2
            skipped++
        }
        val builder = StringBuilder()
        while (cursor + 1 < bytes.size && builder.length < 256) {
            val word = bytes[cursor].toInt() and 0xFF or
                ((bytes[cursor + 1].toInt() and 0xFF) shl 8)
            if (word == 0) break
            builder.append(word.toChar())
            cursor += 2
        }
        return builder.toString().trim().ifEmpty { null }
    }

    private fun indexOf(haystack: ByteArray, needle: ByteArray): Int {
        if (needle.isEmpty() || needle.size > haystack.size) return -1
        outer@ for (i in 0..haystack.size - needle.size) {
            for (j in needle.indices) {
                if (haystack[i + j] != needle[j]) continue@outer
            }
            return i
        }
        return -1
    }

    private const val MAX_RESOURCE_SCAN_BYTES = 32 * 1024 * 1024
    private const val MAX_HEAD_BYTES = 4L * 1024 * 1024
}
