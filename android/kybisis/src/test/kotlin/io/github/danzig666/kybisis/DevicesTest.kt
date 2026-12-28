package io.github.danzig666.kybisis

import io.github.danzig666.kybisis.testing.RealServer
import io.github.danzig666.kybisis.testing.until
import java.io.File
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/** The Kotlin interface on this computer, with a real server. */
class DevicesTest {
    private val server = RealServer()
    private val opened = mutableListOf<Kybisis>()

    @After
    fun end() {
        opened.forEach { it.shutDown() }
        server.close()
    }

    private fun open(name: String): Kybisis {
        val options = Options(File(server.dir, "$name.db").path, "org.example.test", name, server.origin, isShared = false, isLive = true)
        val listener = object : Listener {
            override fun changed() {}
        }
        return Kybisis.open(options, HttpNetwork(), listener).also { opened += it }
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
        server.start()
        val (tv, phone) = listOf(open("tv"), open("phone"))
        phone.edit(film("from the phone"))
        val (showing, reading) = listOf(tv.connect(), phone.connect())
        showing.enter(server.setupLink())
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
        assertEquals(lost.link, tv.recoverySheet()?.link)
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
    fun `an edit can be taken back`() {
        val phone = open("phone")
        phone.edit(film("Ran"))
        phone.edit(listOf(Edit.Delete("films", phone.list("films").single().id)))
        assertEquals(emptyList<String>(), phone.films())
        val (deleted, added) = phone.recent(9u)
        assertNull(deleted.changes.single().after)
        assertNull(added.changes.single().before)
        phone.undo()
        assertEquals(listOf("Ran"), phone.films())
        phone.undo(added.id)
        assertEquals(emptyList<String>(), phone.films())
        assertThrows(KybisisException::class.java) { phone.undo(999) }
    }

    @Test
    fun `a file carries everything to another device`() {
        val (old, new) = listOf(open("old"), open("new"))
        old.edit(film("on the old phone"))
        val file = File(server.dir, "copy.age").path
        val passphrase = old.exportFile(file)
        assertThrows(KybisisException.Local::class.java) { old.exportFile(file) }
        assertThrows(KybisisException.Other::class.java) { new.previewImport(file, "wrong") }
        assertEquals(1u, new.previewImport(file, passphrase).added)
        assertEquals(emptyList<String>(), new.films())
        new.importFile(file, passphrase, false)
        assertEquals(listOf("on the old phone"), new.films())
        assertEquals(1u, new.importFile(file, passphrase, true).same)
    }

    @Test
    fun `a vault moves to another server, and the other device follows`() {
        server.start()
        val (tv, phone) = listOf(open("tv"), open("phone"))
        val (showing, reading) = listOf(tv.connect(), phone.connect())
        showing.enter(server.setupLink())
        reading.enter(showing.reach<Step.ShowCode> { it.isCreated && it.code != null }.code!!.link)
        listOf(showing, reading).map { it.reach<Step.Confirm>() }
        listOf(showing, reading).forEach { it.confirm(true) }
        listOf(showing, reading).forEach { it.reach<Step.Done>() }
        assertEquals(Moved.NOT, tv.resumeMove())
        RealServer().use { other ->
            other.start()
            assertEquals(Moved.THERE, tv.moveTo(other.setupLink()))
            phone.edit(film("after the move"))
            until("the phone's film on the television") { tv.films() == listOf("after the move") }
            // Nobody needs the old one any more.
            server.stop()
            tv.edit(film("without the old server"))
            until("the television's film on the phone") { phone.films().size == 2 }
        }
    }

    @Test
    fun `without a server everything stays here`() {
        val phone = open("phone")
        val connecting = phone.connect()
        connecting.start(false)
        assertEquals(Trouble.OFFLINE, connecting.reach<Step.Failed>().trouble)
    }
}
