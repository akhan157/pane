package io.github.akhan157.pane

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.Looper
import android.os.SystemClock
import android.view.PixelCopy
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.WindowInsetsController
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.addCallback
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.ComposeView
import androidx.core.view.WindowCompat
import io.github.akhan157.pane.ui.PaneTheme
import io.github.akhan157.pane.ui.StreamActions
import io.github.akhan157.pane.ui.StreamOverlay
import java.io.File
import kotlin.math.roundToInt

sealed interface Phase {
    data object Connecting : Phase
    data class Approval(val code: String) : Phase
    data object Live : Phase
    data object Reconnecting : Phase
    /** The PC lets this device in, but is it the user's? [code] is what was shown, if it asked. */
    data class Unconfirmed(val code: String?) : Phase
    data class Ended(val reason: Int, val message: String) : Phase
}

/** What the overlay shows. Main thread only. */
class StreamState(val pc: Pc, settings: Settings) {
    var phase by mutableStateOf<Phase>(Phase.Connecting)
    var settings by mutableStateOf(settings)
    var screens by mutableStateOf(emptyList<Screen>())
    var screen by mutableStateOf(pc.screen)
    var mode by mutableIntStateOf(pc.mode)
    var menu by mutableStateOf(false)
    var keyboard by mutableStateOf(false)
    /** The key row stays without the keyboard. */
    var keys by mutableStateOf(false)
    var modifiers by mutableIntStateOf(0)
    var stats by mutableStateOf(false)
    var zoomed by mutableStateOf(false)
    var route by mutableStateOf("")
    /** Why what is on the screen only takes input on the PC. */
    var notice by mutableStateOf<String?>(null)
    /** Tailscale is installed, which carries files. */
    var canSend by mutableStateOf(false)
    var backdrop by mutableStateOf<ImageBitmap?>(null)
}

class StreamActivity : ComponentActivity(), Native.Listener, StreamActions {
    private lateinit var store: PcStore
    private lateinit var settingsStore: SettingsStore
    private lateinit var pc: Pc
    private lateinit var state: StreamState
    private lateinit var view: StreamView
    private lateinit var overlay: ComposeView

    private val main = Handler(Looper.getMainLooper())
    private var session = 0
    private var running = false
    private var confirmed = false
    private var code: String? = null
    /** Where PCs said to be when this was opened. */
    private var announced = emptyList<Offer>()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        store = PcStore(this)
        settingsStore = SettingsStore(this)
        pc = intent.getStringExtra(EXTRA_PC)?.let(store::find) ?: return finish()
        confirmed = pc.confirmed
        announced = announced(intent, pc)
        state = StreamState(pc, settingsStore.load())
        state.stats = state.settings.showStats
        loadBackdrop()

        WindowCompat.setDecorFitsSystemWindows(window, false)
        preferFastestRefresh()
        volumeControlStream = AudioManager.STREAM_MUSIC

        view = StreamView(this, object : StreamView.Host {
            override fun tapped() = this@StreamActivity.tapped()
            override fun used() = this@StreamActivity.used()
        })
        view.setSettings(state.settings)
        view.modifiersChanged = { state.modifiers++ }
        overlay = ComposeView(this).apply {
            setContent { PaneTheme(dark = true) { StreamOverlay(state, view.modifiers, this@StreamActivity) } }
        }
        val root = FrameLayout(this)
        root.addView(view, MATCH, MATCH)
        root.addView(overlay, MATCH, MATCH)
        setContentView(root)
        window.insetsController?.apply {
            hide(WindowInsets.Type.systemBars())
            systemBarsBehavior = WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        }
        root.setOnApplyWindowInsetsListener { _, insets ->
            insetsChanged(insets)
            insets
        }
        root.addOnLayoutChangeListener { _, l, t, r, b, ol, ot, or, ob ->
            if (r - l != or - ol || b - t != ob - ot) areaChanged()
        }
        view.requestFocus()

