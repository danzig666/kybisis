package io.github.danzig666.kybisis.panel

import android.app.UiModeManager
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.pm.PackageManager
import android.content.res.Configuration
import android.text.format.DateUtils
import android.text.format.Formatter
import androidx.annotation.StringRes
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.key.utf16CodePoint
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import androidx.lifecycle.viewmodel.compose.viewModel
import io.github.danzig666.kybisis.Code
import io.github.danzig666.kybisis.KybisisException
import io.github.danzig666.kybisis.Point
import io.github.danzig666.kybisis.Progress
import io.github.danzig666.kybisis.Recent
import io.github.danzig666.kybisis.State
import io.github.danzig666.kybisis.Step
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Trouble
import io.github.danzig666.kybisis.Value
import io.github.danzig666.kybisis.Why
import kotlin.math.floor

/** What to call a record in lists. By default its title, name or text. */
typealias Describe = (collection: String, id: String, fields: Map<String, Value>) -> String

/**
 * Everything a user needs to connect this app with other devices. It scrolls by itself. An app that opens
 * more than one [sync] gives each an [id] of its own. [isManager]: for a program that manages other apps. It
 * has a title of its own, and forgets an app that it was disconnected from.
 */
@Composable
fun SyncPanel(
    sync: Sync,
    modifier: Modifier = Modifier,
    id: String = "kybisis",
    isManager: Boolean = false,
    describe: Describe = ::nameOf,
) = Panel(viewModel(key = id) { PanelModel(sync, isManager) }, modifier, describe)

/**
 * Only connects [sync] with a device that shows a code. It begins with the camera, if there is one. Calls [close] at the
 * end, whether that worked or not.
 */
@Composable
fun ConnectPanel(sync: Sync, id: String, close: () -> Unit) {
    val packages = LocalContext.current.packageManager
    val model = viewModel(key = "connect $id") {
        PanelModel(sync, isManager = true).also {
            it.connect()
            if (packages.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) it.go(Screen.Scan)
        }
    }
    if (model.screen == Screen.Home) LaunchedEffect(Unit) { close() } else Panel(model, Modifier, ::nameOf)
}

@Composable
private fun Panel(model: PanelModel, modifier: Modifier, describe: Describe) {
    val remote = isRemote(LocalContext.current)
    BackHandler(enabled = model.screen != Screen.Home) { model.back() }
    // Another screen starts at its top.
    key(model.screen) {
        Column(
            modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            when (val screen = model.screen) {
                Screen.Home -> Home(model, remote)
                Screen.Another -> Another(model, remote)
                Screen.Connect -> Connect(model, remote)
                Screen.Scan -> Scan(model)
                Screen.Recovery -> Recovery(model, remote)
                Screen.Recently -> Recently(model, remote, describe)
                Screen.Points -> Points(model, remote)
                Screen.Files -> Files(model)
                is Screen.Differences -> Differences(model, screen.point, remote, describe)
                is Screen.Sure -> Sure(model, screen.question, remote)
            }
        }
    }
}

private fun nameOf(collection: String, id: String, fields: Map<String, Value>): String {
    val texts = listOf("title", "name", "text", "url").mapNotNull { (fields[it] as? Value.Text)?.value }
    return texts.firstOrNull { it.isNotBlank() }?.take(80) ?: "$collection $id"
}

/** Whether the user has arrow keys and no touchscreen, as on a television. */
private fun isRemote(context: Context): Boolean {
    val mode = context.getSystemService(UiModeManager::class.java).currentModeType
    return mode == Configuration.UI_MODE_TYPE_TELEVISION ||
        !context.packageManager.hasSystemFeature(PackageManager.FEATURE_TOUCHSCREEN)
}

// Pieces

/** With arrow keys, something has to have the focus from the beginning. */
@Composable
private fun Modifier.first(remote: Boolean): Modifier {
    if (!remote) return this
    val requester = remember { FocusRequester() }
    LaunchedEffect(requester) { requester.requestFocus() }
    return focusRequester(requester)
}

@Composable
private fun Title(text: String) =
    Text(text, Modifier.semantics { heading() }, style = MaterialTheme.typography.headlineSmall)

