package dev.nexarch

import android.content.Intent
import android.os.Bundle
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import dev.nexarch.bridge.PlayInputRouter
import dev.nexarch.service.ImportService
import dev.nexarch.ui.NexNavHost
import dev.nexarch.ui.theme.NexArchTheme

/**
 * NexArch Shell host activity (plan §3.3).
 *
 * Owns only window behaviour (keep-screen-on, immersive); all
 * content lives in the Compose NavHost. Session lifecycle is
 * forwarded by the play destination's `NexView` host, not here.
 */
class MainActivity : ComponentActivity() {

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        handleOpenIntent(intent)
        setContent {
            NexArchTheme {
                NexNavHost()
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleOpenIntent(intent)
    }

    private fun handleOpenIntent(intent: Intent?) {
        val container = (application as NexArchApplication).container
        intent?.getStringExtra(ImportService.EXTRA_OPEN_GAME)?.let { gameId ->
            container.pendingOpenGame.value = gameId
        }
        intent?.dataString?.let { uri ->
            container.pendingDeepLink.value = uri
        }
    }

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        PlayInputRouter.keyHandler?.invoke(event)?.let { if (it) return true }
        return super.dispatchKeyEvent(event)
    }

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        PlayInputRouter.motionHandler?.invoke(event)
        return super.onGenericMotionEvent(event)
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) {
            @Suppress("DEPRECATION")
            window.decorView.systemUiVisibility =
                View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                    View.SYSTEM_UI_FLAG_FULLSCREEN or
                    View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
        }
    }
}
