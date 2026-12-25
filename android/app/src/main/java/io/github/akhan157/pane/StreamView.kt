package io.github.akhan157.pane

import android.annotation.SuppressLint
import android.content.Context
import android.graphics.Bitmap
import android.graphics.Canvas
import android.graphics.Matrix
import android.graphics.Paint
import android.os.SystemClock
import android.text.Editable
import android.text.InputType
import android.text.Selection
import android.text.SpannableStringBuilder
import android.view.Choreographer
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.PointerIcon
import android.view.Surface
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import java.nio.ByteBuffer
import kotlin.math.max
import kotlin.math.roundToInt

/** The desktop's picture and cursor, and everything that types, points or scrolls on it. */
@SuppressLint("ViewConstructor")
class StreamView(context: Context, private val host: Host) : ViewGroup(context) {
    interface Host {
        /** The left button was clicked; a text field may be about to get focus. */
        fun tapped()
        /** Any input at all. */
        fun used()
    }

    private val density = resources.displayMetrics.density
    val viewport = Viewport()
    val surface = SurfaceView(context)
    private val cursor = CursorView(context)
    private val imm = context.getSystemService(InputMethodManager::class.java)
    private var frameRate = 60f

    val modifiers = Modifiers({ code, pressed -> Native.key(code, pressed) }) { modifiersChanged() }
    var modifiersChanged: () -> Unit = {}

    private var mirrored = true
    private var speed = 1f