@Composable
private fun Dim(text: String) =
    Text(text, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)

/** Read aloud when it appears. */
@Composable
private fun News(text: String, isBad: Boolean = false) = Text(
    text,
    Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    color = if (isBad) MaterialTheme.colorScheme.error else Color.Unspecified,
)

@Composable
private fun Large(text: String) = Text(
    text,
    Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    fontFamily = FontFamily.Monospace,
    style = MaterialTheme.typography.headlineLarge,
)

@Composable
private fun Main(model: PanelModel, text: String, modifier: Modifier = Modifier, run: () -> Unit) =
    Button(run, modifier, enabled = !model.isBusy) { Text(text) }

@Composable
private fun Other(model: PanelModel, text: String, modifier: Modifier = Modifier, run: () -> Unit) =
    OutlinedButton(run, modifier, enabled = !model.isBusy) { Text(text) }

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Buttons(content: @Composable () -> Unit) =
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) { content() }

@Composable
private fun Back(model: PanelModel, modifier: Modifier = Modifier) =
    OutlinedButton(model::back, modifier) { Text(stringResource(R.string.kybisis_back)) }

@Composable
private fun Check(text: String, checked: Boolean, change: (Boolean) -> Unit) = Row(
    Modifier.fillMaxWidth().toggleable(checked, role = Role.Checkbox, onValueChange = change).padding(vertical = 8.dp),
    horizontalArrangement = Arrangement.spacedBy(12.dp),
    verticalAlignment = Alignment.CenterVertically,
) {
    Checkbox(checked, onCheckedChange = null)
    Text(text)
}

@Composable
private fun Busy(model: PanelModel) {
    if (model.isBusy) News(stringResource(R.string.kybisis_opening))
    model.problem?.let {
        val text = when (it) {
            is KybisisException.Offline -> stringResource(R.string.kybisis_trouble_offline)
            is KybisisException.Local -> "${stringResource(R.string.kybisis_trouble_failed)} ${it.reason}"
            is KybisisException.Other -> "${stringResource(R.string.kybisis_trouble_failed)} ${it.reason}"
            else -> "${stringResource(R.string.kybisis_trouble_failed)} ${it.message.orEmpty()}"
        }
        News(text, isBad = true)
    }
}

@Composable
private fun Downloaded(progress: Progress) {
    val (done, of) = progress.done.toInt() to progress.of.toInt()
    LinearProgressIndicator({ if (of == 0) 0f else done.toFloat() / of }, Modifier.fillMaxWidth())
    Dim(stringResource(R.string.kybisis_progress, done, of))
}

@Composable
private fun items(id: Int, count: Int) = pluralStringResource(id, count, count)

private fun time(context: Context, ms: ULong): String = DateUtils.formatDateTime(
    context,
    ms.toLong(),
    DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_SHOW_TIME or DateUtils.FORMAT_ABBREV_ALL,
)

@Composable
private fun labelOf(point: Point): String {
    val before = when (point.why) {
        Why.CHANGE -> null
        Why.CONNECT -> R.string.kybisis_before_connect
        Why.IMPORT -> R.string.kybisis_before_import
        Why.RESTORE -> R.string.kybisis_before_restore
    }
    val time = time(LocalContext.current, point.atMs)
    return if (before == null) time else "$time, ${stringResource(before)}"
}

/** The text for it, as the panel shows it. */
@StringRes
fun textOf(state: State): Int = when (state) {
    State.LOCAL -> R.string.kybisis_state_local
    State.SYNCING -> R.string.kybisis_state_syncing
    State.CURRENT -> R.string.kybisis_state_current
    State.OFFLINE -> R.string.kybisis_state_offline
    State.UNAVAILABLE -> R.string.kybisis_state_unavailable
    State.CLOCK -> R.string.kybisis_state_clock
    State.FULL -> R.string.kybisis_state_full
    State.RESTORED -> R.string.kybisis_state_restored
    State.MOVING -> R.string.kybisis_state_moving
    State.REMOVED -> R.string.kybisis_state_removed
    State.STORAGE -> R.string.kybisis_state_storage
    State.FAILING -> R.string.kybisis_state_failing
}

