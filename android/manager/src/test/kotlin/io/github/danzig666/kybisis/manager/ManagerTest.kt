package io.github.danzig666.kybisis.manager

import android.app.Application
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.Canvas
import androidx.activity.ComponentActivity
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.hasClickAction
import androidx.compose.ui.test.hasContentDescription
import androidx.compose.ui.test.hasText
import androidx.compose.ui.test.junit4.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import androidx.compose.ui.test.performTextInput
import io.github.danzig666.kybisis.Connecting
import io.github.danzig666.kybisis.Edit
import io.github.danzig666.kybisis.Options
import io.github.danzig666.kybisis.State
import io.github.danzig666.kybisis.Step
import io.github.danzig666.kybisis.Sync
import io.github.danzig666.kybisis.Value
import io.github.danzig666.kybisis.testing.RealServer
import io.github.danzig666.kybisis.testing.until
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

/** Presses the buttons, with real servers and other devices. Also draws the screens, for people to look at. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "w411dp-h891dp-420dpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
class ManagerTest {
    @get:Rule
    val screen = createAndroidComposeRule<ComponentActivity>()

    private val home = RealServer()
    private val work = RealServer()
    private val dir get() = File(home.dir, "phone")
    private val opened = mutableListOf<AutoCloseable>()
    private var isDark by mutableStateOf(false)

    @Before
    fun touch() = shadowOf(RuntimeEnvironment.getApplication().packageManager)
        .setSystemFeature(PackageManager.FEATURE_TOUCHSCREEN, true)

    @After
    fun end() {
        opened.forEach { it.close() }
        home.close()
        work.close()
    }

    private fun manager() = Manager(dir, "Phone").also { opened += AutoCloseable { it.close() } }

    /** A television that makes a vault for its app. */
    private fun television(server: RealServer, app: String, name: String): Sync {
        val file = File(server.dir, "${opened.size}.db")
        val sync = Sync.open(Options(file.path, app, name, server.origin, isShared = true))
        opened += AutoCloseable { sync.kybisis.shutDown() }
        val connecting = sync.kybisis.connect().also { it.create() }
        connecting.reach<Step.Done>()
        connecting.close()
        return sync
    }

    private fun picture(name: String) {
        screen.waitForIdle()
        val view = screen.activity.window.decorView
        val bitmap = Bitmap.createBitmap(view.width, view.height, Bitmap.Config.ARGB_8888)
        screen.runOnUiThread { view.draw(Canvas(bitmap)) }
        val file = File("build/screens/$name.png").also { it.parentFile!!.mkdirs() }
        file.outputStream().use { bitmap.compress(Bitmap.CompressFormat.PNG, 100, it) }
    }

    private fun see(text: String) =
        screen.waitUntil("“$text”", 40_000) { screen.onAllNodes(hasText(text, substring = true)).fetchSemanticsNodes().isNotEmpty() }

    private fun press(text: String) {
        see(text)
        screen.onNode(hasText(text) and hasClickAction()).performClick()
    }

    private fun pressBelow(text: String) {
        see(text)
        screen.onNode(hasText(text) and hasClickAction()).performScrollTo().performClick()
    }

    private fun pressAdd() {
        val button = hasContentDescription("Add app") and hasClickAction()
        screen.waitUntil("the button", 10_000) { screen.onAllNodes(button).fetchSemanticsNodes().isNotEmpty() }
        screen.onNode(button).performClick()
    }

    private fun back() = screen.onNode(hasContentDescription("All apps")).performClick()

    private inline fun <reified S : Step> Connecting.reach(crossinline isIt: (S) -> Boolean = { true }): S {
        until("${S::class.simpleName}, but ${step()}") { step().let { it is S && isIt(it) } }
        return step() as S
    }

    /** Adds the app of [tv], with what [read] takes from the code on its screen. */
    private fun add(tv: Sync, read: (Step.ShowCode) -> String) {
        val showing = tv.kybisis.connect().also { it.start(false) }
        val code = showing.reach<Step.ShowCode> { it.code != null }
        pressAdd()
        see("Enter the code from the other device")
        screen.onNodeWithText("Enter the code from the other device").performTextInput(read(code))
        press("Continue")
        val question = showing.reach<Step.Confirm>()
        assertTrue(question.asAdmin)
        see(question.value)
        picture("compare")
        showing.confirm(true)
        press("Yes, it's the same")
        press("Done")
        showing.reach<Step.Done>()
        showing.close()
        // It goes on to the app itself.
        see("Everything is synced.")
    }

    @Test
    fun `the code of an app is all it needs`() {
        home.start(create = "open")
        work.start(create = "open")
        val films = television(home, "org.example.films", "Living room")
        val notes = television(work, "org.example.notes", "Laptop")
        films.kybisis.edit(listOf(Edit.Put("films", "Ran", mapOf("title" to Value.Text("Ran")))))
        films.kybisis.sync()
        val manager = manager()
        screen.setContent { Theme(isDark) { ManagerScreen(manager) } }
        see("Manage your synced apps here")
        picture("empty")

        add(films) { it.code!!.link }
        see("Living room")
        picture("app")
        back()
        see("Everything is synced.")
        // Now it knows a server, so digits are enough there.
        val music = television(home, "org.example.music", "Kitchen")
        add(music) { it.code!!.digits!! }
        back()
        add(notes) { it.code!!.link }
        back()
        for (text in listOf("films", "music", "notes", "Living room", "Kitchen", "Laptop")) see(text)
        see(work.origin.substringAfter("://"))
        picture("apps")
        isDark = true
        picture("apps-dark")
        isDark = false

        val phone = manager.apps.first().sync.kybisis
        assertEquals(listOf("Ran"), phone.list("films").map { it.id })
        phone.removeDevice(phone.devices().first { !it.isThis }.key)
        assertEquals(State.REMOVED, films.kybisis.sync().state)

        // Everything is there after a restart.
        manager.close()
        val again = manager()
        assertEquals(listOf("films", "music", "notes"), again.apps.map { it.name })
        assertEquals(2, again.apps.map { it.server }.distinct().size)
        assertTrue(again.apps.all { again.isIn(it) })
    }

    @Test
    fun `an app that it left is forgotten`() {
        home.start(create = "open")
        val tv = television(home, "org.example.films", "Living room")
        val manager = manager()
        screen.setContent { Theme { ManagerScreen(manager) } }
        add(tv) { it.code!!.link }
        pressBelow("Disconnect this device")
        see("This phone forgets what it has of this app.")
        press("Disconnect this device")
        see("Manage your synced apps here")
        assertTrue(manager.apps.isEmpty())
        assertEquals(emptyList<String>(), dir.list().orEmpty().toList())
        assertEquals(State.CURRENT, tv.kybisis.sync().state)
    }

    @Test
    fun `it leaves nothing behind if no app lets it in`() {
        val manager = manager()
        screen.setContent { Theme { ManagerScreen(manager) } }
        pressAdd()
        see("Enter the code from the other device")
        screen.onNodeWithText("Enter the code from the other device").performTextInput("https://example.org/")
        press("Continue")
        see("That isn't a code for connecting.")
        picture("wrong")
        back()
        see("Manage your synced apps here")
        assertEquals(emptyList<String>(), dir.list().orEmpty().toList())
    }
}
