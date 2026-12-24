package io.github.akhan157.pane.ui

import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.sizeIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import io.github.akhan157.pane.QrReader
import java.util.concurrent.Executors

/** Reads pairing codes with the camera. Pictures never leave memory. [found] is called once. */
@Composable
fun ScanPage(found: (String) -> Unit, failed: () -> Unit, back: () -> Unit) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    val view = remember { PreviewView(context) }
    DisposableEffect(owner) {
        val main = ContextCompat.getMainExecutor(context)
        val worker = Executors.newSingleThreadExecutor()
        val cameras = ProcessCameraProvider.getInstance(context)
        var done = false
        cameras.addListener({
            if (done) return@addListener
            try {
                val provider = cameras.get()
                val preview = Preview.Builder().build().apply { surfaceProvider = view.surfaceProvider }
                val analysis = ImageAnalysis.Builder().setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST).build()
                val reader = QrReader()
                analysis.setAnalyzer(worker) { image ->
                    val text = image.use { it.planes[0].run { reader.read(buffer, rowStride, it.width, it.height) } }
                    if (text != null) main.execute {
                        if (!done) {
                            done = true
                            found(text)
                        }
                    }
                }
                val camera = if (provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA)) CameraSelector.DEFAULT_BACK_CAMERA
                else CameraSelector.DEFAULT_FRONT_CAMERA
                provider.unbindAll()
                provider.bindToLifecycle(owner, camera, preview, analysis)
            } catch (_: Exception) {
                // No camera, or another app does not let go of it.
                done = true
                failed()
            }
        }, main)
        onDispose {
            done = true
            if (cameras.isDone) runCatching { cameras.get().unbindAll() }
            worker.shutdown()
        }
    }
    Box(Modifier.fillMaxSize().background(Color.Black)) {
        AndroidView({ view }, Modifier.fillMaxSize())
        Box(
            Modifier.align(Alignment.Center).padding(48.dp).sizeIn(maxWidth = 280.dp, maxHeight = 280.dp).aspectRatio(1f)
                .border(3.dp, Color.White, RoundedCornerShape(24.dp)),
        )
        Box(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).padding(12.dp)) {
            IconButton(back, Modifier.background(Color(0x99000000), RoundedCornerShape(50))) { Icon(Icons.Back, "Back", tint = Color.White) }
            Text(
                "Open Pane on the PC and choose “Pair a phone”",
                Modifier.align(Alignment.BottomCenter).padding(bottom = 16.dp)
                    .background(Color(0x99000000), RoundedCornerShape(12.dp)).padding(horizontal = 16.dp, vertical = 10.dp),
                color = Color.White, textAlign = TextAlign.Center, style = MaterialTheme.typography.bodyLarge,
            )
        }
    }
}
