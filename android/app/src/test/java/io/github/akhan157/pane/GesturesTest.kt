package io.github.akhan157.pane

import io.github.akhan157.pane.Gestures.Action.CANCEL
import io.github.akhan157.pane.Gestures.Action.DOWN
import io.github.akhan157.pane.Gestures.Action.MOVE
import io.github.akhan157.pane.Gestures.Action.UP
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

class GesturesTest {
    private val log = ArrayList<String>()
    private var scrolled = 0
    private var timer: Long? = null
    private var frame = false
    private val view = Viewport().apply {
        setArea(0f, 0f, 1000f, 1000f)
        setPicture(1000, 500) // Margins of 250 above and below.
    }
    private val g = Gestures(view, 1f, object : Gestures.Output {
        override fun move(x: Float, y: Float) { if (log.lastOrNull() != "move") log += "move" }
        override fun button(button: Int, pressed: Boolean) { log += (if (pressed) "+" else "-") + button }
        override fun scroll(dx: Int, dy: Int, end: Boolean) {
            scrolled += dy
            if (end) log += "end" else if (log.lastOrNull() != "scroll") log += "scroll"
        }
        override fun viewportChanged() = Unit
        override fun tapped() { log += "tapped" }
        override fun held() { log += "held" }
        override fun timer(delayMs: Long?) { timer = delayMs }
        override fun requestFrame() { frame = true }
    })

    private val ids = intArrayOf(0, 1, 2, 3)
    private fun at(action: Gestures.Action, time: Long, vararg points: Pair<Int, Int>, changed: Int = points.size - 1) =
        g.touch(action, points.size, changed, ids, FloatArray(4) { points.getOrNull(it)?.first?.toFloat() ?: 0f },
            FloatArray(4) { points.getOrNull(it)?.second?.toFloat() ?: 0f }, time)

    @Test fun tapClicksOnce() {
        at(DOWN, 0, 500 to 500); at(MOVE, 20, 501 to 501); at(UP, 80, 501 to 501)
        assertEquals(listOf("+0", "-0", "tapped"), log)
    }

    @Test fun movingNeverClicksOrOpensTheKeyboard() {
        at(DOWN, 0, 500 to 500); at(MOVE, 20, 500 to 600); at(MOVE, 40, 500 to 990); at(UP, 60, 500 to 990)
        assertEquals(listOf("move"), log)
        assertTrue(g.y > 0.5f)
    }

    @Test fun holdThenDragSelects() {
        at(DOWN, 0, 500 to 500); g.onTimer(); at(MOVE, 500, 540 to 500); at(MOVE, 520, 600 to 500); at(UP, 540, 600 to 500)
        assertEquals(listOf("held", "+0", "move", "-0"), log)
    }

    @Test fun holdThenLetGoIsARightClick() {
        at(DOWN, 0, 500 to 500); g.onTimer(); at(UP, 600, 500 to 500)
        assertEquals(listOf("held", "+1", "-1"), log)
    }

    @Test fun tapThenHoldDrags() {
        at(DOWN, 0, 500 to 500); at(UP, 50, 500 to 500)
        at(DOWN, 150, 500 to 500)
        assertEquals(Gestures.TAP_HOLD_MS, timer)
        g.onTimer(); at(MOVE, 400, 520 to 500); at(UP, 420, 520 to 500)
        assertEquals(listOf("+0", "-0", "tapped", "held", "+0", "move", "-0"), log)
    }

    @Test fun secondFingerDoesNotLeaveTheButtonStuck() {
        at(DOWN, 0, 500 to 500); g.onTimer(); at(MOVE, 500, 600 to 500)
        at(DOWN, 510, 600 to 500, 200 to 200)
        at(MOVE, 520, 650 to 500, 200 to 200)
        at(UP, 530, 650 to 500, 200 to 200, changed = 0) // The dragging finger leaves first.
        at(UP, 540, 200 to 200)
        assertEquals(1, log.count { it == "+0" })
        assertEquals(1, log.count { it == "-0" })
        assertFalse(g.active)
    }

