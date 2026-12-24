package io.github.akhan157.pane

import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader

/** Finds a QR code in a camera picture, at any angle. */
class QrReader {
    private val reader = QRCodeReader()
    private val hints = mapOf(DecodeHintType.TRY_HARDER to true)
    private var bytes = ByteArray(0)

    /** [luma] is the brightness of each pixel, with rows [stride] bytes apart. */
    fun read(luma: java.nio.ByteBuffer, stride: Int, width: Int, height: Int): String? {
        // The last row may end before its stride does.
        if (bytes.size != stride * height) bytes = ByteArray(stride * height)
        luma.rewind()
        luma.get(bytes, 0, minOf(luma.remaining(), bytes.size))
        val picture = PlanarYUVLuminanceSource(bytes, stride, height, 0, 0, width, height, false)
        // Light on dark, for PCs with a dark theme.
        return decode(picture) ?: decode(picture.invert())
    }

    private fun decode(picture: LuminanceSource): String? = try {
        reader.decode(BinaryBitmap(HybridBinarizer(picture)), hints).text
    } catch (_: ReaderException) {
        null
    } finally {
        reader.reset()
    }
}
