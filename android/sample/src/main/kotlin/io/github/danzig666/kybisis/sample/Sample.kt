package io.github.danzig666.kybisis.sample

import android.app.Application
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawingPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.PrimaryTabRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import io.github.danzig666.kybisis.Edit
import io.github.danzig666.kybisis.KybisisException
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Value
import io.github.danzig666.kybisis.panel.SyncPanel
import java.util.UUID

/** A list that several devices share. */
class SampleApp : Application() {
    override fun onCreate() {
        super.onCreate()
        Sync.start(this, app = "io.github.danzig666.kybisis.sample")
    }
}

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        val sync = Sync.current!!
        setContent {
            MaterialTheme(if (isSystemInDarkTheme()) darkColorScheme() else lightColorScheme()) {
                Surface(Modifier.fillMaxSize()) { Main(sync) }
            }
        }
    }
}

private const val NOTES = "notes"

@Composable
private fun Main(sync: Sync) {
    var tab by rememberSaveable { mutableIntStateOf(0) }
    Column(Modifier.safeDrawingPadding()) {
        PrimaryTabRow(tab) {
            Tab(tab == 0, { tab = 0 }, text = { Text("List") })
            Tab(tab == 1, { tab = 1 }, text = { Text("Sync") })
        }
        if (tab == 0) Notes(sync) else SyncPanel(sync)
    }
}

@Composable
private fun Notes(sync: Sync) {
    val changes by sync.changes.collectAsState()
    val notes = remember(changes) { sync.kybisis.list(NOTES) }
    var text by rememberSaveable { mutableStateOf("") }
    var problem by remember { mutableStateOf<String?>(null) }
    // Small edits are quick enough to wait for.
    fun edit(edit: Edit) {
        problem = try {
            sync.kybisis.edit(listOf(edit))
            null
        } catch (e: KybisisException) {
            e.message
        }
    }
    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            OutlinedTextField(text, { text = it }, Modifier.weight(1f), label = { Text("New item") }, singleLine = true)
            Button({
                edit(Edit.Put(NOTES, UUID.randomUUID().toString(), mapOf("text" to Value.Text(text.trim()))))
                if (problem == null) text = ""
            }, enabled = text.isNotBlank()) { Text("Add") }
        }
        problem?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        LazyColumn {
            items(notes, key = { it.id }) { note ->
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text((note.fields["text"] as? Value.Text)?.value.orEmpty(), Modifier.weight(1f))
                    TextButton({ edit(Edit.Delete(NOTES, note.id)) }) { Text("Remove") }
                }
            }
        }
    }
}
