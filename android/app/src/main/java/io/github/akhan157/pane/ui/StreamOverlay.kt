package io.github.akhan157.pane.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.displayCutout
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import io.github.akhan157.pane.Keys
import io.github.akhan157.pane.Modifiers
import io.github.akhan157.pane.Native
import io.github.akhan157.pane.Phase
import io.github.akhan157.pane.Screen
import io.github.akhan157.pane.Settings
import io.github.akhan157.pane.StreamActivity
import io.github.akhan157.pane.StreamState
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

interface StreamActions {
    fun leave()
    fun endDesktop()
    fun retry()
    fun confirm(mine: Boolean)
    fun toggleKeyboard()
    fun showKeys(on: Boolean)
    fun choose(screen: Screen)
    fun change(settings: Settings)
    fun resetZoom()
    fun openMenu()
    fun sendFiles()
    fun tapKey(code: Int)
    fun tapModifier(code: Int)
}

/** Drawn over the desktop. While it is in use, that is one small handle and nothing else. */
@Composable
fun StreamOverlay(state: StreamState, modifiers: Modifiers, actions: StreamActions) = Box(Modifier.fillMaxSize()) {
    when (val phase = state.phase) {
        Phase.Live -> {
            Column(Modifier.align(Alignment.TopCenter), horizontalAlignment = Alignment.CenterHorizontally) {
                if (state.stats) Numbers(state)
                state.notice?.let { Strip(it, Modifier.semantics { liveRegion = LiveRegionMode.Polite }) }
            }
            if (state.keyboard || state.keys) KeyRow(state, modifiers, actions, Modifier.align(Alignment.BottomCenter))
            if (!state.menu) Handle(state, actions)
            Menu(state, actions)
        }
        Phase.Reconnecting -> {
            Box(Modifier.fillMaxSize().background(Dusk.copy(alpha = 0.6f)).block())
            Notice("Connection lost", "Trying to reach ${state.pc.name} again.") {
                TextButton(actions::leave) { Text("Leave") }
            }
        }
        Phase.Connecting -> Waiting(state) {
            Notice("Opening ${state.pc.name}", null) { TextButton(actions::leave) { Text("Cancel") } }
        }
        is Phase.Approval -> Waiting(state) {
            Notice(phase.code, "Allow this device on ${state.pc.name}, if it shows the same number.", large = true) {
                TextButton(actions::leave) { Text("Cancel") }
            }
        }
        is Phase.Unconfirmed -> Waiting(state) {
            Notice(
                if (phase.code != null) "Did your PC show ${phase.code}?" else "${state.pc.name} did not ask you",
                if (phase.code != null) "If it did not ask you, another device is pretending to be ${state.pc.name}. Nothing has been sent to it yet."
                else "That is fine if you have used it with this device before. If not, another device is pretending to be " +
                    "${state.pc.name}. Nothing has been sent to it yet.",
            ) {
                TextButton({ actions.confirm(false) }) { Text(if (phase.code != null) "No, remove it" else "Remove it") }
                Button({ actions.confirm(true) }) { Text(if (phase.code != null) "Yes, connect" else "Connect") }
            }
        }
        is Phase.Ended -> Waiting(state) {
            val (title, text) = explain(phase, state.pc.name)
            Notice(title, text) {
                TextButton(actions::leave) { Text("Back") }
                if (phase.reason != 2) Button(actions::retry) { Text(if (phase.reason == 5) "Use it here" else "Try again") }
            }
        }
    }
}

private fun explain(end: Phase.Ended, name: String): Pair<String, String> = when (end.reason) {
    1 -> "$name does not answer" to "Check that it is on and awake. Away from home, also check that Tailscale is connected on this device and on the PC."
    2 -> "This is not $name" to "Something answered at its address with a different key, so nothing was sent to it. If you reinstalled Pane on the PC, add it again."
    3 -> "$name did not let this device in" to (end.message + " ").trimStart() + "Choose Allow on the PC when it asks, or add the PC again with a new code."
    4 -> "Versions do not match" to "Install the same version of Pane on the PC and on this device."
    5 -> "In use on another device" to "$name shows its desktop on one device at a time."
    else -> "The PC stopped the picture" to end.message.ifBlank { "It gave no reason." }
}

