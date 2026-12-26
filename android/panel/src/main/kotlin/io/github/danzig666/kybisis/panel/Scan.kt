package io.github.danzig666.kybisis.panel

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts.RequestPermission
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.lifecycle.awaitInstance
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.widthIn
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.compose.LocalLifecycleOwner
import io.github.danzig666.kybisis.readQrCode
import java.util.concurrent.Executors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.awaitCancellation

private fun isAllowed(context: Context) =
    context.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

@Composable
internal fun Scan(model: PanelModel) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    // Null while the user is asked.
    var allowed by remember { mutableStateOf(if (isAllowed(context)) true else null) }
    var works by remember { mutableStateOf(true) }
    val ask = rememberLauncherForActivityResult(RequestPermission()) { allowed = it }
    LaunchedEffect(Unit) { if (allowed == null) ask.launch(Manifest.permission.CAMERA) }
    val view = remember { PreviewView(context) }

    Text(stringResource(if (allowed == false || !works) R.string.kybisis_no_camera else R.string.kybisis_scanning))
    if (allowed == true && works) {
        AndroidView({ view }, Modifier.widthIn(max = 480.dp).aspectRatio(1f).clipToBounds())
        LaunchedEffect(owner) {
            try {
                film(context, owner, view, model::scanned)
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // Another app has the camera, or there is none that works.
                works = false
            }
        }
    }
    OutlinedButton(model::back) { Text(stringResource(R.string.kybisis_back)) }
}

/** Shows what the camera sees until this is cancelled, and gives the text of the first QR code. */
private suspend fun film(context: Context, owner: LifecycleOwner, view: PreviewView, found: (String) -> Unit) {
    val cameras = ProcessCameraProvider.awaitInstance(context)
    val thread = Executors.newSingleThreadExecutor()
    val preview = Preview.Builder().build().apply { surfaceProvider = view.surfaceProvider }
    // What came while it was looking is left out.
    val analysis = ImageAnalysis.Builder().setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST).build()
    var isFound = false
    analysis.setAnalyzer(thread) { image ->
        val text = image.use { if (isFound) null else read(it) }
        if (text != null) {
            isFound = true
            view.post { found(text) }
        }
    }
    try {
        val back = CameraSelector.DEFAULT_BACK_CAMERA
        val which = if (cameras.hasCamera(back)) back else CameraSelector.DEFAULT_FRONT_CAMERA
        cameras.bindToLifecycle(owner, which, preview, analysis)
        awaitCancellation()
    } finally {
        cameras.unbind(preview, analysis)
        analysis.clearAnalyzer()
        thread.shutdown()
    }
}

/** The first plane is the brightness. */
private fun read(image: ImageProxy): String? {
    val plane = image.planes[0]
    val light = ByteArray(plane.buffer.remaining()).also { plane.buffer.get(it) }
    return readQrCode(light, image.width.toUInt(), image.height.toUInt(), plane.rowStride.toUInt())
}