private fun textOf(trouble: Trouble) = when (trouble) {
    Trouble.NOT_A_CODE -> R.string.kybisis_trouble_not_a_code
    Trouble.EXPIRED -> R.string.kybisis_trouble_expired
    Trouble.USED -> R.string.kybisis_trouble_used
    Trouble.WRONG_DIGITS -> R.string.kybisis_trouble_wrong_digits
    Trouble.DECLINED -> R.string.kybisis_trouble_declined
    Trouble.NO_RELAY -> R.string.kybisis_trouble_no_relay
    Trouble.OTHER_APP -> R.string.kybisis_trouble_other_app
    Trouble.OLD_SHEET -> R.string.kybisis_trouble_old_sheet
    Trouble.OFFLINE -> R.string.kybisis_trouble_offline
    Trouble.NOT_ADMIN -> R.string.kybisis_trouble_not_admin
    Trouble.NO_VAULT -> R.string.kybisis_trouble_no_vault
    Trouble.NEEDS_LINK -> R.string.kybisis_trouble_needs_link
    Trouble.WRONG_PASSWORD -> R.string.kybisis_trouble_wrong_password
    Trouble.TWO_VAULTS -> R.string.kybisis_trouble_two_vaults
    Trouble.SAME_VAULT -> R.string.kybisis_trouble_same_vault
    Trouble.SETUP_REFUSED -> R.string.kybisis_trouble_setup_refused
    Trouble.TOO_MANY -> R.string.kybisis_trouble_too_many
    Trouble.FAILED -> R.string.kybisis_trouble_failed
}

private val BAD = setOf(State.FULL, State.STORAGE, State.FAILING, State.CLOCK, State.RESTORED)
private val RETRY = setOf(State.UNAVAILABLE, State.OFFLINE, State.FULL, State.FAILING, State.CLOCK, State.STORAGE)

// Screens

@Composable
private fun Home(model: PanelModel, remote: Boolean) {
    val status = model.status
    val context = LocalContext.current
    if (!model.isManager) Title(stringResource(R.string.kybisis_title))
    val isBad = status.state in BAD
    val colors = MaterialTheme.colorScheme
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(if (isBad) colors.errorContainer else colors.secondaryContainer),
    ) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            // The colours of the card fit what is on it.
            Text(
                stringResource(textOf(status.state)),
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                style = MaterialTheme.typography.titleMedium,
            )
            val small = MaterialTheme.typography.bodyMedium
            if (status.state == State.FAILING) status.error?.let { Text(it, style = small) }
            status.progress?.let { Downloaded(it) }
            if (model.lets && status.pending > 0u) Text(items(R.plurals.kybisis_pending, status.pending.toInt()), style = small)
            status.syncedMs?.takeIf { model.lets && status.state != State.CURRENT }?.let {
                Text(stringResource(R.string.kybisis_synced, time(context, it)), style = small)
            }
            model.usage?.takeIf { model.lets }?.let {
                val (used, limit) = listOf(it.usedBytes, it.limitBytes)
                    .map { n -> Formatter.formatShortFileSize(context, n.toLong()) }
                Text(stringResource(R.string.kybisis_usage, used, limit), style = small)
            }
        }
    }
    model.restored?.let { News(items(R.plurals.kybisis_restored_items, it)) }
    Busy(model)
    val canConnect = !model.lets || status.isAdmin
    Buttons {
        if (canConnect) {
            val text = if (model.lets) R.string.kybisis_connect else R.string.kybisis_begin
            Main(model, stringResource(text), Modifier.first(remote)) { model.begin() }
        }
        if (status.state in RETRY) Other(model, stringResource(R.string.kybisis_retry)) { model.retry() }
        if (status.state == State.RESTORED && status.isAdmin) {
            Other(model, stringResource(R.string.kybisis_confirm_backup)) { model.sure(Question.ConfirmBackup) }
        }
    }
    if (model.devices.isNotEmpty()) {
        Section(stringResource(R.string.kybisis_devices)) {
            for (device in model.devices) {
                val about = listOfNotNull(
                    stringResource(R.string.kybisis_this_device).takeIf { device.isThis },
                    stringResource(R.string.kybisis_manages).takeIf { device.isAdmin },
                )
                val name = device.name.ifEmpty { stringResource(R.string.kybisis_unnamed) }
                ListItem(
                    headlineContent = { Text(name) },
                    supportingContent = { if (about.isNotEmpty()) Text(about.joinToString()) },
                    trailingContent = {
                        if (status.isAdmin && !device.isThis) {
                            val remove = stringResource(R.string.kybisis_remove)
                            val described = Modifier.semantics { contentDescription = "$remove: $name" }
                            Other(model, remove, described) { model.sure(Question.Remove(device)) }
                        }
                    },
                    colors = ListItemDefaults.colors(containerColor = Color.Transparent),
                )
            }
        }
    }
    val manages = model.lets && status.isAdmin
    if (manages && !model.hasSheet) Text(stringResource(R.string.kybisis_recovery_none))
    Section(stringResource(R.string.kybisis_rest)) {
        if (manages) Entry(model, stringResource(R.string.kybisis_recovery)) { model.showSheet() }
        val first = if (canConnect) Modifier else Modifier.first(remote)
        Entry(model, stringResource(R.string.kybisis_recent), first) { model.showRecent() }
        Entry(model, stringResource(R.string.kybisis_earlier)) { model.showPoints() }
        // Televisions have nothing to choose files with.
        if (!remote) Entry(model, stringResource(R.string.kybisis_file)) { model.go(Screen.Files) }
        if (status.isConnected) {
            Entry(model, stringResource(R.string.kybisis_disconnect), color = colors.error) { model.sure(Question.Disconnect) }
        }
    }
}

