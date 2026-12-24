package io.github.akhan157.pane.ui

import android.graphics.BitmapFactory
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.akhan157.pane.Native
import io.github.akhan157.pane.Offer
import io.github.akhan157.pane.Pc
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

interface HomeActions {
    fun open(pc: Pc)
    fun setMode(pc: Pc, mode: Int)
    fun rename(pc: Pc, name: String)
    fun remove(pc: Pc)
    fun add(offer: Offer)
    fun scan()
    fun showNewVersion()
    fun paste()
    fun settings()
}

/** The most recent PC fills the screen with its own desktop; everything else stays small. */
@Composable
fun Home(pcs: List<Pc>, nearby: List<Offer>, newVersion: String?, picture: (Pc) -> File, actions: HomeActions) {
    val fresh = nearby.filter { offer -> pcs.none { it.fingerprint == offer.fingerprint } }
    var adding by rememberSaveable { mutableStateOf(false) }
    var editing by remember { mutableStateOf<Pc?>(null) }
    val screen = LocalConfiguration.current
    val wide = screen.screenWidthDp >= 560 && screen.screenWidthDp > screen.screenHeightDp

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
        Column(Modifier.widthIn(max = if (wide) 1200.dp else 880.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text("Pane", Modifier.weight(1f), style = MaterialTheme.typography.titleLarge)
                if (pcs.isNotEmpty()) IconButton({ adding = true }) { Icon(Icons.Add, "Add a PC") }
                IconButton(actions::settings) { Icon(Icons.Settings, "Settings") }
            }
            if (newVersion != null) Row(Modifier.padding(top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Explanation("Pane $newVersion is out. Update this device and your PC together.", Modifier.weight(1f))
                TextButton(actions::showNewVersion) { Text("See what is new") }
            }
            Spacer(Modifier.height(12.dp))

            val main = pcs.firstOrNull()
            if (main == null) {
                Welcome(fresh, wide, actions)
            } else {
                MainPc(main, nearby.any { it.fingerprint == main.fingerprint }, picture(main), wide, actions) { editing = main }
                if (pcs.size > 1) {
                    Heading("Other PCs")
                    for (pc in pcs.drop(1)) {
                        OtherPc(pc, nearby.any { it.fingerprint == pc.fingerprint }, picture(pc), actions) { editing = pc }
                    }
                }
                if (fresh.isNotEmpty()) {
                    Heading("New on this network")
                    for (offer in fresh) NearbyPc(offer, actions)
                }
            }
        }
    }

    if (adding) AlertDialog(
        onDismissRequest = { adding = false },
        title = { Text("Add a PC") },
        text = {
            Column { WaysToAdd(actions, fresh) { adding = false } }
        },
        confirmButton = { TextButton({ adding = false }) { Text("Cancel") } },
    )
    editing?.let { pc -> EditPc(pc, actions) { editing = null } }
}

@Composable
private fun Heading(text: String) = Text(
    text, Modifier.padding(top = 36.dp, bottom = 8.dp), style = MaterialTheme.typography.titleMedium,
)