        onBackPressedDispatcher.addCallback(this) {
            when {
                state.phase !is Phase.Live -> leave()
                state.menu -> state.menu = false
                state.keys -> state.keys = false.also { updateCovered() }
                else -> openMenu()
            }
        }
    }

    // Session

    /** Starts once the size of the screen is known: a desktop may be created to match it. */
    private fun connect() {
        if (running || width == 0 || !::state.isInitialized) return
        running = true
        state.phase = Phase.Connecting
        code = null
        view.forgetCursors()
        session = Native.begin(this)
        val s = state.settings
        val error = Native.connect(
            session, File(filesDir, "identity.der").path, phoneName(this),
            PcList.candidates(pc, announced).toTypedArray(), pc.port, pc.fingerprint, pc.token, confirmed, state.mode, width, height, refreshMhz(), s.desktopScale,
            state.screen, Decoder.numbers(s.preferH264), s.sound,
        )
        if (error != null) ended(6, error)
    }

    private fun refreshMhz() = if (state.settings.smooth) 120_000 else 60_000

    private fun disconnect(endDesktop: Boolean = false) {
        if (!running) return
        running = false
        view.releaseEverything()
        Native.disconnect(session, endDesktop)
        Native.forget(session)
    }

    override fun cursor(x: Int, y: Int, shape: Int, visible: Boolean) = view.hostCursor(x, y, shape, visible)

    override fun cursorShape(shape: Int, width: Int, height: Int, hotX: Int, hotY: Int, rgba: ByteArray) =
        view.cursorShape(shape, width, height, hotX, hotY, rgba)

    override fun awaitingApproval(code: String) {
        this.code = code
        state.phase = Phase.Approval(code)
        keepScreenOn()
    }

    override fun streaming(host: String, width: Int, height: Int, resumed: Boolean, screens: List<Screen>, modes: Int) {
        val first = state.phase !is Phase.Live
        state.phase = Phase.Live
        state.screens = screens
        view.setPicture(width, height, state.mode == Native.MODE_MIRROR, state.settings.desktopScale / 100f)
        if (first) {
            keepScreenOn()
            val remote = Native.remote()
            store.update(pc.fingerprint) {
                val used = it.copy(token = null, lastUsed = System.currentTimeMillis()).offering(modes)
                if (remote == null) used else PcList.learn(used, remote, announced)
            }
            pc = pc.copy(token = null)
            shareClipboard()
        }
    }

    override fun reconnecting() {
        // Cursor numbers start over with the next connection.
        view.releaseEverything()
        view.forgetCursors()
        state.notice = null
        state.phase = Phase.Reconnecting
    }

    override fun ended(reason: Int, message: String) {
        running = false
        Native.forget(session)
        view.hideKeyboard()
        state.menu = false
        when (reason) {
            0 -> finish()
            7 -> state.phase = Phase.Unconfirmed(code)
            else -> state.phase = Phase.Ended(reason, message)
        }
        window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
    }

    override fun network(relayed: Boolean, label: String) {
        state.route = if (relayed) "through a relay" else "direct"
    }

    // Size

    private var width = 0
    private var height = 0
    private val applySize = Runnable {
        if (state.mode != Native.MODE_MIRROR) sendDisplay()
    }

    private fun sendDisplay() = Native.setDisplay(
        state.mode, width, height, refreshMhz(), state.settings.desktopScale, state.screen,
    )

    private fun areaChanged() {
        if (!::view.isInitialized) return
        val root = view.parent as View
        val hole = root.rootWindowInsets?.getInsets(WindowInsets.Type.displayCutout())
        val left = hole?.left ?: 0
        val top = hole?.top ?: 0
        val right = root.width - (hole?.right ?: 0)
        val bottom = root.height - (hole?.bottom ?: 0)
        if (right <= left || bottom <= top) return
        view.setArea(left, top, right, bottom)
        root.systemGestureExclusionRects = listOf(android.graphics.Rect(0, 0, root.width, root.height))
        // Video needs even sizes.
        val (w, h) = (right - left) / 2 * 2 to (bottom - top) / 2 * 2
        if (w == width && h == height) return
        width = w
        height = h
        if (!running && state.phase is Phase.Connecting && started) return connect()
        // Folding passes through several sizes.
        main.removeCallbacks(applySize)
        main.postDelayed(applySize, 350)
    }

    private var keyboardHeight = 0

    private fun insetsChanged(insets: WindowInsets) {
        keyboardHeight = insets.getInsets(WindowInsets.Type.ime()).bottom
        state.keyboard = keyboardHeight > 0 && insets.isVisible(WindowInsets.Type.ime())
        updateCovered()
        areaChanged()
    }

    private fun updateCovered() {
        val row = if (state.keyboard || state.keys) (KEY_ROW_DP * resources.displayMetrics.density).roundToInt() else 0
        view.setCovered((if (state.keyboard) keyboardHeight else 0) + row)
    }

    /** Shows each picture up to 8 ms sooner, even if there are only 60 of them a second. */
    private fun preferFastestRefresh() {
        val current = display?.mode ?: return
        val best = display?.supportedModes
            ?.filter { it.physicalWidth == current.physicalWidth && it.physicalHeight == current.physicalHeight }
            ?.maxByOrNull { it.refreshRate } ?: return
        window.attributes = window.attributes.apply { preferredDisplayModeId = best.modeId }
    }

    // Keyboard

    private var tappedAt = -10_000L
    private val showIfStillEditable = Runnable {
        if (view.editable && state.phase is Phase.Live) view.showKeyboard()
    }

    /** A click may focus a text field; the PC tells within a moment. */
    private fun tapped() {
        tappedAt = SystemClock.uptimeMillis()
        state.zoomed = view.viewport.zoomed
        if (!state.settings.autoKeyboard || state.keyboard) return
        main.removeCallbacks(showIfStillEditable)
        // Already in a text field: wait and see whether the click leaves it.
        if (view.editable) main.postDelayed(showIfStillEditable, 300)
    }

    override fun focus(generation: Int, editable: Boolean, purpose: Int, notice: String?) {
        state.notice = notice
        view.setFocus(generation, editable, purpose)
        if (!state.settings.autoKeyboard) return
        if (editable && !state.keyboard && SystemClock.uptimeMillis() - tappedAt < 1500) {
            main.removeCallbacks(showIfStillEditable)
            view.showKeyboard()
        }
    }

    // Clipboard

    private val clipboard by lazy { getSystemService(ClipboardManager::class.java) }
    private var clipTime = 0L
    private var lastShared: String? = null
    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener { shareClipboard() }

    private fun shareClipboard() {
        if (!state.settings.shareClipboard || state.phase !is Phase.Live || !hasWindowFocus()) return
        // Looking at the description does not make Android announce that the clipboard was read.
        val about = clipboard.primaryClipDescription ?: return
        if (about.timestamp == clipTime) return
        clipTime = about.timestamp
        val secret = "android.content.extra.IS_SENSITIVE" // ClipDescription.EXTRA_IS_SENSITIVE
        if (about.extras?.getBoolean(secret) == true || about.label == CLIP_LABEL) return
        if (!about.hasMimeType(ClipDescription.MIMETYPE_TEXT_PLAIN) && !about.hasMimeType(ClipDescription.MIMETYPE_TEXT_HTML)) {
            if (about.hasMimeType("image/*")) shareImage(about)
            return
        }
        val text = clipboard.primaryClip?.getItemAt(0)?.coerceToText(this)?.toString() ?: return
        if (text.isEmpty() || text.length > MAX_CLIP || text == lastShared) return
        lastShared = text
        Native.clipboard(text)
    }

    private class Shared(val id: Int, val mime: String, val uri: Uri)

    @Volatile
    private var sharedImage: Shared? = null
    private var nextImage = System.currentTimeMillis().toInt()

    /**
     * Only announced. It is read when something on the PC asks for it. By then Pane may not have the
     * focus, without which there is no looking at the clipboard, hence the address is kept.
     */
    private fun shareImage(about: ClipDescription) {
        // Others, such as HEIC, are converted.
        val mime = PC_IMAGES.find { about.hasMimeType(it) } ?: "image/png"
        val uri = clipboard.primaryClip?.getItemAt(0)?.uri ?: return
        val image = Shared(nextImage++, mime, uri)
        sharedImage = image
        lastShared = null
        Native.clipboardImage(image.id, mime)
    }

    override fun readImage(id: Int): File? {
        val image = sharedImage?.takeIf { it.id == id } ?: return null
        return if (state.settings.shareClipboard) imageForPc(this, image.uri, image.mime) else null
    }

    override fun clipboardImage(id: Int, mime: String) {
        if (!state.settings.shareClipboard || mime !in PC_IMAGES) return
        lastShared = null
        runCatching { clipboard.setPrimaryClip(PcImage.offer(this, id, mime, CLIP_LABEL)) }.onFailure { return }
        clipTime = clipboard.primaryClipDescription?.timestamp ?: 0
        if (!started) PcImage.latest?.fetchSoon()
    }

    override fun clipboard(text: String) {
        if (!state.settings.shareClipboard || text == lastShared) return
        // Android refuses more, and ends the app that tries.
        val done = text.length <= MAX_CLIP && runCatching { clipboard.setPrimaryClip(ClipData.newPlainText(CLIP_LABEL, text)) }.isSuccess
        if (!done) return Toast.makeText(this, "The text copied on the PC is too long for this device", Toast.LENGTH_LONG).show()
        lastShared = text
        clipTime = clipboard.primaryClipDescription?.timestamp ?: 0
    }

    // Life cycle

    private var started = false
    private val giveUp: Runnable = object : Runnable {
        override fun run() {
            if (PcImage.latest?.busy == true) main.postDelayed(this, 5_000)
            else if (running) disconnect()
        }
    }
    private val dim: Runnable = object : Runnable {
        override fun run() {
            // Watching a video counts as using it.
            val fps = Native.stats()[1] / 10
            if (running && fps >= 15) main.postDelayed(this, 60_000)
            else window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    /**
     * Follows the networks below a VPN. With Tailscale on, the default network is always the VPN, and
     * says nothing about Wi-Fi coming and going.
     */
    private val network = object : ConnectivityManager.NetworkCallback() {
        private val unmetered = mutableMapOf<Network, Boolean>()
        private var best: Network? = null

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
            unmetered[network] = !caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)
            update()
        }

        override fun onLost(network: Network) {
            unmetered.remove(network)
            update()
        }

        /** Mobile data often stays on next to Wi-Fi, without being used. */
        private fun update() {
            val now = best?.takeIf { unmetered[it] == true }
                ?: unmetered.entries.find { it.value }?.key
                ?: best?.takeIf { it in unmetered }
                ?: unmetered.keys.firstOrNull()
                ?: return
            if (best != null && best != now) Native.networkChanged()
            best = now
        }

        fun forget() = unmetered.clear()
    }
    @Suppress("DEPRECATION") // The low latency mode exists since 29, but older Wi-Fi chips ignore it.
    private val wifi by lazy {
        applicationContext.getSystemService(WifiManager::class.java)
            ?.createWifiLock(WifiManager.WIFI_MODE_FULL_LOW_LATENCY, "Pane")
            ?.apply { setReferenceCounted(false) }
    }

    override fun onStart() {
        super.onStart()
        if (!::state.isInitialized) return
        started = true
        main.removeCallbacks(giveUp)
        getSystemService(ConnectivityManager::class.java).registerNetworkCallback(
            NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build(), network, main,
        )
        clipboard.addPrimaryClipChangedListener(clipListener)
        runCatching { wifi?.acquire() }
        when {
            running -> Native.setPaused(false)
            state.phase !is Phase.Ended && state.phase !is Phase.Unconfirmed -> {
                state.phase = Phase.Connecting
                connect()
            }
        }
    }

    override fun onStop() {
        super.onStop()
        if (!started) return
        started = false
        getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(network)
        network.forget()
        clipboard.removePrimaryClipChangedListener(clipListener)
        runCatching { wifi?.release() }
        if (running && !isFinishing) {
            view.releaseEverything()
            Native.setPaused(true)
            // Probably about to be pasted, and soon there is no network to get it.
            if (clipboard.primaryClipDescription?.label == CLIP_LABEL) PcImage.latest?.fetchSoon()
            // Long enough to answer a message, short enough not to drain anything.
            main.postDelayed(giveUp, 60_000)
        }
    }

    override fun onPause() {
        if (::state.isInitialized) keepPicture()
        super.onPause()
    }

    override fun onDestroy() {
        main.removeCallbacksAndMessages(null)
        if (::state.isInitialized) disconnect()
        super.onDestroy()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (!::state.isInitialized) return
        if (hasFocus) shareClipboard() else view.releaseEverything()
    }

    /** The screen may turn off when nobody has touched it for a while. */
    private fun keepScreenOn() {
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        main.removeCallbacks(dim)
        main.postDelayed(dim, 10 * 60_000L)
    }

    private var usedAt = 0L

    private fun used() {
        val now = SystemClock.uptimeMillis()
        if (now - usedAt < 5_000) return
        usedAt = now
        keepScreenOn()
    }

    // Last picture

    private fun loadBackdrop() {
        val file = store.picture(pc.fingerprint)
        Thread {
            val bitmap = file.takeIf(File::exists)?.let { BitmapFactory.decodeFile(it.path) } ?: return@Thread
            main.post { state.backdrop = bitmap.asImageBitmap() }
        }.start()
    }

    private fun keepPicture() {
        if (!state.settings.keepPictures || state.phase !is Phase.Live) return
        val surface = view.surface.holder.surface.takeIf { it.isValid } ?: return
        val (w, h) = view.viewport.pictureWidth to view.viewport.pictureHeight
        val shrink = (1280f / maxOf(w, h)).coerceAtMost(1f)
        val bitmap = Bitmap.createBitmap(
            (w * shrink).roundToInt().coerceAtLeast(1), (h * shrink).roundToInt().coerceAtLeast(1), Bitmap.Config.ARGB_8888,
        )
        val file = store.picture(pc.fingerprint)
        val thread = HandlerThread("picture").apply { start() }
        runCatching {
            PixelCopy.request(surface, bitmap, { result ->
                if (result == PixelCopy.SUCCESS) {
                    val part = File(file.path + ".part")
                    part.outputStream().use { bitmap.compress(Bitmap.CompressFormat.WEBP_LOSSY, 82, it) }
                    part.renameTo(file)
                }
                thread.quitSafely()
            }, Handler(thread.looper))
        }.onFailure { thread.quitSafely() }
    }

    // Overlay

    override fun leave() {
        keepPicture()
        disconnect()
        finish()
    }

    override fun endDesktop() {
        disconnect(endDesktop = true)
        store.picture(pc.fingerprint).delete()
        finish()
    }

    override fun retry() {
        running = false
        connect()
    }

    override fun confirm(mine: Boolean) {
        if (mine) {
            confirmed = true
            retry()
        } else {
            store.remove(pc.fingerprint)
            finish()
        }
    }

    override fun toggleKeyboard() {
        if (state.keyboard) view.hideKeyboard() else view.showKeyboard()
    }

    override fun showKeys(on: Boolean) {
        state.keys = on
        updateCovered()
    }

    override fun choose(screen: Screen) {
        state.screen = screen.name
        store.update(pc.fingerprint) { it.copy(screen = screen.name) }
        view.resetZoom()
        sendDisplay()
    }

    override fun change(settings: Settings) {
        if (settings.sound != state.settings.sound) Native.setSound(settings.sound)
        state.settings = settings
        settingsStore.save(settings)
        view.setSettings(settings)
    }

    override fun resetZoom() {
        view.resetZoom()
        state.zoomed = false
    }

    private val pickFiles = registerForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { files ->
        if (files.isEmpty()) return@registerForActivityResult
        runCatching { Files.send(this, files) }
            .onFailure { Toast.makeText(this, "Tailscale could not be opened", Toast.LENGTH_LONG).show() }
    }

    override fun sendFiles() {
        state.menu = false
        pickFiles.launch(arrayOf("*/*"))
    }

    override fun openMenu() {
        // It would cover the lower half of the menu.
        view.hideKeyboard()
        state.canSend = Files.canSend(this)
        state.zoomed = view.viewport.zoomed
        state.menu = true
    }

    override fun tapKey(code: Int) = view.tapKey(code)

    override fun tapModifier(code: Int) = view.tapModifier(code)

    companion object {
        const val KEY_ROW_DP = 52
        private const val EXTRA_PC = "pc"
        private const val CLIP_LABEL = "Pane"
        private const val EXTRA_ANNOUNCED = "announced"
        /** Two bytes each. Android has 1 MB for everything that is on its way between apps. */
        private const val MAX_CLIP = 250_000
        private const val MATCH = ViewGroup.LayoutParams.MATCH_PARENT

        fun intent(context: Context, pc: Pc, nearby: List<Offer>): Intent {
            // PcList.candidates picks from these. The limit is for what fits into an intent.
            val same = nearby.filter { it.fingerprint == pc.fingerprint }.sortedBy { o -> o.endpoints.none { it in pc.learned } }.take(50)
            // Each as `port address address`.
            val lines = same.map { "${it.port} ${it.addresses.joinToString(" ")}" }
            return Intent(context, StreamActivity::class.java).putExtra(EXTRA_PC, pc.fingerprint)
                .putExtra(EXTRA_ANNOUNCED, lines.toTypedArray())
        }

        private fun announced(intent: Intent, pc: Pc) = intent.getStringArrayExtra(EXTRA_ANNOUNCED).orEmpty().map {
            val words = it.split(' ')
            Offer(pc.name, words.drop(1), words[0].toInt(), pc.fingerprint, null)
        }
    }
}
