package io.github.akhan157.pane

import android.Manifest
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.net.toUri
import io.github.akhan157.pane.ui.Home
import io.github.akhan157.pane.ui.HomeActions
import io.github.akhan157.pane.ui.LicensesPage
import io.github.akhan157.pane.ui.PaneTheme
import io.github.akhan157.pane.ui.ScanPage
import io.github.akhan157.pane.ui.SettingsPage

private const val NO_CAMERA = "Point the camera app at the code, or paste the link."

class MainActivity : ComponentActivity(), HomeActions {
    private lateinit var store: PcStore
    private lateinit var settingsStore: SettingsStore
    private lateinit var search: Nearby
    private lateinit var updates: Updates
    private val askForCamera = registerForActivityResult(ActivityResultContracts.RequestPermission()) { allowed ->
        if (allowed) scanning = true else say("Pane may not use the camera. $NO_CAMERA")
    }

    private var pcs by mutableStateOf(emptyList<Pc>())
    private var nearby by mutableStateOf(emptyList<Offer>())
    private var settings by mutableStateOf(Settings())
    private var inSettings by mutableStateOf(false)
    private var newVersion by mutableStateOf<String?>(null)
    private var scanning by mutableStateOf(false)
    private var inLicenses by mutableStateOf(false)
    /** From outside the app, so it is not trusted before the user says so. */
    private var offered by mutableStateOf<Offer?>(null)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // Some launchers put a second home screen on top instead of returning to the open desktop.
        if (!isTaskRoot && intent.action == Intent.ACTION_MAIN && intent.hasCategory(Intent.CATEGORY_LAUNCHER)) {
            return finish()
        }
        enableEdgeToEdge()
        store = PcStore(this)
        settingsStore = SettingsStore(this)
        settings = settingsStore.load()
        updates = Updates(this)
        search = Nearby(this) { offers ->
            nearby = offers
            learnAddresses(offers)
        }
        inSettings = savedInstanceState?.getBoolean("settings") ?: false
        scanning = savedInstanceState?.getBoolean("scanning") ?: false
        inLicenses = savedInstanceState?.getBoolean("licenses") ?: false
        if (savedInstanceState == null) openLink(intent)

        setContent {
            PaneTheme {
                if (scanning) {
                    BackHandler { scanning = false }
                    ScanPage(
                        found = { scanning = false; offer(it) },
                        failed = { scanning = false; say("The camera is not available. $NO_CAMERA") },
                        back = { scanning = false },
                    )
                } else if (inLicenses) {
                    BackHandler { inLicenses = false }
                    LicensesPage { inLicenses = false }
                } else if (inSettings) {
                    BackHandler { inSettings = false }
                    SettingsPage(settings, pcs.isEmpty() || pcs.any { it.modes != 1 shl Native.MODE_MIRROR }, ::change, { inLicenses = true }) { inSettings = false }
                } else {
                    Home(pcs, nearby, newVersion, { store.picture(it.fingerprint) }, this)
                }
                offered?.let { Confirm(it) }
            }
        }
    }

    @androidx.compose.runtime.Composable
    private fun Confirm(offer: Offer) {
        val other = PcList.conflict(pcs, offer)
        fun accept() {
            offered = null
            store.save(PcList.accept(store.load(), offer, other))
            store.find(offer.fingerprint)?.let(::open)
        }
        AlertDialog(
            onDismissRequest = { offered = null },
            title = { Text(if (other == null) "Add ${offer.name}?" else "Is this really ${other.name}?") },
            text = {
                Text(
                    if (other == null) "You will see and control this PC, and what you type goes to it. Only add your own."
                    else "This link has a different key than the ${other.name} you added. That is normal if you " +
                        "reinstalled Pane on it. Otherwise it may be another PC pretending to be yours."
                )
            },
            confirmButton = {
                TextButton(::accept) { Text(if (other == null) "Add and connect" else "Yes, replace it") }
            },
            dismissButton = { TextButton({ offered = null }) { Text("Cancel") } },
        )
    }

    override fun onSaveInstanceState(state: Bundle) {
        super.onSaveInstanceState(state)
        state.putBoolean("settings", inSettings)
        state.putBoolean("scanning", scanning)
        state.putBoolean("licenses", inLicenses)
    }

    override fun onStart() {
        super.onStart()
        pcs = store.load()
        settings = settingsStore.load()
        search.start()
        lookForUpdate()
    }

    private fun lookForUpdate() {
        newVersion = if (settings.tellUpdates) updates.known() else null
        if (settings.tellUpdates) updates.ask { if (settings.tellUpdates) newVersion = updates.known() }
    }

    override fun onStop() {
        search.stop()
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        openLink(intent)
    }

    private fun openLink(intent: Intent) {
        if (intent.action != Intent.ACTION_VIEW) return
        offer(intent.dataString)
    }

    private fun offer(text: String?) {
        val offer = text?.let(Offer::fromLink)
        if (offer == null) say("That is not a Pane link. Open “Pair a phone” on the PC to get one.") else offered = offer
    }

    /** The router may have given a PC a new address since last time. */
    private fun learnAddresses(offers: List<Offer>) {
        val updated = pcs.map { pc ->
            val offer = offers.find { it.fingerprint == pc.fingerprint } ?: return@map pc
            pc.copy(addresses = (offer.addresses + pc.addresses).distinct().take(6), port = offer.port)
        }
        if (updated != pcs) {
            store.save(updated)
            pcs = updated
        }
    }

    private fun change(new: Settings) {
        if (settings.keepPictures && !new.keepPictures) store.deletePictures()
        settings = new
        settingsStore.save(new)
        lookForUpdate()
    }

    override fun showNewVersion() {
        val page = Intent(Intent.ACTION_VIEW, "${Updates.WEBSITE}/releases/latest".toUri())
        runCatching { startActivity(page) }.onFailure { say("There is no browser. Look at ${Updates.WEBSITE}") }
    }

    private fun say(text: String) = Toast.makeText(this, text, Toast.LENGTH_LONG).show()

    override fun open(pc: Pc) = startActivity(StreamActivity.intent(this, pc))

    override fun setMode(pc: Pc, mode: Int) {
        store.update(pc.fingerprint) { it.copy(mode = mode) }
        pcs = store.load()
    }

    override fun rename(pc: Pc, name: String) {
        store.update(pc.fingerprint) { it.copy(name = name) }
        pcs = store.load()
    }

    override fun remove(pc: Pc) {
        store.remove(pc.fingerprint)
        pcs = store.load()
    }

    override fun add(offer: Offer) {
        // Known from the network only: the PC asks its user, and both show the same code.
        if (PcList.conflict(pcs, offer) != null) {
            offered = offer
            return
        }
        store.save(PcList.accept(store.load(), offer))
        store.find(offer.fingerprint)?.let(::open)
    }

    override fun scan() {
        if (checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED) scanning = true
        else askForCamera.launch(Manifest.permission.CAMERA)
    }

    override fun paste() {
        val clip = getSystemService(ClipboardManager::class.java).primaryClip
        offer(clip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(this)?.toString())
    }

    override fun settings() {
        inSettings = true
    }
}
