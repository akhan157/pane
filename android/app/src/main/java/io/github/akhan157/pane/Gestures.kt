package io.github.akhan157.pane

import kotlin.math.abs
import kotlin.math.exp
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Turns fingers into mouse input. No Android classes, so that it can be tested.
 *
 * Trackpad: one finger moves the cursor wherever it touches, a tap clicks.
 * Touch: a tap clicks where it lands, dragging scrolls.
 * Both: hold, then drag to select or move things, or let go for a right click; two fingers scroll,
 * pinch or tap for a right click; three fingers tap for a middle click.
 */
class Gestures(private val view: Viewport, private val density: Float, private val out: Output) {
    interface Output {
        fun move(x: Float, y: Float)
        fun button(button: Int, pressed: Boolean)
        /** In 1/120 of a wheel notch. */
        fun scroll(dx: Int, dy: Int, end: Boolean)
        fun viewportChanged()
        /** A finished left click, never a drag. */
        fun tapped()
        fun held()
        /** Calls [Gestures.onTimer] later, replacing an earlier request. Null cancels. */
        fun timer(delayMs: Long?)
        /** Calls [Gestures.onFrame] with the next screen refresh. */
        fun requestFrame()
    }

    enum class Action { DOWN, MOVE, UP, CANCEL }

    private enum class State {
        IDLE,
        /** One finger, not yet clear what it wants. */
        PRESSED,
        /** The same, right after a tap. */
        PRESSED_AGAIN,
        MOVING,
        /** Held still; dragging and right click are both possible. */
        HELD,
        DRAGGING,
        TOUCH_SCROLL,
        TWO,
        SCROLL,
        PINCH,
        THREE,
        /** Waits for all fingers to lift. */
        DONE,
    }

    var touchMode = false
    var speed = 1f
    /** Desktop pixels per logical pixel, for scrolling that follows the finger. */
    var desktopScale = 1f

    /** Cursor position, 0..1. */
    var x = 0.5f; private set
    var y = 0.5f; private set
    val active get() = state != State.IDLE

    private var state = State.IDLE
    private val slop = 8f * density
    private var finger = -1
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var lastTime = 0L
    private var downTime = 0L
    private var lastTap = -10_000L

    private var span = 0f
    private var downSpan = 0f
    private var horizontal = false
    private var vertical = false
    private var restX = 0f
    private var restY = 0f

    // Pixels per ms, smoothed.
    private var velocityX = 0f
    private var velocityY = 0f
    private var flingX = 0f
    private var flingY = 0f
    private var flingTime = 0L

    /** The PC moved the cursor by itself. */
    fun cursorAt(nx: Float, ny: Float) {
        x = nx
        y = ny
    }

    /**
     * `ids`, `xs` and `ys` describe the `count` fingers on the screen. For [Action.UP], `changed`
     * is the index of the finger that is leaving and still included.
     */
    fun touch(action: Action, count: Int, changed: Int, ids: IntArray, xs: FloatArray, ys: FloatArray, time: Long) {
        when (action) {
            Action.DOWN -> when {
                state == State.DRAGGING || state == State.HELD -> Unit // Palm or second thumb.
                count == 1 -> firstDown(ids[0], xs[0], ys[0], time)
                state == State.DONE -> Unit
                count == 2 && state != State.PINCH -> {
                    endScroll()
                    out.timer(null)
                    state = State.TWO
                    downTime = time
                    centre(xs, ys)
                    downX = lastX
                    downY = lastY
                    downSpan = span
                    lastTime = time
                }
                count == 3 -> {
                    endScroll()
                    downTime = time
                    state = if (state == State.TWO) State.THREE else State.DONE
                }
                else -> {
                    endScroll()
                    state = State.DONE
                }
            }
            Action.MOVE -> moved(count, ids, xs, ys, time)
            Action.UP -> lifted(count, ids[changed], time)
            Action.CANCEL -> {
                out.timer(null)
                if (state == State.DRAGGING) out.button(Native.LEFT, false)
                endScroll()
                state = State.IDLE
            }
        }
    }

