package dev.nexarch.ui

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import org.junit.Rule
import org.junit.Test

/**
 * §19.2 harness smoke: proves the Compose test rule + ui-test
 * dependencies are wired. Full screen-flow coverage (library render,
 * wizard transitions, settings editors, onboarding grant paths)
 * runs on-device per docs/android_qa.md; this test must stay green
 * on any emulator/device the instrumented job runs on.
 */
class ComposeSmokeTest {

    @get:Rule
    val composeRule = createComposeRule()

    @Test
    fun themedSurfaceRendersText() {
        composeRule.setContent {
            MaterialTheme {
                Surface {
                    Text("NexArch Shell")
                }
            }
        }
        composeRule.onNodeWithText("NexArch Shell").assertIsDisplayed()
    }
}
