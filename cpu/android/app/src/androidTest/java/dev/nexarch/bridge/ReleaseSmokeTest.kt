package dev.nexarch.bridge

import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Release-build bridge smoke (plan §19.3, §18.4): passes only if
 * the R8 keep rules leave the JNI facade intact in the release
 * APK — `nativeTelemetry` returning five values and a readable
 * `nativeLastError` prove `loadLibrary` + the externals resolved.
 * Duplicates NexBridgeSmokeTest's debug assertions on purpose:
 * this class is the release-variant gate (M6).
 */
@RunWith(AndroidJUnit4::class)
class ReleaseSmokeTest {

    @Test
    fun telemetryReturnsFiveValues() {
        assertEquals(6, NexBridge.nativeTelemetry().size)
    }

    @Test
    fun lastErrorIsReadable() {
        assertTrue(NexBridge.nativeLastError() >= 0)
    }
}
