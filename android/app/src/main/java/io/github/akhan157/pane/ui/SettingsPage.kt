package io.github.akhan157.pane.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import io.github.akhan157.pane.BuildConfig
import io.github.akhan157.pane.Settings

/** [ownScreens]: whether any PC has more to offer than its monitors. */
@Composable
fun SettingsPage(s: Settings, ownScreens: Boolean, change: (Settings) -> Unit, licenses: () -> Unit, back: () -> Unit) {
    Column(
        Modifier
            .fillMaxSize()
            .background(MaterialTheme.colorScheme.background)
            .verticalScroll(rememberScrollState())
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .padding(horizontal = 20.dp)
            .padding(top = 8.dp, bottom = 32.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Column(Modifier.widthIn(max = 640.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                IconButton(back, Modifier.padding(end = 4.dp)) { Icon(Icons.Back, "Back") }
                Text("Settings", style = MaterialTheme.typography.titleLarge)
            }

            Group("Pointer") {
                Choice(
                    listOf(false to "Trackpad", true to "Touch"), s.touchMode,
                    { change(s.copy(touchMode = it)) },
                )
                Explanation(
                    if (s.touchMode) "Tap where you want to click. Drag to scroll. Hold, then drag to select."
                    else "The whole screen is a trackpad. Tap to click, two fingers to scroll. Hold, then drag to select.",
                    Modifier.padding(top = 10.dp, bottom = 12.dp),
                )
                if (!s.touchMode) {
                    Text("Pointer speed", style = MaterialTheme.typography.bodyLarge)
                    Slider(
                        s.pointerSpeed, { change(s.copy(pointerSpeed = it)) }, valueRange = 0.5f..2f,
                        modifier = Modifier.semantics { contentDescription = "Pointer speed" },
                    )
                }
            }
            Group("Keyboard") {
                SwitchRow(
                    "Open when I tap a text field", s.autoKeyboard, { change(s.copy(autoKeyboard = it)) },
                    "Only after a tap, never while the pointer moves.",
                )
                SwitchRow("Suggestions and autocorrect", s.suggestions, { change(s.copy(suggestions = it)) })
            }
            if (ownScreens) Group("Extra screen and separate desktop") {
                Text("Size of text and buttons", Modifier.padding(bottom = 10.dp), style = MaterialTheme.typography.bodyLarge)
                Choice(Settings.SCALES.map { it to "$it%" }, s.desktopScale, { change(s.copy(desktopScale = it)) })
                SwitchRow(
                    "Smoother motion", s.smooth, { change(s.copy(smooth = it)) },
                    "Up to 120 pictures a second instead of 60. Uses more battery and data.",
                )
            }
            Group("Sharing") {
                SwitchRow(
                    "Share the clipboard", s.shareClipboard, { change(s.copy(shareClipboard = it)) },
                    "Copy on one, paste on the other. Passwords marked as such stay where they are.",
                )
                SwitchRow("Play the PC's sound", s.sound, { change(s.copy(sound = it)) })
                SwitchRow(
                    "Show desktops on the home screen", s.keepPictures, { change(s.copy(keepPictures = it)) },
                    "Keeps the last picture of each PC on this device.",
                )
            }
            Group("If something is wrong") {
                SwitchRow(
                    "Show connection numbers", s.showStats, { change(s.copy(showStats = it)) },
                    "Delay, pictures per second and data rate, while connected.",
                )
                SwitchRow(
                    "Compatible video (H.264)", s.preferH264, { change(s.copy(preferH264 = it)) },
                    "Try this if the picture is broken or stays black. Needs more data.",
                )
            }
            Group("New versions") {
                SwitchRow(
                    "Tell me about new versions", s.tellUpdates, { change(s.copy(tellUpdates = it)) },
                    "Asks GitHub once a day, without saying anything about you.",
                )
            }
            Explanation(
                "Version ${BuildConfig.VERSION_NAME}. Free software under the GNU GPL 3.0. Nothing about you or your PC is sent to its makers.",
                Modifier.padding(top = 32.dp),
            )
            TextButton(licenses, contentPadding = PaddingValues(0.dp)) { Text("Licenses of what Pane is made of") }
        }
    }
}

@Composable
private fun Group(title: String, content: @Composable ColumnScope.() -> Unit) {
    Text(title, Modifier.padding(top = 32.dp, bottom = 10.dp), style = MaterialTheme.typography.titleMedium)
    Column(content = content)
}