/** A card with a heading above it, as in Android's own settings. */
@Composable
private fun Section(title: String, content: @Composable ColumnScope.() -> Unit) = Column {
    Text(
        title,
        Modifier.padding(start = 16.dp, top = 8.dp, bottom = 8.dp).semantics { heading() },
        color = MaterialTheme.colorScheme.primary,
        style = MaterialTheme.typography.titleSmall,
    )
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(MaterialTheme.colorScheme.surfaceContainerHigh),
        content = content,
    )
}

/** Leads to another screen. */
@Composable
private fun Entry(
    model: PanelModel,
    text: String,
    modifier: Modifier = Modifier,
    color: Color = Color.Unspecified,
    run: () -> Unit,
) = Text(
    text,
    modifier.fillMaxWidth().clickable(enabled = !model.isBusy, role = Role.Button, onClick = run).padding(16.dp),
    color = color,
    style = MaterialTheme.typography.bodyLarge,
)

@Composable
private fun Sure(model: PanelModel, question: Question, remote: Boolean) {
    val (yes, text) = when (question) {
        is Question.Remove -> stringResource(R.string.kybisis_remove) to listOfNotNull(
            stringResource(
                R.string.kybisis_remove_sure,
                question.device.name.ifEmpty { stringResource(R.string.kybisis_unnamed) },
            ),
            stringResource(R.string.kybisis_remove_code).takeIf { question.device.isAdmin && model.hasSheet },
        ).joinToString(" ")
        Question.NewCode ->
            stringResource(R.string.kybisis_recovery_replace) to stringResource(R.string.kybisis_recovery_replace_sure)
        Question.Disconnect ->
            stringResource(R.string.kybisis_disconnect) to listOfNotNull(
                stringResource(if (model.isManager) R.string.kybisis_disconnect_forgets else R.string.kybisis_disconnect_sure),
                stringResource(R.string.kybisis_disconnect_last).takeIf { model.isLastAdmin },
            ).joinToString(" ")
        Question.ConfirmBackup ->
            stringResource(R.string.kybisis_restored_yes) to stringResource(R.string.kybisis_restored)
        Question.Combine -> stringResource(R.string.kybisis_combine) to listOfNotNull(
            stringResource(R.string.kybisis_combine_sure),
            stringResource(R.string.kybisis_combine_last).takeIf { model.isLastAdmin },
        ).joinToString(" ")
        is Question.Replace ->
            stringResource(R.string.kybisis_replace_yes) to items(R.plurals.kybisis_replace_sure, question.count)
    }
    Title(yes)
    Text(text)
    Busy(model)
    Buttons {
        // The careful answer comes first, so that nobody gives the other one by pressing twice.
        Other(model, stringResource(R.string.kybisis_cancel), Modifier.first(remote)) { model.back() }
        Other(model, yes) { model.answer(question) }
    }
}