    @Test fun cancelReleasesTheButton() {
        at(DOWN, 0, 500 to 500); g.onTimer(); at(MOVE, 500, 600 to 500); at(CANCEL, 510, 600 to 500)
        assertEquals("-0", log.last())
    }

    @Test fun twoFingersTapRightAndThreeTapMiddle() {
        at(DOWN, 0, 400 to 500); at(DOWN, 10, 400 to 500, 600 to 500)
        at(UP, 90, 400 to 500, 600 to 500); at(UP, 100, 400 to 500)
        assertEquals(listOf("+1", "-1"), log)
        log.clear()
        at(DOWN, 1000, 400 to 500); at(DOWN, 1010, 400 to 500, 600 to 500); at(DOWN, 1020, 400 to 500, 600 to 500, 500 to 500)
        at(UP, 1090, 400 to 500, 600 to 500, 500 to 500); at(UP, 1100, 400 to 500, 600 to 500); at(UP, 1110, 400 to 500)
        assertEquals(listOf("+2", "-2"), log)
    }

    private fun swipe(step: Int, from: Long = 0) {
        at(DOWN, from, 400 to 500); at(DOWN, from, 400 to 500, 600 to 500)
        for (i in 1..10) at(MOVE, from + i * 10, 400 to 500 + i * step, 600 to 500 + i * step)
    }

    @Test fun twoFingersScrollAndKeepRolling() {
        swipe(20)
        val dragged = scrolled
        assertTrue(dragged > 500)
        at(UP, 101, 400 to 700, 600 to 700); at(UP, 105, 400 to 700)
        assertTrue(frame)
        assertFalse("end" in log)
        var t = 105L
        while ("end" !in log && t < 5000) { t += 8; g.onFrame(t) }
        assertTrue(scrolled > dragged)
        assertEquals(1, log.count { it == "end" })
    }

    @Test fun restingBeforeLiftingDoesNotRoll() {
        swipe(20)
        at(UP, 300, 400 to 700, 600 to 700); at(UP, 305, 400 to 700)
        assertEquals("end", log.last())
    }

    @Test fun touchStopsRollingWithoutClicking() {
        swipe(20)
        at(UP, 101, 400 to 700, 600 to 700); at(UP, 105, 400 to 700)
        at(DOWN, 150, 500 to 500); at(UP, 190, 500 to 500)
        assertFalse("+0" in log)
        assertEquals("end", log.last())
    }

    @Test fun pinchZooms() {
        at(DOWN, 0, 450 to 500); at(DOWN, 0, 450 to 500, 550 to 500)
        for (i in 1..10) at(MOVE, i * 10L, 450 - i * 10 to 500, 550 + i * 10 to 500)
        assertTrue(view.zoom > 1.8f)
        assertEquals(0, scrolled)
    }

    @Test fun touchModeClicksWhereItLandsAndIgnoresMargins() {
        g.touchMode = true
        at(DOWN, 0, 250 to 375); at(UP, 60, 250 to 375)
        assertEquals(0.25f, g.x, 0.001f)
        assertEquals(0.25f, g.y, 0.001f)
        assertEquals(listOf("move", "+0", "-0", "tapped"), log)
        log.clear()
        at(DOWN, 1000, 500 to 100); at(UP, 1060, 500 to 100)
        assertEquals(emptyList<String>(), log)
    }

    @Test fun touchModeDragScrollsAsFarAsTheFinger() {
        g.touchMode = true
        at(DOWN, 0, 500 to 300); for (i in 1..10) at(MOVE, i * 20L, 500 to 300 + i * 20)
        at(UP, 400, 500 to 500)
        // 200 px less what it took to recognise the drag, at 1.2 units per pixel.
        assertTrue("$scrolled", abs(scrolled - 228) < 20)
        assertFalse("+0" in log)
    }
}
