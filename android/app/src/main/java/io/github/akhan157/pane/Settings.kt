package io.github.akhan157.pane

import android.content.Context
import android.provider.Settings as SystemSettings
import android.os.Build
import androidx.core.content.edit

data class Settings(
    val touchMode: Boolean = false,
    val pointerSpeed: Float = 1f,
    val autoKeyboard: Boolean = true,
    val suggestions: Boolean = true,
    val shareClipboard: Boolean = true,
    val sound: Boolean = true,
    /** Size of things on an extra screen or a separate desktop, in percent. */
    val desktopScale: Int = 175,
    val smooth: Boolean = false,
    val preferH264: Boolean = false,
    val keepPictures: Boolean = true,
    val showStats: Boolean = false,
    val tellUpdates: Boolean = true,
) {
    companion object {
        val SCALES = listOf(100, 125, 150, 175, 200, 250)
    }
}

class SettingsStore(context: Context) {
    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    fun load() = Settings().let { d ->
        Settings(
            touchMode = prefs.getBoolean("touchMode", d.touchMode),
            pointerSpeed = prefs.getFloat("pointerSpeed", d.pointerSpeed),
            autoKeyboard = prefs.getBoolean("autoKeyboard", d.autoKeyboard),
            suggestions = prefs.getBoolean("suggestions", d.suggestions),
            shareClipboard = prefs.getBoolean("shareClipboard", d.shareClipboard),
            sound = prefs.getBoolean("sound", d.sound),
            desktopScale = prefs.getInt("desktopScale", d.desktopScale),
            smooth = prefs.getBoolean("smooth", d.smooth),
            preferH264 = prefs.getBoolean("preferH264", d.preferH264),
            keepPictures = prefs.getBoolean("keepPictures", d.keepPictures),
            showStats = prefs.getBoolean("showStats", d.showStats),
            tellUpdates = prefs.getBoolean("tellUpdates", d.tellUpdates),
        )
    }

    fun save(s: Settings) = prefs.edit {
        putBoolean("touchMode", s.touchMode)
        putFloat("pointerSpeed", s.pointerSpeed)
        putBoolean("autoKeyboard", s.autoKeyboard)
        putBoolean("suggestions", s.suggestions)
        putBoolean("shareClipboard", s.shareClipboard)
        putBoolean("sound", s.sound)
        putInt("desktopScale", s.desktopScale)
        putBoolean("smooth", s.smooth)
        putBoolean("preferH264", s.preferH264)
        putBoolean("keepPictures", s.keepPictures)
        putBoolean("showStats", s.showStats)
        putBoolean("tellUpdates", s.tellUpdates)
    }
}

/** What the PC calls this phone when it asks whether to let it in. */
fun phoneName(context: Context): String =
    SystemSettings.Global.getString(context.contentResolver, SystemSettings.Global.DEVICE_NAME)
        ?.takeIf { it.isNotBlank() } ?: "${Build.MANUFACTURER} ${Build.MODEL}"
