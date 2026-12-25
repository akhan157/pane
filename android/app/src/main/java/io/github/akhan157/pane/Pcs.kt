package io.github.akhan157.pane

import android.content.Context
import androidx.core.content.edit
import org.json.JSONArray
import org.json.JSONObject
import java.io.File

/** A paired PC. Its key, not its address, is what makes it the same PC. */
data class Pc(
    val fingerprint: String,
    val name: String,
    val addresses: List<String>,
    val port: Int,
    val mode: Int = Native.MODE_MIRROR,
    /** The monitor last looked at; null for whichever the PC prefers. */
    val screen: String? = null,
    /** From a pairing link; works once. */
    val token: String? = null,
    val lastUsed: Long = 0,
    /** One bit for each mode the PC said it has. */
    val modes: Int = ALL_MODES,
    /** `address:port` where the PC was also found. Apart from [addresses], so that they cannot displace those. */
    val learned: List<String> = emptyList(),
) {
    /**
     * That the key belongs to the user's PC is known from its link or from using it before. A PC that
     * was only found on the network can be anyone's.
     */
    val confirmed get() = token != null || lastUsed > 0

    fun has(mode: Int) = modes and (1 shl mode) != 0

    /** Without the chosen mode, the PC shows what comes closest. */
    fun offering(modes: Int) = copy(modes = modes).let {
        when {
            it.has(mode) -> it
            it.has(Native.MODE_EXTRA) -> it.copy(mode = Native.MODE_EXTRA)
            else -> it.copy(mode = Native.MODE_MIRROR)
        }
    }

    companion object {
        /** Until the first connection tells. */
        const val ALL_MODES = 7
    }
}

/** A PC that a link or the network told us about, before it is saved. */
data class Offer(
    val name: String,
    val addresses: List<String>,
    val port: Int,
    val fingerprint: String,
    val token: String?,
) {
    val endpoints get() = addresses.map { "$it:$port" }

    companion object {
        fun fromLink(text: String): Offer? {
            val link = Regex("pane://\\S+", RegexOption.IGNORE_CASE).find(text)?.value ?: return null
            val fields = Native.parseLink(link) ?: return null
            val (host, port, fingerprint, name, token) = fields
            val tailscale = fields[5]
            return Offer(
                name = name.ifBlank { host },
                addresses = listOf(host, tailscale).filter { it.isNotBlank() }.distinct(),
                port = port.toInt(),
                fingerprint = fingerprint,
                token = token.ifBlank { null },
            )
        }
    }
}

object PcList {
    /** A saved PC this offer claims to be while having a different key. Must be confirmed. */
    fun conflict(pcs: List<Pc>, offer: Offer): Pc? =
        if (pcs.any { it.fingerprint == offer.fingerprint }) null
        else pcs.find { it.name.equals(offer.name, ignoreCase = true) || it.addresses.any(offer.addresses::contains) }

    /** Adds the PC, or updates how to reach it. */
    fun accept(pcs: List<Pc>, offer: Offer, replace: Pc? = null): List<Pc> {
        val known = pcs.find { it.fingerprint == offer.fingerprint }
        val pc = (known ?: replace)?.copy(
            fingerprint = offer.fingerprint,
            addresses = (offer.addresses + (known?.addresses ?: emptyList())).distinct().take(6),
            port = offer.port,
            token = offer.token ?: known?.token,
            modes = known?.modes ?: Pc.ALL_MODES,
            // Another key has to be confirmed again.
            lastUsed = known?.lastUsed ?: 0,
            learned = known?.learned ?: emptyList(),
        ) ?: Pc(offer.fingerprint, offer.name, offer.addresses, offer.port, token = offer.token)
        return listOf(pc) + pcs.filter { it != known && it != replace }
    }

    /**
     * Where to look for [pc], best first. Anyone can announce its key on the network, so what is
     * announced now is tried as well, and nothing more. Those with a port of their own are hearsay.
     */
    fun candidates(pc: Pc, announced: List<Offer>): List<String> {
        val saved = pc.addresses.map { "$it:${pc.port}" }.toSet()
        val now = announced.filter { it.fingerprint == pc.fingerprint }.flatMap { it.endpoints }.distinct() - saved
        // On the same network, which is the fastest. The PC was at some of them before.
        val near = now.filter { !onTailscale(it) }.sortedBy { it !in pc.learned }.take(MOST_ANNOUNCED)
        val (far, home) = (pc.addresses + (pc.learned - saved)).partition(::onTailscale)
        // Every address before those of Tailscale costs time away from home.
        val old = home.filter { it !in pc.addresses }.drop(1)
        return (near + (home - old.toSet()) + far + old + now.filter(::onTailscale).take(MOST_ANNOUNCED)).distinct()
    }