@Composable
private fun Another(model: PanelModel, remote: Boolean) {
    Title(stringResource(R.string.kybisis_begin))
    Text(stringResource(R.string.kybisis_another))
    Buttons {
        Main(model, stringResource(R.string.kybisis_another_yes), Modifier.first(remote)) { model.connect() }
        Other(model, stringResource(R.string.kybisis_another_no)) { model.connect(first = true) }
        Back(model)
    }
}

@Composable
private fun Connect(model: PanelModel, remote: Boolean) {
    val step = model.step
    val unnamed = stringResource(R.string.kybisis_unnamed)
    if (step !is Step.Confirm) {
        Title(stringResource(if (model.lets) R.string.kybisis_connect else R.string.kybisis_connect_this))
    }
    when (step) {
        Step.Opening -> {
            News(stringResource(R.string.kybisis_opening))
            Back(model, Modifier.first(remote))
        }
        Step.Checking -> {
            News(stringResource(R.string.kybisis_checking))
            Back(model, Modifier.first(remote))
        }
        is Step.ShowCode -> ShowCode(model, step, remote)
        is Step.Confirm -> {
            val title = when {
                step.makes -> R.string.kybisis_confirm_make
                step.gives -> R.string.kybisis_confirm_give
                else -> R.string.kybisis_confirm_take
            }
            val count = step.count.toInt()
            val takes = !step.gives && count > 0
            Title(stringResource(title, step.other.ifEmpty { unnamed }))
            Text(stringResource(R.string.kybisis_shares))
            if (takes) Text(items(R.plurals.kybisis_adds, count))
            if (step.asAdmin) Text(stringResource(R.string.kybisis_admin))
            Dim(stringResource(R.string.kybisis_same))
            Large(step.value)
            Buttons {
                Main(model, stringResource(R.string.kybisis_yes), Modifier.first(remote)) { model.confirm() }
                Other(model, stringResource(R.string.kybisis_no)) { model.decline() }
            }
            if (takes) {
                Other(model, stringResource(R.string.kybisis_replace)) { model.sure(Question.Replace(count)) }
            }
        }
        is Step.Waiting -> {
            News(stringResource(R.string.kybisis_waiting, step.other.ifEmpty { unnamed }))
            Large(step.value)
            Back(model, Modifier.first(remote))
        }
        Step.Copying -> {
            News(stringResource(R.string.kybisis_copying))
            model.status.progress?.let { Downloaded(it) }
        }
        is Step.Done -> {
            News(
                when {
                    step.state != State.CURRENT -> stringResource(R.string.kybisis_done_later)
                    model.isFirst -> stringResource(R.string.kybisis_created)
                    else -> items(R.plurals.kybisis_done, step.count.toInt())
                },
            )
            Main(model, stringResource(R.string.kybisis_close), Modifier.first(remote)) { model.go(Screen.Home) }
        }
        Step.Restored -> {
            Text(stringResource(R.string.kybisis_restored))
            Buttons {
                Back(model, Modifier.first(remote))
                Other(model, stringResource(R.string.kybisis_restored_yes)) { model.acceptRestored() }
            }
        }
        is Step.Failed -> {
            News(stringResource(textOf(step.trouble)), isBad = true)
            if (step.trouble == Trouble.FAILED) step.error?.let { Dim(it) }
            Buttons {
                Main(model, stringResource(R.string.kybisis_retry), Modifier.first(remote)) { model.connect(model.isFirst) }
                if (step.trouble == Trouble.TWO_VAULTS && !model.isManager) {
                    Other(model, stringResource(R.string.kybisis_combine)) { model.sure(Question.Combine) }
                }
                Back(model)
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ShowCode(model: PanelModel, step: Step.ShowCode, remote: Boolean) {
    if (step.isCreated) News(stringResource(R.string.kybisis_created))
    val trouble = step.trouble
    if (trouble != null) {
        News(stringResource(textOf(trouble)), isBad = true)
    } else if (step.isRenewed) {
        News(stringResource(R.string.kybisis_renewed))
    }
    if (model.lets) Check(stringResource(R.string.kybisis_as_admin), model.asAdmin, model::letManage)
    // A television is read from across the room, so its code leads. Elsewhere, typing is likelier.
    FlowRow(
        horizontalArrangement = Arrangement.spacedBy(24.dp),
        verticalArrangement = Arrangement.spacedBy(16.dp),
    ) {
        if (remote && !step.asks) {
            step.code?.let { Shown(it, canCopy = false) }
            DigitPad(model)
        } else {
            Enter(model, step.asks)
            step.code?.let { Shown(it, canCopy = true) }
        }
    }
    Back(model)
}

@Composable
private fun Shown(code: Code, canCopy: Boolean) = Column(
    Modifier.widthIn(max = 320.dp),
    verticalArrangement = Arrangement.spacedBy(8.dp),
) {
    Picture(code)
    code.digits?.let { Large(it) }
    Dim(stringResource(R.string.kybisis_code_help))
    if (canCopy) {
        val context = LocalContext.current
        // Android says itself that something was copied.
        OutlinedButton({
            val clipboard = context.getSystemService(ClipboardManager::class.java)
            clipboard.setPrimaryClip(ClipData.newPlainText(null, code.link))
        }) { Text(stringResource(R.string.kybisis_copy_link)) }
    }
}

/** Dark on light also in dark themes, because not every camera reads the reverse. */
@Composable
private fun Picture(code: Code) {
    val description = stringResource(R.string.kybisis_qr)
    val width = code.width.toInt()
    Canvas(Modifier.size(240.dp).semantics { contentDescription = description }) {
        drawRect(Color.White)
        // Whole pixels, or there would be lines between the modules.
        val module = floor(size.width / width).coerceAtLeast(1f)
        val margin = floor((size.width - module * width) / 2)
        for (n in code.modules.indices) {
            if (code.modules[n].toInt() == 0) continue
            val at = Offset(margin + n % width * module, margin + n / width * module)
            drawRect(Color.Black, at, Size(module, module))
        }
    }
}

@Composable
private fun Enter(model: PanelModel, isPassword: Boolean) = Column(
    Modifier.widthIn(max = 400.dp),
    verticalArrangement = Arrangement.spacedBy(8.dp),
) {
    OutlinedTextField(
        model.typed,
        { model.typed = it },
        Modifier.fillMaxWidth(),
        label = { Text(stringResource(if (isPassword) R.string.kybisis_password else R.string.kybisis_enter)) },
        placeholder = { if (!isPassword) Text(stringResource(R.string.kybisis_enter_hint)) },
        singleLine = true,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Go),
        keyboardActions = KeyboardActions(onGo = { model.enter() }),
    )
    Buttons {
        Main(model, stringResource(R.string.kybisis_go)) { model.enter() }
        val packages = LocalContext.current.packageManager
        if (packages.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)) {
            Other(model, stringResource(R.string.kybisis_scan)) { model.go(Screen.Scan) }
        }
    }
}

/** For a remote control, with or without digits of its own. */
@Composable
private fun DigitPad(model: PanelModel) = Column(
    Modifier.onPreviewKeyEvent {
        val digit = it.utf16CodePoint.toChar()
        val isDigit = digit in '0'..'9'
        if (isDigit && it.type == KeyEventType.KeyDown) model.type(digit)
        isDigit
    },
    verticalArrangement = Arrangement.spacedBy(8.dp),
) {
    Dim(stringResource(R.string.kybisis_enter))
    val typed = model.typed.chunked(3)
    // Digits come in groups of three, and the last one has the rest.
    Large(if (typed.isEmpty()) "–" else typed.joinToString("-"))
    val (erase, go) = stringResource(R.string.kybisis_erase) to stringResource(R.string.kybisis_go)
    for (row in listOf("123", "456", "789", "<0>")) {
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            for (sign in row) {
                val size = Modifier.size(width = 72.dp, height = 48.dp)
                when (sign) {
                    '<' -> OutlinedButton({ model.type(null) }, size.semantics { contentDescription = erase }) { Text("⌫") }
                    '>' -> Button({ model.enter() }, size.semantics { contentDescription = go }) { Text("→") }
                    else -> {
                        val modifier = if (sign == '1') size.first(true) else size
                        OutlinedButton({ model.type(sign) }, modifier) { Text("$sign") }
                    }
                }
            }
        }
    }
}

@Composable
private fun Recovery(model: PanelModel, remote: Boolean) {
    Title(stringResource(R.string.kybisis_recovery))
    val sheet = model.sheet
    val replace = @Composable {
        Other(model, stringResource(R.string.kybisis_recovery_replace)) { model.sure(Question.NewCode) }
    }
    if (sheet == null) {
        if (!model.isBusy) {
            Text(stringResource(if (model.hasSheet) R.string.kybisis_recovery_some else R.string.kybisis_recovery_none))
        }
        Busy(model)
        Buttons {
            if (model.hasSheet) {
                Back(model, Modifier.first(remote))
                replace()
            } else {
                Main(model, stringResource(R.string.kybisis_recovery_new), Modifier.first(remote)) { model.newSheet() }
                Back(model)
            }
        }
        return
    }
    Text(stringResource(R.string.kybisis_recovery_help))
    SelectionContainer {
        Text(sheet.code, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.headlineSmall)
    }
    if (sheet.earlierLingers) Dim(stringResource(R.string.kybisis_recovery_lingers))
    Busy(model)
    Buttons {
        Main(model, stringResource(R.string.kybisis_close), Modifier.first(remote)) { model.go(Screen.Home) }
        replace()
    }
}

@Composable
private fun Recently(model: PanelModel, remote: Boolean, describe: Describe) {
    val context = LocalContext.current
    Title(stringResource(R.string.kybisis_recent))
    Busy(model)
    if (!model.isBusy && model.problem == null && model.recent.isEmpty()) {
        Text(stringResource(R.string.kybisis_recent_none))
    }
    // It is always there, so it can have the focus.
    Back(model, Modifier.first(remote))
    for (step in model.recent) {
        val text = textOf(model, step, describe)
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(text)
                Dim(time(context, step.atMs))
            }
            if (step.changes.isNotEmpty()) {
                val undo = stringResource(if (step.isReplaced) R.string.kybisis_bring_back else R.string.kybisis_undo)
                Other(model, undo, Modifier.semantics { contentDescription = "$undo: $text" }) { model.undo(step) }
            }
        }
    }
}

