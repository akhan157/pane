package io.github.akhan157.pane

import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Surface
import java.io.File

/** The Rust client. One session at a time; events carry the session's number. */
object Native {
    const val MODE_MIRROR = 0
    const val MODE_EXTRA = 1
    const val MODE_OWN = 2

    const val LEFT = 0
    const val RIGHT = 1
    const val MIDDLE = 2
    const val BACK = 3
    const val FORWARD = 4

    /** Everything arrives on the main thread, except [cursor]. */
    interface Listener {
        /** From a network thread. Positions are 0..65535. */
        fun cursor(x: Int, y: Int, shape: Int, visible: Boolean)
        fun cursorShape(shape: Int, width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteArray)
        fun awaitingApproval(code: String)
        fun streaming(host: String, width: Int, height: Int, resumed: Boolean, screens: List<Screen>, modes: Int)
        fun reconnecting()
        fun ended(reason: Int, message: String)
        /** [notice] says why what is on the screen only takes input on the PC. */
        fun focus(generation: Int, editable: Boolean, purpose: Int, notice: String?)
        fun clipboard(text: String)
        fun clipboardImage(id: Int, mime: String)
        /** From a background thread. A file the caller deletes, or null if the image is gone. */
        fun readImage(id: Int): File?
        fun network(relayed: Boolean, label: String)
    }

    private class Current(val id: Int, val listener: Listener)

    private val main = Handler(Looper.getMainLooper())

    @Volatile
    private var current: Current? = null
    private var lastId = 0

    /** Must be called before [connect]; the result is the session's number. */
    fun begin(listener: Listener): Int {
        current = Current(++lastId, listener)
        return lastId
    }

    fun forget(id: Int) {
        if (current?.id == id) current = null
    }

    private inline fun post(id: Int, crossinline event: Listener.() -> Unit) {
        main.post { current?.takeIf { it.id == id }?.listener?.event() }
    }

    init {
        System.loadLibrary("pane_android_core")
    }

    /** `[host, port, fingerprint, name, token, Tailscale address]`, or null if it is not a Pane link. */
    @JvmStatic external fun parseLink(link: String): Array<String>?

    @JvmStatic external fun connect(
        id: Int, keyFile: String, deviceName: String, addresses: Array<String>, port: Int,
        fingerprint: String, token: String?, known: Boolean, mode: Int, width: Int, height: Int, refreshMhz: Int,
        scale: Int, output: String?, decoders: IntArray, sound: Boolean,
    ): String?

    @JvmStatic external fun disconnect(id: Int, endDesktop: Boolean)
    @JvmStatic external fun setSurface(surface: Surface?)
    @JvmStatic external fun setDisplay(
        mode: Int, width: Int, height: Int, refreshMhz: Int, scale: Int, output: String?,
    )
    @JvmStatic external fun setPaused(paused: Boolean)
    @JvmStatic external fun setSound(on: Boolean)
    @JvmStatic external fun networkChanged()
    @JvmStatic external fun pointerMove(x: Int, y: Int)
    @JvmStatic external fun pointerButton(x: Int, y: Int, button: Int, pressed: Boolean)
    @JvmStatic external fun scroll(dx120: Int, dy120: Int, gestureEnd: Boolean)
    @JvmStatic external fun key(evdev: Int, pressed: Boolean)
    @JvmStatic external fun editText(
        focusGeneration: Int, beforeChars: Int, beforeBytes: Int, afterChars: Int, afterBytes: Int,
        text: String,
    )
    @JvmStatic external fun clipboard(text: String)
    /** Announces an image. The PC asks for it with [onReadImage]. */
    @JvmStatic external fun clipboardImage(id: Int, mime: String)
    /** Gets an image of the PC into the file [path]. Blocks. */
    @JvmStatic external fun fetchImage(id: Int, path: String): Boolean

    /** `address:port` where the PC has proven its key. Null while not connected. */
    @JvmStatic external fun remote(): String?

    /** `[round trip µs, fps * 10, kbit/s, encode µs, decode µs, total latency µs]` */
    @JvmStatic external fun stats(): IntArray

    // Called by the native library.

    @JvmStatic fun onCursor(id: Int, x: Int, y: Int, shape: Int, visible: Boolean) {
        current?.takeIf { it.id == id }?.listener?.cursor(x, y, shape, visible)
    }

    @JvmStatic fun onCursorShape(id: Int, shape: Int, w: Int, h: Int, hotX: Int, hotY: Int, rgba: ByteArray) =
        post(id) { cursorShape(shape, w, h, hotX, hotY, rgba) }

    @JvmStatic fun onAwaitingApproval(id: Int, code: String) = post(id) { awaitingApproval(code) }

    @JvmStatic fun onStreaming(id: Int, host: String, w: Int, h: Int, resumed: Boolean, outputs: String, modes: Int) =
        post(id) { streaming(host, w, h, resumed, Screen.parse(outputs), modes) }

    @JvmStatic fun onReconnecting(id: Int) = post(id) { reconnecting() }

    @JvmStatic fun onEnded(id: Int, reason: Int, message: String) {
        Log.i("Pane", "Session $id ended: $reason $message")
        post(id) { ended(reason, message) }
    }

    @JvmStatic fun onFocus(id: Int, generation: Int, editable: Boolean, purpose: Int, notice: String?) =
        post(id) { focus(generation, editable, purpose, notice) }

    @JvmStatic fun onClipboard(id: Int, text: String) = post(id) { clipboard(text) }

    @JvmStatic fun onClipboardImage(id: Int, image: Int, mime: String) = post(id) { clipboardImage(image, mime) }

    @JvmStatic fun onReadImage(id: Int, image: Int): String? =
        current?.takeIf { it.id == id }?.listener?.readImage(image)?.path

    @JvmStatic fun onNetwork(id: Int, relayed: Boolean, label: String) = post(id) { network(relayed, label) }
}

/** A monitor of the PC. */
data class Screen(val name: String, val width: Int, val height: Int) {
    companion object {
        fun parse(lines: String): List<Screen> = lines.lines().mapNotNull { line ->
            val (name, w, h) = line.split('\t').takeIf { it.size == 3 } ?: return@mapNotNull null
            Screen(name, w.toIntOrNull() ?: 0, h.toIntOrNull() ?: 0)
        }
    }
}
