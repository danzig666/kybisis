package io.github.danzig666.kybisis

import java.io.IOException
import java.net.HttpURLConnection
import java.net.URI

/** Sends requests with the network stack of the platform, which knows its certificates and proxies. */
class HttpNetwork : Network {
    override fun send(request: HttpRequest): HttpAnswer {
        try {
            val connection = URI(request.url).toURL().openConnection() as HttpURLConnection
            try {
                return answer(connection, request)
            } finally {
                connection.inputStreamOrNull()?.close()
            }
        } catch (e: IOException) {
            throw NoAnswer.Because(e.toString())
        }
    }

    private fun answer(connection: HttpURLConnection, request: HttpRequest): HttpAnswer {
        connection.requestMethod = request.method
        connection.instanceFollowRedirects = false
        connection.useCaches = false
        connection.connectTimeout = 15_000
        // The service holds some answers back for up to a minute.
        connection.readTimeout = 90_000
        for ((name, value) in request.headers) connection.setRequestProperty(name, value)
        if (request.method == "POST" || request.method == "PUT") {
            connection.doOutput = true
            connection.setFixedLengthStreamingMode(request.body.size)
            connection.outputStream.use { it.write(request.body) }
        }
        val status = connection.responseCode
        val body = connection.inputStreamOrNull()?.use { it.readBytes() } ?: ByteArray(0)
        val headers = connection.headerFields.flatMap { (name, values) ->
            // The status line has no name.
            if (name == null) emptyList() else values.map { Header(name, it) }
        }
        return HttpAnswer(status.toUShort(), headers, body)
    }

    /** What came with the answer, also if it is a refusal. */
    private fun HttpURLConnection.inputStreamOrNull() =
        try {
            if (responseCode >= 400) errorStream else inputStream
        } catch (_: IOException) {
            null
        }
}
