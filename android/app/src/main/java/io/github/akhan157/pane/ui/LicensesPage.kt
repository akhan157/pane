package io.github.akhan157.pane.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp

/** The text comes from scripts/licenses.py. Far too long to lay out at once. */
@Composable
fun LicensesPage(back: () -> Unit) {
    val context = LocalContext.current
    val paragraphs = remember {
        context.assets.open("licenses.txt").bufferedReader().use { it.readText() }.split("\n\n").filter { it.isNotBlank() }
    }
    LazyColumn(
        Modifier.fillMaxSize().background(MaterialTheme.colorScheme.background).padding(horizontal = 20.dp),
        contentPadding = WindowInsets.safeDrawing.asPaddingValues(),
    ) {
        item {
            Row(Modifier.padding(top = 8.dp, bottom = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                IconButton(back, Modifier.padding(end = 4.dp)) { Icon(Icons.Back, "Back") }
                Text("Licenses", style = MaterialTheme.typography.titleLarge)
            }
        }
        items(paragraphs) { paragraph ->
            val text = paragraph.trimStart('=', '\n')
            if (text.length < paragraph.length) HorizontalDivider(Modifier.padding(vertical = 16.dp))
            Text(text, Modifier.padding(bottom = 10.dp), style = MaterialTheme.typography.bodySmall)
        }
    }
}
