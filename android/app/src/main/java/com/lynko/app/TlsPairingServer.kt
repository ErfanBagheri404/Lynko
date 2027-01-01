package com.lynko.app

import android.content.Context
import android.util.Log
import java.io.BufferedInputStream
import java.io.ByteArrayOutputStream
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.SocketTimeoutException
import java.security.cert.X509Certificate
import javax.net.ssl.SSLServerSocket
import javax.net.ssl.SSLSocket

/**
 * Pairing endpoint over pinned TLS 1.3 (replaces the old plaintext NanoHTTPD
 * server on :7912). Every connection must present a client certificate; the
 * handler receives its SPKI fingerprint so a successful PIN pairing can bind
 * the desktop's certificate for the control link.
 */
class TlsPairingServer(
    private val port: Int,
    private val context: Context,
    private val identity: PhoneTls.Identity,
    private val handle: (method: String, path: String, body: String, peerFp: String?) -> Reply,
) {
    data class Reply(val status: Int, val contentType: String, val body: String)

    private val tag = "lynko"
    @Volatile private var running = false
    private var serverSocket: SSLServerSocket? = null
    private var thread: Thread? = null

    fun start() {
        val ctx = PhoneTls.serverSslContext(context, identity, requirePinned = false)
        val ss = ctx.serverSocketFactory.createServerSocket() as SSLServerSocket
        ss.reuseAddress = true
        ss.bind(InetSocketAddress("0.0.0.0", port))
        ss.enabledProtocols = arrayOf("TLSv1.3")
        ss.needClientAuth = true
        serverSocket = ss
        running = true
        thread = Thread({
            Log.i(tag, "pair TLS 1.3 server on :$port fp=${identity.fingerprint.take(12)}…")
            while (running) {
                val sock = try {
                    ss.accept() as SSLSocket
                } catch (e: Exception) {
                    if (running) Log.w(tag, "pair accept: ${e.message}")
                    continue
                }
                Thread({ serve(sock) }, "lynko-pair-tls").apply { isDaemon = true }.start()
            }
        }, "lynko-pair-accept").apply {
            isDaemon = true
            start()
        }
    }

    fun stop() {
        running = false
        try { serverSocket?.close() } catch (_: Exception) {}
        serverSocket = null
        try { thread?.interrupt() } catch (_: Exception) {}
        thread = null
    }

    private fun serve(sock: SSLSocket) {
        try {
            sock.use { s ->
                s.soTimeout = 8000
                s.startHandshake()
                val peerFp = try {
                    (s.session.peerCertificates.firstOrNull() as? X509Certificate)
                        ?.let { PhoneTls.sha256Hex(it.publicKey.encoded) }
                } catch (_: Exception) {
                    null
                }
                val input = BufferedInputStream(s.inputStream)
                val requestLine = readLine(input) ?: return
                val parts = requestLine.split(" ")
                val method = parts.getOrNull(0) ?: return
                val path = (parts.getOrNull(1) ?: "/").substringBefore('?')
                var contentLength = 0
                while (true) {
                    val line = readLine(input) ?: break
                    if (line.isEmpty()) break
                    val colon = line.indexOf(':')
                    if (colon > 0 && line.substring(0, colon).equals("Content-Length", ignoreCase = true)) {
                        contentLength = line.substring(colon + 1).trim().toIntOrNull() ?: 0
                    }
                }
                if (contentLength < 0 || contentLength > 64 * 1024) {
                    writeResponse(s, Reply(413, "application/json", "{\"ok\":false,\"error\":\"body too large\"}"))
                    return
                }
                val bodyBytes = ByteArray(contentLength)
                var read = 0
                while (read < contentLength) {
                    val n = input.read(bodyBytes, read, contentLength - read)
                    if (n < 0) break
                    read += n
                }
                val body = String(bodyBytes, 0, read, Charsets.UTF_8)
                val reply = try {
                    handle(method, path, body, peerFp)
                } catch (e: Exception) {
                    Log.e(tag, "pair handler error", e)
                    Reply(500, "application/json", "{\"ok\":false,\"error\":\"pairing failed\"}")
                }
                writeResponse(s, reply)
            }
        } catch (e: SocketTimeoutException) {
            // A slow/abandoned handshake or probe; nothing to answer.
        } catch (e: Exception) {
            Log.w(tag, "pair TLS connection failed: ${e.javaClass.simpleName}: ${e.message}")
        }
    }

    private fun readLine(input: BufferedInputStream): String? {
        val out = ByteArrayOutputStream()
        while (true) {
            val b = input.read()
            if (b < 0) return if (out.size() == 0) null else out.toString(Charsets.UTF_8.name())
            if (b == '\n'.code) return out.toString(Charsets.UTF_8.name()).trimEnd('\r')
            if (out.size() > 16 * 1024) return null
            out.write(b)
        }
    }

    private fun writeResponse(sock: SSLSocket, reply: Reply) {
        val body = reply.body.toByteArray(Charsets.UTF_8)
        val reason = when (reply.status) {
            200 -> "OK"
            404 -> "Not Found"
            413 -> "Payload Too Large"
            else -> "Error"
        }
        val head = "HTTP/1.1 ${reply.status} $reason\r\n" +
            "Content-Type: ${reply.contentType}\r\n" +
            "Content-Length: ${body.size}\r\n" +
            "Connection: close\r\n\r\n"
        sock.outputStream.write(head.toByteArray(Charsets.US_ASCII))
        sock.outputStream.write(body)
        sock.outputStream.flush()
    }
}
