package io.github.akhan157.pane

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class PcListTest {
    private val key = "a".repeat(64)
    private val desk = Pc(key, "desk", listOf("192.168.1.5"), 48990, Native_OWN, token = null, lastUsed = 5)
    private fun offer(name: String, address: String, fingerprint: String = key, token: String? = null) =
        Offer(name, listOf(address), 48990, fingerprint, token)

    @Test fun sameKeyUpdatesAddressesAndKeepsChoices() {
        val pc = PcList.accept(listOf(desk), offer("desk", "10.0.0.2", token = "t")).single()
        assertEquals(listOf("10.0.0.2", "192.168.1.5"), pc.addresses)
        assertEquals(desk.mode, pc.mode)
        assertEquals("t", pc.token)
        assertNull(PcList.conflict(listOf(desk), offer("other", "192.168.1.5")))
    }

    @Test fun differentKeyMustBeConfirmed() {
        val other = "b".repeat(64)
        assertEquals(desk, PcList.conflict(listOf(desk), offer("DESK", "1.2.3.4", other)))
        assertEquals(desk, PcList.conflict(listOf(desk), offer("x", "192.168.1.5", other)))
        assertNull(PcList.conflict(listOf(desk), offer("x", "1.2.3.4", other)))
        val replaced = PcList.accept(listOf(desk), offer("desk", "1.2.3.4", other), desk).single()
        assertEquals(other, replaced.fingerprint)
        // Addresses of the old key are not carried over.
        assertEquals(listOf("1.2.3.4"), replaced.addresses)
    }

    @Test fun listSurvivesStorage() {
        val pcs = listOf(desk, desk.copy(fingerprint = "c".repeat(64), token = "t", screen = "DP-4", modes = 1))
        assertEquals(pcs, PcList.fromJson(PcList.toJson(pcs)))
        assertEquals(emptyList<Pc>(), PcList.fromJson("broken"))
    }

    @Test fun modesThePcLacksAreNotKept() {
        assertEquals(desk, desk.offering(7))
        assertEquals(1, desk.offering(3).mode)
        assertEquals(0, desk.offering(1).mode)
        // Saved by an older version.
        val old = PcList.toJson(listOf(desk)).replace(",\"modes\":7", "")
        assertEquals(listOf(desk), PcList.fromJson(old))
        // Another key may be another system.
        val other = offer("desk", "1.2.3.4", "b".repeat(64))
        assertEquals(Pc.ALL_MODES, PcList.accept(listOf(desk.offering(1)), other, desk.offering(1)).single().modes)
    }

    @Test fun whatTheNetworkSaysIsOnlyTriedAsWell() {
        val real = offer("desk", "192.168.1.9").copy(addresses = listOf("192.168.1.9", "100.64.1.2"))
        val fakes = List(9) { offer("desk", "10.9.9.$it").copy(port = 1) }
        val tried = PcList.candidates(desk.copy(learned = listOf("192.168.1.7:48990")), fakes + real)
        assertEquals(listOf("10.9.9.0:1", "10.9.9.1:1", "10.9.9.2:1", "192.168.1.5", "192.168.1.7:48990", "100.64.1.2:48990"), tried)

        // The router gave the PC another address: found there before, it goes first.
        val moved = desk.copy(addresses = listOf("192.168.1.5", "100.64.1.2"), learned = listOf("192.168.1.9:48990", "192.168.1.8:48990"))
        assertEquals(
            listOf("192.168.1.9:48990", "10.9.9.0:1", "10.9.9.1:1", "192.168.1.5", "100.64.1.2", "192.168.1.8:48990"),
            PcList.candidates(moved, fakes + real),
        )
        assertEquals(listOf("192.168.1.5", "192.168.1.9:48990", "100.64.1.2", "192.168.1.8:48990"), PcList.candidates(moved, emptyList()))
        assertEquals(listOf("192.168.1.5"), PcList.candidates(desk, listOf(offer("desk", "10.0.0.2", "b".repeat(64)), offer("desk", "192.168.1.5"))))

        // Learned only from where the PC has proven its key, and never instead of the address it was added with.
        var pc = PcList.learn(desk, "192.168.1.9:48990", fakes + real)
        assertEquals(listOf("192.168.1.9:48990", "100.64.1.2:48990"), pc.learned)
        for (i in 0..20) pc = PcList.learn(pc, "10.9.9.$i:1", emptyList())
        assertEquals(4, pc.learned.size)
        assertEquals(desk, pc.copy(learned = emptyList()))
        assertEquals(desk, PcList.learn(desk, "192.168.1.5:48990", emptyList()))
        assertEquals(listOf(pc), PcList.fromJson(PcList.toJson(listOf(pc))))
        assertEquals(listOf(desk), PcList.fromJson(PcList.toJson(listOf(desk)).replace(",\"learned\":[]", "")))
    }

    @Test fun announcedTailscaleAddressIsNeverAName() {
        for (good in listOf("100.64.0.1", "100.127.255.254")) assertEquals(good, PcList.tailscale(good))
        for (bad in listOf(null, "", "evil.example", "100.63.0.1", "100.128.0.1", "10.0.0.1", "100.64.0", "100.64.0.256", "100.64.0.1:1", "100.64.0.٣", "100.64..1", "100.064.0.1", "100.99.0.01")) {
            assertNull(PcList.tailscale(bad))
        }
    }

    @Test fun aNewKeyIsConfirmedOnce() {
        val other = "b".repeat(64)
        assertEquals(true, desk.confirmed)
        assertEquals(false, PcList.accept(emptyList(), offer("desk", "1.2.3.4")).single().confirmed)
        assertEquals(true, PcList.accept(emptyList(), offer("desk", "1.2.3.4", token = "t")).single().confirmed)
        // In place of a PC that was in use.
        assertEquals(false, PcList.accept(listOf(desk), offer("desk", "1.2.3.4", other), desk).single().confirmed)
        assertEquals(true, PcList.accept(listOf(desk), offer("desk", "1.2.3.4")).single().confirmed)
    }

    private companion object {
        /** Reading it from `Native` would load the library. */
        const val Native_OWN = 2
    }
}
