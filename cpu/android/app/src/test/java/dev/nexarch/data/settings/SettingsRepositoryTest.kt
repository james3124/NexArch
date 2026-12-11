package dev.nexarch.data.settings

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import dev.nexarch.domain.session.InputMode
import dev.nexarch.domain.session.ProfilePreset
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

/**
 * SettingsRepository DataStore round-trip (plan §19.1), Robolectric:
 * the singleton `preferencesDataStore` delegate is backed by the
 * real framework under Robolectric, with a sandboxed files dir.
 *
 * `@Before` resets to defaults because the delegate (and its file)
 * lives for the whole sandbox; no test may assume a pristine store.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SettingsRepositoryTest {

    private lateinit var context: Context
    private lateinit var repo: SettingsRepository

    @Before
    fun setUp() {
        context = ApplicationProvider.getApplicationContext<Context>()
        repo = SettingsRepository(context)
        runBlocking {
            repo.update { Settings.DEFAULT }
            repo.setOnboardingDone(false)
            repo.setStorageAccessGranted(false)
        }
    }

    @Test
    fun defaultsRoundTripAfterReset() {
        runBlocking {
            assertEquals(Settings.DEFAULT, repo.current())
            assertFalse(repo.onboardingDone.first())
            assertFalse(repo.storageAccessGranted.first())
        }
    }

    @Test
    fun updateThenCurrentRoundTrips() {
        runBlocking {
            repo.update {
                it.copy(
                    defaultStepBudget = 5_000,
                    resolutionScale = 0.5f,
                )
            }
            val current = repo.current()
            assertEquals(5_000, current.defaultStepBudget)
            assertEquals(0.5f, current.resolutionScale)
        }
    }

    @Test
    fun clampingIsPersistedNotJustRead() {
        runBlocking {
            repo.update {
                it.copy(
                    defaultStepBudget = 10,
                    resolutionScale = 4.0f,
                    hudRefreshMs = 5,
                    logKeepDays = 0,
                )
            }
            val current = repo.current()
            assertEquals(1_000, current.defaultStepBudget)
            assertEquals(1.0f, current.resolutionScale)
            assertEquals(100, current.hudRefreshMs)
            assertEquals(1, current.logKeepDays)
        }
    }

    @Test
    fun fullSnapshotRoundTrips() {
        runBlocking {
            val expectedEnv = mapOf("NG_DEBUG" to "1", "SAVE_DIR" to "/tmp/a=b")
            repo.update {
                it.copy(
                    defaultPreset = ProfilePreset.High,
                    defaultStepBudget = 120_000,
                    resolutionScale = 0.75f,
                    inputModeDefault = InputMode.Relative,
                    gamepadEnabled = false,
                    audioEnabled = false,
                    audioLatencyClass = LatencyClass.Low,
                    hudDefault = true,
                    hudRefreshMs = 500,
                    logLevel = LogLevel.Debug,
                    logKeepDays = 7,
                    allowRotationInPlay = true,
                    keepScreenOn = false,
                    envOverrides = expectedEnv,
                    checkLibraryOnLaunch = false,
                    autoCoverFromFirstFrame = false,
                )
            }

            val current = repo.current()
            assertEquals(ProfilePreset.High, current.defaultPreset)
            assertEquals(120_000, current.defaultStepBudget)
            assertEquals(0.75f, current.resolutionScale)
            assertEquals(InputMode.Relative, current.inputModeDefault)
            assertFalse(current.gamepadEnabled)
            assertFalse(current.audioEnabled)
            assertEquals(LatencyClass.Low, current.audioLatencyClass)
            assertTrue(current.hudDefault)
            assertEquals(500, current.hudRefreshMs)
            assertEquals(LogLevel.Debug, current.logLevel)
            assertEquals(7, current.logKeepDays)
            assertTrue(current.allowRotationInPlay)
            assertFalse(current.keepScreenOn)
            assertEquals(expectedEnv, current.envOverrides)
            assertFalse(current.checkLibraryOnLaunch)
            assertFalse(current.autoCoverFromFirstFrame)
        }
    }

    @Test
    fun onboardingAndStorageFlagsRoundTrip() {
        runBlocking {
            repo.setOnboardingDone(true)
            repo.setStorageAccessGranted(true)
            assertTrue(repo.onboardingDone.first())
            assertTrue(repo.storageAccessGranted.first())
            // Flags live outside the Settings snapshot.
            assertEquals(ProfilePreset.Medium, repo.current().defaultPreset)
        }
    }

    @Test
    fun secondRepositoryInstanceSeesPersistedValues() {
        runBlocking {
            repo.update { it.copy(defaultStepBudget = 42_000) }
            val other = SettingsRepository(context)
            assertEquals(42_000, other.current().defaultStepBudget)
        }
    }
}
