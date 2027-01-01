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

    /** Capture-width target the desktop asked for (0 = keep the 540p default). */
    @Volatile private var requestedMaxWidth = 0
    /** JPEG quality ceiling the desktop asked for (0 = keep 65). The
     *  adaptive ladder may step below it under link pressure, never above. */
    @Volatile private var requestedQuality = 0

    /** Adaptive link ladder, adapted to Lynko's JPEG path from the tiered
     *  adaptive controller Another runs on its desktop (`useAdaptiveBitrate`):
     *  Zfinix/another is MIT-licensed (https://github.com/Zfinix/another) —
     *  only the tier/backoff idea is adapted here, the implementation below is
     *  rewritten for Lynko's JPEG + latest-wins pipeline, no Another code copied.
     *  The user's preset is the ceiling; under sustained send pressure the
     *  session steps down one tier at a time — JPEG quality first (free, live),
     *  then the frame-rate cap (live), and only last the capture width (surface
     *  rebuilt on the SAME MediaProjection, so no reconnect and no new consent).
     *  Recovery walks back up after a stable window, with a cooldown after
     *  every change and an exponential block on a tier that failed right after
     *  an upgrade — the same anti-flap rules, with drop counts standing in for
     *  decoder lag/queue size (JPEG has no decode backlog: frames are coalesced
     *  before they are sent, so a replaced frame is the pressure signal). */
    private class Tier(val qualityDrop: Int, val maxFps: Int, val widthScale: Float)
    private val tiers = arrayOf(
        Tier(0, 30, 1f),
        Tier(10, 30, 1f),
        Tier(18, 24, 1f),
        Tier(25, 24, 0.75f),
        Tier(30, 15, 0.75f),
        Tier(35, 15, 0.5f),
    )
    /** 1-second samples with at least this many replaced frames count as
     *  pressure; a sample this heavy is "severe" and steps two tiers at once. */
    private val DEGRADED_DROPS_PER_SEC = 2
    private val SEVERE_DROPS_PER_SEC = 8
    private val DEGRADED_SAMPLES = 2
    private val STABLE_SAMPLES = 10
    /** An idle screen still emits ~1 frame/s; that is not evidence the link
     *  can carry a full-rate stream, so only samples at or above this send
     *  rate count toward recovery (otherwise an idle phone climbs back to the
     *  top tier and the next swipe slams into the same congested link). */
    private val STABLE_MIN_SENDS_PER_SEC = 3
    private val DOWNGRADE_COOLDOWN_MS = 3_000L
    private val UPGRADE_COOLDOWN_MS = 5_000L
    private val FAILED_UPGRADE_WINDOW_MS = 15_000L
    private val BLOCK_MIN_MS = 30_000L
    private val BLOCK_MAX_MS = 300_000L

    private val adaptLock = Any()
    @Volatile private var tierIndex = 0
    @Volatile private var frameIntervalMs = 33L
    private var windowStart = 0L
    private var windowDrops = 0
    private var windowSends = 0
    private var degradedSamples = 0
    private var stableSamples = 0
    private var lastChangeAt = 0L
    private var lastUpgradeAt = 0L
    private var blockedTier = -1
    private var blockedUntil = 0L
    private var blockMs = BLOCK_MIN_MS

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

    /** JPEG quality ceiling: the desktop's preset wins, otherwise the tuned 65
     *  default. The adaptive ladder only ever dips BELOW this. */
    private fun qualityCeiling() = if (requestedQuality > 0) requestedQuality else 65

    private fun qualityForTier(i: Int): Int {
        val ceiling = qualityCeiling()
        // requestedQuality may legally be 30; never pass min > max to coerceIn.
        return (ceiling - tiers[i].qualityDrop).coerceIn(minOf(30, ceiling), ceiling)
    }

    /** Base capture width for the current tier: preset target × tier scale. */
    private fun tierBaseWidth(): Int {
        val base = if (requestedMaxWidth > 0) requestedMaxWidth else 540
        return (base * tiers[tierIndex].widthScale).toInt().coerceAtLeast(360)
    }

    /** Capture size/density for a width target. Width is clamped to >=360 but
     *  height always follows the panel's real aspect ratio — the old separate
     *  `height.coerceAtLeast(720)` stretched narrow adaptive tiers vertically
     *  (e.g. 360x720 on a 0.449-aspect phone) and would also squash landscape. */
    private fun resolveDims(targetWidth: Int): Triple<Int, Int, Int> {
        val real = ScreenSize.size(context)
        val scale = (targetWidth / real.x.toFloat()).coerceAtMost(1f)
        val w = (real.x * scale).toInt().coerceAtLeast(360)
        val s = w / real.x.toFloat()
        val h = (real.y * s).toInt().coerceAtLeast(1)
        val d = (metrics.densityDpi * s).toInt().coerceAtLeast(120)
        return Triple(w, h, d)
    }

    /** Backpressure feedback from LinkService: a newly captured frame replaced
     *  an unsent one in the latest-wins mailbox. Counted into 1-second samples. */
    fun noteDrop() = noteSample(dropped = true)

    /** A frame left every socket's writer queue cleanly. */
    fun noteClean() = noteSample(dropped = false)

    private fun noteSample(dropped: Boolean) {
        val now = System.currentTimeMillis()
        synchronized(adaptLock) {
            if (dropped) windowDrops++ else windowSends++
            if (windowStart == 0L) { windowStart = now; return }
            if (now - windowStart < 1000L) return
            windowStart = now
            val drops = windowDrops
            val sends = windowSends
            windowDrops = 0
            windowSends = 0
            // No traffic (capture paused / screen idle with no new frames):
            // neither pressure nor stability evidence.
            if (drops == 0 && sends == 0) return
            val current = tierIndex
            val severe = drops >= SEVERE_DROPS_PER_SEC
            val degraded = severe || drops >= DEGRADED_DROPS_PER_SEC
            if (degraded) {
                stableSamples = 0
                degradedSamples++
                if (now - lastChangeAt < DOWNGRADE_COOLDOWN_MS) return
                val steps = when {
                    severe -> 2
                    degradedSamples >= DEGRADED_SAMPLES -> 1
                    else -> return
                }
                // Higher index = lower quality tier.
                val target = (current + steps).coerceAtMost(tiers.size - 1)
                if (target == current) return
                if (lastUpgradeAt > 0 && now - lastUpgradeAt < FAILED_UPGRADE_WINDOW_MS) {
                    // The tier we just upgraded into did not hold: keep it
                    // blocked for a while and back off the block further on
                    // every failure.
                    blockedTier = current
                    blockedUntil = now + blockMs
                    blockMs = (blockMs * 2).coerceAtMost(BLOCK_MAX_MS)
                    lastUpgradeAt = 0L
                }
                applyTierLocked(target, now, drops, sends)
            } else if (drops == 0 && sends >= STABLE_MIN_SENDS_PER_SEC) {
                degradedSamples = 0
                stableSamples++
                if (stableSamples >= STABLE_SAMPLES && now - lastChangeAt >= UPGRADE_COOLDOWN_MS) {
                    // Walk back up one tier (lower index). If that tier already
                    // failed right after an upgrade, wait out its block instead
                    // of skipping past it into an even heavier tier.
                    val candidate = current - 1
                    val blocked = candidate >= 0 && blockedTier == candidate && now < blockedUntil
                    if (candidate >= 0 && !blocked) {
                        lastUpgradeAt = now
                        applyTierLocked(candidate, now, drops, sends)
                    }
                }
            } else if (drops == 0) {
                // Quiet wire (static screen, ~1 frame/s): no pressure, but too
                // little traffic to call the link healthy — hold the tier.
                degradedSamples = 0
                stableSamples = 0
            } else {
                // 1 drop in a sample: neither degraded nor stable — hold.
                degradedSamples = 0
                stableSamples = 0
            }
        }
    }

    /** Caller holds [adaptLock]. [drops]/[sends] are the sample that triggered it. */
    private fun applyTierLocked(target: Int, now: Long, drops: Int, sends: Int) {
        val prev = tiers[tierIndex]
        tierIndex = target
        val t = tiers[target]
        frameIntervalMs = (1000L / t.maxFps).coerceAtLeast(33L)
        jpegQuality = qualityForTier(target)
        lastChangeAt = now
        degradedSamples = 0
        stableSamples = 0
        Log.i(
            "lynko",
            "adaptive tier $target/${tiers.size - 1} q=$jpegQuality pacing=${frameIntervalMs}ms " +
                "widthScale=${t.widthScale} (drops=$drops sends=$sends/sec)"
        )
        if (t.widthScale != prev.widthScale) {
            // Width is the one knob the capture surface cannot change live:
            // rebuild on the frame handler thread, projection token stays alive.
            handler?.post {
                if (!running) return@post
                val (w, h, _) = resolveDims(tierBaseWidth())
                if (w != width || h != height) safeBuild("adaptive")
            }
        }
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
        synchronized(adaptLock) {
            if (maxWidth > 0) requestedMaxWidth = maxWidth.coerceIn(360, 2160)
            if (quality > 0) requestedQuality = quality.coerceIn(30, 100)
            // A user preset is a fresh starting ceiling: leave any adaptive
            // backoff and its anti-flap state behind. JPEG quality is a
            // per-compress argument, so the next frame uses it immediately
            // without tearing down ImageReader/VirtualDisplay.
            tierIndex = 0
            frameIntervalMs = 33L
            jpegQuality = qualityForTier(0)
            degradedSamples = 0
            stableSamples = 0
            lastUpgradeAt = 0L
            lastChangeAt = System.currentTimeMillis()
            blockedTier = -1
            blockedUntil = 0L
            blockMs = BLOCK_MIN_MS
        }
        // Width-only presets still need a rebuild (the capture surface has to
        // change), but only when the resolved dimensions actually changed.
        if (maxWidth <= 0) return
        handler?.post {
            if (!running) return@post
            val (w, h, _) = resolveDims(tierBaseWidth())
            if (w != width || h != height) safeBuild("quality")
        }
    }

    /** Resolve the effective capture size: the desktop's preset times the
     *  current adaptive tier scale. Re-reads the panel size every time so a
     *  mid-mirror rotation lands on the new aspect ratio. */
    private fun applyRequested() {
        realSize = ScreenSize.size(context)
        val (w, h, d) = resolveDims(tierBaseWidth())
        width = w
        height = h
        density = d
        scaleToDisplay = width / realSize.x.toFloat()
        jpegQuality = qualityForTier(tierIndex)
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