@Composable
private fun textOf(model: PanelModel, step: Recent, describe: Describe): String {
    val tooMuch = stringResource(R.string.kybisis_too_much)
    val lookEarlier = stringResource(R.string.kybisis_look_earlier)
    val (record, before, after) = step.changes.firstOrNull()
        ?: return if (model.points.any { it.atMs <= step.atMs }) "$tooMuch $lookEarlier" else tooMuch
    val what = when {
        step.isReplaced -> R.string.kybisis_replaced
        before == null -> R.string.kybisis_added
        after == null -> R.string.kybisis_deleted
        else -> R.string.kybisis_changed
    }
    // A step has only the fields that are different.
    val fields = model.now(record) ?: (after.orEmpty() + before.orEmpty())
    val name = describe(record.collection, record.id, fields)
    val others = step.changes.size - 1
    val more = if (others > 0) " ${items(R.plurals.kybisis_more, others)}" else ""
    return "$name$more: ${stringResource(what)}"
}

@Composable
private fun Points(model: PanelModel, remote: Boolean) {
    Title(stringResource(R.string.kybisis_earlier))
    Busy(model)
    if (!model.isBusy && model.problem == null) {
        val isEmpty = model.points.isEmpty()
        Text(stringResource(if (isEmpty) R.string.kybisis_earlier_none else R.string.kybisis_earlier_help))
        model.points.forEachIndexed { n, point ->
            Other(model, labelOf(point), if (n == 0) Modifier.first(remote) else Modifier) { model.show(point) }
        }
        Back(model, if (isEmpty) Modifier.first(remote) else Modifier)
    } else {
        Back(model)
    }
}

