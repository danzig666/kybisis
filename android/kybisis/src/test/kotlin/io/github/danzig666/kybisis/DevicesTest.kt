package io.github.danzig666.kybisis

import java.io.File
import java.net.HttpURLConnection
import java.net.ServerSocket
import java.net.URI
import java.nio.file.Files
import java.util.concurrent.TimeUnit
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/** The Kotlin interface on this computer, with a real server. */
class DevicesTest {
    private val dir: File = Files.createTempDirectory("kybisis-").toFile()
    private val opened = mutableListOf<Kybisis>()
    private var server: Process? = null
    private val origin = "http://127.0.0.1:${ServerSocket(0).use { it.localPort }}"
    private val program = System.getProperty("kybisis.programs") + "/kybisis"

    @After
    fun end() {
        opened.forEach { it.shutDown() }
        server?.destroy()
        server?.waitFor()
        dir.deleteRecursively()
    }

    private fun open(name: String): Kybisis {
        val options = Options(File(dir, "$name.db").path, "org.example.test", name, origin, false)
        val listener = object : Listener {
            override fun changed() {}
        }
        return Kybisis.open(options, HttpNetwork(), listener).also { opened += it }
    }

    private fun serve() {
        val config = File(dir, "kybisis.toml")
        config.writeText(
            """
            origin = "$origin"
            listen = "${origin.removePrefix("http://")}"
            data_dir = "data"
            create = "key"
            [tls]
            mode = "off"
            """.trimIndent(),
        )
        server = ProcessBuilder(program, "serve", "--config", config.path)
            .redirectErrorStream(true).redirectOutput(File(dir, "log")).start()
        until("the server") {
            try {
                (URI("$origin/healthz").toURL().openConnection() as HttpURLConnection).responseCode == 200
            } catch (_: java.io.IOException) {
                false
            }
        }
    }

    private fun setupLink(): String {
        val process = ProcessBuilder(program, "link", "--config", File(dir, "kybisis.toml").path).start()
        val link = process.inputStream.bufferedReader().readLine().trim()
        assertTrue(process.waitFor(10, TimeUnit.SECONDS))
        return link
    }

    private fun until(what: String, isSo: () -> Boolean) = until({ what }, isSo)

    private fun until(what: () -> String, isSo: () -> Boolean) {
        // Without a server, connecting tries for 20 seconds before it says so.
        val end = System.nanoTime() + 40_000_000_000
        while (!isSo()) {
            check(System.nanoTime() < end) { "not in time: ${what()}" }
            Thread.sleep(20)
        }
    }

    private inline fun <reified S : Step> Connecting.reach(crossinline isIt: (S) -> Boolean = { true }): S {
        until({ "${S::class.simpleName}, but ${step()}" }) { step().let { it is S && isIt(it) } }
        return step() as S
    }

    private fun film(title: String) =
        listOf(Edit.Put("films", title, mapOf("title" to Value.Text(title), "seen" to Value.Bool(true))))

    private fun Kybisis.films() = list("films").map { (it.fields["title"] as Value.Text).value }

    @Test
    fun `edits are kept, all of them or none`() {
        val phone = open("phone")
        val nested = mapOf(
            "all" to Value.Fields(
                mapOf("a" to Value.Array(listOf(Value.Null, Value.Int(-7), Value.Float(1.5), Value.Text("é😀")))),
            ),
        )
        phone.edit(listOf(Edit.Put("a", "1", nested)))
        assertEquals(nested, phone.get("a", "1")?.fields)
        assertThrows(KybisisException.Edit::class.java) {
            phone.edit(film("one") + Edit.Patch("films", "nobody", nested))
        }
        assertEquals(emptyList<String>(), phone.films())
        // Two of them would be two writers with one identity.
        assertThrows(KybisisException.Local::class.java) { open("phone") }
    }

    @Test
    fun `two devices connect and share`() {
        serve()
        val (tv, phone) = listOf(open("tv"), open("phone"))
        phone.edit(film("from the phone"))
        val (showing, reading) = listOf(tv.connect(), phone.connect())
        showing.enter(setupLink())
        val code = showing.reach<Step.ShowCode> { it.isCreated && it.code != null }.code!!
        assertEquals(code.width.toInt() * code.width.toInt(), code.modules.size)
        // What the phone's camera gives.
        reading.enter(code.link)
        val questions = listOf(showing, reading).map { it.reach<Step.Confirm>() }
        assertEquals(questions[0].value, questions[1].value)
        assertEquals(listOf("phone", "tv"), questions.map { it.other })
        listOf(showing, reading).forEach { it.confirm(true) }
        listOf(showing, reading).forEach { it.reach<Step.Done>() }

        until("the phone's film on the television") { tv.films() == listOf("from the phone") }
        tv.edit(film("from the television"))
        // Longer than an ordinary change, to go through the bodies in both directions.
        tv.edit((1..300).map { Edit.Put("notes", "$it", mapOf("text" to Value.Text("x".repeat(1000)))) })
        assertEquals(State.CURRENT, phone.sync().state)
        until("everything on the phone") { phone.films().size == 2 && phone.list("notes").size == 300 }

        val lost = tv.newRecoverySheet()
        assertTrue(tv.hasRecoverySheet())
        val replacement = open("replacement")
        val recovering = replacement.connect()
        recovering.enter(lost.link)
        recovering.reach<Step.Done>()
        until("everything on the replacement") { replacement.films().size == 2 }

        // The newest one is first.
        val points = phone.points()
        assertEquals(points.sortedByDescending { it.atMs }, points)
        val point = points.last()
        assertTrue(phone.differences(point.id).isNotEmpty())
        assertThrows(KybisisException::class.java) { phone.removeDevice(ByteArray(3)) }
    }

    @Test
    fun `without a server everything stays here`() {
        val phone = open("phone")
        val connecting = phone.connect()
        connecting.start(false)
        assertEquals(Trouble.OFFLINE, connecting.reach<Step.Failed>().trouble)
    }
}
