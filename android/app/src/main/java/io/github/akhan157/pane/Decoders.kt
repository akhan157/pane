package io.github.akhan157.pane

import android.media.MediaCodecInfo.VideoCapabilities
import android.media.MediaCodecList
import android.media.MediaFormat
import android.util.Log

/** What this device can decode. [long] and [short] are the sides of the largest picture. */
data class Decoder(val codec: Int, val long: Int, val short: Int, val hardware: Boolean) {
    companion object {
        const val HEVC = 0
        const val H264 = 1

        /** For [Native.connect]: codec, long side, short side; best first. */
        fun numbers(preferH264: Boolean): IntArray {
            val list = choose(available(), preferH264)
            Log.i("Pane", "Decoders: $list")
            return list.flatMap { listOf(it.codec, it.long, it.short) }.toIntArray()
        }

        /** HEVC is sharper for the same data, but not worth decoding without the hardware for it. */
        fun choose(all: List<Decoder>, preferH264: Boolean): List<Decoder> {
            val best = all.groupBy { it.codec }.values
                .map { same -> same.maxWith(compareBy({ it.hardware }, { it.long.toLong() * it.short })) }
                .sortedBy { it.codec }
            val fast = best.filter { it.hardware }.ifEmpty { best }
            val wanted = if (preferH264) fast.filter { it.codec == H264 }.ifEmpty { fast } else fast
            // Something to try, should the device not say what it has.
            return wanted.ifEmpty { listOf(Decoder(H264, 1920, 1088, false)) }
        }

        private fun available() = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .filter { !it.isEncoder && !it.isAlias }
            .flatMap { info ->
                listOf(HEVC to MediaFormat.MIMETYPE_VIDEO_HEVC, H264 to MediaFormat.MIMETYPE_VIDEO_AVC).mapNotNull { (codec, mime) ->
                    if (mime !in info.supportedTypes) return@mapNotNull null
                    val (long, short) = info.getCapabilitiesForType(mime).videoCapabilities?.let(::largest) ?: return@mapNotNull null
                    Decoder(codec, long, short, info.isHardwareAccelerated)
                }
            }

        /** Sides that work in both directions, since the device may be turned. */
        private fun largest(can: VideoCapabilities): Pair<Int, Int>? = runCatching {
            val long = minOf(can.supportedWidths.upper, 8192)
            // A decoder that takes 1920x1080 may still say 2048 is the widest, but only for low pictures.
            listOf(long, 4096, 3840, 2560, 1920, 1280).filter { it <= long }.mapNotNull { side ->
                val short = runCatching { minOf(can.getSupportedHeightsFor(side).upper, side) }.getOrNull() ?: return@mapNotNull null
                val turned = runCatching { can.getSupportedWidthsFor(side).upper }.getOrDefault(short)
                side to minOf(short, turned)
            }.maxByOrNull { (l, s) -> usefulPixels(l, s) }
        }.getOrNull()

        /** Of a 16:9 picture that fits. */
        private fun usefulPixels(long: Int, short: Int): Long {
            val width = minOf(long, short * 16 / 9).toLong()
            return width * width
        }
    }
}
