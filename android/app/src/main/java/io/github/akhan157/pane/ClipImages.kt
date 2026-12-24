package io.github.akhan157.pane

import android.content.ClipData
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.OpenableColumns
import android.util.Log
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import kotlin.concurrent.thread

/** What the PC accepts. Anything else is converted. */
val PC_IMAGES = listOf("image/png", "image/jpeg", "image/webp")
const val MAX_IMAGE = 32L * 1024 * 1024

/** An image copied on the PC. It stays there until another app wants it or Pane is left. */
class PcImage private constructor(private val id: Int, private val file: File) {
    @Volatile
    var busy = false
        private set

    /** Blocks until it is here. Null if it cannot be fetched (any more). */
    @Synchronized
    fun get(): File? {
        if (file.exists()) return file
        busy = true
        val part = File(file.path + ".part")
        try {
            return file.takeIf { Native.fetchImage(id, part.path) && part.renameTo(file) }
        } finally {
            part.delete()
            busy = false
        }
    }

    /** While Pane still has the network, which Android takes from apps in the background. */
    fun fetchSoon() {
        thread(name = "pane-image") { get() }
    }

    companion object {
        @Volatile
        var latest: PcImage? = null
            private set

        fun folder(context: Context) = File(context.cacheDir, "clipboard")

        /** The clip that stands for the image. */
        fun offer(context: Context, id: Int, mime: String, label: String): ClipData {
            val folder = folder(context)
            folder.deleteRecursively()
            folder.mkdirs()
            val file = File(folder, "${System.currentTimeMillis()}.${mime.substringAfter('/')}")
            latest = PcImage(id, file)
            val uri = Uri.parse("content://${context.packageName}.clipboard/${file.name}")
            return ClipData(label, arrayOf(mime), ClipData.Item(uri))
        }

        /** Also one from before the app was restarted, if it had arrived. */
        fun find(context: Context, name: String): File? {
            latest?.takeIf { it.file.name == name }?.let { return it.get() }
            return folder(context).listFiles()?.find { it.name == name }
        }
    }
}

/** Hands [PcImage]s to the app that pastes them. Only reachable with the clipboard's permission. */
class ClipboardProvider : ContentProvider() {
    override fun onCreate() = true

    override fun getType(uri: Uri) = "image/" + (uri.lastPathSegment ?: "").substringAfterLast('.')

    override fun openFile(uri: Uri, mode: String): ParcelFileDescriptor {
        if (mode != "r") throw SecurityException("read only")
        val file = PcImage.find(context!!, uri.lastPathSegment ?: "")
            ?: throw FileNotFoundException("The image is not available any more")
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    /** Name only: the size would need the whole image. */
    override fun query(uri: Uri, columns: Array<String>?, s: String?, a: Array<String>?, o: String?): Cursor {
        val known = (columns ?: arrayOf(OpenableColumns.DISPLAY_NAME))
        return MatrixCursor(known).apply {
            addRow(known.map { if (it == OpenableColumns.DISPLAY_NAME) uri.lastPathSegment else null })
        }
    }

    override fun insert(uri: Uri, values: ContentValues?) = null
    override fun update(uri: Uri, values: ContentValues?, s: String?, a: Array<String>?) = 0
    override fun delete(uri: Uri, s: String?, a: Array<String>?) = 0
}

/** Copies the image at [uri] for the PC, converted if it is of a kind other than [announced]. */
fun imageForPc(context: Context, uri: Uri, announced: String): File? {
    val file = File.createTempFile("to-pc", null, context.cacheDir)
    val done = runCatching {
        file.outputStream().use { out ->
            if (context.contentResolver.getType(uri) == announced) {
                context.contentResolver.openInputStream(uri)!!.use { copyLimited(it, out) }
            } else {
                val source = ImageDecoder.createSource(context.contentResolver, uri)
                val bitmap = ImageDecoder.decodeBitmap(source) { decoder, _, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                }
                val format = if (announced == "image/jpeg") Bitmap.CompressFormat.JPEG else Bitmap.CompressFormat.PNG
                bitmap.compress(format, 92, out)
            }
        }
        file.length() in 1..MAX_IMAGE
    }.onFailure { Log.w("Pane", "Could not read the copied image", it) }.getOrDefault(false)
    if (!done) file.delete()
    return file.takeIf { done }
}

fun copyLimited(from: InputStream, to: OutputStream, limit: Long = MAX_IMAGE) {
    val buffer = ByteArray(64 * 1024)
    var total = 0L
    while (true) {
        val n = from.read(buffer)
        if (n < 0) return
        total += n
        if (total > limit) throw IOException("too large")
        to.write(buffer, 0, n)
    }
}
