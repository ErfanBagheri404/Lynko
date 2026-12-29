package com.lynko.app

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RectF
import android.content.res.Configuration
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
 * Full-screen host for [RemotePcPanel]. Home embeds the same panel under its
 * "Mirror desktop" mode; this activity keeps the standalone viewer path working.
 */
class RemotePcActivity : AppCompatActivity() {

    private var panel: RemotePcPanel? = null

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
        val host = RemotePcPanel(this, showDone = true) { finish() }
        panel = host
        setContentView(host)
        host.startSession()
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        panel?.onConfigurationChanged()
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

    override fun onStop() {
        super.onStop()
        // Leaving the viewer (Home, task switch, screen off) must end remote
        // control rather than leaving the PC capturing/streaming in the
        // background. Rotation is handled via configChanges and does not stop.
        if (!isChangingConfigurations) {
            panel?.stopSession()
            if (!isFinishing) finish()
        }
    }

    override fun onDestroy() {
        panel?.destroy()
        super.onDestroy()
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
    /// A left-button press (touch-mode drag or trackpad long-press drag) began
    /// during this gesture. A second finger lifting must not turn it into a
    /// right click.
    private var hadDrag = false
    private var scrollAccX = 0f
    private var scrollAccY = 0f
    private var lastMoveSent = 0L
    private var pendingMove: Runnable? = null

    private val slop = ViewConfiguration.get(context).scaledTouchSlop.toFloat()
    private val longPressDelay = 320L

    private val longPress = Runnable {
        if (!dragging && !moved && !twoFinger && activePointerId != MotionEvent.INVALID_POINTER_ID && modeTrackpad) {
            dragging = true
            hadDrag = true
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

    /** Drop the last streamed frame so a stopped session leaves no stale image. */
    fun clearFrame() {
        val old = frame
        frame = null
        if (old != null && !old.isRecycled) old.recycle()
        imageRect.setEmpty()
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

    /**
     * Deliver a queued pointer position immediately. Cancelling a pending move
     * on release without this loses the tail of a drag: the PC sees the up at
     * the last throttled position instead of where the finger stopped.
     * Returns true when a pending move was sent.
     */
    private fun flushPendingMove(): Boolean {
        val r = pendingMove ?: return false
        removeCallbacks(r)
        pendingMove = null
        lastMoveSent = SystemClock.uptimeMillis()
        sendMove()
        return true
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
                hadDrag = false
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
                    hadDrag = true
                    invalidate()
                    sendAction(JSONObject().put("type", "down").put("x", nx.toDouble()).put("y", ny.toDouble()).put("button", "left"))
                }
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                if (event.pointerCount >= 2) {
                    removeCallbacks(longPress)
                    if (dragging) {
                        dragging = false
                        if (modeTrackpad) flushPendingMove()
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
                // the browser remote. Once the fingers scroll or drag (including
                // a left-button drag that the second finger interrupted), never
                // click.
                if (twoFinger && !twoFingerMoved && !hadDrag &&
                    SystemClock.uptimeMillis() - downAt < 300) {
                    if (!flushPendingMove()) sendMove()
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
                if (modeTrackpad) {
                    if (dragging) {
                        dragging = false
                        // Flush before up so the release lands where the finger
                        // actually stopped, not at the last throttled move.
                        flushPendingMove()
                        sendAction(JSONObject().put("type", "up").put("button", "left"))
                    } else if (!moved && !twoFinger && SystemClock.uptimeMillis() - downAt < 300) {
                        // Ensure the pointer sits at the cursor before clicking.
                        pendingMove?.let { removeCallbacks(it) }
                        pendingMove = null
                        sendMove()
                        sendAction(JSONObject().put("type", "click").put("button", "left"))
                    } else {
                        flushPendingMove()
                    }
                } else {
                    pendingMove?.let { removeCallbacks(it) }
                    pendingMove = null
                    dragging = false
                    sendAction(JSONObject().put("type", "up").put("button", "left"))
                }
                activePointerId = MotionEvent.INVALID_POINTER_ID
                twoFinger = false
                performClick()
            }
            MotionEvent.ACTION_CANCEL -> {
                removeCallbacks(longPress)
                if (dragging) {
                    dragging = false
                    if (modeTrackpad) flushPendingMove() else {
                        pendingMove?.let { removeCallbacks(it) }
                        pendingMove = null
                    }
                    sendAction(JSONObject().put("type", "up").put("button", "left"))
                } else {
                    pendingMove?.let { removeCallbacks(it) }
                    pendingMove = null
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
