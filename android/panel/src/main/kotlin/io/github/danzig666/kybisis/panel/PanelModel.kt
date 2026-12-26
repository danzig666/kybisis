package io.github.danzig666.kybisis.panel

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import io.github.danzig666.kybisis.Connecting
import io.github.danzig666.kybisis.DeviceInfo
import io.github.danzig666.kybisis.Difference
import io.github.danzig666.kybisis.Kybisis
import io.github.danzig666.kybisis.KybisisException
import io.github.danzig666.kybisis.Point
import io.github.danzig666.kybisis.Record
import io.github.danzig666.kybisis.RecoverySheet
import io.github.danzig666.kybisis.State
import io.github.danzig666.kybisis.Status
import io.github.danzig666.kybisis.Step
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Usage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

internal sealed interface Screen {
    data object Home : Screen

    data object Connect : Screen

    data object Scan : Screen

    data object Recovery : Screen

    data object Points : Screen

    data class Differences(val point: Point) : Screen

    /** Something that cannot be taken back easily. */
    data class Sure(val question: Question, val back: Screen) : Screen
}

internal sealed interface Question {
    data class Remove(val device: DeviceInfo) : Question

    data object Disconnect : Question

    data object ConfirmBackup : Question

    /** Leave the vault, to connect to another one with everything that is here. */
    data object Combine : Question

    /** Connect, and drop the [count] records that are here. */
    data class Replace(val count: Int) : Question
}

/** What the panel shows. It stays while the phone is turned, and so does a connection in progress. */
internal class PanelModel(private val sync: Sync) : ViewModel() {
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
    var points by mutableStateOf<List<Point>>(emptyList())
        private set

    /** Null while they are looked up. */
    var differences by mutableStateOf<List<Difference>?>(null)
        private set
    var wanted by mutableStateOf<Set<Record>>(emptySet())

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
        if (to != Screen.Recovery) sheet = null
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

    override fun onCleared() = end()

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

    fun connect() {
        end()
        typed = ""
        step = Step.Opening
        go(Screen.Connect)
        connecting = kybisis.connect().also { it.start(asAdmin) }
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
        val run: () -> Unit = when (question) {
            is Question.Remove -> { -> kybisis.removeDevice(question.device.key) }
            Question.Disconnect -> { -> kybisis.disconnect() }
            Question.ConfirmBackup -> { -> kybisis.confirmRestored() }
            Question.Combine -> { -> kybisis.disconnect() }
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

    fun newSheet() = during({ kybisis.newRecoverySheet() }) { sheet = it }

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
}