    private fun onTailscale(endpoint: String) = tailscale(endpoint.substringBefore(':')) != null

    /**
     * The PC has proven its key at [remote]. The Tailscale address announced from there is most likely
     * its own, for when Tailscale was installed after pairing. If not, it is only tried in vain.
     */
    fun learn(pc: Pc, remote: String, announced: List<Offer>): Pc {
        val saved = pc.addresses.map { "$it:${pc.port}" }
        val also = announced.find { it.fingerprint == pc.fingerprint && remote in it.endpoints }?.endpoints ?: emptyList()
        return pc.copy(learned = ((listOf(remote) + also + pc.learned).distinct() - saved.toSet()).take(MOST_LEARNED))
    }

    private const val MOST_ANNOUNCED = 3
    private const val MOST_LEARNED = 4

    /** The Tailscale address a PC announces, if it is one. Never a name, which would be looked up. */
    fun tailscale(text: String?): String? = text?.takeIf {
        val parts = it.split('.').map { part -> part.takeIf { p -> p.length in 1..3 && p.all { c -> c in '0'..'9' } }?.toInt() }
        parts.size == 4 && parts.all { part -> part != null && part < 256 } && parts[0] == 100 && parts[1] in 64..127 &&
            // Not 0100, which some take for 64.
            parts.joinToString(".") == it
    }

    fun toJson(pcs: List<Pc>): String = JSONArray().apply {
        for (pc in pcs) put(
            JSONObject()
                .put("fingerprint", pc.fingerprint).put("name", pc.name)
                .put("addresses", JSONArray(pc.addresses)).put("port", pc.port)
                .put("mode", pc.mode).put("screen", pc.screen ?: JSONObject.NULL)
                .put("token", pc.token ?: JSONObject.NULL).put("lastUsed", pc.lastUsed)
                .put("modes", pc.modes).put("learned", JSONArray(pc.learned))
        )
    }.toString()

    fun fromJson(json: String): List<Pc> = runCatching {
        val array = JSONArray(json)
        List(array.length()) { i ->
            val o = array.getJSONObject(i)
            val addresses = o.getJSONArray("addresses")
            Pc(
                fingerprint = o.getString("fingerprint"),
                name = o.getString("name"),
                addresses = List(addresses.length(), addresses::getString),
                port = o.getInt("port"),
                mode = o.optInt("mode"),
                screen = if (o.isNull("screen")) null else o.getString("screen"),
                token = if (o.isNull("token")) null else o.getString("token"),
                lastUsed = o.optLong("lastUsed"),
                modes = o.optInt("modes", Pc.ALL_MODES),
                learned = o.optJSONArray("learned")?.let { l -> List(l.length(), l::getString) } ?: emptyList(),
            )
        }
    }.getOrDefault(emptyList())
}

class PcStore(context: Context) {
    private val prefs = context.getSharedPreferences("pcs", Context.MODE_PRIVATE)
    private val pictures = File(context.filesDir, "pictures")

    fun load(): List<Pc> = PcList.fromJson(prefs.getString("list", null) ?: "[]").sortedByDescending { it.lastUsed }

    fun find(fingerprint: String): Pc? = load().find { it.fingerprint == fingerprint }

    fun save(pcs: List<Pc>) = prefs.edit { putString("list", PcList.toJson(pcs)) }

    fun update(fingerprint: String, change: (Pc) -> Pc) =
        save(load().map { if (it.fingerprint == fingerprint) change(it) else it })

    fun remove(fingerprint: String) {
        save(load().filter { it.fingerprint != fingerprint })
        picture(fingerprint).delete()
    }

    /** What the desktop looked like when it was last on screen. */
    fun picture(fingerprint: String): File {
        pictures.mkdirs()
        return File(pictures, "${fingerprint.take(32)}.webp")
    }

    fun deletePictures() {
        pictures.deleteRecursively()
    }
}
