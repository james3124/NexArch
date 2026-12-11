package dev.nexarch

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
 * SurfaceView owned by the NexArch native session.
 *
 * The UI thread handles surface lifecycle and input only. All guest
 * translation, Win32 emulation and CPU rasterization happen on the Rust
 * render thread inside `nexarch_android_bridge`. The Android compositor only
 * presents the finished CPU framebuffer.
 */
class NexView(context: Context) : SurfaceView(context), SurfaceHolder.Callback,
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
    }

    override fun surfaceCreated(holder: SurfaceHolder) {
        attached = true
        startSession(holder.surface)
        if (resumed) startFrames()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) {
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

    /** 0 = low, 1 = medium, 2 = high translation budget. */
    fun setProfile(code: Int) {
        nativeSetProfileCode(code)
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
        nativeFrame(frameTimeNanos)
        choreographer?.postFrameCallback(this)
    }

    private fun startSession(surface: Surface) {
        if (session != 0L) return
        val w = widthPx.takeIf { it > 0 } ?: this.width
        val h = heightPx.takeIf { it > 0 } ?: this.height
        // Non-zero token means the native render thread owns the window.
        session = nativeCreate(surface, w, h, refreshHz)
    }

    private fun stopSession() {
        if (session == 0L) return
        nativeDestroy() // joins the render thread before returning
        session = 0L
    }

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

    companion object {
        init {
            System.loadLibrary("nexarch_android_bridge")
        }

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

        @JvmStatic
        private external fun nativeTouch(action: Int, pointer: Int, x: Float, y: Float)

        @JvmStatic
        private external fun nativeSetProfileCode(code: Int)

        /** Drains queued mixer PCM into [samples] for the AudioTrack consumer. */
        @JvmStatic
        private external fun nativeReadAudio(samples: ShortArray): Int

        /** Samples currently queued for the audio consumer. */
        @JvmStatic
        private external fun nativeAudioAvailable(): Int
    }
}
