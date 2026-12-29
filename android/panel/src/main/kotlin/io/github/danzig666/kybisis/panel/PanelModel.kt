package io.github.danzig666.kybisis.panel

import android.content.Context
import android.net.Uri
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import io.github.danzig666.kybisis.Connecting
import io.github.danzig666.kybisis.DeviceInfo
import io.github.danzig666.kybisis.Difference
import io.github.danzig666.kybisis.Import
import io.github.danzig666.kybisis.Kybisis
import io.github.danzig666.kybisis.KybisisException
import io.github.danzig666.kybisis.Point
import io.github.danzig666.kybisis.Recent
import io.github.danzig666.kybisis.Record
import io.github.danzig666.kybisis.RecoverySheet
import io.github.danzig666.kybisis.State
import io.github.danzig666.kybisis.Status
import io.github.danzig666.kybisis.Step
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Trouble
import io.github.danzig666.kybisis.Usage
import java.io.File
import java.io.IOException
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal sealed interface Screen {
    data object Home : Screen

    /** Whether there is another device to connect to. Only the user knows. */
    data object Another : Screen

    data object Connect : Screen

    data object Scan : Screen

    data object Recovery : Screen

    data object Recently : Screen

    data object Points : Screen

    data object Files : Screen

    data class Differences(val point: Point) : Screen

    /** Something that cannot be taken back easily. */
    data class Sure(val question: Question, val back: Screen) : Screen
}

internal sealed interface Question {
    data class Remove(val device: DeviceInfo) : Question

    data object Disconnect : Question

    data object ConfirmBackup : Question

    /** The access code that there is stops working. */
    data object NewCode : Question

    /** Leave the vault, to connect to another one with everything that is here. */
    data object Combine : Question

    /** Connect, and drop the [count] records that are here. */
    data class Replace(val count: Int) : Question
}

/** Whether the first device is asked for a password or a link. */
internal val Step.ShowCode.asks get() = trouble == Trouble.NEEDS_LINK || trouble == Trouble.WRONG_PASSWORD

/** What the panel shows. It stays while the phone is turned, and so does a connection in progress. */
internal class PanelModel(private val sync: Sync, val isManager: Boolean = false) : ViewModel() {
    private val kybisis: Kybisis = sync.kybisis
    private var connecting: Connecting? = null

    var screen by mutableStateOf<Screen>(Screen.Home)
        private set
    var step by mutableStateOf<Step>(Step.Opening)
        private set
    var status: Status by mutableStateOf(kybisis.status())
        private set
    var devices: List<DeviceInfo> by mutableStateOf(kybisis.devices())
        private set
    var hasSheet by mutableStateOf(kybisis.hasRecoverySheet())
        private set
    var usage by mutableStateOf<Usage?>(null)
        private set

    /** Something takes a while, and nothing else can be pressed. */
    var isBusy by mutableStateOf(false)
        private set
    var problem by mutableStateOf<KybisisException?>(null)
        private set
    var restored by mutableStateOf<Int?>(null)
        private set

    var typed by mutableStateOf("")
    var asAdmin by mutableStateOf(false)
        private set
    var sheet by mutableStateOf<RecoverySheet?>(null)
        private set
    var recent by mutableStateOf<List<Recent>>(emptyList())
        private set
    var points by mutableStateOf<List<Point>>(emptyList())
        private set

    /** Null while they are looked up. */
    var differences by mutableStateOf<List<Difference>?>(null)
        private set
    var wanted by mutableStateOf<Set<Record>>(emptySet())

    /** The passphrase of the file that was exported just now. */
    var secret by mutableStateOf<String?>(null)
        private set

    /** Our copy of the file to import, still encrypted. */
    var picked by mutableStateOf<File?>(null)
        private set

    /** What importing it would do. */
    var found by mutableStateOf<Import?>(null)
        private set
    var isImported by mutableStateOf(false)
        private set
    var phrase by mutableStateOf("")

    /** This device makes a vault, and does not look for another one. */
    var isFirst by mutableStateOf(false)
        private set

    /** Whether this device can let others in. Otherwise it looks for one that does. */
    val lets get() = status.isConnected && status.state != State.REMOVED

    /** Whether the devices that this one is connected to could not add or remove any without it. */
    val isLastAdmin get() = devices.size > 1 && devices.none { it.isAdmin && !it.isThis }

    init {
        viewModelScope.launch { sync.changes.collect { look() } }
        ask()
    }

    private fun look() {
        status = kybisis.status()
        devices = kybisis.devices()
        hasSheet = kybisis.hasRecoverySheet()
        val next = connecting?.step() ?: return
        // Another code on the same screen must not take what was typed, unless that was wrong.
        if (next is Step.ShowCode && next.trouble == null && step !is Step.ShowCode) typed = ""
        if (next is Step.ShowCode && !next.asks) isFirst = false
        step = next
    }

    private fun ask() {
        if (!lets) return
        viewModelScope.launch {
            // If there is no answer, the status says what is wrong.
            usage = withContext(Dispatchers.IO) { runCatching { kybisis.usage() }.getOrNull() }
        }
    }

    fun go(to: Screen) {
        val stays = to == Screen.Connect || to == Screen.Scan || (to is Screen.Sure && to.back == Screen.Connect)
        if (!stays) end()
        if (to != Screen.Recovery && to != Screen.Sure(Question.NewCode, Screen.Recovery)) sheet = null
        if (to != Screen.Files) forget()
        problem = null
        if (to != Screen.Home) restored = null
        screen = to
        if (to == Screen.Home) {
            look()
            ask()
        }
    }

