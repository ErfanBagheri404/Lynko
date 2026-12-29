package com.lynko.app

import android.content.Context
import android.graphics.BitmapFactory
import android.graphics.Color
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.ViewGroup
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Embedded phone ↔ PC remote viewer/controller. Lives inside Home next to the
 * phone mirror mode, and is also the whole content of the full-screen
 * RemotePcActivity. Frames arrive as binary "LC1" WebSocket messages over the
 * already-paired link; input goes back as pc_remote_input JSON.
 *
 * Lifecycle is explicit so Home can stop the desktop capture when the user
 * switches mode/tab or backgrounds the app:
 *  - startSession() attaches listeners and asks the desktop to start/retry.
 *  - stopSession() releases held input, sends pc_remote_stop, drops frames.
 *  - onLinkLost() tears the session down locally when the link disappears.
 */
class RemotePcPanel(
    context: Context,
    private val showDone: Boolean = false,
    private val onDone: (() -> Unit)? = null,
) : LinearLayout(context) {

    private val status: TextView
    private val remoteView: PcRemoteView
    private val modeBtn: TextView
    private val input: EditText
    private val sendBtn: TextView

    private val handler = Handler(Looper.getMainLooper())
    private val decoder = Executors.newSingleThreadExecutor { r ->
        Thread(r, "lynko-pc-frame-decode").apply { isDaemon = true }
    }
    private val decoding = AtomicBoolean(false)
    private var listening = false
    private var sessionRequested = false
    private var sessionActive = false
    private var everStarted = false
    private var destroyed = false
    /// Stop was sent; listeners stay up until the desktop confirms (or 3 s).
    private var stopPending = false
    /// Session is active but frames stopped flowing (PC asleep, network blip).
    private var framesStale = false
    private var lastFrameAt = 0L

    private val frameListener: (ByteArray) -> Unit
    private val stateListener: (String, String) -> Unit
    private val linkWatch: Runnable
    private lateinit var stopTimeout: Runnable

    init {
        orientation = VERTICAL
        setBackgroundColor(Color.BLACK)

        // Top bar: live status (+ Done when hosted full-screen). Kept narrow
        // so the mirrored screen gets the height.
        val top = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(Color.parseColor("#0e0e0e"))
            setPadding(dp(14), dp(6), dp(8), dp(6))
        }
        status = TextView(context).apply {
            text = Loc.t("phone", "pc_remote_disconnected")
            textSize = 14f
            setTextColor(DIM)
            maxLines = 1
        }
        top.addView(status, LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        if (showDone) {
            val done = TextView(context).apply {
                text = Loc.t("phone", "pc_remote_done")
                textSize = 15f
                setTextColor(ACCENT)
                setPadding(dp(12), dp(8), dp(12), dp(8))
                setOnClickListener {
                    Haptics.tap(it)
                    onDone?.invoke()
                }
            }
            top.addView(done)
        }
        addView(top, LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        remoteView = PcRemoteView(context)
        remoteView.onDisconnected = {
            sessionActive = false
            status.text = Loc.t("phone", "pc_remote_disconnected")
            status.setTextColor(DANGER)
        }
        addView(remoteView, LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))

        // Bottom controls: mode switch, text entry for the PC, send.
        val bottom = LinearLayout(context).apply {
            orientation = HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(Color.parseColor("#0e0e0e"))
            setPadding(dp(8), dp(6), dp(8), dp(6))
        }
        modeBtn = TextView(context).apply {
            textSize = 13f
            setTextColor(ACCENT)
            gravity = Gravity.CENTER
            setPadding(dp(10), dp(9), dp(10), dp(9))
            setOnClickListener {
                Haptics.tap(it)
                remoteView.modeTrackpad = !remoteView.modeTrackpad
                updateModeLabel()
            }
        }
        bottom.addView(modeBtn)
        input = EditText(context).apply {
            hint = Loc.t("phone", "pc_remote_type_hint")
            setHintTextColor(Color.parseColor("#7a7a7a"))
            setTextColor(Color.WHITE)
            textSize = 14f
            inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            imeOptions = EditorInfo.IME_ACTION_SEND
            setSingleLine(true)
            setBackgroundColor(Color.TRANSPARENT)
            setPadding(dp(8), dp(6), dp(8), dp(6))
            setOnEditorActionListener { _, actionId, _ ->
                if (actionId == EditorInfo.IME_ACTION_SEND) {
                    sendTyped()
                    true
                } else false
            }
        }
        bottom.addView(input, LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        sendBtn = TextView(context).apply {
            text = Loc.t("phone", "pc_remote_send")
            textSize = 13f
            setTextColor(ACCENT)
            setPadding(dp(12), dp(9), dp(12), dp(9))
            setOnClickListener {
                Haptics.tap(it)
                sendTyped()
            }
        }
        bottom.addView(sendBtn)
        addView(bottom, LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        frameListener = remoteFrame@{ bytes ->
        if (!listening) return@remoteFrame
        lastFrameAt = SystemClock.elapsedRealtime()
        if (framesStale) {
            framesStale = false
            handler.post {
                if (!destroyed && listening && sessionActive) {
                    status.text = Loc.t("phone", "pc_remote_live")
                    status.setTextColor(ACCENT)
                }
            }
        }
        if (!decoding.compareAndSet(false, true)) return@remoteFrame
        decoder.execute {
            val bmp = try {
                BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
            } catch (_: Throwable) {
                null
            }
            if (bmp == null) {
                decoding.set(false)
                return@execute
            }
            handler.post {
                decoding.set(false)
                if (!destroyed && listening) {
                    remoteView.setFrame(bmp)
                } else {
                    bmp.recycle()
                }
            }
        }
    }

        stateListener = { event, msg ->
        handler.post {
            if (destroyed || !listening) return@post
            when (event) {
                "started" -> {
                    sessionRequested = true
                    sessionActive = true
                    everStarted = true
                    stopPending = false
                    framesStale = false
                    lastFrameAt = SystemClock.elapsedRealtime()
                    status.text = Loc.t("phone", "pc_remote_live")
                    status.setTextColor(ACCENT)
                }
                "stopped" -> {
                    stopPending = false
                    endListeningLocally()
                    status.text = Loc.t("phone", "pc_remote_stopped")
                    status.setTextColor(DIM)
                }
                "error" -> {
                    // Errors for a session we already asked to stop (an input
                    // action raced the stop) must not overwrite "stopped" or
                    // end the wait for the desktop's confirmation.
                    if (stopPending) return@post
                    // A start failure leaves no running session; an input error
                    // (e.g. input disabled on the PC) must not make Stop skip the
                    // stop request for a server that is still alive.
                    if (!everStarted) endListeningLocally()
                    status.text = msg.ifBlank { Loc.t("phone", "pc_remote_failed") }
                    status.setTextColor(DANGER)
                }
            }
        }
    }

        linkWatch = object : Runnable {
        override fun run() {
            if (destroyed || !listening) return
            if (!PhoneState.link) {
                onLinkLost()
                return
            }
            // Frames are the liveness signal: a running session with a silent
            // stream (PC suspended, Wi-Fi blip) must not keep claiming "Live".
            if (sessionActive && !framesStale &&
                SystemClock.elapsedRealtime() - lastFrameAt > 3000) {
                framesStale = true
                status.text = Loc.t("phone", "pc_remote_disconnected")
                status.setTextColor(DANGER)
            }
            handler.postDelayed(this, 1000)
        }
    }

        stopTimeout = Runnable {
            if (listening && stopPending) {
                stopPending = false
                endListeningLocally()
                status.text = Loc.t("phone", "pc_remote_stopped")
                status.setTextColor(DIM)
            }
        }

        updateModeLabel()
    }

    /** Ask the desktop to start (or re-attach to) the remote session. */
    fun startSession() {
        if (destroyed || listening) return
        val svc = LinkService.instance
        if (!PhoneState.link || svc == null) {
            showDisconnected()
            return
        }
        listening = true
        sessionRequested = false
        sessionActive = false
        everStarted = false
        stopPending = false
        framesStale = false
        lastFrameAt = 0L
        remoteView.clearFrame()
        PcRemoteSession.setListeners(frameListener, stateListener)
        status.text = Loc.t("phone", "pc_remote_connecting")
        status.setTextColor(DIM)
        if (svc.sendToDesktop("pc_remote_start", JSONObject())) {
            sessionRequested = true
            handler.removeCallbacks(linkWatch)
            handler.postDelayed(linkWatch, 1000)
        } else {
            endListeningLocally()
            showDisconnected()
        }
    }

    /**
     * Leaving the viewer (mode/tab switch, background, screen off) must end
     * remote control rather than leaving the PC capturing/streaming.
     */
    fun stopSession() {
        input.clearFocus()
        (context.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager)
            ?.hideSoftInputFromWindow(input.windowToken, 0)
        if (!listening || stopPending) return
        if (PhoneState.link && (sessionRequested || sessionActive)) {
            // Release any button held by the view before the socket goes.
            remoteView.releaseForFinish()
            sessionActive = false
            if (LinkService.instance?.sendToDesktop("pc_remote_stop", JSONObject()) == true) {
                // Keep listeners until the desktop confirms: leaving now would
                // leave the PC capturing until it times out, and late replies
                // for the dying session must not land as errors in a new one.
                stopPending = true
                status.text = Loc.t("phone", "pc_remote_stopped")
                status.setTextColor(DIM)
                handler.removeCallbacks(stopTimeout)
                handler.postDelayed(stopTimeout, 3000)
                return
            }
        }
        endListeningLocally()
        status.text = Loc.t("phone", "pc_remote_stopped")
        status.setTextColor(DIM)
    }

    /** Link dropped while the panel is open: tear down and show it offline. */
    fun onLinkLost() {
        endListeningLocally()
        showDisconnected()
    }

    fun showDisconnected() {
        status.text = Loc.t("phone", "pc_remote_disconnected")
        status.setTextColor(DANGER)
    }

    fun onConfigurationChanged() {
        // Orientation changes without recreation; the view recomputes its
        // letterboxed image rect on the next layout pass.
        remoteView.requestLayout()
    }

    fun destroy() {
        input.clearFocus()
        if (!listening) {
            // Still make sure a previous stop/error left no listeners behind.
            PcRemoteSession.clearListeners()
        } else {
            stopSession()
        }
        destroyed = true
        handler.removeCallbacksAndMessages(null)
        PcRemoteSession.clearListeners()
        remoteView.clearFrame()
        decoder.shutdownNow()
    }

    /** Drop listeners/frames/timers without sending pc_remote_stop. */
    private fun endListeningLocally() {
        handler.removeCallbacks(linkWatch)
        handler.removeCallbacks(stopTimeout)
        listening = false
        sessionRequested = false
        sessionActive = false
        everStarted = false
        stopPending = false
        framesStale = false
        PcRemoteSession.clearListeners()
        remoteView.clearFrame()
    }

    private fun updateModeLabel() {
        modeBtn.text = if (remoteView.modeTrackpad) Loc.t("phone", "pc_remote_trackpad")
        else Loc.t("phone", "pc_remote_touch")
        modeBtn.setBackgroundResource(R.drawable.btn_outline)
    }

    private fun sendTyped() {
        val text = input.text?.toString().orEmpty()
        if (text.isEmpty()) return
        val ok = PcRemoteSession.sendInput(JSONObject().put("type", "text").put("text", text))
        if (ok) input.setText("") else {
            status.text = Loc.t("phone", "pc_remote_disconnected")
            status.setTextColor(DANGER)
        }
    }

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density + 0.5f).toInt()

    companion object {
        private val ACCENT = Color.parseColor("#f5a623")
        private val DIM = Color.parseColor("#9a9a9a")
        private val DANGER = Color.parseColor("#ff6b6b")
    }
}