    private fun firstDown(id: Int, px: Float, py: Float, time: Long) {
        val stopped = flingX != 0f || flingY != 0f
        endScroll()
        finger = id
        downX = px
        downY = py
        lastX = px
        lastY = py
        downTime = time
        lastTime = time
        velocityX = 0f
        velocityY = 0f
        restX = 0f
        restY = 0f
        if (touchMode && !view.contains(px, py)) {
            state = State.DONE
            return
        }
        // Touching a moving page only stops it.
        val again = !stopped && time - lastTap <= DOUBLE_TAP_MS
        state = if (again) State.PRESSED_AGAIN else State.PRESSED
        downTime = if (stopped) time - TAP_MS - 1 else time
        out.timer(if (again && !touchMode) TAP_HOLD_MS else HOLD_MS)
        if (touchMode && !stopped) moveTo(px, py)
    }

    fun onTimer() {
        if (state != State.PRESSED && state != State.PRESSED_AGAIN) return
        out.held()
        if (state == State.PRESSED_AGAIN && !touchMode) {
            state = State.DRAGGING
            out.button(Native.LEFT, true)
        } else {
            state = State.HELD
        }
    }

    private fun moved(count: Int, ids: IntArray, xs: FloatArray, ys: FloatArray, time: Long) {
        when (state) {
            State.PRESSED, State.PRESSED_AGAIN, State.HELD, State.MOVING, State.DRAGGING, State.TOUCH_SCROLL -> {
                var i = 0
                while (i < count && ids[i] != finger) i++
                if (i < count) oneFinger(xs[i], ys[i], time)
            }
            State.TWO, State.SCROLL, State.PINCH -> if (count >= 2) twoFingers(xs, ys, time)
            else -> Unit
        }
    }

    private fun oneFinger(px: Float, py: Float, time: Long) {
        val travelled = hypot(px - downX, py - downY)
        when (state) {
            State.PRESSED, State.PRESSED_AGAIN -> {
                // Small, so that the cursor reacts at once; still more than a finger rolls in a tap.
                if (travelled < (if (touchMode) slop else slop * 0.4f)) return
                out.timer(null)
                state = if (touchMode) State.TOUCH_SCROLL else State.MOVING
                if (touchMode) chooseAxis(px - downX, py - downY)
            }
            State.HELD -> {
                if (travelled < slop) return
                state = State.DRAGGING
                out.button(Native.LEFT, true)
                if (touchMode) moveTo(px, py)
            }
            State.TOUCH_SCROLL -> {
                val perPixel = PER_LOGICAL_PIXEL / (view.scale * desktopScale)
                scrollBy(px - lastX, py - lastY, perPixel, time)
            }
            State.DRAGGING -> if (touchMode) moveTo(px, py) else moveBy(px - lastX, py - lastY, time - lastTime)
            else -> moveBy(px - lastX, py - lastY, time - lastTime)
        }
        lastX = px
        lastY = py
        lastTime = time
    }

    private fun twoFingers(xs: FloatArray, ys: FloatArray, time: Long) {
        val (oldX, oldY, oldSpan) = Triple(lastX, lastY, span)
        centre(xs, ys)
        when (state) {
            State.TWO -> {
                val stretched = abs(span - downSpan)
                val moved = hypot(lastX - downX, lastY - downY)
                if (stretched > 20f * density && stretched > moved * 0.7f) {
                    state = State.PINCH
                } else if (moved > slop) {
                    state = State.SCROLL
                    chooseAxis(lastX - downX, lastY - downY)
                }
            }
            State.SCROLL -> {
                // Fingers on glass never keep a constant distance while scrolling.
                if (abs(span - downSpan) > 56f * density && abs(span / downSpan - 1) > 0.35f) {
                    endScroll()
                    state = State.PINCH
                } else {
                    scrollBy(lastX - oldX, lastY - oldY, TRACKPAD_PER_DP / density, time)
                }
            }
            else -> {
                view.pinch(span / oldSpan, lastX, lastY, lastX - oldX, lastY - oldY)
                out.viewportChanged()
            }
        }
        lastTime = time
    }

    private fun lifted(count: Int, id: Int, time: Long) {
        val last = count == 1
        val quick = time - downTime <= (if (state == State.TWO || state == State.THREE) MULTI_TAP_MS else TAP_MS)
        out.timer(null)
        when (state) {
            State.PRESSED, State.PRESSED_AGAIN -> {
                if (quick) {
                    click(Native.LEFT)
                    lastTap = time
                    out.tapped()
                }
                state = State.IDLE
            }
            State.HELD -> {
                click(Native.RIGHT)
                state = State.IDLE
            }
            State.DRAGGING -> {
                if (id != finger && !last) return
                out.button(Native.LEFT, false)
                state = State.DONE
            }
            State.TWO, State.THREE -> {
                // Decided when the first finger leaves; the others follow within the same tap.
                if (quick) click(if (state == State.TWO) Native.RIGHT else Native.MIDDLE)
                state = State.DONE
            }
            State.SCROLL, State.TOUCH_SCROLL -> {
                fling(time)
                state = State.DONE
            }
            else -> state = State.DONE
        }
        if (last) state = State.IDLE
    }

