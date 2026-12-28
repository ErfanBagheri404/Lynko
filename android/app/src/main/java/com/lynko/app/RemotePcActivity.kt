package com.lynko.app

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.text.InputType
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.view.ViewConfiguration
import android.view.ViewGroup
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import org.json.JSONObject
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Full-screen native viewer/controller for the PC's screen. Frames arrive as
 * binary "LC1" WebSocket messages over the already-paired link; input goes
 * back as pc_remote_input JSON. No browser, LAN URL, token or QR required.
 *
 * Two control modes:
 *  - Touch: absolute — tapping the image injects at that exact screen point.
 *  - Trackpad: relative virtual pointer with a visible cursor, tap = click,
 *    tap-and-hold then move = drag, two fingers = scroll.
 */
class RemotePcActivity : AppCompatActivity() {

    private lateinit var status: TextView
    private lateinit var remoteView: PcRemoteView
    private lateinit var modeBtn: TextView
    private lateinit var input: EditText
    private lateinit var sendBtn: TextView

    private val handler = Handler(Looper.getMainLooper())
    private val decoder = Executors.newSingleThreadExecutor { r ->
        Thread(r, "lynko-pc-frame-decode").apply { isDaemon = true }
    }
    private val decoding = AtomicBoolean(false)
    private var sessionActive = false
    private var everStarted = false
    private var destroyed = false

    private val frameListener: (ByteArray) -> Unit = remoteFrame@{ bytes ->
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
                if (!destroyed) {
                    remoteView.setFrame(bmp)
                    decoding.set(false)
                }
            }
        }
    }

    private val stateListener: (String, String) -> Unit = { event, msg ->
        handler.post {
            if (destroyed) return@post
            when (event) {
                "started" -> {
                    sessionActive = true
                    everStarted = true
                    status.text = Loc.t("phone", "pc_remote_live")
                    status.setTextColor(ACCENT)
                }
                "stopped" -> {
                    sessionActive = false
                    status.text = Loc.t("phone", "pc_remote_stopped")
                    status.setTextColor(DIM)
                }
                "error" -> {
                    // A start failure leaves no running session; an input error
                    // (e.g. input disabled on the PC) must not make Done skip the
                    // stop request for a server that is still alive.
                    if (!everStarted) sessionActive = false
                    status.text = msg.ifBlank { Loc.t("phone", "pc_remote_failed") }
                    status.setTextColor(Color.parseColor("#ff6b6b"))
                }
            }
        }
    }

    private val linkWatch = object : Runnable {
        override fun run() {
            if (destroyed) return
            if (!PhoneState.link && sessionActive) {
                sessionActive = false
                status.text = Loc.t("phone", "pc_remote_disconnected")
                status.setTextColor(Color.parseColor("#ff6b6b"))
            }
            handler.postDelayed(this, 1000)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        ThemeMode.apply(this)
        super.onCreate(savedInstanceState)
        Loc.init(this)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        window.statusBarColor = Color.BLACK
        window.navigationBarColor = Color.BLACK

        if (!PhoneState.link || LinkService.instance == null) {
            Toast.makeText(this, Loc.t("phone", "pc_remote_disconnected"), Toast.LENGTH_SHORT).show()
            finish()
            return
        }

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(Color.BLACK)
        }

        // Top bar: live status + Done. Kept narrow so the screen gets the height.
        val top = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(Color.parseColor("#0e0e0e"))
            setPadding(dp(14), dp(6), dp(8), dp(6))
        }
        status = TextView(this).apply {
            text = Loc.t("phone", "pc_remote_connecting")
            textSize = 14f
            setTextColor(DIM)
            maxLines = 1
        }
        top.addView(status, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        val done = TextView(this).apply {
            text = Loc.t("phone", "pc_remote_done")
            textSize = 15f
            setTextColor(ACCENT)
            setPadding(dp(12), dp(8), dp(12), dp(8))
            setOnClickListener {
                Haptics.tap(it)
                finish()
            }
        }
        top.addView(done)
        root.addView(top, LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        remoteView = PcRemoteView(this)
        remoteView.onDisconnected = {
            sessionActive = false
            status.text = Loc.t("phone", "pc_remote_disconnected")
            status.setTextColor(Color.parseColor("#ff6b6b"))
        }
        root.addView(remoteView, LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f))

        // Bottom controls: mode switch, text entry for the PC, send.
        val bottom = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setBackgroundColor(Color.parseColor("#0e0e0e"))
            setPadding(dp(8), dp(6), dp(8), dp(6))
        }
        modeBtn = TextView(this).apply {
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
        input = EditText(this).apply {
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
        bottom.addView(input, LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f))
        sendBtn = TextView(this).apply {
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
        root.addView(bottom, LinearLayout.LayoutParams(
            ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT))

        setContentView(root)
        updateModeLabel()
        PcRemoteSession.setListeners(frameListener, stateListener)

        // Ask the desktop to start (or re-attach to) the remote session.
        val svc = LinkService.instance
        if (svc != null && svc.sendToDesktop("pc_remote_start", JSONObject())) {
            status.text = Loc.t("phone", "pc_remote_connecting")
        } else {
            status.text = Loc.t("phone", "pc_remote_disconnected")
            status.setTextColor(Color.parseColor("#ff6b6b"))
        }
        handler.postDelayed(linkWatch, 1000)
    }

    override fun onConfigurationChanged(newConfig: android.content.res.Configuration) {
        super.onConfigurationChanged(newConfig)
        // Manifest handles orientation without recreating; the custom view
        // recomputes its letterboxed image rect on the next layout pass.
        remoteView.requestLayout()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemBars()
    }

    private fun hideSystemBars() {
        @Suppress("DEPRECATION")
        window.decorView.systemUiVisibility = (
            View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
                View.SYSTEM_UI_FLAG_FULLSCREEN or
                View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
                View.SYSTEM_UI_FLAG_LAYOUT_STABLE or
                View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
                View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
            )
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
            status.setTextColor(Color.parseColor("#ff6b6b"))
        }
    }

    override fun onStop() {
        super.onStop()
        // Leaving the viewer (Home, task switch, screen off) must end remote
        // control rather than leaving the PC capturing/streaming in the
        // background. Rotation is handled via configChanges and does not stop.
        if (!isChangingConfigurations) {
            if (sessionActive) {
                LinkService.instance?.sendToDesktop("pc_remote_stop", JSONObject())
                sessionActive = false
            }
            if (!isFinishing) finish()
        }
    }

    override fun onDestroy() {
        destroyed = true
        handler.removeCallbacksAndMessages(null)
        PcRemoteSession.clearListeners()
        // Release any button held by the view before the socket goes.
        remoteView.releaseForFinish()
        if (isFinishing && sessionActive) {
            LinkService.instance?.sendToDesktop("pc_remote_stop", JSONObject())
        }
        decoder.shutdownNow()
        super.onDestroy()
    }

    private fun dp(v: Int): Int = (v * resources.displayMetrics.density + 0.5f).toInt()

    companion object {
        private val ACCENT = Color.parseColor("#f5a623")
        private val DIM = Color.parseColor("#9a9a9a")
    }
}