/** More rows than this at once would make the screen slow. */
private const val MANY = 50

@Composable
private fun Differences(model: PanelModel, point: Point, remote: Boolean, describe: Describe) {
    Title(labelOf(point))
    Busy(model)
    val all = model.differences
    if (all.isNullOrEmpty()) {
        if (all != null) Text(stringResource(R.string.kybisis_no_difference))
        Back(model, Modifier.first(remote))
        return
    }
    var shown by remember { mutableIntStateOf(MANY) }
    val wanted = model.wanted
    Text(stringResource(R.string.kybisis_restore_help))
    Buttons {
        if (wanted.isNotEmpty()) {
            Main(model, items(R.plurals.kybisis_restore_items, wanted.size)) { model.restore(point) }
        }
        val select = if (wanted.isEmpty()) R.string.kybisis_select_all else R.string.kybisis_select_none
        // It is always there, so it can have the focus.
        Other(model, stringResource(select), Modifier.first(remote)) {
            model.wanted = if (wanted.isEmpty()) all.mapTo(HashSet()) { it.record } else emptySet()
        }
        Back(model)
    }
    for (difference in all.take(shown)) {
        val (record, then, now) = difference
        val what = when {
            now == null -> R.string.kybisis_comes_back
            then == null -> R.string.kybisis_goes_away
            else -> R.string.kybisis_changes_back
        }
        val name = describe(record.collection, record.id, then ?: now ?: emptyMap())
        Check("$name: ${stringResource(what)}", record in wanted) { isWanted ->
            model.wanted = if (isWanted) wanted + record else wanted - record
        }
    }
    if (all.size > shown) Other(model, stringResource(R.string.kybisis_show_more)) { shown += MANY }
}

