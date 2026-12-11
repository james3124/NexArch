package dev.nexarch.domain.import

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.ByteBuffer
import java.nio.ByteOrder

class PeInspectorTest {

    @Test
    fun `detects x64 machine and subsystem`() {
        val info = PeInspector.inspect(minimalPe(machine = 0x8664, subsystem = 2))
        assertEquals(PeMachine.X64, info?.machine)
        assertEquals(2, info?.subsystem)
        assertEquals(false, info?.isDll)
    }

    @Test
    fun `detects x86 machine and dll flag`() {
        val info = PeInspector.inspect(
            minimalPe(machine = 0x014C, subsystem = 3, characteristics = 0x2022),
        )
        assertEquals(PeMachine.X86, info?.machine)
        assertEquals(true, info?.isDll)
    }

    @Test
    fun `extracts version strings`() {
        val info = PeInspector.inspect(
            minimalPe(
                machine = 0x8664,
                subsystem = 2,
                versionStrings = mapOf(
                    "ProductName" to "Moonlight Tavern",
                    "FileDescription" to "Moonlight Tavern game client",
                ),
            ),
        )
        assertEquals("Moonlight Tavern", info?.productName)
        assertEquals("Moonlight Tavern game client", info?.fileDescription)
    }

    @Test
    fun `rejects non-PE data`() {
        assertNull(PeInspector.inspect(byteArrayOf(1, 2, 3, 4)))
        assertNull(PeInspector.inspect(ByteArray(0x90)))
    }

    companion object {
        /** Builds a minimal synthetic PE image (headers + optional
         *  UTF-16LE version strings appended at the end). */
        fun minimalPe(
            machine: Int,
            subsystem: Int,
            characteristics: Int = 0x0022,
            versionStrings: Map<String, String> = emptyMap(),
        ): ByteArray {
            val versionBytes = versionStrings.entries.fold(byteArrayOf()) { acc, (key, value) ->
                acc + key.toByteArray(Charsets.UTF_16LE) + byteArrayOf(0, 0) +
                    value.toByteArray(Charsets.UTF_16LE) + byteArrayOf(0, 0)
            }
            val bytes = ByteArray(0x200 + versionBytes.size)
            val buffer = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
            buffer.putShort(0, 0x5A4D)
            buffer.putInt(0x3C, 0x80)
            buffer.put(0x80, 'P'.code.toByte())
            buffer.put(0x81, 'E'.code.toByte())
            buffer.putShort(0x84, machine.toShort())
            buffer.putShort(0x84 + 18, characteristics.toShort())
            val optional = 0x84 + 20
            buffer.putShort(optional, 0x20B)
            buffer.putShort(optional + 68, subsystem.toShort())
            if (versionBytes.isNotEmpty()) {
                System.arraycopy(versionBytes, 0, bytes, 0x200, versionBytes.size)
            }
            assertTrue(bytes.size >= 0x200)
            return bytes
        }
    }
}
