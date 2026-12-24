package io.github.akhan157.pane

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class UpdatesTest {
    @Test
    fun comparesNumbersNotLetters() {
        assertTrue(Updates.isNewer("0.10.0", "0.9.9"))
        assertTrue(Updates.isNewer("1.0.0", "0.9.9"))
        assertFalse(Updates.isNewer("0.3.0", "0.3.0"))
        assertFalse(Updates.isNewer("0.2.9", "0.3.0"))
        for (nonsense in listOf("", "1.0", "1.0.0.0", "1.0.0-rc1", "+9.0.0", "99999999999.0.0")) {
            assertFalse(nonsense, Updates.isNewer(nonsense, "0.3.0"))
        }
    }

    @Test
    fun onlyTakesAVersionFromARelease() {
        assertEquals("0.4.1", Updates.versionIn("${Updates.WEBSITE}/releases/tag/v0.4.1"))
        assertNull(Updates.versionIn("${Updates.WEBSITE}/releases"))
        assertNull(Updates.versionIn("${Updates.WEBSITE}/releases/tag/v1.2.3?x"))
    }
}
