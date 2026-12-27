package io.github.danzig666.kybisis

import android.app.Application
import android.os.Build
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/** An app's synced content, and a way to hear about news. */
class Sync private constructor(options: Options, network: Network) {
    private val count = MutableStateFlow(0L)

    /** Rises when there is something new to see, in the content, the status or while connecting. */
    val changes: StateFlow<Long> = count.asStateFlow()

    val kybisis: Kybisis = Kybisis.open(
        options,
        network,
        object : Listener {
            override fun changed() = count.update { it + 1 }
        },
    )

    companion object {
        /** The one that [start] made in this process. */
        @Volatile
        var current: Sync? = null
            private set

        /** Only opens the file. The caller says whether it is visible, and when to sync. */
        fun open(options: Options, network: Network = HttpNetwork()) = Sync(options, network)

        /**
         * Call this once, in the `onCreate` of the application, because Android also starts it to sync
         * in the background. The content is where the phone's own backups do not look: they would make a
         * second device with the identity of this one.
         *
         * [app] must never change. [relay] is a server where codes for connecting are exchanged. With
         * [isLive], a request stays open while the app is visible, so that changes from other devices arrive
         * within a second. Without it, they arrive when the app opens, and about once an hour. With the
         * [password] of the server, the user of the first device is not asked for it. Whoever has the app can
         * find it there.
         */
        fun start(
            application: Application,
            app: String,
            relay: String? = null,
            deviceName: String = Build.MODEL,
            isShared: Boolean = false,
            isLive: Boolean = false,
            password: String? = null,
        ): Sync {
            check(current == null) { "it was started already" }
            val file = File(application.noBackupFilesDir, "kybisis.db")
            val sync = open(Options(file.path, app, deviceName, relay, isShared, isLive, password))
            current = sync
            Presence(application, sync.kybisis).begin()
            return sync
        }
    }
}
