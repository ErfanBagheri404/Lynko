package com.lynko.app

import android.content.ClipboardManager
import android.content.Context

/**
 * Clipboard sync (Samsung Flow parity):
 *  - clipboard watch loop phone → desktop
 *  - write desktop → phone via ClipboardBridge
 *
 * The system fires onPrimaryClipChanged, but Android 10+ only gives an app the
 * clipboard while it has focus or is the active input method. So phone→PC
 * sync works while Lynko is open in front, or from any app when "Lynko
 * Keyboard" is the active keyboard. Poll every 2s as a fallback for listener
 * callbacks that get dropped while the process is alive.
 */
object ClipSync {
    /** Wire cap shared with the desktop (UClip uses 256 KiB; Lynko keeps a
     *  tighter 64 KiB so a copied log/dump can never wedge the control link). */
    const val MAX_TEXT_BYTES = 64 * 1024
    @Volatile private var lastPushed = ""
    @Volatile private var watching = false
    private var cm: ClipboardManager? = null
    private var listener: ClipboardManager.OnPrimaryClipChangedListener? = null
    private var poller: Thread? = null

    fun start(ctx: Context, push: (String) -> Unit) {
        if (watching) return
        watching = true
        lastPushed = ClipboardBridge.read(ctx)
        val manager = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm = manager
        // Listener is REMOVED in stop(): re-adding per link otherwise piles up
        // listeners bound to dead sockets across reconnects.
        val l = ClipboardManager.OnPrimaryClipChangedListener {
            if (!watching) return@OnPrimaryClipChangedListener
            val text = try { ClipboardBridge.read(ctx) } catch (e: Exception) { "" }
            if (shouldPush(text)) {
                lastPushed = text
                push(buildJson(text))
            }
        }
        listener = l
        manager.addPrimaryClipChangedListener(l)
        // Android 10+ blocks clipboard reads for background apps; the listener
        // alone is unreliable, so also poll while a link is active. stop()
        // interrupts this thread — without that, a wake during the 2s sleep pushed to
        // the CLOSED socket (WebsocketNotConnectedException killed the
        // process, taking the accessibility service with it).
        poller = Thread {
            while (watching) {
                try {
                    Thread.sleep(2000)
                    if (!watching) break
                    val text = try { ClipboardBridge.read(ctx) } catch (e: Exception) { "" }
                    if (shouldPush(text)) {
                        lastPushed = text
                        push(buildJson(text))
                    }
                } catch (_: InterruptedException) { break }
            }
        }.also { it.start() }
    }

    fun stop() {
        watching = false
        try { cm?.removePrimaryClipChangedListener(listener) } catch (_: Exception) {}
        cm = null
        listener = null
        poller?.interrupt()
        poller = null
    }

    /** Desktop wrote the phone clipboard — don't echo it back. */
    fun markLocal(text: String) { lastPushed = text }

    /** Blank, oversized or already-seen clips never hit the socket. */
    private fun shouldPush(text: String): Boolean =
        text.isNotBlank() && text != lastPushed && text.toByteArray(Charsets.UTF_8).size <= MAX_TEXT_BYTES

    private fun buildJson(text: String): String =
        org.json.JSONObject()
            .put("t", "clipboard")
            .put("d", org.json.JSONObject().put("text", text))
            .toString()
}
