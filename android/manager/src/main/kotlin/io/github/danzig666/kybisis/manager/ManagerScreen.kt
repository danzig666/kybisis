package io.github.danzig666.kybisis.manager

import androidx.activity.compose.BackHandler
import androidx.annotation.DrawableRes
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LargeTopAppBar
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewmodel.compose.viewModel
import io.github.danzig666.kybisis.State
import io.github.danzig666.kybisis.panel.ConnectPanel
import io.github.danzig666.kybisis.panel.SyncPanel
import io.github.danzig666.kybisis.panel.textOf

/** An app that is being added. It stays while the phone is turned. */
internal class Adding(private val manager: Manager) : ViewModel() {
    var app by mutableStateOf<Managed?>(null)
        private set

    fun begin() {
        if (app == null) app = manager.begin()
    }

    /** The ID of the app, if it let the phone in. */
    fun end(): String? {
        val ended = app ?: return null
        app = null
        return ended.id.takeIf { manager.finish(ended) }
    }

    override fun onCleared() {
        end()
    }
}

@Composable
fun ManagerScreen(manager: Manager) {
    val adding = viewModel { Adding(manager) }
    var open by rememberSaveable { mutableStateOf<String?>(null) }
    val new = adding.app
    val app = manager.apps.find { it.id == open }
    when {
        new != null -> Add(new) { open = adding.end() }
        app != null -> OneApp(manager, app) { open = null }
        else -> Home(manager, add = adding::begin) { open = it.id }
    }
}

@Composable
private fun Picture(@DrawableRes id: Int, @StringRes label: Int? = null, modifier: Modifier = Modifier) =
    Icon(painterResource(id), label?.let { stringResource(it) }, modifier)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Home(manager: Manager, add: () -> Unit, open: (Managed) -> Unit) {
    val scroll = TopAppBarDefaults.exitUntilCollapsedScrollBehavior()
    Scaffold(
        Modifier.nestedScroll(scroll.nestedScrollConnection),
        topBar = { LargeTopAppBar({ Text(stringResource(R.string.app_name)) }, scrollBehavior = scroll) },
        floatingActionButton = {
            ExtendedFloatingActionButton(
                { Text(stringResource(R.string.add_app)) },
                // This button keeps its text from screen readers, and has them read this.
                { Picture(R.drawable.ic_add, R.string.add_app) },
                onClick = add,
            )
        },
    ) { inner ->
        if (manager.apps.isEmpty() && manager.problems.isEmpty()) Empty(Modifier.padding(inner)) else LazyColumn(
            Modifier.fillMaxSize().padding(inner),
            // The last card can move out from under the button.
            contentPadding = PaddingValues(16.dp, 8.dp, 16.dp, 104.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            items(manager.problems) { Text(stringResource(R.string.broken, it), color = MaterialTheme.colorScheme.error) }
            for ((server, apps) in manager.apps.groupBy { it.server }) {
                item(server) {
                    Text(
                        server,
                        Modifier.padding(start = 16.dp, top = 16.dp).semantics { heading() },
                        color = MaterialTheme.colorScheme.primary,
                        style = MaterialTheme.typography.titleSmall,
                    )
                }
                items(apps, key = { it.id }) { AppCard(it) { open(it) } }
            }
        }
    }
}

/** What to do is all there is to say. */
@Composable
private fun Empty(modifier: Modifier) = Column(
    modifier.fillMaxSize().padding(32.dp),
    Arrangement.spacedBy(16.dp, Alignment.CenterVertically),
    Alignment.CenterHorizontally,
) {
    Surface(Modifier.size(96.dp), CircleShape, MaterialTheme.colorScheme.primaryContainer) {
        Picture(R.drawable.ic_devices, modifier = Modifier.padding(24.dp))
    }
    Text(stringResource(R.string.empty), style = MaterialTheme.typography.titleLarge, textAlign = TextAlign.Center)
    Text(
        stringResource(R.string.empty_help),
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        textAlign = TextAlign.Center,
    )
}

private val BAD = setOf(State.REMOVED, State.FULL, State.STORAGE, State.FAILING, State.CLOCK, State.RESTORED)

@Composable
private fun AppCard(app: Managed, open: () -> Unit) {
    val changes by app.sync.changes.collectAsState()
    val (status, others) = remember(changes) {
        app.sync.kybisis.status() to app.sync.kybisis.devices().filter { !it.isThis }.map { it.name }.filter { it.isNotEmpty() }
    }
    val colors = MaterialTheme.colorScheme
    Card(open, colors = CardDefaults.cardColors(colors.surfaceContainerHigh)) {
        ListItem(
            headlineContent = { Text(app.name, style = MaterialTheme.typography.titleMedium) },
            supportingContent = {
                Column {
                    if (others.isNotEmpty()) Text(others.joinToString(), maxLines = 1, overflow = TextOverflow.Ellipsis)
                    Text(stringResource(textOf(status.state)), color = if (status.state in BAD) colors.error else Color.Unspecified)
                }
            },
            leadingContent = {
                Surface(Modifier.size(48.dp).clearAndSetSemantics {}, CircleShape, colors.primaryContainer) {
                    Box(contentAlignment = Alignment.Center) {
                        Text(app.name.take(1).uppercase(), style = MaterialTheme.typography.titleLarge)
                    }
                }
            },
            colors = ListItemDefaults.colors(containerColor = Color.Transparent),
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun Below(title: String, @DrawableRes icon: Int, back: () -> Unit, content: @Composable () -> Unit) = Scaffold(
    topBar = {
        TopAppBar(
            { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
            navigationIcon = { IconButton(back) { Picture(icon, R.string.all_apps) } },
        )
    },
) { inner -> Box(Modifier.padding(inner)) { content() } }

@Composable
private fun Add(app: Managed, end: () -> Unit) =
    Below(stringResource(R.string.add_app), R.drawable.ic_close, end) { ConnectPanel(app.sync, app.id, end) }

@Composable
private fun OneApp(manager: Manager, app: Managed, back: () -> Unit) {
    BackHandler(onBack = back)
    val changes by app.sync.changes.collectAsState()
    LaunchedEffect(changes) {
        // The user disconnected this phone from it.
        if (!manager.isIn(app)) {
            back()
            manager.forget(app)
        }
    }
    // The screens inside have their own way back, which counts first.
    Below(app.name, R.drawable.ic_back, back) { SyncPanel(app.sync, id = "one ${app.id}", isManager = true) }
}
