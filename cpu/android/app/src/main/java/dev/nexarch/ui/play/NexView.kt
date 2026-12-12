package dev.nexarch.ui.play

import android.content.Context
import android.os.Build
import android.view.Choreographer
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.WindowManager
import dev.nexarch.bridge.NexBridge

/**
 * SurfaceView owned by the NexArch native session.
 *
 * The UI thread handles surface lifecycle and input only. All guest
 * translation, Win32 emulation and CPU rasterization happen on the
 * Rust render thread inside the bridge. The Android compositor only
 * presents the finished CPU framebuffer. All JNI goes through
 * [NexBridge] (plan §11).
 */
class NexView(context: Context) : SurfaceView(context), SurfaceHolder.Callback,
    Choreographer.FrameCallback {

    private companion object {
        const val MAX_CREATE_RETRIES = 12
    }

    /** Wire-format launch parameters (plan Appendix A.1), handed to
     *  `nativeCreate`. Must be set before the surface attaches. */
    var launchParams: Array<String> = emptyArray()

    /** When false, touches are not forwarded (menu/editor capturing,
     *  plan §12.4). Toggled by the play screen. */
    var touchForwardingEnabled: Boolean = true

    /** Invoked with the bridge error code when `nativeCreate`
     *  returns a 0 token, so the play screen can show the §16.3
     *  failure card instead of a silent black surface. */
    var onSessionError: ((Int) -> Unit)? = null

    /** Pointer ids swallowed as the Direct-mode right-click (§12.1). */
    private val rightClickPointers = mutableSetOf<Int>()

    private var choreographer: Choreographer? = null
    private var session = 0L
    private var lastSurface: Surface? = null
    private var widthPx = 0
    private var heightPx = 0
    private var resumed = false
    private var attached = false

    // Bounded create-retry (bug-hunt #1): surfaceCreated can fire
    // before the native window is configured (BLAST transaction not
    // yet applied) — ANativeWindow_fromSurface then returns null and
    // surfaceChanged arrives back-to-back in the same window, leaving
    // no later callback to retry from. Repost attempts with backoff
    // while attached and sessionless.
    private val handler = android.os.Handler(android.os.Looper.getMainLooper())
    private var createRetries = 0
    private val createRetryRunnable = Runnable {
        if (attached && session == 0L) {
            val surface = holder.surface
            if (surface != null && surface.isValid) {
                startSession(surface)
                if (resumed && session != 0L) startFrames()
            }
        }
    }

    private fun scheduleCreateRetry() {
        if (!attached || session != 0L || createRetries >= MAX_CREATE_RETRIES) return
        val delayMs = minOf(100L * (1L shl createRetries.coerceAtMost(4)), 1_000L)
        createRetries++
        handler.removeCallbacks(createRetryRunnable)
        handler.postDelayed(createRetryRunnable, delayMs)
    }

    private val refreshHz: Float
        get() {
            val rate = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                display?.refreshRate ?: 60f
            } else {
                @Suppress("DEPRECATION")
                (context.getSystemService(Context.WINDOW_SERVICE) as WindowManager)
                    .defaultDisplay.refreshRate
            }
            return if (rate > 1f) rate else 60f
        }

    init {
        holder.addCallback(this)
        holder.setFormat(android.graphics.PixelFormat.RGBA_8888)
        isFocusable = true
        isFocusableInTouchMode = true
        keepScreenOn = true
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        attached = true
        startSession(holder.surface)
        if (resumed) startFrames()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        if (width == widthPx && height == heightPx && session != 0L) return
        val sizeChanged = width != widthPx || height != heightPx
        widthPx = width
        heightPx = height
        if (session != 0L && sizeChanged) {
            // Resize in place (plan §11.4): the bridge applies the new
            // geometry on its render thread; no session recreate.
            NexBridge.nativeResize(width, height, refreshHz)
        } else if (session == 0L) {
            startSession(holder.surface)
            if (resumed) startFrames()
        }
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        attached = false
        handler.removeCallbacks(createRetryRunnable)
        createRetries = 0
        stopFrames()
        stopSession()
        // No stale geometry/surface may leak into the next surface
        // incarnation (bug-hunt #1 stale-size variant).
        widthPx = 0
        heightPx = 0
        lastSurface = null
    }

    fun onResumed() {
        resumed = true
        if (attached && session == 0L) {
            // Recovery path: a failed early create must not strand
            // the session (Launch tap lands here).
            ensureSession()
        } else if (attached && session != 0L) {
            NexBridge.nativeResume()
            startFrames()
        }
    }

    /** Retry session creation on the current surface, if sessionless. */
    fun ensureSession() {
        if (session != 0L || !attached) return
        val surface = holder.surface
        if (surface != null && surface.isValid) {
            startSession(surface)
            if (resumed && session != 0L) startFrames()
        } else {
            scheduleCreateRetry()
        }
    }

    fun onPaused() {
        resumed = false
        stopFrames()
        if (session != 0L) NexBridge.nativePause()
    }

    /** 0 = low, 1 = medium, 2 = high translation budget. */
    fun setProfile(code: Int) {
        if (!NexBridge.available) return
        NexBridge.nativeSetProfileCode(code)
    }

    private fun startFrames() {
        val c = choreographer ?: Choreographer.getInstance().also { choreographer = it }
        c.removeFrameCallback(this)
        c.postFrameCallback(this)
    }

    private fun stopFrames() {
        choreographer?.removeFrameCallback(this)
    }

    override fun doFrame(frameTimeNanos: Long) {
        if (!resumed || session == 0L) return
        NexBridge.nativeFrame(frameTimeNanos)
        choreographer?.postFrameCallback(this)
    }

    private fun startSession(surface: Surface) {
        if (session != 0L) return
        if (!NexBridge.available) {
            // Native library failed to load: surface the failure
            // card instead of crashing the process (§16.3).
            dev.nexarch.util.ShellLog.log(
                "session",
                "native bridge unavailable: ${NexBridge.loadFailureMessage()}",
            )
            onSessionError?.invoke(5)
            return
        }
        lastSurface = surface
        val w = widthPx.takeIf { it > 0 } ?: this.width
        val h = heightPx.takeIf { it > 0 } ?: this.height
        // Non-zero token means the native render thread owns the window.
        session = NexBridge.nativeCreate(surface, launchParams, w, h, refreshHz)
        if (session == 0L) {
            val code = runCatching { NexBridge.nativeLastError() }.getOrDefault(5)
            recordCreateFailure(code, surface, w, h)
            onSessionError?.invoke(code)
            // The window may simply not be configured yet (early
            // create): retry with backoff instead of stranding.
            scheduleCreateRetry()
        } else {
            createRetries = 0
            handler.removeCallbacks(createRetryRunnable)
        }
    }

    /**
     * Persist create-failure detail into the diagnostics export
     * (tombstone dir ships in every bundle, §16.4): distinguishes
     * bridge code 3 (surface invalid) from 5 (nativewindow symbols
     * unresolved — see android.rs create()) and records view/surface
     * geometry at the failing call.
     */
    private fun recordCreateFailure(code: Int, surface: Surface, w: Int, h: Int) {
        runCatching {
            val dir = java.io.File(context.filesDir, "diagnostics").apply { mkdirs() }
            val exeName = launchParams.firstOrNull { it.startsWith("exe=") }
                ?.substringAfterLast('/') ?: "?"
            java.io.File(dir, "create-failure.txt").appendText(
                "${System.currentTimeMillis()} code=$code exe=$exeName " +
                    "surfaceValid=${surface.isValid} view=${width}x$height " +
                    "requested=${w}x$h refreshHz=$refreshHz " +
                    "bridgeAvailable=${NexBridge.available}\n",
            )
        }
    }

    /** Destroy and recreate the native session on the current
     *  surface (in-game menu → Restart, plan §7.6). */
    fun restartSession() {
        val surface = lastSurface ?: return
        stopSession()
        startSession(surface)
        if (resumed) startFrames()
    }

    private fun stopSession() {
        if (session == 0L) return
        NexBridge.nativeDestroy() // joins the render thread before returning
        session = 0L
    }

    private fun pointerIdFor(event: MotionEvent, index: Int): Int =
        if (event.getToolType(index) == MotionEvent.TOOL_TYPE_STYLUS) {
            0
        } else {
            event.getPointerId(index)
        }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (session == 0L || !touchForwardingEnabled) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                rightClickPointers.clear()
                val i = event.actionIndex
                NexBridge.nativeTouch(0, pointerIdFor(event, i), event.getX(i), event.getY(i))
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                val i = event.actionIndex
                val id = pointerIdFor(event, i)
                if (event.pointerCount >= 2 && rightClickPointers.isEmpty()) {
                    // Direct mode (§12.1): a second simultaneous
                    // pointer is a right-click; swallow that pointer
                    // so it doesn't also drive the guest cursor.
                    rightClickPointers += id
                    NexBridge.nativeTouch(0, 1, event.getX(i), event.getY(i))
                    NexBridge.nativeTouch(1, 1, event.getX(i), event.getY(i))
                } else if (id !in rightClickPointers) {
                    NexBridge.nativeTouch(0, id, event.getX(i), event.getY(i))
                }
            }
            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until event.pointerCount) {
                    val id = pointerIdFor(event, i)
                    if (id in rightClickPointers) continue
                    NexBridge.nativeTouch(2, id, event.getX(i), event.getY(i))
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val i = event.actionIndex
                val id = pointerIdFor(event, i)
                if (id !in rightClickPointers) {
                    NexBridge.nativeTouch(1, id, event.getX(i), event.getY(i))
                }
                rightClickPointers -= id
            }
            MotionEvent.ACTION_CANCEL -> {
                for (i in 0 until event.pointerCount) {
                    val id = pointerIdFor(event, i)
                    if (id !in rightClickPointers) {
                        NexBridge.nativeTouch(1, id, event.getX(i), event.getY(i))
                    }
                }
                rightClickPointers.clear()
            }
            else -> return false
        }
        return true
    }
}
