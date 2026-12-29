package io.github.danzig666.kybisis.panel

import android.content.pm.PackageManager
import android.net.Uri
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultRegistry
import androidx.activity.result.ActivityResultRegistryOwner
import androidx.activity.result.contract.ActivityResultContract
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.test.SemanticsMatcher
import androidx.compose.ui.test.assertIsFocused
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextClearance
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTextReplacement
import androidx.core.app.ActivityOptionsCompat
import io.github.danzig666.kybisis.Connecting
import io.github.danzig666.kybisis.Edit
import io.github.danzig666.kybisis.Options
import io.github.danzig666.kybisis.Step
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Value
import io.github.danzig666.kybisis.testing.RealServer
import io.github.danzig666.kybisis.testing.until
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config

/** Presses the buttons of the panel, with a real server and another device. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class SyncPanelTest {
    @get:Rule
    val screen = createComposeRule()

    private val server = RealServer()
    private val opened = mutableListOf<Sync>()

    @Before
    fun touch() = shadowOf(RuntimeEnvironment.getApplication().packageManager)
        .setSystemFeature(PackageManager.FEATURE_TOUCHSCREEN, true)

    @After
    fun end() {
        opened.forEach { it.kybisis.shutDown() }
        server.close()
    }

    private fun open(name: String) =
        Sync.open(Options(File(server.dir, "$name.db").path, "org.example.test", name, server.origin, isShared = false, isLive = true))
            .also { opened += it }

    private fun show(sync: Sync) = screen.setContent { MaterialTheme { SyncPanel(sync) } }

    /** Connecting tries for 20 s before it says that there is no server. */
    private fun see(text: String) =
        screen.waitUntil("“$text”", 40_000) { screen.onAllNodes(hasText(text, substring = true)).fetchSemanticsNodes().isNotEmpty() }

    private fun press(text: String) {
        see(text)
        // A title can say the same.
        screen.onNode(hasText(text) and hasClickAction()).performScrollTo().performClick()
    }

    private fun film(title: String) = listOf(Edit.Put("films", title, mapOf("title" to Value.Text(title))))

    private inline fun <reified S : Step> Connecting.reach(crossinline isIt: (S) -> Boolean = { true }): S {
        until("${S::class.simpleName}, but ${step()}") { step().let { it is S && isIt(it) } }
        return step() as S
    }

    @Test
    fun `a phone connects, and takes back what was changed`() {
        server.start()
        val (tv, phone) = listOf(open("Living room"), open("Phone"))
        phone.kybisis.edit(film("Ran"))
        val showing = tv.kybisis.connect()
        showing.enter(server.setupLink())
        val code = showing.reach<Step.ShowCode> { it.isCreated && it.code != null }.code!!

        show(phone)
        see("Not connected to other devices")
        press("Start syncing")
        press("Yes, connect to it")
        see("Enter the code from the other device")
        screen.onNodeWithText("Enter the code from the other device").performTextInput(code.digits!!)
        press("Continue")
        see("Connect to Living room?")
        see("The 1 item on this device will be added.")
        see(showing.reach<Step.Confirm>().value)
        showing.confirm(true)
        press("Yes, it's the same")
        see("Connected. 1 item synced.")
        press("Done")
        see("Everything is synced.")
        see("Living room")

        phone.kybisis.edit(listOf(Edit.Delete("films", "Ran")))
        press("Earlier versions")
        see("Choose a time")
        screen.onNodeWithText("before connecting", substring = true).performScrollTo().performClick()
        see("Ran: comes back")
        press("Restore 1 item")
        see("1 item restored.")
        assertEquals(listOf("Ran"), phone.kybisis.list("films").map { it.id })
    }

    @Test
    fun `a first phone needs only the address of an open server`() {
        server.start(create = "open")
        val phone = open("Phone")
        phone.kybisis.edit(film("Ran"))
        show(phone)
        press("Start syncing")
        press("No, this is the first one")
        see("Ready. Now connect your other devices.")
        press("Done")
        see("Everything is synced.")
        // The access code is there whenever the user wants it, and only a user who says so gets another one.
        press("Access code")
        press("Make an access code")
        see("Keep a copy outside your devices")
        val first = phone.kybisis.recoverySheet()!!.code
        see(first)
        press("Done")
        press("Access code")
        see(first)
        press("Replace the access code")
        see("The present code stops working")
        press("Cancel")
        see(first)
        press("Replace the access code")
        see("The present code stops working")
        press("Replace the access code")
        see("Keep a copy outside your devices")
        until("another code") { phone.kybisis.recoverySheet()?.code.let { it != null && it != first } }
        see(phone.kybisis.recoverySheet()!!.code)
    }

    @Test
    fun `a first phone is asked for the password or a link`() {
        server.start(password = "correct horse")
        val phone = open("Phone")
        show(phone)
        press("Start syncing")
        press("No, this is the first one")
        see("has a password for the first device")
        screen.onNodeWithText("Password or setup link").performTextInput("wrong password")
        press("Continue")
        see("That isn't the password")
        screen.onNodeWithText("Password or setup link").performTextReplacement("correct horse")
        press("Continue")
        see("Ready. Now connect your other devices.")
    }

    @Test
    fun `a phone that is connected elsewhere brings everything along`() {
        server.start()
        val (tv, phone) = listOf(open("Living room"), open("Phone"))
        for ((sync, title) in listOf(tv to "Ran", phone to "Heat")) {
            sync.kybisis.edit(film(title))
            val connecting = sync.kybisis.connect()
            connecting.enter(server.setupLink())
            connecting.reach<Step.ShowCode> { it.isCreated }
            connecting.close()
        }
        // Something with the same name that was deleted there must not delete it here.
        phone.kybisis.edit(film("Ran"))
        phone.kybisis.edit(listOf(Edit.Delete("films", "Ran")))

        fun enter(showing: Connecting) {
            see("Enter the code from the other device")
            val digits = showing.reach<Step.ShowCode> { it.code?.digits != null }.code!!.digits!!
            screen.onNodeWithText("Enter the code from the other device").performTextInput(digits)
            press("Continue")
        }
        show(phone)
        press("Connect a device")
        val first = tv.kybisis.connect().also { it.start(false) }
        enter(first)
        see("but not to each other")
        first.close()
        press("Bring everything from here")
        see("This device leaves the devices it is connected to now")
        press("Bring everything from here")
        val second = tv.kybisis.connect().also { it.start(false) }
        enter(second)
        second.reach<Step.Confirm>()
        second.confirm(true)
        press("Yes, it's the same")
        press("Done")
        for (sync in listOf(tv, phone)) {
            until("both films") { sync.kybisis.list("films").map { it.id }.sorted() == listOf("Heat", "Ran") }
        }
    }

    /** Always chooses the same place. */
    private class Chooser(private val place: Uri) : ActivityResultRegistryOwner {
        override val activityResultRegistry = object : ActivityResultRegistry() {
            override fun <I, O> onLaunch(
                requestCode: Int,
                contract: ActivityResultContract<I, O>,
                input: I,
                options: ActivityOptionsCompat?,
            ) {
                dispatchResult(requestCode, place)
            }
        }
    }

    @Test
    fun `everything goes to a file and comes back`() {
        val phone = open("Phone")
        phone.kybisis.edit(film("Ran"))
        val place = Uri.parse("content://files/copy.age")
        val saved = ByteArrayOutputStream()
        val context = RuntimeEnvironment.getApplication()
        val resolver = shadowOf(context.contentResolver)
        resolver.registerOutputStream(place, saved)
        val chooser = Chooser(place)
        screen.setContent {
            CompositionLocalProvider(LocalActivityResultRegistryOwner provides chooser) {
                MaterialTheme { SyncPanel(phone) }
            }
        }
        press("Export and import")
        press("Export to a file")
        see("It can only be opened with this passphrase")
        val looksLikeOne = Regex("([0-9A-Z]{4}-){6}[0-9A-Z]{4}")
        val isPassphrase = SemanticsMatcher("a passphrase") { node ->
            node.config.getOrNull(SemanticsProperties.Text).orEmpty().any { looksLikeOne.matches(it.text) }
        }
        val passphrase = screen.onNode(isPassphrase).fetchSemanticsNode().config[SemanticsProperties.Text].first().text
        press("Done")

        phone.kybisis.edit(listOf(Edit.Delete("films", "Ran")) + film("Heat"))
        resolver.registerInputStream(place, ByteArrayInputStream(saved.toByteArray()))
        press("Export and import")
        press("Import a file")
        see("Passphrase of the file")
        screen.onNodeWithText("Passphrase of the file").performTextInput("wrong")
        press("Open")
        see("the passphrase does not open this file")
        screen.onNodeWithText("Passphrase of the file").performTextClearance()
        screen.onNodeWithText("Passphrase of the file").performTextInput(passphrase)
        press("Open")
        see("1 item is different here or was deleted.")
        press("Add, and replace what is different")
        see("Imported.")
        assertEquals(listOf("Heat", "Ran"), phone.kybisis.list("films").map { it.id })
        press("Back")
        assertEquals(emptyList<String>(), context.cacheDir.list().orEmpty().filter { it.endsWith(".age") })
    }

    @Test
    fun `what was changed lately can be taken back`() {
        val phone = open("Phone")
        phone.kybisis.edit(film("Ran") + film("Heat"))
        phone.kybisis.edit(listOf(Edit.Delete("films", "Ran")))
        show(phone)
        press("Recently changed")
        see("Ran: deleted")
        see("Heat and 1 more: added")
        screen.onNode(hasContentDescription("Undo: Ran: deleted")).performScrollTo().performClick()
        see("Ran: added")
        assertEquals(listOf("Heat", "Ran"), phone.kybisis.list("films").map { it.id })
        press("Back")
        see("Not connected to other devices")
    }

    @Test
    fun `it says why a code does not work`() {
        show(open("Phone"))
        press("Start syncing")
        press("Yes, connect to it")
        see("The service can't be reached.")
        press("Back")
        server.start()
        press("Start syncing")
        press("Yes, connect to it")
        see("Enter the code from the other device")
        screen.onNodeWithText("Enter the code from the other device").performTextInput("https://example.org/")
        press("Continue")
        see("That isn't a code for connecting.")
        press("Back")
        see("Not connected to other devices")
    }

    @Test
    fun `a remote control has something to press on each screen`() {
        shadowOf(RuntimeEnvironment.getApplication().packageManager)
            .setSystemFeature(PackageManager.FEATURE_TOUCHSCREEN, false)
        server.start()
        show(open("Living room"))
        see("Start syncing")
        screen.onNodeWithText("Start syncing").assertIsFocused()
        press("Start syncing")
        press("Yes, connect to it")
        // The pad for digits.
        see("Enter the code from the other device")
        see("7")
        screen.onNodeWithText("1").assertIsFocused()
        for (digit in listOf("4", "0", "7", "1")) press(digit)
        see("407-1")
        press("⌫")
        see("407")
        press("Back")
        see("Not connected to other devices")
        press("Earlier versions")
        see("There are no earlier versions")
        screen.onNodeWithText("Back").assertIsFocused()
    }
}