@Composable
private fun MainPc(pc: Pc, near: Boolean, file: File, wide: Boolean, actions: HomeActions, onEdit: () -> Unit) = Beside(
    wide,
    {
        Window(
            file, lit = true,
            Modifier
                .fillMaxWidth()
                .clickable(onClickLabel = "Connect", role = Role.Button) { actions.open(pc) },
        )
    },
) {
    Row(verticalAlignment = Alignment.Top) {
        Column(Modifier.weight(1f)) {
            val type = MaterialTheme.typography
            Text(pc.name, style = if (wide) type.titleLarge else type.displaySmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Status(pc, near)
        }
        IconButton(onEdit) { Icon(Icons.More, "Rename or remove ${pc.name}") }
    }
    Spacer(Modifier.height(if (wide) 12.dp else 20.dp))
    val modes = MODES.filter { pc.has(it.first) }
    if (modes.size > 1) {
        Choice(modes.map { it.first to it.second }, pc.mode, { actions.setMode(pc, it) })
        Explanation(MODES.first { it.first == pc.mode }.third, Modifier.padding(top = 10.dp, start = 4.dp, end = 4.dp))
        Spacer(Modifier.height(if (wide) 12.dp else 20.dp))
    }
    Button({ actions.open(pc) }, Modifier.fillMaxWidth().height(56.dp)) { Text("Connect") }
}

/** The picture above what belongs to it, or next to it where a screen is wider than it is high. */
@Composable
private fun Beside(wide: Boolean, picture: @Composable () -> Unit, rest: @Composable ColumnScope.() -> Unit) {
    if (wide) {
        Row(horizontalArrangement = Arrangement.spacedBy(28.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.weight(1f)) { picture() }
            Column(Modifier.weight(1f), content = rest)
        }
    } else {
        Column {
            picture()
            Spacer(Modifier.height(20.dp))
            rest()
        }
    }
}

private val MODES = listOf(
    Triple(Native.MODE_MIRROR, "PC's screen", "Shows what is on your PC's monitor."),
    Triple(Native.MODE_EXTRA, "Extra screen", "Adds this device to your PC as another monitor, in the right shape."),
    Triple(Native.MODE_OWN, "Separate desktop", "Opens a desktop of its own that nobody sees on the PC's monitor. It stays open for a while after you leave."),
)

@Composable
private fun Status(pc: Pc, near: Boolean) = Row(verticalAlignment = Alignment.CenterVertically) {
    if (near) Box(Modifier.padding(end = 8.dp).size(9.dp).clip(CircleShape).background(Color(0xFFF0A92E)))
    Explanation(if (near) "On, on this network" else lastUsed(pc.lastUsed))
}

private fun lastUsed(time: Long): String {
    if (time == 0L) return "Not used yet"
    val days = java.time.temporal.ChronoUnit.DAYS.between(
        java.time.Instant.ofEpochMilli(time).atZone(java.time.ZoneId.systemDefault()).toLocalDate(),
        java.time.LocalDate.now(),
    )
    return when (days) {
        0L -> "Last used today"
        1L -> "Last used yesterday"
        else -> "Last used $days days ago"
    }
}

@Composable
private fun OtherPc(pc: Pc, near: Boolean, file: File, actions: HomeActions, onEdit: () -> Unit) = Row(
    Modifier
        .fillMaxWidth()
        .clip(MaterialTheme.shapes.medium)
        .clickable(onClickLabel = "Connect", role = Role.Button) { actions.open(pc) }
        .padding(vertical = 8.dp),
    verticalAlignment = Alignment.CenterVertically,
    horizontalArrangement = Arrangement.spacedBy(16.dp),
) {
    Window(file, lit = near, Modifier.size(width = 104.dp, height = 66.dp), small = true)
    Column(Modifier.weight(1f)) {
        Text(pc.name, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        Status(pc, near)
    }
    IconButton(onEdit) { Icon(Icons.More, "Rename or remove ${pc.name}") }
}

@Composable
private fun NearbyPc(offer: Offer, actions: HomeActions, done: () -> Unit = {}) = Action(Icons.Screen, offer.name, "Tap, then allow this device on the PC") {
    done()
    actions.add(offer)
}

@Composable
private fun Action(icon: androidx.compose.ui.graphics.vector.ImageVector, title: String, text: String, onClick: () -> Unit) = Row(
    Modifier
        .fillMaxWidth()
        .clip(MaterialTheme.shapes.medium)
        .clickable(role = Role.Button, onClick = onClick)
        .heightIn(min = 64.dp)
        .padding(vertical = 8.dp),
    verticalAlignment = Alignment.CenterVertically,
    horizontalArrangement = Arrangement.spacedBy(16.dp),
) {
    Box(
        Modifier.size(44.dp).clip(RoundedCornerShape(10.dp)).background(MaterialTheme.colorScheme.secondaryContainer),
        contentAlignment = Alignment.Center,
    ) { Icon(icon, null, tint = MaterialTheme.colorScheme.onSecondaryContainer) }
    Column(Modifier.weight(1f)) {
        Text(title, style = MaterialTheme.typography.bodyLarge)
        Explanation(text)
    }
}

@Composable
private fun ColumnScope.WaysToAdd(actions: HomeActions, nearby: List<Offer>, done: () -> Unit = {}) {
    for (offer in nearby) NearbyPc(offer, actions, done)
    Action(Icons.Scan, "Scan a code", "Open “Pair a phone” on the PC to show one") {
        done()
        actions.scan()
    }
    Action(Icons.Paste, "Paste a link", "It starts with pane://") {
        done()
        actions.paste()
    }
}

@Composable
private fun Welcome(nearby: List<Offer>, wide: Boolean, actions: HomeActions) = Beside(
    wide, { Window(null, lit = nearby.isNotEmpty(), Modifier.fillMaxWidth()) },
) {
    Text(
        if (nearby.isEmpty()) "Add your PC" else "Found on this network",
        style = MaterialTheme.typography.displaySmall,
    )
    Explanation(
        if (nearby.isEmpty()) "It appears here when Pane is running on it and both are on the same Wi-Fi. From elsewhere, use a code or a link."
        else "Pick your PC. It will ask whether to let this device in.",
        Modifier.padding(top = 6.dp, bottom = 16.dp),
    )
    WaysToAdd(actions, nearby)
}

/** A window onto a PC: its last picture, or the glass alone. */
@Composable
fun Window(file: File?, lit: Boolean, modifier: Modifier, small: Boolean = false) {
    val picture by produceState<ImageBitmap?>(null, file, file?.lastModified()) {
        value = file?.takeIf(File::exists)?.let {
            withContext(Dispatchers.IO) { BitmapFactory.decodeFile(it.path)?.asImageBitmap() }
        }
    }
    val shape = RoundedCornerShape(if (small) 8.dp else 16.dp)
    val ratio = picture?.let { it.width.toFloat() / it.height }?.coerceIn(1.6f, 2.2f) ?: 2.2f
    Box(
        Modifier
            .clip(shape)
            .then(modifier)
            .then(if (small) Modifier else Modifier.aspectRatio(ratio))
            .background(Brush.linearGradient(if (lit) listOf(Color(0xFF2C5A76), Color(0xFFE9AE57)) else listOf(Color(0xFF22394A), Color(0xFF4A6577))))
            .border(1.dp, MaterialTheme.colorScheme.outlineVariant, shape),
    ) {
        val frame = MaterialTheme.colorScheme.background
        if (picture == null) Canvas(Modifier.fillMaxSize()) {
            val bar = size.width * 0.012f
            for (i in 1..2) drawRect(frame, Offset(size.width * i / 3 - bar / 2, 0f), Size(bar, size.height))
            drawRect(frame, Offset(0f, size.height * 0.36f), Size(size.width, bar))
        }
        picture?.let {
            Image(it, null, Modifier.fillMaxSize(), contentScale = ContentScale.Crop, alignment = Alignment.TopCenter)
        }
    }
}

@Composable
private fun EditPc(pc: Pc, actions: HomeActions, done: () -> Unit) {
    var name by rememberSaveable { mutableStateOf(pc.name) }
    var removing by rememberSaveable { mutableStateOf(false) }
    if (removing) return AlertDialog(
        onDismissRequest = done,
        title = { Text("Remove ${pc.name}?") },
        text = { Text("This device forgets how to reach it. To connect again, allow the device on the PC once more.") },
        confirmButton = { TextButton({ actions.remove(pc); done() }) { Text("Remove", color = MaterialTheme.colorScheme.error) } },
        dismissButton = { TextButton(done) { Text("Keep") } },
    )
    AlertDialog(
        onDismissRequest = done,
        title = { Text("Rename or remove") },
        text = {
            Column {
                OutlinedTextField(name, { name = it }, label = { Text("Name") }, singleLine = true)
                Explanation("Reached at ${pc.addresses.joinToString(" or ")}", Modifier.padding(top = 12.dp))
                TextButton({ removing = true }, Modifier.padding(top = 8.dp)) {
                    Text("Remove this PC", color = MaterialTheme.colorScheme.error)
                }
            }
        },
        confirmButton = {
            TextButton({ actions.rename(pc, name.trim()); done() }, enabled = name.isNotBlank()) { Text("Save") }
        },
        dismissButton = { TextButton(done) { Text("Cancel") } },
    )
}
