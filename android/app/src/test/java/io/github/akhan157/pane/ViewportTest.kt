package io.github.akhan157.pane

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class ViewportTest {
    private fun view(w: Int, h: Int, pw: Int, ph: Int) = Viewport().apply {
        setArea(0f, 0f, w.toFloat(), h.toFloat())
        setPicture(pw, ph)
    }

    @Test fun matchingDesktopIsShownPixelForPixel() {
        val v = view(1969, 2185, 1968, 2184)
        assertEquals(1f, v.scale, 0f)
        assertEquals(v.left, v.left.toInt().toFloat(), 0f)
    }

    @Test fun monitorIsCentredAndMarginsAreOutside() {
        val v = view(1968, 2184, 1920, 1080)
        assertEquals(1968f, v.width, 0.5f)
        assertEquals((2184 - v.height) / 2, v.top, 1f)
        assertFalse(v.contains(500f, 10f))
        assertTrue(v.contains(500f, 1000f))
        assertEquals(0.5f, v.toDesktopY(1092f), 0.001f)
    }

    @Test fun keyboardSlidesTheCaretIntoViewAndBack() {
        val v = view(1968, 2184, 1968, 2184)
        v.setCovered(900f)
        assertTrue(v.reveal(0.5f, 0.95f, 100f))
        assertTrue(v.toViewY(0.95f) <= 2184 - 900 - 100 + 1f)
        assertEquals(1f, v.scale, 0f)
        v.setCovered(0f)
        assertEquals(0f, v.top, 0f)
    }

    @Test fun pinchKeepsThePointUnderTheFingers() {
        val v = view(1000, 1000, 1000, 1000)
        v.pinch(2f, 300f, 700f, 0f, 0f)
        assertEquals(0.3f, v.toDesktopX(300f), 0.001f)
        assertEquals(0.7f, v.toDesktopY(700f), 0.001f)
        v.pinch(0.1f, 0f, 0f, 0f, 0f)
        assertEquals(1f, v.zoom, 0f)
        assertEquals(0f, v.left, 0f)
    }

    @Test fun zoomedPictureLeavesNoGap() {
        val v = view(1000, 1000, 1000, 1000)
        v.pinch(3f, 500f, 500f, 5000f, -5000f)
        assertEquals(0f, v.left, 0f)
        assertEquals(-2000f, v.top, 0f)
    }
}