/** Keeps touches away from the desktop underneath. */
@Composable
private fun Modifier.block() = clickable(remember { MutableInteractionSource() }, indication = null) {}

@Composable
private fun Waiting(state: StreamState, content: @Composable BoxScope.() -> Unit) = Box(Modifier.fillMaxSize().background(Dusk).block()) {
    state.backdrop?.let {
        Image(it, null, Modifier.fillMaxSize().alpha(0.32f), contentScale = ContentScale.Fit)
    }
    content()
}

@Composable
private fun BoxScope.Notice(title: String, text: String?, large: Boolean = false, buttons: @Composable () -> Unit) = Surface(
    Modifier.align(Alignment.Center).padding(24.dp).widthIn(max = 420.dp).semantics { liveRegion = LiveRegionMode.Polite },
    shape = MaterialTheme.shapes.large,
    color = MaterialTheme.colorScheme.surfaceContainer.copy(alpha = 0.96f),
) {
    Column(Modifier.padding(start = 28.dp, end = 20.dp, top = 26.dp, bottom = 14.dp)) {
        Text(title, style = if (large) MaterialTheme.typography.displayLarge else MaterialTheme.typography.headlineMedium)
        if (text != null) Explanation(text, Modifier.padding(top = 8.dp))
        Row(
            Modifier.fillMaxWidth().padding(top = 20.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
            verticalAlignment = Alignment.CenterVertically,
        ) { buttons() }
    }
}

@Composable
private fun Numbers(state: StreamState) {
    val text by produceState("") {
        while (true) {
            val (_, fps, kbps, _, _) = Native.stats()
            val latency = Native.stats()[5]
            value = "${latency / 1000} ms delay   ${fps / 10} fps   ${"%.1f".format(kbps / 1000f)} Mbit/s   ${state.route}"
            delay(500)
        }
    }
    Strip(text)
}

/** A line or two at the top. Touches go through it. */
@Composable
private fun Strip(text: String, modifier: Modifier = Modifier) = Text(
    text,
    modifier.windowInsetsPadding(WindowInsets.displayCutout).padding(8.dp).widthIn(max = 480.dp).clip(RoundedCornerShape(8.dp))
        .background(Dusk.copy(alpha = 0.78f)).padding(horizontal = 10.dp, vertical = 4.dp),
    style = MaterialTheme.typography.bodyMedium.copy(fontFeatureSettings = "tnum"),
    color = Color.White,
)

/** Keyboard and menu. Can be moved out of the way along either side. */
@Composable
private fun Handle(state: StreamState, actions: StreamActions) = BoxWithConstraints(
    Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.displayCutout).imePadding(),
) {
    var onLeft by rememberSaveable { mutableStateOf(false) }
    var height by rememberSaveable { mutableFloatStateOf(0.62f) }
    var drag by remember { mutableFloatStateOf(0f) }
    var touched by remember { mutableIntStateOf(0) }
    var faded by remember { mutableStateOf(false) }
    LaunchedEffect(touched, state.keyboard) {
        faded = false
        delay(2500)
        faded = true
    }
    val alpha by animateFloatAsState(if (faded) 0.6f else 1f, label = "handle")
    val room = constraints
    val keyRow = if (state.keyboard || state.keys) StreamActivity.KEY_ROW_DP.dp else 0.dp
    // Above a keyboard on a low screen there is no room for two buttons on top of each other.
    val flat = maxHeight - keyRow < 104.dp
    val tall = if (flat) 58.dp else 104.dp
    Surface(
        Modifier
            .align(if (onLeft) Alignment.TopStart else Alignment.TopEnd)
            .offset {
                val free = room.maxHeight - (tall + keyRow).roundToPx()
                IntOffset(drag.roundToInt(), (height * free).roundToInt().coerceAtLeast(0))
            }
            .pointerInput(onLeft, flat, keyRow) {
                detectDragGestures(
                    onDragStart = { touched++ },
                    onDragEnd = {
                        if (kotlin.math.abs(drag) > room.maxWidth / 3) onLeft = !onLeft
                        drag = 0f
                        touched++
                    },
                    onDragCancel = { drag = 0f },
                ) { change, by ->
                    change.consume()
                    drag += by.x
                    height = (height + by.y / (room.maxHeight - (tall + keyRow).toPx()).coerceAtLeast(1f)).coerceIn(0f, 1f)
                }
            }
            .padding(6.dp)
            .alpha(alpha),
        shape = RoundedCornerShape(16.dp),
        color = Slate.copy(alpha = 0.92f),
        contentColor = Color.White,
    ) {
        val buttons = @Composable {
            HandleButton(Icons.Keyboard, if (state.keyboard) "Hide keyboard" else "Show keyboard") {
                touched++
                actions.toggleKeyboard()
            }
            HandleButton(Icons.More, "Menu", actions::openMenu)
        }
        if (flat) Row { buttons() } else Column { buttons() }
    }
}

