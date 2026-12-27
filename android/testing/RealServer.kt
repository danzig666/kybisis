package io.github.danzig666.kybisis.testing

import java.io.File
import java.io.IOException
import java.net.HttpURLConnection
import java.net.ServerSocket
import java.net.URI
import java.nio.file.Files
import java.util.concurrent.TimeUnit

/** A folder for the files of a test, and a Kybisis server on this computer. */
class RealServer : AutoCloseable {
    val dir: File = Files.createTempDirectory("kybisis-").toFile()
    val origin = "http://127.0.0.1:${ServerSocket(0).use { it.localPort }}"
    private val program = System.getProperty("kybisis.programs") + "/kybisis"
    private val config = File(dir, "kybisis.toml")
    private var process: Process? = null

    /** [create]: who may make a vault. [password]: what allows it as well. */
    fun start(create: String = "key", password: String? = null) {
        config.writeText(
            """
            origin = "$origin"
            listen = "${origin.removePrefix("http://")}"
            data_dir = "data"
            create = "$create"
            ${password?.let { "password = \"$it\"" }.orEmpty()}
            [tls]
            mode = "off"
            """.trimIndent(),
        )
        process = ProcessBuilder(program, "serve", "--config", config.path)
            .redirectErrorStream(true).redirectOutput(File(dir, "log")).start()
        until("the server") {
            try {
                (URI("$origin/healthz").toURL().openConnection() as HttpURLConnection).responseCode == 200
            } catch (_: IOException) {
                false
            }
        }
    }

    /** What a user enters on the first device. */
    fun setupLink(): String {
        val process = ProcessBuilder(program, "link", "--config", config.path).start()
        val link = process.inputStream.bufferedReader().readLine().trim()
        check(process.waitFor(10, TimeUnit.SECONDS)) { "no setup link" }
        return link
    }

    fun stop() {
        process?.destroy()
        process?.waitFor()
    }

    override fun close() {
        stop()
        dir.deleteRecursively()
    }
}

fun until(what: String, isSo: () -> Boolean) = until({ what }, isSo)

fun until(what: () -> String, isSo: () -> Boolean) {
    // Without a server, connecting tries for 20 seconds before it says so.
    val end = System.nanoTime() + 40_000_000_000
    while (!isSo()) {
        check(System.nanoTime() < end) { "not in time: ${what()}" }
        Thread.sleep(20)
    }
}
