package io.github.danzig666.kybisis.manager

import android.app.Application
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalContext
import java.io.File

/** Manages the devices of several apps, on several servers. No app needs it. */
class ManagerApp : Application() {
    // Backups leave this folder out: they would make a second phone with the identity of this one.
    val manager by lazy { Manager(File(noBackupFilesDir, "apps"), Build.MODEL) }
}

class MainActivity : ComponentActivity() {
    private val manager get() = (application as ManagerApp).manager

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent { Theme { ManagerScreen(manager) } }
    }

    /** The apps look for changes whenever somebody comes back. */
    override fun onStart() {
        super.onStart()
        manager.setVisible(true)
    }

    override fun onStop() {
        super.onStop()
        if (!isChangingConfigurations) manager.setVisible(false)
    }
}

/** With the colours of the phone, where Android has them. */
@Composable
fun Theme(isDark: Boolean = isSystemInDarkTheme(), content: @Composable () -> Unit) {
    val context = LocalContext.current
    val colors = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S ->
            if (isDark) dynamicDarkColorScheme(context) else dynamicLightColorScheme(context)
        isDark -> darkColorScheme()
        else -> lightColorScheme()
    }
    MaterialTheme(colors, content = content)
}
