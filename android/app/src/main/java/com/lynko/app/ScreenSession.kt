package com.lynko.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Bitmap
import android.graphics.PixelFormat
import android.hardware.display.DisplayManager
import android.media.ImageReader
import android.media.projection.MediaProjection
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import java.io.ByteArrayOutputStream

/** MediaProjection capture -> JPEG frames. Projection is created ONCE by
 * LinkService (consent tokens are single-use) and passed in here.
 *
 * Threading: ALL pipeline work (build/teardown/frame callbacks) runs on the
 * frame handler thread — closing the reader from another thread while a
 * callback is mid-copy segfaults (Bitmap_copyPixelsFromBuffer use-after-free).
 *
 * Screen lock: with AUTO_MIRROR, turning the physical display off stops the
 * compositor feed and on MIUI it does NOT resume on unlock — the mirror goes
 * permanently black. Fix: rebuild the whole capture pipeline (fresh
 * ImageReader + fresh VirtualDisplay re-attached to the same projection)
 * whenever the screen turns back on. */
class ScreenSession(
    private val context: Context,
    private val projection: MediaProjection,
    /** Pipeline creation failed (e.g. consent token consumed/expired —
     * SecurityException from createVirtualDisplay). MUST be handled by the
     * owner: without this the exception dies on the frame HandlerThread and
     * crashes the whole process (observed FATAL EXCEPTION: lynko-frames). */
    private val onFatal: (String) -> Unit = {},
    /** First real frame captured — the moment mirroring is genuinely live.
     * Owners set "mirroring" state here, not at start(), so the UI never
     * claims streaming before frames exist. */
    private val onLive: () -> Unit = {},
    private val onFrame: (ByteArray) -> Unit,
) {
    private val metrics = context.resources.displayMetrics
    // Capture AT 720p directly: the compositor scales on the GPU while
    // composing, so the phone CPU never touches full-res pixels. Encoding
    // 4x fewer pixels is 4x faster AND the desktop decodes 4x smaller
    // frames. Touch coords stay normalized — taps map onto the 720p
    // surface exactly as they did onto the native one.
    //
    // Size source: PHYSICAL panel via ScreenSize (system bars included).
    // Service displayMetrics returns the app window (2400-136=2264 on this
    // device), which produced a 720x1510 VirtualDisplay on a 1080x2400
    // panel — wrong aspect, taps mapped 37% off vertically.
    //
    // Rotation: realSize is re-read on EVERY pipeline build, not once at
    // construction. maximumWindowMetrics follows the live orientation, so a
    // rotated phone produces a landscape VirtualDisplay; the old code kept
    // the portrait dims, squashing landscape into a 540x1200 canvas, and
    // desktop fill(crop) then magnified that distortion.
    private var realSize = ScreenSize.size(context)
    // Capture at 540p: 720p frames saturated the desktop Tauri IPC bridge
    // (211 drops/25s in production logs). 540p halves the per-frame bytes
    // while still looking sharp on the mirrored window. Touch coords stay
    // normalized — same mapping as 720p.
    private var scaleToDisplay = (540f / realSize.x).coerceAtMost(1f)
    private var width = (realSize.x * scaleToDisplay).toInt().coerceAtLeast(360)
    private var height = (realSize.y * scaleToDisplay).toInt().coerceAtLeast(720)
    private var density = (metrics.densityDpi * scaleToDisplay).toInt().coerceAtLeast(120)
    private var lastFrameAt = 0L
    @Volatile private var jpegQuality = 65
    private var drops = 0

    /** Capture-width target the desktop asked for (0 = keep the 540p default). */
    @Volatile private var requestedMaxWidth = 0
    /** JPEG quality ceiling the desktop asked for (0 = keep 65). The
     *  adaptive backoff may still step below it under link pressure. */
    @Volatile private var requestedQuality = 0

    /** Adaptive frame pacing. 33ms = 30fps target on a healthy LAN; the
     *  old fixed 66ms cap made every mirror 15fps by construction. On any
     *  send-side drop (link saturated) the interval backs off toward 66ms
     *  so a congested link degrades to smooth-15 rather than stutter-and-
     *  queue; it recovers one step per clean second. */
    @Volatile private var frameIntervalMs = 33L
    private var cleanFrames = 0
    private var lastAdaptAt = 0L

    // Reused per frame — zero steady-state allocation, no GC churn. Sized
    // from the CURRENT width, so a size change rebuilds them (a JPEG-quality
    // change is live and does not touch the pipeline).
    private var rawBitmap: Bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
    private var row: ByteArray = ByteArray(width * 4)
    // Stride-packing scratch for ImageReader's 64B-aligned rows. Reused like
    // rawBitmap: a fresh allocation here was ~2.6 MB per frame at 540p, every
    // frame, 30 times a second.
    private var packedBuffer: java.nio.ByteBuffer? = null
    private val baos = ByteArrayOutputStream(256 * 1024)

    /** Backpressure feedback from LinkService: when frames are being dropped
     *  on the send side, step JPEG quality down until the link drains.
     *
     *  Deliberately does NOT touch frameIntervalMs. Slowing the pacing looked
     *  like congestion control but it IS the "back and forth": a drop pushed
     *  the rate 33→66ms (15fps) and noteClean only gave back 6ms per SECOND,
     *  so the mirror visibly pumped between 30 and 15fps for seconds after
     *  every burst. Dropping a frame is already free — the link is
     *  latest-wins, nothing queues — so the only lever that actually
     *  reduces bytes (and therefore drops) is the encoder. */
    fun noteDrop() {
        drops++
        if (drops % 2 == 0 && jpegQuality > 50) jpegQuality -= 10
    }

    /** JPEG quality ceiling: the desktop's preset wins, otherwise the
     *  tuned 65 default. The adaptive backoff may dip BELOW this under link
     *  pressure but must never recover ABOVE it — otherwise an eco preset
     *  would silently drift back up to 65. */
    private fun qualityCeiling() = if (requestedQuality > 0) requestedQuality else 65

    /** Called after a frame goes through cleanly — recovers pacing toward
     *  30fps one step per clean second (no thrash: one step per second max,
     *  decided by wall clock, not per frame). */
    fun noteClean() {
        val now = System.currentTimeMillis()
        if (now - lastAdaptAt >= 1000L) {
            lastAdaptAt = now
            if (frameIntervalMs > 33L) frameIntervalMs -= 6L
            if (jpegQuality < qualityCeiling()) {
                jpegQuality = (jpegQuality + 5).coerceAtMost(qualityCeiling())
            }
        }
        cleanFrames++
    }

    private var virtualDisplay: android.hardware.display.VirtualDisplay? = null
    private var reader: ImageReader? = null
    private var thread: HandlerThread? = null
    private var handler: Handler? = null
    // Rotation fires several CONFIGURATION_CHANGED in quick succession —
    // without a debounce every one tears down and rebuilds the pipeline.
    private var lastRotateAt = 0L

    @Volatile private var running = false

    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(c: Context?, i: Intent?) {
            if (i?.action == Intent.ACTION_SCREEN_ON) {
                Log.i("lynko", "screen on — rebuilding capture pipeline")
                handler?.post { safeBuild("rebuild-after-unlock") }
            } else if (i?.action == Intent.ACTION_CONFIGURATION_CHANGED) {
                // Rotation: the panel swapped aspect — rebuild on the new
                // dims (applyRequested re-reads realSize). Without this the
                // mirror kept the old portrait canvas and squashed the
                // landscape feed into it.
                Log.i("lynko", "orientation changed — rebuilding capture pipeline")
                val now = System.currentTimeMillis()
                if (now - lastRotateAt < 800L) return
                lastRotateAt = now
                handler?.post { safeBuild("rebuild-after-rotation") }
            }
        }
    }

    companion object {
        @Volatile private var active: ScreenSession? = null

        /** Re-tune the live capture. A no-op when the mirror is not running,
         *  so a preset clicked in Settings before starting costs nothing.
         *  Runs on the WS thread. A JPEG-quality change applies to the next
         *  compressed frame immediately; only an actual size change tears the
         *  pipeline down (on the frame handler thread and without releasing
         *  the MediaProjection token, so no fresh consent is needed). */
        fun applyQuality(maxWidth: Int, quality: Int) {
            active?.applyQualityLive(maxWidth, quality)
        }
    }

    private fun applyQualityLive(maxWidth: Int, quality: Int) {
        if (maxWidth <= 0 && quality <= 0) return
        if (maxWidth > 0) requestedMaxWidth = maxWidth.coerceIn(360, 2160)
        if (quality > 0) {
            requestedQuality = quality.coerceIn(30, 100)
            // JPEG quality is a per-compress argument: the very next frame
            // uses it. Applying it here instead of rebuilding means a preset
            // change no longer tears down the ImageReader/VirtualDisplay
            // surface and freezes the mirror for a rebuild.
            jpegQuality = requestedQuality
        }
        // Width-only presets still need a rebuild (the capture surface has to
        // change), but only when the resolved dimensions actually changed.
        if (maxWidth <= 0) return
        handler?.post {
            if (!running) return@post
            val real = ScreenSize.size(context)
            val target = if (requestedMaxWidth > 0) requestedMaxWidth else 540
            val scale = (target / real.x.toFloat()).coerceAtMost(1f)
            val w = (real.x * scale).toInt().coerceAtLeast(360)
            val h = (real.y * scale).toInt().coerceAtLeast(720)
            if (w != width || h != height) safeBuild("quality")
        }
    }

    /** Resolve the effective capture size: the desktop's capture width wins,
     *  otherwise the tuned 540p default. Re-reads the panel size every time
     *  so a mid-mirror rotation lands on the new aspect ratio. */
    private fun applyRequested() {
        realSize = ScreenSize.size(context)
        val target = if (requestedMaxWidth > 0) requestedMaxWidth else 540
        scaleToDisplay = (target / realSize.x.toFloat()).coerceAtMost(1f)
        width = (realSize.x * scaleToDisplay).toInt().coerceAtLeast(360)
        height = (realSize.y * scaleToDisplay).toInt().coerceAtLeast(720)
        density = (metrics.densityDpi * scaleToDisplay).toInt().coerceAtLeast(120)
        if (requestedQuality > 0) jpegQuality = requestedQuality
        rawBitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888)
        row = ByteArray(width * 4)
        packedBuffer = null
    }

    fun start() {
        active = this
        // ImageReader callbacks need a looper — the WS thread has none, so
        // give the reader its own background handler thread.
        thread = HandlerThread("lynko-frames").also { it.start() }
        handler = Handler(thread!!.looper)
        running = true

        val f = IntentFilter(Intent.ACTION_SCREEN_ON)
        f.addAction(Intent.ACTION_CONFIGURATION_CHANGED)
        if (Build.VERSION.SDK_INT >= 33) {
            context.registerReceiver(screenReceiver, f, Context.RECEIVER_NOT_EXPORTED)
        } else {
            @Suppress("UnspecifiedRegisterReceiverFlag")
            context.registerReceiver(screenReceiver, f)
        }

        handler?.post { safeBuild("start") }
    }

    /** Idempotent: tears down any existing reader/display, then creates a
     * fresh pair. Called from start() and on every SCREEN_ON. Must run on
     * the frame handler thread. */
    private var liveReported = false
    private fun safeBuild(why: String) {
        if (!running) return
        try { buildPipeline(why) } catch (e: Exception) {
            Log.e("lynko", "capture pipeline failed", e)
            running = false
            stop()
            onFatal(e.message ?: "Capture failed")
        }
    }

    private fun buildPipeline(why: String) {
        // Drop the old pipeline first (in case this is a rebuild).
        virtualDisplay?.surface = null
        reader?.close()
        reader = null
        lastFrameAt = 0L
        applyRequested()

        val r = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 4)
        reader = r
        r.setOnImageAvailableListener({ rr ->
            val img = rr.acquireLatestImage() ?: return@setOnImageAvailableListener
            try {
                // Adaptive fps cap with LATEST-wins: when frames arrive faster
                // than the current interval (30fps healthy → backs off to
                // 15fps under link pressure), skip them — the next frame is
                // fresher, never queue stale. The skip must stay INSIDE the
                // try: returning before finally would leak the acquired
                // Image, and after maxImages (4) leaks acquireLatestImage()
                // returns null forever, silently killing the mirror.
                val now = System.currentTimeMillis()
                if (now - lastFrameAt < frameIntervalMs) return@setOnImageAvailableListener
                lastFrameAt = now
                val plane = img.planes[0]
                val buffer = plane.buffer
                buffer.rewind()
                val stride = plane.rowStride
                if (stride == width * 4) {
                    rawBitmap.copyPixelsFromBuffer(buffer)
                } else {
                    // stride padding (ImageReader rounds rows to 64B): bulk
                    // copy would skew into bands — copy row by row into the
                    // scratch buffer reused across frames.
                    val rowBytes = width * 4
                    val need = rowBytes * height
                    val bb = packedBuffer?.takeIf { it.capacity() >= need }
                        ?: java.nio.ByteBuffer.allocate(need).also { packedBuffer = it }
                    bb.clear()
                    for (y in 0 until height) {
                        buffer.position(y * stride)
                        buffer.get(row, 0, rowBytes)
                        bb.put(row)
                    }
                    bb.rewind()
                    rawBitmap.copyPixelsFromBuffer(bb)
                }
                baos.reset()
                rawBitmap.compress(Bitmap.CompressFormat.JPEG, jpegQuality, baos)
                if (running) {
                    if (!liveReported) { liveReported = true; onLive() }
                    onFrame(baos.toByteArray())
                }
            } catch (e: Exception) {
                Log.w("lynko", "frame encode failed: ${e.message}")
            } finally {
                img.close()
            }
        }, handler)

        if (virtualDisplay != null) {
            virtualDisplay?.surface = r.surface
        } else virtualDisplay = projection.createVirtualDisplay(
            "lynko-capture", width, height, density,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            r.surface, null, null
        )
        Log.i("lynko", "capture pipeline up ($why) ${width}x${height}@$density — pacing ${frameIntervalMs}ms")
    }

    fun stop() {
        running = false
        if (active === this) active = null
        try { context.unregisterReceiver(screenReceiver) } catch (_: Exception) {}
        val h = handler
        if (h != null) {
            h.post { teardown() }
        } else {
            teardown()
        }
    }

    /** Runs on the lynko-frames looper — after any in-flight callback. */
    private fun teardown() {
        virtualDisplay?.release()
        virtualDisplay = null
        reader?.close()
        reader = null
        thread?.quitSafely()
        thread = null
        handler = null
        Log.i("lynko", "screen session stopped")
    }
}
