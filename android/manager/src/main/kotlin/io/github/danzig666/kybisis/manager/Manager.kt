package io.github.danzig666.kybisis.manager

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import io.github.danzig666.kybisis.KybisisException
import io.github.danzig666.kybisis.Options
import io.github.danzig666.kybisis.Sync
import java.io.File

/** An app that let this phone in. */
class Managed(internal val file: File, val sync: Sync) {
    val id: String = file.name
    private val app get() = sync.kybisis.app()

    /** `rdtnative` for `io.github.danzig666.rdtnative`. */
    val name get() = app.substringAfterLast('.').ifEmpty { app }
    val server get() = sync.kybisis.service()?.substringAfter("://").orEmpty()
}

/** The apps that this phone manages. Each has its own file in [dir], and there is nothing else to remember. */
class Manager(private val dir: File, private val deviceName: String) {
    var apps by mutableStateOf<List<Managed>>(emptyList())
        private set

    /** Why some could not be opened. Their files stay. */
    val problems = mutableListOf<String>()

    init {
        dir.mkdirs()
        val files = dir.listFiles().orEmpty().filter { it.name.endsWith(ENDING) }.sortedBy { it.name }
        apps = files.mapNotNull {
            try {
                open(it)
            } catch (e: KybisisException) {
                problems += e.message.orEmpty()
                null
            }
        }
        // Android ended the app before the other device had let it in.
        apps.filterNot(::isIn).forEach(::forget)
    }

    private fun open(file: File): Managed {
        // Digits lead to an app only together with a server. With several, nobody knows which one is meant.
        val server = apps.mapNotNull { it.sync.kybisis.service() }.distinct().singleOrNull()
        return Managed(file, Sync.open(Options(file.path, ANY_APP, deviceName, server, isShared = false)))
    }

    /** One that is not on the list yet, because no app has let it in. */
    fun begin(): Managed = open(File(dir, "${System.currentTimeMillis()}$ENDING"))

    /** Whether the app let this phone in. That stays so if another device removed the phone. */
    fun isIn(app: Managed) = app.sync.kybisis.status().isConnected

    /** Puts it on the list if the app has let it in. */
    fun finish(app: Managed): Boolean {
        if (!isIn(app)) {
            forget(app)
            return false
        }
        if (app !in apps) apps = apps + app
        return true
    }

    /** Deletes what this phone has of the app, and the keys for it. */
    fun forget(app: Managed) {
        apps = apps - app
        app.sync.kybisis.shutDown()
        dir.listFiles().orEmpty().filter { it.name.startsWith(app.file.name) }.forEach { it.delete() }
    }

    fun setVisible(isVisible: Boolean) = apps.forEach { it.sync.kybisis.setVisible(isVisible) }

    fun close() = apps.forEach { it.sync.kybisis.shutDown() }

    private companion object {
        const val ANY_APP = "*"
        const val ENDING = ".db"
    }
}