    private fun click(button: Int) {
        out.button(button, true)
        out.button(button, false)
    }

    private fun centre(xs: FloatArray, ys: FloatArray) {
        lastX = (xs[0] + xs[1]) / 2
        lastY = (ys[0] + ys[1]) / 2
        span = hypot(xs[1] - xs[0], ys[1] - ys[0]).coerceAtLeast(1f)
    }

    /** Slow movements are precise, fast ones cross the desktop in one swipe. */
    private fun moveBy(dx: Float, dy: Float, dt: Long) {
        if (dx == 0f && dy == 0f) return
        val dpPerSecond = hypot(dx, dy) / density / dt.coerceIn(1, 64) * 1000
        val gain = when {
            dpPerSecond < 90 -> 0.65f + dpPerSecond / 90 * 0.35f
            dpPerSecond < 500 -> 1f + (dpPerSecond - 90) / 410 * 0.75f
            else -> (1.75f + (dpPerSecond - 500) / 900 * 0.65f).coerceAtMost(2.4f)
        } * speed
        // In view pixels, so a zoomed picture gives proportionally finer control.
        x = (x + dx * gain / view.width).coerceIn(0f, 1f)
        y = (y + dy * gain / view.height).coerceIn(0f, 1f)
        if (view.reveal(x, y, 28f * density)) out.viewportChanged()
        out.move(x, y)
    }

    private fun moveTo(px: Float, py: Float) {
        x = view.toDesktopX(px)
        y = view.toDesktopY(py)
        out.move(x, y)
    }

    private fun chooseAxis(dx: Float, dy: Float) {
        // Pages should not drift sideways, but diagonal movement stays possible.
        horizontal = abs(dx) > abs(dy) * 0.6f
        vertical = abs(dy) > abs(dx) * 0.6f
    }

    private fun scrollBy(dx: Float, dy: Float, perPixel: Float, time: Long) {
        val ux = if (horizontal) dx * perPixel else 0f
        val uy = if (vertical) dy * perPixel else 0f
        val dt = (time - lastTime).coerceIn(1, 64)
        val weight = 1 - exp(-dt / 25f)
        velocityX += (ux / dt - velocityX) * weight
        velocityY += (uy / dt - velocityY) * weight
        lastTime = time
        emitScroll(ux, uy)
    }

    private fun emitScroll(ux: Float, uy: Float) {
        restX += ux
        restY += uy
        val sx = restX.roundToInt()
        val sy = restY.roundToInt()
        if (sx == 0 && sy == 0) return
        restX -= sx
        restY -= sy
        scrolling = true
        out.scroll(sx, sy, false)
    }

    private var scrolling = false

    private fun fling(time: Long) {
        // Rested before lifting: the page should stay where it is.
        val fast = time - lastTime < 40 && hypot(velocityX, velocityY) > 0.35f
        if (!fast) return endScroll()
        flingX = velocityX
        flingY = velocityY
        flingTime = time
        out.requestFrame()
    }

    /** `time` uses the same clock as [touch]. */
    fun onFrame(time: Long) {
        if (flingX == 0f && flingY == 0f) return
        val dt = (time - flingTime).coerceIn(0, 50).toFloat()
        flingTime = time
        val decay = exp(-dt / FLING_MS)
        emitScroll(flingX * FLING_MS * (1 - decay), flingY * FLING_MS * (1 - decay))
        flingX *= decay
        flingY *= decay
        if (hypot(flingX, flingY) < 0.03f) endScroll() else out.requestFrame()
    }

    private fun endScroll() {
        flingX = 0f
        flingY = 0f
        if (scrolling) {
            scrolling = false
            out.scroll(0, 0, true)
        }
    }

    companion object {
        const val TAP_MS = 220L
        const val MULTI_TAP_MS = 300L
        const val DOUBLE_TAP_MS = 260L
        const val TAP_HOLD_MS = 160L
        const val HOLD_MS = 420L
        private const val FLING_MS = 325f
        private const val TRACKPAD_PER_DP = 4.5f
        /** Browsers scroll by about 100 logical pixels per wheel notch. */
        private const val PER_LOGICAL_PIXEL = 1.2f
    }
}
