package dev.nexarch.bridge

import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import kotlin.math.abs

/**
 * Activity-level input forwarding for the play screen (plan §12):
 * `MainActivity` dispatches hardware key/motion events here while
 * a session is launched; the play screen registers handlers.
 */
object PlayInputRouter {
    @Volatile
    var keyHandler: ((KeyEvent) -> Boolean)? = null

    @Volatile
    var motionHandler: ((MotionEvent) -> Unit)? = null

    /** Multi-window enter/exit (§12.4 split-screen pause). */
    @Volatile
    var multiWindowHandler: ((Boolean) -> Unit)? = null
}

/**
 * Physical gamepad translation (plan §12.2): Android key/motion
 * events become XInput snapshots packed for
 * `NexBridge.nativeGamepad` — `[slot, lx, ly, rx, ry, lt, rt,
 * buttons]` with Android axis conventions (the bridge inverts Y).
 * Triggers degrade to digital when a pad reports them as buttons.
 */
object GamepadInput {

    // XInput button bits (standard values, matching nexarch_input).
    private const val XI_DPAD_UP = 0x0001
    private const val XI_DPAD_DOWN = 0x0002
    private const val XI_DPAD_LEFT = 0x0004
    private const val XI_DPAD_RIGHT = 0x0008
    private const val XI_START = 0x0010
    private const val XI_BACK = 0x0020
    private const val XI_LEFT_THUMB = 0x0040
    private const val XI_RIGHT_THUMB = 0x0080
    private const val XI_LEFT_SHOULDER = 0x0100
    private const val XI_RIGHT_SHOULDER = 0x0200
    private const val XI_A = 0x1000
    private const val XI_B = 0x2000
    private const val XI_X = 0x4000
    private const val XI_Y = 0x8000

    @Volatile
    var enabled: Boolean = true

    private class PadState {
        var lx = 0f
        var ly = 0f
        var rx = 0f
        var ry = 0f
        // Analog trigger axes (from motion events); merged with the
        // digital flags at send time so button-only pads don't flicker.
        var lt = 0f
        var rt = 0f
        var digitalL2 = false
        var digitalR2 = false
        var hatX = 0f
        var hatY = 0f
        var mask = 0
        var dirty: Boolean = false
    }

    private val pads = mutableMapOf<Int, PadState>()
    private val slotByDevice = mutableMapOf<Int, Int>()

    /** Devices denied a slot because all 4 XInput slots are taken;
     *  they stay inert until disconnect/reconnect (no eviction thrash). */
    private val blockedDevices = mutableSetOf<Int>()

    private fun isGamepadSource(source: Int): Boolean =
        source and InputDevice.SOURCE_GAMEPAD != 0 ||
            source and InputDevice.SOURCE_JOYSTICK != 0

    /** Returns true when the event was consumed as gamepad input. */
    @Synchronized
    fun onKey(event: KeyEvent): Boolean {
        // Disabled: don't consume — physical keyboards share this path
        // and must fall through to nativeKey (play-audit HIGH).
        if (!enabled) return false
        if (!isGamepadSource(event.source)) return false
        val state = pads.getOrPut(event.deviceId) { PadState() }
        val down = event.action == KeyEvent.ACTION_DOWN
        when (event.keyCode) {
            KeyEvent.KEYCODE_BUTTON_L2 -> state.digitalL2 = down
            KeyEvent.KEYCODE_BUTTON_R2 -> state.digitalR2 = down
            else -> {
                val bit = when (event.keyCode) {
                    KeyEvent.KEYCODE_BUTTON_A -> XI_A
                    KeyEvent.KEYCODE_BUTTON_B -> XI_B
                    KeyEvent.KEYCODE_BUTTON_X -> XI_X
                    KeyEvent.KEYCODE_BUTTON_Y -> XI_Y
                    KeyEvent.KEYCODE_BUTTON_L1 -> XI_LEFT_SHOULDER
                    KeyEvent.KEYCODE_BUTTON_R1 -> XI_RIGHT_SHOULDER
                    KeyEvent.KEYCODE_BUTTON_THUMBL -> XI_LEFT_THUMB
                    KeyEvent.KEYCODE_BUTTON_THUMBR -> XI_RIGHT_THUMB
                    KeyEvent.KEYCODE_DPAD_UP -> XI_DPAD_UP
                    KeyEvent.KEYCODE_DPAD_DOWN -> XI_DPAD_DOWN
                    KeyEvent.KEYCODE_DPAD_LEFT -> XI_DPAD_LEFT
                    KeyEvent.KEYCODE_DPAD_RIGHT -> XI_DPAD_RIGHT
                    KeyEvent.KEYCODE_BUTTON_START -> XI_START
                    KeyEvent.KEYCODE_BUTTON_SELECT -> XI_BACK
                    KeyEvent.KEYCODE_BACK -> XI_BACK
                    else -> 0
                }
                if (bit == 0) return true // consume unmapped pad keys
                if (down) {
                    if (event.repeatCount == 0) state.mask = state.mask or bit
                } else {
                    state.mask = state.mask and bit.inv()
                }
            }
        }
        state.dirty = true
        return true
    }

