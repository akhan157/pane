package io.github.akhan157.pane

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.net.Uri

/** Files go through Tailscale's own sharing screen, where the PC is chosen. */
object Files {
    fun canSend(context: Context) =
        intent(Intent.ACTION_SEND_MULTIPLE).resolveActivity(context.packageManager) != null

    fun send(context: Context, files: List<Uri>) {
        val send = if (files.size == 1) {
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, files.first())
        } else {
            intent(Intent.ACTION_SEND_MULTIPLE).putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(files))
        }
        // Lets Tailscale read exactly these files.
        send.clipData = ClipData.newRawUri(null, files.first()).apply {
            files.drop(1).forEach { addItem(ClipData.Item(it)) }
        }
        context.startActivity(send.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
    }

    private fun intent(action: String) = Intent(action).setType("*/*").setPackage("com.tailscale.ipn")
}
