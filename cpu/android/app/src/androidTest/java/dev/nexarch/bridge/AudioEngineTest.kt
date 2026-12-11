package dev.nexarch.bridge

import android.content.Context
import android.media.AudioManager
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * AudioEngine smoke (plan §19.3/§13.3): building the track, taking
 * focus, starting the drain loop, and tearing it all down must not
 * crash without a session. No routing/format assertions — those
 * need a reference device and are out of scope for the smoke test.
 *
 * Note: the created track is private state in AudioEngine with no
 * public accessor, so "starts" is asserted as "start()/stop()
 * return normally and the public underrun counter stays readable".
 */
@RunWith(AndroidJUnit4::class)
class AudioEngineTest {

    @Test
    fun startAndStopWithoutSessionDoesNotCrash() {
        val context = ApplicationProvider.getApplicationContext<Context>()
        val audioManager =
            context.getSystemService(Context.AUDIO_SERVICE) as AudioManager
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        val engine = AudioEngine(scope, audioManager)
        try {
            engine.start()
            assertTrue(engine.underruns >= 0)
            engine.stop()
            assertTrue(engine.underruns >= 0)
        } finally {
            runCatching { engine.stop() }
            scope.cancel()
        }
    }
}