    @Synchronized
    fun onMotion(event: MotionEvent) {
        if (!enabled) return
        if (!isGamepadSource(event.source)) return
        val state = pads.getOrPut(event.deviceId) { PadState() }
        state.lx = event.getAxisValue(MotionEvent.AXIS_X)
        state.ly = event.getAxisValue(MotionEvent.AXIS_Y)
        state.rx = event.getAxisValue(MotionEvent.AXIS_Z)
        state.ry = event.getAxisValue(MotionEvent.AXIS_RZ)
        state.lt = event.getAxisValue(MotionEvent.AXIS_LTRIGGER)
        state.rt = event.getAxisValue(MotionEvent.AXIS_RTRIGGER)
        state.hatX = event.getAxisValue(MotionEvent.AXIS_HAT_X)
        state.hatY = event.getAxisValue(MotionEvent.AXIS_HAT_Y)
        state.dirty = true
    }

    /** Vsync-cadenced flush: sends packets only for pads whose
     *  state changed since the last flush (plan §12.2 batching). */
    @Synchronized
    fun flush() {
        pads.entries.filter { it.value.dirty }.forEach { (deviceId, state) ->
            send(deviceId, state)
        }
    }

    /** Zero a disconnected pad's guest state (§12.2). */
    @Synchronized
    fun onDeviceRemoved(deviceId: Int) {
        blockedDevices.remove(deviceId)
        val slot = slotByDevice.remove(deviceId) ?: return
        pads.remove(deviceId)
        if (!NexBridge.available) return
        NexBridge.nativeGamepad(
            floatArrayOf(slot.toFloat(), 0f, 0f, 0f, 0f, 0f, 0f, 0f),
        )
    }

    /**
     * Zero every pad's guest state and clear local state. Call on
     * session start and when gamepad input is disabled, so held
     * buttons/triggers can never stick into the guest (bridge-audit).
     */
    @Synchronized
    fun reset() {
        if (NexBridge.available) {
            slotByDevice.values.distinct().forEach { slot ->
                runCatching {
                    NexBridge.nativeGamepad(
                        floatArrayOf(slot.toFloat(), 0f, 0f, 0f, 0f, 0f, 0f, 0f),
                    )
                }
            }
        }
        pads.values.forEach { state ->
            state.lx = 0f; state.ly = 0f; state.rx = 0f; state.ry = 0f
            state.lt = 0f; state.rt = 0f
            state.digitalL2 = false; state.digitalR2 = false
            state.hatX = 0f; state.hatY = 0f
            state.mask = 0; state.dirty = false
        }
    }

    /** First free slot, or -1 when all 4 slots are taken (device is
     *  marked blocked instead of evicting a live pad — no thrash). */
    private fun slotFor(deviceId: Int): Int {
        slotByDevice[deviceId]?.let { return it }
        if (deviceId in blockedDevices) return -1
        if (slotByDevice.size >= 4) {
            blockedDevices += deviceId
            return -1
        }
        val used = slotByDevice.values.toSet()
        val slot = (0..3).first { it !in used }
        slotByDevice[deviceId] = slot
        return slot
    }

    private fun send(deviceId: Int, state: PadState) {
        state.dirty = false
        if (!NexBridge.available) return
        var mask = state.mask
        if (state.hatX <= -0.5f) mask = mask or XI_DPAD_LEFT
        if (state.hatX >= 0.5f) mask = mask or XI_DPAD_RIGHT
        if (state.hatY <= -0.5f) mask = mask or XI_DPAD_UP
        if (state.hatY >= 0.5f) mask = mask or XI_DPAD_DOWN

        fun deadzone(value: Float): Float = if (abs(value) < 0.15f) 0f else value

        val slot = slotFor(deviceId)
        if (slot < 0) return
        // Merge digital trigger buttons with analog axes so pads
        // reporting only-button triggers don't flicker on motion.
        val lt = maxOf(state.lt, if (state.digitalL2) 1f else 0f)
        val rt = maxOf(state.rt, if (state.digitalR2) 1f else 0f)
        runCatching {
            NexBridge.nativeGamepad(
                floatArrayOf(
                    slot.toFloat(),
                    deadzone(state.lx),
                    deadzone(state.ly),
                    deadzone(state.rx),
                    deadzone(state.ry),
                    lt,
                    rt,
                    mask.toFloat(),
                ),
            )
        }
    }
}