@Composable
private fun Files(model: PanelModel) {
    val context = LocalContext.current
    var hasNoFiles by remember { mutableStateOf(false) }
    val save = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("application/octet-stream")) {
        if (it != null) model.export(context.applicationContext, it)
    }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) {
        if (it != null) model.pick(context.applicationContext, it)
    }

    fun choose(launch: () -> Unit) {
        hasNoFiles = false
        try {
            launch()
        } catch (_: ActivityNotFoundException) {
            hasNoFiles = true
        }
    }

    Title(stringResource(R.string.kybisis_file))
    Busy(model)
    if (hasNoFiles) News(stringResource(R.string.kybisis_no_files), isBad = true)
    if (model.isImported) News(stringResource(R.string.kybisis_imported))
    val (secret, found) = model.secret to model.found
    if (secret != null) {
        News(stringResource(R.string.kybisis_exported))
        SelectionContainer {
            Text(secret, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.headlineSmall)
        }
        Main(model, stringResource(R.string.kybisis_close)) { model.go(Screen.Home) }
        return
    }
    if (found != null) {
        val different = (found.different + found.deletedHere).toInt()
        Text(items(R.plurals.kybisis_import_new, found.added.toInt()))
        if (found.same > 0u) Dim(items(R.plurals.kybisis_import_same, found.same.toInt()))
        if (different > 0) Text(items(R.plurals.kybisis_import_different, different))
        Buttons {
            Main(model, stringResource(R.string.kybisis_import_add)) { model.bring(false) }
            if (different > 0) Other(model, stringResource(R.string.kybisis_import_all)) { model.bring(true) }
            Back(model)
        }
        return
    }
    if (model.picked != null) {
        OutlinedTextField(
            model.phrase,
            { model.phrase = it },
            Modifier.widthIn(max = 400.dp).fillMaxWidth(),
            enabled = !model.isBusy,
            label = { Text(stringResource(R.string.kybisis_passphrase)) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, imeAction = ImeAction.Go),
            keyboardActions = KeyboardActions(onGo = { model.open() }),
        )
        Buttons {
            Main(model, stringResource(R.string.kybisis_open)) { model.open() }
            Back(model)
        }
        return
    }
    Text(stringResource(R.string.kybisis_file_help))
    val name = "${context.applicationInfo.loadLabel(context.packageManager)}.age"
    Buttons {
        Main(model, stringResource(R.string.kybisis_export)) { choose { save.launch(name) } }
        Other(model, stringResource(R.string.kybisis_import)) { choose { pick.launch(arrayOf("*/*")) } }
        Back(model)
    }
}
