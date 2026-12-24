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

    private companion object {
        /** Reading it from `Native` would load the library. */
        const val Native_OWN = 2
    }
}
