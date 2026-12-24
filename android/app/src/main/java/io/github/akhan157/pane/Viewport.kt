package io.github.akhan157.pane

import kotlin.math.abs
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Where the desktop's picture sits on the phone's screen. All positions are in view pixels.
 *
 * The keyboard covers the bottom of the screen without shrinking the picture; instead the picture
 * may slide up far enough to show all of it.
 */
class Viewport {
    /** The part of the view that is not behind a camera hole. */
    var areaLeft = 0f; private set
    var areaTop = 0f; private set
    var areaWidth = 1f; private set
    var areaHeight = 1f; private set
    var covered = 0f; private set

    var pictureWidth = 1f; private set
    var pictureHeight = 1f; private set

    var zoom = 1f; private set
    var left = 0f; private set
    var top = 0f; private set

    private var fit = 1f

    /** View pixels per desktop pixel. */
    val scale get() = fit * zoom
    val width get() = pictureWidth * scale
    val height get() = pictureHeight * scale
    val zoomed get() = zoom > 1.001f

    private val visibleHeight get() = (areaHeight - covered).coerceAtLeast(1f)

    fun setArea(left: Float, top: Float, width: Float, height: Float) {
        areaLeft = left
        areaTop = top
        areaWidth = width.coerceAtLeast(1f)
        areaHeight = height.coerceAtLeast(1f)
        refit()
    }

    fun setPicture(width: Int, height: Int) {
        pictureWidth = width.coerceAtLeast(1).toFloat()
        pictureHeight = height.coerceAtLeast(1).toFloat()
        refit()
    }

    /** Height hidden behind the keyboard and the key row. */
    fun setCovered(height: Float) {
        covered = height.coerceIn(0f, areaHeight - 1f)
        clamp()
    }

    private fun refit() {
        fit = min(areaWidth / pictureWidth, areaHeight / pictureHeight)
        // Sizes are rounded to even numbers on the way to the PC. Showing pixels one to one is
        // much sharper than stretching them by a fraction of a percent.
        if (abs(fit - 1f) < 0.006f) fit = 1f
        clamp()
    }

    fun contains(x: Float, y: Float) = x >= left && y >= top && x < left + width && y < top + height

    fun toDesktopX(x: Float) = ((x - left) / width).coerceIn(0f, 1f)
    fun toDesktopY(y: Float) = ((y - top) / height).coerceIn(0f, 1f)
    fun toViewX(nx: Float) = left + nx * width
    fun toViewY(ny: Float) = top + ny * height

    /** Zooms around a point and moves by a distance, as two fingers do. */
    fun pinch(factor: Float, x: Float, y: Float, dx: Float, dy: Float) {
        val target = (zoom * factor).coerceIn(1f, MAX_ZOOM)
        val ratio = target / zoom
        left = x - (x - left) * ratio + dx
        top = y - (y - top) * ratio + dy
        zoom = target
        clamp()
    }

    fun resetZoom() {
        zoom = 1f
        clamp()
    }

    /** Moves the picture as little as possible so that a point keeps `margin` from the edges. */
    fun reveal(nx: Float, ny: Float, margin: Float): Boolean {
        val (oldLeft, oldTop) = left to top
        val mx = min(margin, areaWidth / 3)
        val my = min(margin, visibleHeight / 3)
        val x = toViewX(nx)
        val y = toViewY(ny)
        left += (areaLeft + mx - x).coerceAtLeast(0f) - (x - (areaLeft + areaWidth - mx)).coerceAtLeast(0f)
        top += (areaTop + my - y).coerceAtLeast(0f) - (y - (areaTop + visibleHeight - my)).coerceAtLeast(0f)
        clamp()
        return left != oldLeft || top != oldTop
    }

    /** The picture never leaves a gap it could fill, and is centred when it is smaller. */
    private fun clamp() {
        left = place(left, width, areaLeft, areaWidth)
        top = place(top, height, areaTop, visibleHeight)
        if (!zoomed) {
            left = left.roundToInt().toFloat()
            top = top.roundToInt().toFloat()
        }
    }

    private fun place(at: Float, size: Float, start: Float, room: Float) =
        if (size <= room + 0.5f) start + (room - size) / 2 else at.coerceIn(start + room - size, start)

    companion object {
        const val MAX_ZOOM = 5f
    }
}
