package dev.nexarch.bridge

import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Instrumented bridge smoke tests (plan §19.3): the native library
 * loads and the no-session queries answer sanely. Compiled in CI
 * via `assembleDebugAndroidTest`; executed only on a device.
 */
@RunWith(AndroidJUnit4::class)
class NexBridgeSmokeTest {

    @Test
    fun telemetryReturnsFiveValuesWithoutSession() {
        val values = NexBridge.nativeTelemetry()
        assertEquals(6, values.size) // [steps, apiCalls, frames, presented, sessionMs, destroyMs]
    }

    @Test
    fun lastErrorIsReadableWithoutSession() {
        assertTrue(NexBridge.nativeLastError() >= 0)
        assertEquals(-1, NexBridge.nativeGuestExitCode())
    }

    @Test
    fun audioStatsReportMixerFormat() {
        val stats = NexBridge.nativeAudioStats()
        assertEquals(3, stats.size)
    }
}
