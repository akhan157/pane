package io.github.akhan157.pane

import org.junit.Assert.assertEquals
import org.junit.Test

class DecodersTest {
    private fun decoder(codec: Int, long: Int, hardware: Boolean) = Decoder(codec, long, long * 9 / 16, hardware)

    @Test
    fun hardwareFirst() {
        val softHevc = decoder(Decoder.HEVC, 4096, false)
        val hevc = decoder(Decoder.HEVC, 3840, true)
        val h264 = decoder(Decoder.H264, 1920, true)
        assertEquals(listOf(hevc, h264), Decoder.choose(listOf(h264, softHevc, hevc), false))
        assertEquals(listOf(h264), Decoder.choose(listOf(h264, softHevc), false))
        assertEquals(listOf(softHevc), Decoder.choose(listOf(softHevc), false))
        assertEquals(listOf(h264), Decoder.choose(listOf(hevc, h264), true))
        assertEquals(1, Decoder.choose(emptyList(), false).size)
    }
}