@Composable
private fun HandleButton(icon: ImageVector, name: String, onClick: () -> Unit) = Box(
    Modifier.size(width = 44.dp, height = 46.dp).clickable(role = Role.Button, onClickLabel = name, onClick = onClick),
    contentAlignment = Alignment.Center,
) { Icon(icon, name) }

@Composable
private fun BoxScope.Menu(state: StreamState, actions: StreamActions) {
    AnimatedVisibility(state.menu, enter = fadeIn(), exit = fadeOut()) {
        Box(
            Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.35f))
                .clickable(remember { MutableInteractionSource() }, indication = null, onClickLabel = "Close menu") { state.menu = false },
        )
    }
    AnimatedVisibility(
        state.menu, Modifier.align(Alignment.CenterEnd),
        enter = slideInHorizontally { it / 3 } + fadeIn(), exit = slideOutHorizontally { it / 3 } + fadeOut(),
    ) {
        Surface(
            Modifier.windowInsetsPadding(WindowInsets.displayCutout).padding(12.dp).widthIn(max = 340.dp),
            shape = MaterialTheme.shapes.large,
            color = MaterialTheme.colorScheme.surfaceContainer,
        ) {
            Column(Modifier.padding(horizontal = 20.dp)) {
                MenuContent(state, actions)
            }
        }
    }
}

@Composable
private fun ColumnScope.MenuContent(state: StreamState, actions: StreamActions) {
    var ending by remember { mutableStateOf(false) }
    if (ending) {
        Text("End this desktop?", Modifier.padding(top = 18.dp), style = MaterialTheme.typography.titleLarge)
        Explanation("Everything open in it closes. Anything not saved is lost.", Modifier.padding(top = 8.dp, bottom = 16.dp))
        MenuRow(Icons.Power, "End desktop", MaterialTheme.colorScheme.error, actions::endDesktop)
        MenuRow(Icons.Back, "Keep it") { ending = false }
        Spacer(Modifier.height(10.dp))
        return
    }
    // On a low screen this part scrolls; the way out stays in view.
    val scroll = rememberScrollState()
    val card = MaterialTheme.colorScheme.surfaceContainer
    Column(
        Modifier.weight(1f, fill = false).drawWithContent {
            drawContent()
            if (scroll.canScrollForward) {
                val top = size.height - 36.dp.toPx()
                drawRect(Brush.verticalGradient(listOf(card.copy(alpha = 0f), card), top, size.height), Offset(0f, top))
            }
        }.verticalScroll(scroll),
    ) {
        Text(state.pc.name, Modifier.padding(top = 18.dp, bottom = 14.dp), style = MaterialTheme.typography.titleLarge)

        if (state.mode == Native.MODE_MIRROR && state.screens.size > 1) {
            val shown = state.screens.find { it.name == state.screen } ?: state.screens.first()
            Choice(
                state.screens.mapIndexed { i, s -> s to if (state.screens.size > 3) "${i + 1}" else "Screen ${i + 1}" },
                shown, {
                    state.menu = false
                    actions.choose(it)
                },
                Modifier.padding(bottom = 12.dp),
            )
        }
        Choice(
            listOf(false to "Trackpad", true to "Touch"), state.settings.touchMode,
            { actions.change(state.settings.copy(touchMode = it)) },
        )
        SwitchRow("Keep Ctrl, Alt and arrows on screen", state.keys, actions::showKeys)
        SwitchRow("Sound", state.settings.sound, { actions.change(state.settings.copy(sound = it)) })
        SwitchRow("Connection numbers", state.stats, { state.stats = it })
        if (state.zoomed) MenuRow(Icons.Screen, "Show the whole screen") {
            actions.resetZoom()
            state.menu = false
        }
        if (state.canSend) MenuRow(Icons.Send, "Send files to a PC", onClick = actions::sendFiles)
    }
    HorizontalDivider(Modifier.padding(bottom = 4.dp), color = MaterialTheme.colorScheme.outlineVariant)
    MenuRow(Icons.Leave, "Disconnect", onClick = actions::leave)
    if (state.mode == Native.MODE_OWN) {
        MenuRow(Icons.Power, "End desktop", MaterialTheme.colorScheme.error) { ending = true }
    }
    Spacer(Modifier.height(10.dp))
}

