package io.github.akhan157.pane

import android.content.Context
import androidx.core.content.edit
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors
import kotlin.math.abs

/**
 * Tells when there is a new version. Once a day this asks the project's page on GitHub where its newest
 * release is, which says nothing about this device, and only while the user wants it.
 */
class Updates(private val context: Context) {
    private val prefs = context.getSharedPreferences("updates", Context.MODE_PRIVATE)
    private val worker = Executors.newSingleThreadExecutor()

    /** The number of a newer version, as far as is known without asking. */
    fun known(): String? = prefs.getString("latest", null)?.takeIf { isNewer(it, BuildConfig.VERSION_NAME) }

    /** [tell] is called on the main thread if there was an answer. */
    fun ask(tell: () -> Unit) {
        val now = System.currentTimeMillis()
        // Not "less than a day ago", or a wrong clock could stop it for years.
        if (abs(now - prefs.getLong("asked", 0)) < DAY || fromStore()) return
        prefs.edit { putLong("asked", now) }
        worker.execute {
            val latest = runCatching { newest() }.getOrNull() ?: return@execute
            prefs.edit { putString("latest", latest) }
            context.mainExecutor.execute(tell)
        }
    }

    /** A store brings updates itself. */
    private fun fromStore(): Boolean {
        val installer = runCatching { context.packageManager.getInstallSourceInfo(context.packageName).installingPackageName }
        return installer.getOrNull() in setOf("com.android.vending", "org.fdroid.fdroid")
    }

    private fun newest(): String? {
        val connection = URL("$WEBSITE/releases/latest").openConnection() as HttpURLConnection
        try {
            connection.instanceFollowRedirects = false
            connection.requestMethod = "HEAD"
            connection.connectTimeout = 15_000
            connection.readTimeout = 15_000
            // Otherwise it names the device.
            connection.setRequestProperty("User-Agent", "Pane")
            return connection.getHeaderField("Location")?.let(::versionIn)
        } finally {
            connection.disconnect()
        }
    }

    companion object {
        const val WEBSITE = "https://github.com/akhan157/pane"
        private const val DAY = 24 * 3600 * 1000L

        fun versionIn(address: String): String? =
            address.substringAfterLast("/releases/tag/v", "").takeIf { numbers(it) != null }

        fun isNewer(version: String, than: String): Boolean {
            val new = numbers(version) ?: return false
            val old = numbers(than) ?: return false
            return (0..2).firstOrNull { new[it] != old[it] }?.let { new[it] > old[it] } ?: false
        }

        private fun numbers(version: String): List<Int>? =
            Regex("(\\d{1,6})\\.(\\d{1,6})\\.(\\d{1,6})").matchEntire(version)?.groupValues?.drop(1)?.map(String::toInt)
    }
}
