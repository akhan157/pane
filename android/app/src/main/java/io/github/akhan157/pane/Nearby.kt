package io.github.akhan157.pane

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.net.Inet4Address

/** Finds PCs that announce themselves on the local network. Main thread only. */
class Nearby(context: Context, private val changed: (List<Offer>) -> Unit) {
    private val nsd = context.getSystemService(NsdManager::class.java)
    private val main = Handler(Looper.getMainLooper())
    private val lock = context.applicationContext.getSystemService(WifiManager::class.java)
        ?.createMulticastLock("Pane")?.apply { setReferenceCounted(false) }

    private val found = LinkedHashMap<String, Offer>()
    private val watches = HashMap<String, Any>()
    private var listener: NsdManager.DiscoveryListener? = null

    fun start() {
        if (listener != null || nsd == null) return
        runCatching { lock?.acquire() }
        val l = object : NsdManager.DiscoveryListener {
            fun current(block: () -> Unit) = main.post { if (listener === this) block() }

            override fun onServiceFound(info: NsdServiceInfo) { current { resolve(info) } }
            override fun onServiceLost(info: NsdServiceInfo) { current { lost(info.serviceName) } }
            override fun onDiscoveryStarted(type: String) = Unit
            override fun onDiscoveryStopped(type: String) = Unit
            override fun onStopDiscoveryFailed(type: String, error: Int) = Unit
            override fun onStartDiscoveryFailed(type: String, error: Int) {
                Log.w("Pane", "Cannot look for PCs: error $error")
                main.post { if (listener === this) listener = null }
            }
        }
        listener = l
        runCatching { nsd.discoverServices("_pane._udp", NsdManager.PROTOCOL_DNS_SD, l) }
            .onFailure { listener = null }
    }

    fun stop() {
        val l = listener ?: return
        listener = null
        runCatching { nsd?.stopServiceDiscovery(l) }
        for (name in watches.keys.toList()) unwatch(name)
        runCatching { lock?.release() }
        // Keeps what was found on screen: it is most likely still there after coming back.
    }

    private fun resolve(info: NsdServiceInfo) {
        val name = info.serviceName
        if (Build.VERSION.SDK_INT >= 34) {
            unwatch(name)
            val callback = object : NsdManager.ServiceInfoCallback {
                override fun onServiceUpdated(info: NsdServiceInfo) {
                    val address = info.hostAddresses.find { it is Inet4Address }
                    main.post { add(name, info, address?.hostAddress) }
                }

                override fun onServiceLost() { main.post { lost(name) } }
                override fun onServiceInfoCallbackRegistrationFailed(error: Int) = Unit
                override fun onServiceInfoCallbackUnregistered() = Unit
            }
            watches[name] = callback
            runCatching { nsd?.registerServiceInfoCallback(info, Runnable::run, callback) }
                .onFailure { watches.remove(name) }
        } else {
            @Suppress("DEPRECATION")
            nsd?.resolveService(info, object : NsdManager.ResolveListener {
                override fun onResolveFailed(info: NsdServiceInfo, error: Int) = Unit
                override fun onServiceResolved(info: NsdServiceInfo) {
                    val address = info.host?.takeIf { it is Inet4Address }?.hostAddress
                    main.post { add(name, info, address) }
                }
            })
        }
    }

    private fun unwatch(name: String) {
        val callback = watches.remove(name) ?: return
        if (Build.VERSION.SDK_INT >= 34) {
            runCatching { nsd?.unregisterServiceInfoCallback(callback as NsdManager.ServiceInfoCallback) }
        }
    }

    private fun add(name: String, info: NsdServiceInfo, address: String?) {
        fun text(key: String) = info.attributes[key]?.toString(Charsets.UTF_8)?.takeIf { it.isNotBlank() }
        val fingerprint = text("fp")?.lowercase()?.takeIf { it.length == 64 } ?: return
        address ?: return
        found[name] = Offer(text("host") ?: name, listOfNotNull(address, PcList.tailscale(text("ts"))).distinct(), info.port, fingerprint, null)
        changed(found.values.toList())
    }

    private fun lost(name: String) {
        if (found.remove(name) != null) changed(found.values.toList())
    }
}