@Composable
private fun MenuRow(icon: ImageVector, text: String, color: Color = MaterialTheme.colorScheme.onSurface, onClick: () -> Unit) = Row(
    Modifier.fillMaxWidth().clip(MaterialTheme.shapes.small).clickable(role = Role.Button, onClick = onClick).height(52.dp),
    verticalAlignment = Alignment.CenterVertically,
    horizontalArrangement = Arrangement.spacedBy(14.dp),
) {
    Icon(icon, null, tint = color)
    Text(text, style = MaterialTheme.typography.bodyLarge, color = color)
}

/** The keys phone keyboards lack. */
@Composable
private fun KeyRow(state: StreamState, modifiers: Modifiers, actions: StreamActions, modifier: Modifier) = Row(
    modifier.fillMaxWidth().imePadding().height(StreamActivity.KEY_ROW_DP.dp).background(Slate).block()
        .horizontalScroll(rememberScrollState()).padding(horizontal = 6.dp),
    verticalAlignment = Alignment.CenterVertically,
    horizontalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterHorizontally),
) {
    @Composable
    fun key(label: String, code: Int, icon: ImageVector? = null) = KeyCap(label, icon) { actions.tapKey(code) }

    @Composable
    fun modifier(label: String, code: Int) {
        state.modifiers // Changes whenever one of them does.
        KeyCap(label, state = modifiers.state(code)) { actions.tapModifier(code) }
    }

    key("Esc", Keys.KEY_ESC)
    key("Tab", Keys.KEY_TAB)
    modifier("Ctrl", Keys.KEY_LEFTCTRL)
    modifier("Alt", Keys.KEY_LEFTALT)
    modifier("Shift", Keys.KEY_LEFTSHIFT)
    modifier("Super", Keys.KEY_LEFTMETA)
    key("Left", Keys.KEY_LEFT, Icons.Left)
    key("Up", Keys.KEY_UP, Icons.Up)
    key("Down", Keys.KEY_DOWN, Icons.Down)
    key("Right", Keys.KEY_RIGHT, Icons.Right)
    key("Del", Keys.KEY_DELETE)
    key("Home", Keys.KEY_HOME)
    key("End", Keys.KEY_END)
    key("PgUp", Keys.KEY_PAGEUP)
    key("PgDn", Keys.KEY_PAGEDOWN)
    for (i in 1..12) key("F$i", if (i <= 10) Keys.KEY_F1 + i - 1 else Keys.KEY_F11 + i - 11)
}

@Composable
private fun KeyCap(label: String, icon: ImageVector? = null, state: Modifiers.State = Modifiers.State.UP, onClick: () -> Unit) {
    val down = state != Modifiers.State.UP
    val ink = if (down) Color(0xFF2E2003) else Color.White
    Box(
        Modifier
            .clip(RoundedCornerShape(9.dp))
            .background(if (down) Lamp else Color(0xFF3A4D5D))
            .clickable(role = Role.Button, onClick = onClick)
            .fillMaxHeight(0.8f)
            .widthIn(min = 44.dp)
            .padding(horizontal = 10.dp)
            .semantics {
                contentDescription = label
                when (state) {
                    Modifiers.State.UP -> Unit
                    Modifiers.State.ONCE -> stateDescription = "for the next key"
                    Modifiers.State.LOCKED -> stateDescription = "held down"
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        if (icon != null) Icon(icon, null, Modifier.size(20.dp), tint = ink)
        else Text(label, style = MaterialTheme.typography.labelLarge, color = ink, textAlign = TextAlign.Center)
        if (state == Modifiers.State.LOCKED) Box(
            Modifier.align(Alignment.BottomCenter).padding(bottom = 4.dp).size(width = 16.dp, height = 2.dp).background(ink),
        )
    }
}