/**
 * Screen + virtual pointer. Draws the latest frame letterboxed, a visible
 * ring cursor at the injected PC coordinate (never a hidden invisible
 * pointer), and translates gestures into remote input actions.
 */
class PcRemoteView(context: Context) : View(context) {

    var modeTrackpad: Boolean = true
    var onDisconnected: (() -> Unit)? = null

    private var frame: Bitmap? = null
    private val imageRect = RectF()
    private val framePaint = Paint(Paint.FILTER_BITMAP_FLAG or Paint.ANTI_ALIAS_FLAG)
    private val cursorShadow = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        color = Color.argb(190, 0, 0, 0)
        strokeWidth = 5.5f * resources.displayMetrics.density
    }
    private val cursorRing = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        color = Color.WHITE
        strokeWidth = 2.8f * resources.displayMetrics.density
    }
    private val cursorDot = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.FILL
        color = Color.WHITE
    }
    private val borderPaint = Paint(Paint.ANTI_ALIAS_FLAG).apply {
        style = Paint.Style.STROKE
        color = Color.parseColor("#2a2a2a")
        strokeWidth = resources.displayMetrics.density
    }

    /** Injected PC pointer, normalized to the full frame (0..1). */
    private var cursorNx = 0.5f
    private var cursorNy = 0.5f
    private var cursorVisible = true

    private var activePointerId = MotionEvent.INVALID_POINTER_ID
    private var downX = 0f
    private var downY = 0f
    private var lastX = 0f
    private var lastY = 0f
    private var downAt = 0L
    private var moved = false
    private var dragging = false
    private var twoFinger = false
    private var twoFingerMoved = false
    private var scrollAccX = 0f
    private var scrollAccY = 0f
    private var lastMoveSent = 0L
    private var pendingMove: Runnable? = null

    private val slop = ViewConfiguration.get(context).scaledTouchSlop.toFloat()
    private val longPressDelay = 320L

    private val longPress = Runnable {
        if (!dragging && !moved && !twoFinger && activePointerId != MotionEvent.INVALID_POINTER_ID && modeTrackpad) {
            dragging = true
            performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            sendAction(JSONObject().put("type", "down").put("x", cursorNx.toDouble()).put("y", cursorNy.toDouble()).put("button", "left"))
        }
    }

    init {
        isFocusable = true
        isClickable = true
        setBackgroundColor(Color.BLACK)
    }

    fun setFrame(bmp: Bitmap) {
        val old = frame
        frame = bmp
        if (old != null && !old.isRecycled && old !== bmp) old.recycle()
        recomputeRect()
        invalidate()
    }

    override fun onSizeChanged(w: Int, h: Int, oldw: Int, oldh: Int) {
        super.onSizeChanged(w, h, oldw, oldh)
        recomputeRect()
    }

    private fun recomputeRect() {
        val b = frame ?: return
        if (width <= 0 || height <= 0) return
        val vw = width.toFloat()
        val vh = height.toFloat()
        val bw = b.width.toFloat()
        val bh = b.height.toFloat()
        if (bw <= 0f || bh <= 0f) return
        val scale = minOf(vw / bw, vh / bh)
        val dw = bw * scale
        val dh = bh * scale
        val left = (vw - dw) / 2f
        val top = (vh - dh) / 2f
        imageRect.set(left, top, left + dw, top + dh)
    }

    override fun onDraw(canvas: Canvas) {
        super.onDraw(canvas)
        canvas.drawColor(Color.BLACK)
        val b = frame
        if (b != null && !b.isRecycled && !imageRect.isEmpty) {
            canvas.drawBitmap(b, null, imageRect, framePaint)
            canvas.drawRect(imageRect, borderPaint)
        }
        if (cursorVisible && !imageRect.isEmpty) {
            val px = imageRect.left + cursorNx * imageRect.width()
            val py = imageRect.top + cursorNy * imageRect.height()
            val d = resources.displayMetrics.density
            canvas.drawCircle(px, py, 12f * d, cursorShadow)
            canvas.drawCircle(px, py, 12f * d, cursorRing)
            canvas.drawCircle(px, py, 2.2f * d, cursorDot)
        }
    }

    private fun normAt(x: Float, y: Float): Pair<Float, Float> {
        if (imageRect.isEmpty) return Pair(0.5f, 0.5f)
        val nx = ((x - imageRect.left) / imageRect.width()).coerceIn(0f, 1f)
        val ny = ((y - imageRect.top) / imageRect.height()).coerceIn(0f, 1f)
        return Pair(nx, ny)
    }

    private fun sendAction(action: JSONObject): Boolean {
        val ok = PcRemoteSession.sendInput(action)
        if (!ok) {
            pendingMove?.let { removeCallbacks(it) }
            pendingMove = null
            onDisconnected?.invoke()
        }
        return ok
    }

    private fun queueMove() {
        val now = SystemClock.uptimeMillis()
        val wait = 16L - (now - lastMoveSent)
        if (wait <= 0L) {
            pendingMove?.let { removeCallbacks(it) }
            pendingMove = null
            lastMoveSent = now
            sendMove()
        } else if (pendingMove == null) {
            val r = Runnable {
                pendingMove = null
                lastMoveSent = SystemClock.uptimeMillis()
                sendMove()
            }
            pendingMove = r
            postDelayed(r, wait)
        }
    }

    private fun sendMove() {
        sendAction(JSONObject().put("type", "move_to").put("x", cursorNx.toDouble()).put("y", cursorNy.toDouble()))
        invalidate()
    }

    private fun sendScroll(dy: Float) {
        // Natural scrolling: finger up (negative dy) scrolls content up
        // (enigo positive = wheel down), matching the browser remote.
        sendAction(JSONObject().put("type", "scroll").put("dx", 0).put("dy", (-dy).toDouble()))
    }

    override fun onTouchEvent(event: MotionEvent): Boolean {
        when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                activePointerId = event.getPointerId(0)
                downX = event.x
                downY = event.y
                lastX = downX
                lastY = downY
                moved = false
                dragging = false
                twoFinger = false
                twoFingerMoved = false
                scrollAccX = 0f
                scrollAccY = 0f
                downAt = SystemClock.uptimeMillis()
                cursorVisible = true
                if (modeTrackpad) {
                    removeCallbacks(longPress)
                    postDelayed(longPress, longPressDelay)
                } else {
                    val (nx, ny) = normAt(downX, downY)
                    cursorNx = nx
                    cursorNy = ny
                    dragging = true
                    invalidate()
                    sendAction(JSONObject().put("type", "down").put("x", nx.toDouble()).put("y", ny.toDouble()).put("button", "left"))
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    removeCallbacks(longPress)
                    if (dragging) {
                        dragging = false
                        sendAction(JSONObject().put("type", "up").put("button", "left"))
                    }
                    twoFinger = true
                    twoFingerMoved = false
                    moved = true
                    val cx = (event.getX(0) + event.getX(1)) / 2f
                    val cy = (event.getY(0) + event.getY(1)) / 2f
                    lastX = cx
                    lastY = cy
                    scrollAccX = 0f
                    scrollAccY = 0f
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (twoFinger && event.pointerCount >= 2) {
                    val cx = (event.getX(0) + event.getX(1)) / 2f
                    val cy = (event.getY(0) + event.getY(1)) / 2f
                    val dx = cx - lastX
                    val dy = cy - lastY
                    if (kotlin.math.hypot(dx.toDouble(), dy.toDouble()) > slop * 0.5) {
                        twoFingerMoved = true
                    }
                    lastX = cx
                    lastY = cy
                    // Accumulate sub-notch motion so slow scrolls still move.
                    scrollAccX += dx * 0.02f
                    scrollAccY += dy * 0.02f
                    if (kotlin.math.abs(scrollAccX) >= 1f || kotlin.math.abs(scrollAccY) >= 1f) {
                        val sx = scrollAccX.toInt()
                        val sy = scrollAccY.toInt()
                        scrollAccX -= sx
                        scrollAccY -= sy
                        if (sy != 0) sendScroll(sy.toFloat())
                        if (sx != 0) {
                            sendAction(JSONObject().put("type", "scroll").put("dx", sx.toDouble()).put("dy", 0))
                        }
                    }
                } else {
                    val idx = event.findPointerIndex(activePointerId)
                    if (idx < 0) return true
                    val x = event.getX(idx)
                    val y = event.getY(idx)
                    if (modeTrackpad) {
                        val dx = x - lastX
                        val dy = y - lastY
                        if (!moved && kotlin.math.hypot((x - downX).toDouble(), (y - downY).toDouble()) > slop) {
                            moved = true
                            removeCallbacks(longPress)
                        }
                        if (moved) {
                            val w = if (width > 0) width.toFloat() else 1f
                            val h = if (height > 0) height.toFloat() else 1f
                            // Slightly amplified relative movement: one comfortable
                            // thumb swipe crosses most of a 1080p desktop.
                            cursorNx = (cursorNx + dx / w * 1.35f).coerceIn(0f, 1f)
                            cursorNy = (cursorNy + dy / h * 1.35f).coerceIn(0f, 1f)
                            queueMove()
                        }
                        lastX = x
                        lastY = y
                    } else {
                        val (nx, ny) = normAt(x, y)
                        cursorNx = nx
                        cursorNy = ny
                        invalidate()
                        sendAction(JSONObject().put("type", "move_to").put("x", nx.toDouble()).put("y", ny.toDouble()))
                    }
                }
            }
            MotionEvent.ACTION_POINTER_UP -> {
                // A quick stationary two-finger tap is a right click, matching
                // the browser remote. Once the fingers scroll or drag, never click.
                if (twoFinger && !twoFingerMoved && SystemClock.uptimeMillis() - downAt < 300) {
                    sendMove()
                    sendAction(JSONObject().put("type", "click").put("button", "right"))
                }
                // Drop back to the remaining finger without synthesizing a click.
                val upIdx = event.actionIndex
                val remain = if (upIdx == 0) 1 else 0
                if (remain < event.pointerCount) {
                    val id = event.getPointerId(remain)
                    activePointerId = id
                    lastX = event.getX(remain)
                    lastY = event.getY(remain)
                    moved = true
                }
                twoFinger = false
            }
            MotionEvent.ACTION_UP -> {
                removeCallbacks(longPress)
                pendingMove?.let { removeCallbacks(it); pendingMove = null }
                if (modeTrackpad) {
                    if (dragging) {
                        dragging = false
                        sendAction(JSONObject().put("type", "up").put("button", "left"))
                    } else if (!moved && !twoFinger && SystemClock.uptimeMillis() - downAt < 300) {
                        // Ensure the pointer sits at the cursor before clicking.
                        sendMove()
                        sendAction(JSONObject().put("type", "click").put("button", "left"))
                    }
                } else {
                    dragging = false
                    sendAction(JSONObject().put("type", "up").put("button", "left"))
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                twoFinger = false
                performClick()
            }
            MotionEvent.ACTION_CANCEL -> {
                removeCallbacks(longPress)
                pendingMove?.let { removeCallbacks(it); pendingMove = null }
                if (dragging) {
                    dragging = false
                    sendAction(JSONObject().put("type", "up").put("button", "left"))
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                twoFinger = false
            }
        }
        return true
    }

    override fun performClick(): Boolean {
        super.performClick()
        return true
    }

    /** Called before teardown so a held drag button can't stay stuck on the PC. */
    fun releaseForFinish() {
        removeCallbacks(longPress)
        pendingMove?.let { removeCallbacks(it) }
        pendingMove = null
        if (dragging) {
            dragging = false
            sendAction(JSONObject().put("type", "up").put("button", "left"))
        }
    }
}