    fun back() = when (val now = screen) {
        is Screen.Sure -> go(now.back)
        Screen.Scan -> go(Screen.Connect)
        is Screen.Differences -> go(Screen.Points)
        else -> go(Screen.Home)
    }

    private fun end() {
        connecting?.close()
        connecting = null
    }

    override fun onCleared() {
        end()
        forget()
    }

    /** Runs something that takes a while, and keeps what went wrong with it. */
    private fun <T> during(run: () -> T, then: (T) -> Unit) {
        if (isBusy) return
        isBusy = true
        problem = null
        viewModelScope.launch {
            try {
                then(withContext(Dispatchers.IO) { run() })
            } catch (e: KybisisException) {
                problem = e
            } finally {
                isBusy = false
            }
        }
    }

    // Connecting

    fun begin() = if (lets) connect() else go(Screen.Another)

    /** [first]: makes a vault. */
    fun connect(first: Boolean = false) {
        end()
        typed = ""
        isFirst = first
        step = if (first) Step.Checking else Step.Opening
        go(Screen.Connect)
        connecting = kybisis.connect().also { if (first) it.create() else it.start(asAdmin) }
    }

    fun letManage(manage: Boolean) {
        asAdmin = manage
        connecting?.start(manage)
    }

    fun enter(text: String = typed) {
        if (text.isNotBlank()) connecting?.enter(text)
    }

    fun type(digit: Char?) {
        val digits = typed.filter { it in '0'..'9' }
        typed = if (digit == null) digits.dropLast(1) else (digits + digit).take(10)
    }

    fun scanned(text: String) {
        if (screen != Screen.Scan) return
        go(Screen.Connect)
        enter(text)
    }

    fun confirm() {
        connecting?.confirm(true)
    }

    fun decline() {
        connecting?.decline()
    }

    fun acceptRestored() {
        connecting?.acceptRestored()
    }

    // The rest

    fun sure(question: Question) = go(Screen.Sure(question, screen))

    fun answer(question: Question) {
        val back = (screen as? Screen.Sure)?.back ?: return
        if (question == Question.NewCode) {
            go(back)
            return newSheet()
        }
        val run: () -> Unit = when (question) {
            is Question.Remove -> { -> kybisis.removeDevice(question.device.key) }
            Question.Disconnect -> { -> kybisis.disconnect() }
            Question.ConfirmBackup -> { -> kybisis.confirmRestored() }
            Question.Combine -> { -> kybisis.disconnect() }
            Question.NewCode -> { -> }
            is Question.Replace -> { -> connecting?.confirm(false) }
        }
        during(run) {
            if (question == Question.Combine) {
                look()
                connect()
            } else {
                go(back)
            }
        }
    }

    fun retry() = during({ kybisis.sync() }) { look() }

    /** The access code, if there is one that this device knows. */
    fun showSheet() {
        go(Screen.Recovery)
        during({ kybisis.recoverySheet() }) { sheet = it }
    }

    fun newSheet() = during({ kybisis.newRecoverySheet() }) {
        sheet = it
        hasSheet = true
    }

    fun showRecent() {
        go(Screen.Recently)
        during({ kybisis.recent(30u) to kybisis.points() }) { (steps, all) ->
            recent = steps
            points = all
        }
    }

    fun undo(step: Recent) = during({
        kybisis.undo(step.id)
        kybisis.recent(30u)
    }) { recent = it }

    /** The record as it is now. */
    fun now(record: Record) = kybisis.get(record.collection, record.id)?.fields

    fun showPoints() {
        go(Screen.Points)
        during({ kybisis.points() }) { points = it }
    }

    fun show(point: Point) {
        differences = null
        go(Screen.Differences(point))
        during({ kybisis.differences(point.id) }) { all ->
            differences = all
            wanted = all.mapTo(HashSet()) { it.record }
        }
    }

    fun restore(point: Point) {
        val records = wanted.toList()
        during({ kybisis.restore(point.id, records) }) {
            go(Screen.Home)
            restored = it.toInt()
        }
    }

    // Files

    private fun forget() {
        secret = null
        picked?.delete()
        picked = null
        found = null
        phrase = ""
        isImported = false
    }

    /** Has a place of its own for a file while [run] uses it. */
    private fun <T> files(context: Context, run: (File) -> T): T {
        val file = File(context.cacheDir, "kybisis-${UUID.randomUUID()}.age")
        try {
            return run(file)
        } catch (e: IOException) {
            file.delete()
            throw KybisisException.Local(e.message ?: "$e")
        } catch (e: SecurityException) {
            file.delete()
            throw KybisisException.Local(e.message ?: "$e")
        }
    }

    fun export(context: Context, to: Uri) {
        forget()
        during({
            files(context) { file ->
                try {
                    val passphrase = kybisis.exportFile(file.path)
                    // The user may have chosen a file that is there already, and is longer.
                    val out = context.contentResolver.openOutputStream(to, "wt") ?: throw IOException("$to")
                    out.use { file.inputStream().use { from -> from.copyTo(it) } }
                    passphrase
                } finally {
                    file.delete()
                }
            }
        }) { secret = it }
    }

    fun pick(context: Context, from: Uri) {
        forget()
        during({
            files(context) { file ->
                val content = context.contentResolver.openInputStream(from) ?: throw IOException("$from")
                content.use { file.outputStream().use { to -> it.copyTo(to) } }
                file
            }
        }) { picked = it }
    }

    fun open() {
        val file = picked ?: return
        val given = phrase
        during({ kybisis.previewImport(file.path, given) }) { found = it }
    }

    fun bring(overwrite: Boolean) {
        val file = picked ?: return
        val given = phrase
        during({ kybisis.importFile(file.path, given, overwrite) }) {
            forget()
            isImported = true
        }
    }
}
