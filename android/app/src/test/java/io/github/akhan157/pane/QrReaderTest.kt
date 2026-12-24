package io.github.akhan157.pane

import com.google.zxing.BarcodeFormat
import com.google.zxing.qrcode.QRCodeWriter
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.nio.ByteBuffer
import kotlin.math.cos
import kotlin.math.sin

class QrReaderTest {
    private val link = "pane://192.168.1.20:48990?fp=${"ab".repeat(32)}&ts=100.101.102.103&name=Workshop&token=${"cd".repeat(16)}"
    private val width = 1280
    private val height = 720
    private val stride = 1344

    /** A camera's picture of a code that is held at an angle. The last row has no padding. */
    private fun picture(degrees: Double, dark: Boolean): ByteBuffer {
        val size = 480
        val code = QRCodeWriter().encode(link, BarcodeFormat.QR_CODE, size, size)
        val bytes = ByteArray(stride * (height - 1) + width)
        val (c, s) = Math.toRadians(degrees).let { cos(it) to sin(it) }
        for (y in 0 until height) for (x in 0 until width) {
            val (dx, dy) = (x - width / 2) to (y - height / 2)
            val u = (c * dx + s * dy).toInt() + size / 2
            val v = (-s * dx + c * dy).toInt() + size / 2
            val black = u in 0 until size && v in 0 until size && code.get(u, v)
            bytes[y * stride + x] = (if (black != dark) 40 else 210).toByte()
        }
        return ByteBuffer.wrap(bytes)
    }

    @Test
    fun readsPairingCodesAtAnyAngleAndInDarkThemes() {
        val reader = QrReader()
        for (dark in listOf(false, true)) for (degrees in listOf(0.0, 90.0, 180.0, 270.0, 17.0)) {
            assertEquals("$degrees $dark", link, reader.read(picture(degrees, dark), stride, width, height))
        }
    }

    @Test
    fun seesNothingWhereThereIsNothing() {
        assertNull(QrReader().read(ByteBuffer.allocate(stride * height), stride, width, height))
    }
}