    init {
        addView(surface)
        addView(cursor)
        isFocusable = true
        isFocusableInTouchMode = true
        defaultFocusHighlightEnabled = false
        surface.holder.addCallback(object : SurfaceHolder.Callback {
            override fun surfaceCreated(holder: SurfaceHolder) {
                holder.surface.setFrameRate(frameRate, Surface.FRAME_RATE_COMPATIBILITY_DEFAULT)
                Native.setSurface(holder.surface)
            }

            override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) = Unit
            // Returns only after the decoder has let go of it.
            override fun surfaceDestroyed(holder: SurfaceHolder) = Native.setSurface(null)
        })
    }

    // Layout

    fun setSettings(s: Settings) {
        gestures.touchMode = s.touchMode
        speed = s.pointerSpeed
        gestures.speed = speed
        if (suggestions != s.suggestions) {
            suggestions = s.suggestions
            restartTyping()
        }
    }

    fun setPicture(width: Int, height: Int, mirrored: Boolean, desktopScale: Float) {
        this.mirrored = mirrored
        gestures.desktopScale = if (mirrored) 1f else desktopScale
        viewport.setPicture(width, height)
        surface.requestLayout()
        requestLayout()
        place()
    }

    fun setArea(left: Int, top: Int, right: Int, bottom: Int) {
        viewport.setArea(left.toFloat(), top.toFloat(), (right - left).toFloat(), (bottom - top).toFloat())
        requestLayout()
        place()
    }

    /** The keyboard opened, closed or changed its height. */
    fun setCovered(height: Int) {
        val before = viewport.covered
        viewport.setCovered(height.toFloat())
        if (height > before) viewport.reveal(gestures.x, gestures.y, 96 * density)
        place()
    }

    override fun onMeasure(widthSpec: Int, heightSpec: Int) {
        setMeasuredDimension(MeasureSpec.getSize(widthSpec), MeasureSpec.getSize(heightSpec))
        surface.measure(exactly(baseWidth()), exactly(baseHeight()))
        cursor.measure(exactly(measuredWidth), exactly(measuredHeight))
    }

    override fun onLayout(changed: Boolean, l: Int, t: Int, r: Int, b: Int) {
        surface.layout(0, 0, baseWidth(), baseHeight())
        cursor.layout(0, 0, r - l, b - t)
        place()
    }

    private fun exactly(size: Int) = MeasureSpec.makeMeasureSpec(size, MeasureSpec.EXACTLY)
    private fun baseWidth() = (viewport.width / viewport.zoom).roundToInt()
    private fun baseHeight() = (viewport.height / viewport.zoom).roundToInt()

    private fun place() {
        surface.pivotX = 0f
        surface.pivotY = 0f
        surface.scaleX = viewport.zoom
        surface.scaleY = viewport.zoom
        surface.translationX = viewport.left
        surface.translationY = viewport.top
        cursor.invalidate()
    }

    fun resetZoom() {
        viewport.resetZoom()
        place()
    }

    // Cursor

    /** Positions the PC reports lag behind the finger; while it moves, only the phone's count. */
    private var movedAt = 0L

    @Volatile private var hostX = 0
    @Volatile private var hostY = 0
    @Volatile private var hostShape = 0
    @Volatile private var hostVisible = true
    private val applyHostCursor = Runnable { applyHostCursor() }

    /** From a network thread. */
    fun hostCursor(x: Int, y: Int, shape: Int, visible: Boolean) {
        hostX = x
        hostY = y
        hostShape = shape
        hostVisible = visible
        removeCallbacks(applyHostCursor)
        postOnAnimation(applyHostCursor)
    }

    private fun applyHostCursor() {
        val quiet = SystemClock.uptimeMillis() - movedAt
        cursor.show(hostShape, hostVisible || quiet < SETTLE_MS)
        if (gestures.active || quiet < SETTLE_MS) {
            removeCallbacks(applyHostCursor)
            postDelayed(applyHostCursor, SETTLE_MS)
            return
        }
        gestures.cursorAt(hostX / 65535f, hostY / 65535f)
        cursor.invalidate()
    }

    fun cursorShape(shape: Int, w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) {
        if (w <= 0 || h <= 0 || rgba.size < w * h * 4) return
        val bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888)
        bitmap.copyPixelsFromBuffer(ByteBuffer.wrap(rgba))
        cursor.add(shape, bitmap, hotX, hotY)
    }

    /** A new session numbers its cursors from the start. */
    fun forgetCursors() = cursor.clear()

    @SuppressLint("ViewConstructor")
    private inner class CursorView(context: Context) : View(context) {
        private inner class Shape(val bitmap: Bitmap, val hotX: Int, val hotY: Int)

        private val shapes = LinkedHashMap<Int, Shape>()
        private val matrix = Matrix()
        private val paint = Paint(Paint.FILTER_BITMAP_FLAG)
        private var shape = 0
        private var visible = false

        fun add(id: Int, bitmap: Bitmap, hotX: Int, hotY: Int) {
            shapes.remove(id)
            shapes[id] = Shape(bitmap, hotX, hotY)
            // Some systems have very large ones.
            while (shapes.size > 64 || (shapes.size > 1 && shapes.values.sumOf { it.bitmap.byteCount } > 8 * 1024 * 1024)) {
                shapes.remove(shapes.keys.first())
            }
            invalidate()
        }

        fun clear() {
            shapes.clear()
            visible = false
            invalidate()
        }

        fun show(shape: Int, visible: Boolean) {
            if (this.shape == shape && this.visible == visible) return
            this.shape = shape
            this.visible = visible
            invalidate()
        }

        override fun onDraw(canvas: Canvas) {
            val s = shapes[shape] ?: return
            if (!visible) return
            // A monitor squeezed onto a phone would have a cursor too small to see.
            val scale = if (mirrored) max(viewport.scale, 0.7f * density) else viewport.scale
            matrix.setTranslate(-s.hotX.toFloat(), -s.hotY.toFloat())
            matrix.postScale(scale, scale)
            matrix.postTranslate(viewport.toViewX(gestures.x), viewport.toViewY(gestures.y))
            canvas.drawBitmap(s.bitmap, matrix, paint)
        }
    }

    // Fingers

    private val ids = IntArray(10)
    private val xs = FloatArray(10)
    private val ys = FloatArray(10)
    private var pointerDirty = false

    private val gestures: Gestures = Gestures(viewport, density, object : Gestures.Output {
        override fun move(x: Float, y: Float) {
            movedAt = SystemClock.uptimeMillis()
            sendPosition(x, y)
            cursor.invalidate()
        }

        override fun button(button: Int, pressed: Boolean) = button(button, pressed, gestures.x, gestures.y)
        override fun scroll(dx: Int, dy: Int, end: Boolean) = Native.scroll(dx, dy, end)
        override fun viewportChanged() = place()
        override fun tapped() = host.tapped()
        override fun held() {
            performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
        }

        override fun timer(delayMs: Long?) {
            removeCallbacks(onTimer)
            if (delayMs != null) postDelayed(onTimer, delayMs)
        }

        override fun requestFrame() = Choreographer.getInstance().postFrameCallback(onFrame)
    })
    private val onTimer = Runnable { gestures.onTimer() }
    private val onFrame = Choreographer.FrameCallback { gestures.onFrame(it / 1_000_000) }

    private fun sendPosition(x: Float, y: Float) =
        Native.pointerMove((x * 65535).roundToInt(), (y * 65535).roundToInt())

    private fun button(button: Int, pressed: Boolean, x: Float, y: Float) {
        // The caret is somewhere else now.
        if (pressed) restartTyping() else modifiers.used()
        Native.pointerButton((x * 65535).roundToInt(), (y * 65535).roundToInt(), button, pressed)
    }

    @SuppressLint("ClickableViewAccessibility")
    override fun onTouchEvent(event: MotionEvent): Boolean {
        host.used()
        if (event.isFromSource(InputDevice.SOURCE_MOUSE)) return onMouse(event)
        val count = event.pointerCount.coerceAtMost(ids.size)
        for (i in 0 until count) {
            ids[i] = event.getPointerId(i)
            xs[i] = event.getX(i)
            ys[i] = event.getY(i)
        }
        val action = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                // Moves arrive as they are measured, not once per screen refresh.
                requestUnbufferedDispatch(event)
                Gestures.Action.DOWN
            }
            MotionEvent.ACTION_POINTER_DOWN -> Gestures.Action.DOWN
            MotionEvent.ACTION_MOVE -> Gestures.Action.MOVE
            MotionEvent.ACTION_UP, MotionEvent.ACTION_POINTER_UP -> Gestures.Action.UP
            MotionEvent.ACTION_CANCEL -> Gestures.Action.CANCEL
            else -> return true
        }
        gestures.touch(action, count, event.actionIndex.coerceAtMost(count - 1), ids, xs, ys, event.eventTime)
        return true
    }

    // Mouse

    private val pressedButtons = HashSet<Int>()

    override fun onGenericMotionEvent(event: MotionEvent): Boolean {
        if (!event.isFromSource(InputDevice.SOURCE_CLASS_POINTER)) return super.onGenericMotionEvent(event)
        host.used()
        if (event.actionMasked == MotionEvent.ACTION_SCROLL) {
            Native.scroll(
                (-event.getAxisValue(MotionEvent.AXIS_HSCROLL) * 120).roundToInt(),
                (event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 120).roundToInt(),
                false,
            )
            return true
        }
        return onMouse(event)
    }

    private fun onMouse(event: MotionEvent): Boolean {
        val (x, y) = viewport.toDesktopX(event.x) to viewport.toDesktopY(event.y)
        gestures.cursorAt(x, y)
        movedAt = SystemClock.uptimeMillis()
        when (event.actionMasked) {
            MotionEvent.ACTION_HOVER_MOVE, MotionEvent.ACTION_MOVE, MotionEvent.ACTION_HOVER_ENTER -> sendPosition(x, y)
            MotionEvent.ACTION_BUTTON_PRESS, MotionEvent.ACTION_BUTTON_RELEASE -> {
                val button = when (event.actionButton) {
                    MotionEvent.BUTTON_SECONDARY -> Native.RIGHT
                    MotionEvent.BUTTON_TERTIARY -> Native.MIDDLE
                    MotionEvent.BUTTON_BACK -> Native.BACK
                    MotionEvent.BUTTON_FORWARD -> Native.FORWARD
                    else -> Native.LEFT
                }
                val pressed = event.actionMasked == MotionEvent.ACTION_BUTTON_PRESS
                if (pressed) pressedButtons += button else pressedButtons -= button
                button(button, pressed, x, y)
            }
        }
        cursor.invalidate()
        return true
    }

    /** The PC's own cursor is drawn instead. */
    override fun onResolvePointerIcon(event: MotionEvent, pointerIndex: Int): PointerIcon =
        PointerIcon.getSystemIcon(context, PointerIcon.TYPE_NULL)

    // Keys

    private val pressedKeys = LinkedHashSet<Int>()

    fun tapKey(code: Int) {
        Native.key(code, true)
        Native.key(code, false)
        modifiers.used()
        // Arrows, Enter and the like leave the text the keyboard knows about.
        restartTyping()
    }

    fun tapModifier(code: Int) {
        // Letters typed before must not become part of the shortcut.
        restartTyping()
        modifiers.tap(code)
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        val code = Keys.fromAndroidKeyCode(keyCode) ?: return super.onKeyDown(keyCode, event)
        host.used()
        if (event.repeatCount > 0) return true // The PC repeats held keys itself.
        if (pressedKeys.add(code)) Native.key(code, true)
        mirror.reset()
        return true
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        val code = Keys.fromAndroidKeyCode(keyCode) ?: return super.onKeyUp(keyCode, event)
        if (pressedKeys.remove(code)) Native.key(code, false)
        return true
    }

    /** Nothing may stay pressed on the PC once this phone stops listening. */
    fun releaseEverything() {
        for (code in pressedKeys) Native.key(code, false)
        pressedKeys.clear()
        modifiers.releaseAll()
        for (b in pressedButtons) button(b, false, gestures.x, gestures.y)
        pressedButtons.clear()
        gestures.touch(Gestures.Action.CANCEL, 0, 0, ids, xs, ys, SystemClock.uptimeMillis())
    }

    // Typing

    private var suggestions = true
    private var purpose = 0
    private var generation = 0
    var editable = false; private set

    private val text: Editable = SpannableStringBuilder()
    private val mirror = TextMirror(object : TextMirror.Output {
        override fun edit(beforeChars: Int, beforeBytes: Int, afterChars: Int, afterBytes: Int, text: String) =
            Native.editText(generation, beforeChars, beforeBytes, afterChars, afterBytes, text)

        override fun moveCaret(chars: Int) {
            val key = if (chars > 0) Keys.KEY_RIGHT else Keys.KEY_LEFT
            repeat(kotlin.math.abs(chars)) {
                Native.key(key, true)
                Native.key(key, false)
            }
        }
    })

    fun setFocus(generation: Int, editable: Boolean, purpose: Int) {
        val moved = generation != this.generation || purpose != this.purpose
        this.generation = generation
        this.editable = editable
        this.purpose = purpose
        if (moved) restartTyping(always = true)
    }

    fun showKeyboard() {
        requestFocus()
        imm.showSoftInput(this, 0)
    }

    fun hideKeyboard() {
        imm.hideSoftInputFromWindow(windowToken, 0)
    }

    /** Text typed from here on has nothing to do with what was typed before. */
    private fun restartTyping(always: Boolean = false) {
        mirror.reset()
        if (text.isEmpty() && !always) return
        text.clear()
        imm.restartInput(this)
    }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(info: EditorInfo): InputConnection {
        val plain = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
        info.inputType = when (purpose) {
            PURPOSE_URL -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_URI
            PURPOSE_EMAIL -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS
            PURPOSE_PASSWORD -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
            PURPOSE_NUMBER -> plain
            PURPOSE_TERMINAL -> plain or InputType.TYPE_TEXT_VARIATION_VISIBLE_PASSWORD
            else -> if (suggestions) InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_AUTO_CORRECT else plain
        }
        info.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_FULLSCREEN or
            EditorInfo.IME_ACTION_NONE
        info.initialSelStart = Selection.getSelectionStart(text).coerceAtLeast(0)
        info.initialSelEnd = Selection.getSelectionEnd(text).coerceAtLeast(0)
        info.setInitialSurroundingText(text)
        return Typing()
    }

    private inner class Typing : BaseInputConnection(this, true) {
        private var batch = 0

        override fun getEditable(): Editable = text

        override fun beginBatchEdit(): Boolean {
            batch++
            return true
        }

        override fun endBatchEdit(): Boolean {
            if (batch > 0 && --batch == 0) sync()
            return batch > 0
        }

        private inline fun edit(change: () -> Boolean): Boolean {
            batch++
            val result = change()
            if (--batch == 0) sync()
            return result
        }

        private fun sync() {
            host.used()
            val now = text.toString()
            val caret = Selection.getSelectionEnd(text).coerceAtLeast(0)
            if (modifiers.any && now.isNotEmpty()) return shortcut(now)
            mirror.sync(now, caret)
            imm.updateSelection(
                this@StreamView, Selection.getSelectionStart(text).coerceAtLeast(0), caret,
                getComposingSpanStart(text), getComposingSpanEnd(text),
            )
        }

        /** Ctrl is down on the key row: "c" means Ctrl+C. */
        private fun shortcut(now: String) {
            now.last().let(Keys::asciiToEvdev)?.let { (code, shift) ->
                if (shift) Native.key(Keys.KEY_LEFTSHIFT, true)
                Native.key(code, true)
                Native.key(code, false)
                if (shift) Native.key(Keys.KEY_LEFTSHIFT, false)
            }
            modifiers.used()
            restartTyping()
        }

        override fun commitText(value: CharSequence, position: Int): Boolean {
            if (value.toString() == "\n") return enter()
            return edit { super.commitText(value, position) }
        }

        override fun setComposingText(value: CharSequence, position: Int) =
            edit { super.setComposingText(value, position) }

        override fun finishComposingText() = edit { super.finishComposingText() }
        override fun setComposingRegion(start: Int, end: Int) = edit { super.setComposingRegion(start, end) }
        override fun setSelection(start: Int, end: Int) = edit { super.setSelection(start, end) }

        override fun deleteSurroundingText(before: Int, after: Int): Boolean {
            // More than was typed here: the rest is text the phone does not know.
            val known = Selection.getSelectionStart(text).coerceAtLeast(0)
            edit { super.deleteSurroundingText(before, after) }
            repeat((before - known).coerceIn(0, 200)) { press(Keys.KEY_BACKSPACE) }
            return true
        }

        override fun deleteSurroundingTextInCodePoints(before: Int, after: Int): Boolean {
            val caret = Selection.getSelectionStart(text).coerceAtLeast(0)
            val known = Character.codePointCount(text, 0, caret)
            edit { super.deleteSurroundingTextInCodePoints(minOf(before, known), after) }
            repeat((before - known).coerceIn(0, 200)) { press(Keys.KEY_BACKSPACE) }
            return true
        }

        override fun performEditorAction(action: Int) = enter()

        private fun enter(): Boolean {
            edit { super.finishComposingText() }
            tapKey(Keys.KEY_ENTER)
            return true
        }

        private fun press(code: Int) {
            Native.key(code, true)
            Native.key(code, false)
        }

        override fun sendKeyEvent(event: KeyEvent): Boolean {
            if (event.action != KeyEvent.ACTION_DOWN) return true
            val caret = Selection.getSelectionEnd(text)
            when (event.keyCode) {
                KeyEvent.KEYCODE_DEL -> {
                    host.used()
                    val start = Selection.getSelectionStart(text)
                    if (start in 0 until caret) return edit { super.commitText("", 1) }
                    if (caret > 0 && !modifiers.any) {
                        val step = Character.charCount(Character.codePointBefore(text, caret))
                        return edit { super.deleteSurroundingText(step, 0) }
                    }
                    tapKey(Keys.KEY_BACKSPACE)
                }
                KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> enter()
                else -> {
                    val character = event.unicodeChar
                    val code = Keys.fromAndroidKeyCode(event.keyCode)
                    if (character >= 32 && !modifiers.any) {
                        commitText(String(Character.toChars(character)), 1)
                    } else if (code != null) {
                        tapKey(code)
                    }
                }
            }
            return true
        }
    }

    companion object {
        private const val SETTLE_MS = 250L

        const val PURPOSE_URL = 1
        const val PURPOSE_EMAIL = 2
        const val PURPOSE_PASSWORD = 3
        const val PURPOSE_NUMBER = 4
        const val PURPOSE_TERMINAL = 5
    }
}
