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
)

/**
 * Pure-Kotlin PE header inspector (plan §8.2): machine type,
 * DLL flag, subsystem, and the version-info ProductName /
 * FileDescription strings. No Android types — JVM-testable.
 */
object PeInspector {

    fun inspect(file: File): PeInfo? {
        val bytes = runCatching {
            if (file.length() > MAX_VERSION_SCAN_BYTES) {
                file.inputStream().use { it.readBytes(MAX_VERSION_SCAN_BYTES.toInt()) }
            } else {
                file.readBytes()
            }
        }.getOrNull() ?: return null
        return inspect(bytes)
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
        return PeInfo(
            machine = machine,
            isDll = characteristics and 0x2000 != 0,
            subsystem = subsystem,
            productName = findVersionString(bytes, "ProductName"),
            fileDescription = findVersionString(bytes, "FileDescription"),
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

    private const val MAX_VERSION_SCAN_BYTES = 32L * 1024 * 1024
}
