package dev.cpugfx

import android.content.Context
import android.os.Build
import android.view.Choreographer
import android.view.MotionEvent
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager

/**
 * A [SurfaceView] that hands its buffer to the Rust engine.
 *
 * The UI thread never renders. It owns the surface lifecycle, pushes touch
 * events straight into the engine's lock-free input ring, and asks for a frame
 * on every display vsync. The render thread lives entirely inside
 * `crates/gfx-android`.
 *
 * The engine is a single process-wide session: creating a second `GfxView`
 * while the first is live tears the first one down, because there is exactly
 * one `Device` and one `ANativeWindow`.
 */
class GfxView(context: Context) : SurfaceView(context), SurfaceHolder.Callback,
    Choreographer.FrameCallback {

    private var choreographer: Choreographer? = null
    private var session = 0L
    private var widthPx = 0
    private var heightPx = 0
    private var resumed = false
    private var attached = false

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
        systemUiVisibility = SYSTEM_UI_FLAG_FULLSCREEN or
            SYSTEM_UI_FLAG_HIDE_NAVIGATION or
            SYSTEM_UI_FLAG_IMMERSIVE_STICKY
    }

    // ---- Surface lifecycle -------------------------------------------------

    override fun surfaceCreated(holder: SurfaceHolder) {
        attached = true
        startSession(holder.surface)
        if (resumed) startFrames()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
        // A size change needs a fresh `ANativeWindow` config: the engine stores
        // geometry once at construction, so rebuild the session.
        if (width == widthPx && height == heightPx && session != 0L) return
        stopSession()
        widthPx = width
        heightPx = height
        startSession(holder.surface)
        if (resumed) startFrames()
    }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        attached = false
        stopFrames()
        stopSession()
    }

    // ---- Pause / resume ----------------------------------------------------

    fun onResumed() {
        resumed = true
        if (attached && session != 0L) {
            nativeResume()
            startFrames()
        }
    }

    fun onPaused() {
        resumed = false
        stopFrames()
        if (session != 0L) nativePause()
    }

    // ---- Frames ------------------------------------------------------------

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
        nativeFrame(frameTimeNanos)
        choreographer?.postFrameCallback(this)
    }

    // ---- Session -----------------------------------------------------------

    private fun startSession(surface: Surface) {
        if (session != 0L) return
        val w = widthPx.takeIf { it > 0 } ?: this.width
        val h = heightPx.takeIf { it > 0 } ?: this.height
        session = nativeCreate(surface, w, h, refreshHz)
    }

    private fun stopSession() {
        if (session == 0L) return
        // Joins the render thread; the engine releases its window reference
        // before returning, so the Java surface can go away afterwards.
        nativeDestroy()
        session = 0L
    }

    // ---- Input -------------------------------------------------------------

    override fun onTouchEvent(event: MotionEvent): Boolean {
        if (session == 0L) return false
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN, MotionEvent.ACTION_POINTER_DOWN -> {
                val i = event.actionIndex
                nativeTouch(0, event.getPointerId(i), event.getX(i), event.getY(i))
            }
            MotionEvent.ACTION_MOVE -> {
                for (i in 0 until event.pointerCount) {
                    nativeTouch(2, event.getPointerId(i), event.getX(i), event.getY(i))
                }
            }
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> {
                val i = event.actionIndex
                nativeTouch(1, event.getPointerId(i), event.getX(i), event.getY(i))
            }
            MotionEvent.ACTION_CANCEL -> {
                for (i in 0 until event.pointerCount) {
                    nativeTouch(1, event.getPointerId(i), event.getX(i), event.getY(i))
                }
            }
            else -> return false
        }
        return true
    }

    override fun onAttachedToWindow() {
        super.onAttachedToWindow()
        // Re-assert immersive mode when the view returns from a system dialog.
        requestApplyInsets()
    }

    override fun onWindowVisibilityChanged(visibility: Int) {
        super.onWindowVisibilityChanged(visibility)
        if (visibility == View.VISIBLE) {
            @Suppress("DEPRECATION")
            systemUiVisibility = SYSTEM_UI_FLAG_FULLSCREEN or
                SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                SYSTEM_UI_FLAG_IMMERSIVE_STICKY
        }
    }

    // ---- JNI ---------------------------------------------------------------
    //
    // Symbol names on the Rust side: `Java_dev_cpugfx_GfxView_nativeCreate` and
    // friends. `@JvmStatic` is what makes them static methods on `GfxView`
    // rather than on `GfxView$Companion`, so the mangled names stay short.

    companion object {
        init {
            System.loadLibrary("gfx_android")
        }

        /** Returns 0 on failure; the token itself is opaque. */
        @JvmStatic
        private external fun nativeCreate(
            surface: Surface,
            width: Int,
            height: Int,
            refreshHz: Float,
        ): Long

        @JvmStatic
        private external fun nativeFrame(frameTimeNanos: Long)

        @JvmStatic
        private external fun nativePause()

        @JvmStatic
        private external fun nativeResume()

        @JvmStatic
        private external fun nativeDestroy()

        /** action: 0 = down, 1 = up, 2 = move. `pointer` is the pointer id. */
        @JvmStatic
        private external fun nativeTouch(action: Int, pointer: Int, x: Float, y: Float)
    }
}
