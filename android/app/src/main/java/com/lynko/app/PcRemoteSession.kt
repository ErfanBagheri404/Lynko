package com.lynko.app

import org.json.JSONObject
import java.util.concurrent.atomic.AtomicReference

/**
 * Native phone → PC remote session state. LinkService feeds binary "LC1"
 * frames and pc_remote_* control events here; RemotePcActivity consumes them.
 * Kept as a small singleton because the link lives in a Service and the
 * viewer lives in an Activity with different lifecycles.
 */
object PcRemoteSession {
    @Volatile var active: Boolean = false
        private set

    private val frameListener = AtomicReference<((ByteArray) -> Unit)?>(null)
    private val stateListener = AtomicReference<((String, String) -> Unit)?>(null)

    fun setListeners(onFrame: (ByteArray) -> Unit, onState: (String, String) -> Unit) {
        frameListener.set(onFrame)
        stateListener.set(onState)
    }

    fun clearListeners() {
        frameListener.set(null)
        stateListener.set(null)
        // No listener left means no session to feed: a stale `active` from a
        // stop that never got its desktop reply would let old frames leak into
        // the next session before it is acknowledged.
        active = false
    }

    /** Called on the link thread when the desktop acknowledges start. */
    fun onStarted() {
        active = true
        stateListener.get()?.invoke("started", "")
    }

    fun onStopped() {
        active = false
        stateListener.get()?.invoke("stopped", "")
    }

    fun onError(message: String) {
        stateListener.get()?.invoke("error", message)
    }

    /** Called on the link thread for every "LC1" frame (JPEG bytes only). */
    fun onFrame(jpeg: ByteArray) {
        if (active) frameListener.get()?.invoke(jpeg)
    }

    /** True when the desktop link is up and accepted the send. */
    fun sendInput(action: JSONObject): Boolean {
        val svc = LinkService.instance ?: return false
        return svc.sendToDesktop("pc_remote_input", action)
    }
}
