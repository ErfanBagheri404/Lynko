package com.lynko.app

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioManager
import android.media.MediaPlayer
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import org.json.JSONObject

/** Find-my-phone ring (PR #21). Loops the default ringtone at max ring volume
 *  for at most RING_MS, then stops on its own; restores the previous volume
 *  either way. The ceiling keeps a lost desktop (Wi-Fi drop, kill -9) from
 *  ringing the phone forever. ring_state goes back over the link on both start
 *  and the auto-stop, so the desktop toggle never lies.
 */
object DevRing {
    private const val RING_MS = 10_000L
    private var player: MediaPlayer? = null
    private var savedVolume = -1
    private val main = Handler(Looper.getMainLooper())
    private var ctx: Context? = null
    private val timeout = Runnable { ctx?.let { stop(it) } }

    fun set(ctx: Context, on: Boolean) {
        if (on) {
            if (player != null) return
            val am = ctx.getSystemService(AudioManager::class.java) ?: return
            savedVolume = am.getStreamVolume(AudioManager.STREAM_RING)
            val uri: Uri = Settings.System.DEFAULT_RINGTONE_URI
            try {
                am.setStreamVolume(AudioManager.STREAM_RING, am.getStreamMaxVolume(AudioManager.STREAM_RING), 0)
                player = MediaPlayer().apply {
                    setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_NOTIFICATION_RINGTONE)
                            .setContentType(AudioAttributes.CONTENT_TYPE_SONIFICATION)
                            .build(),
                    )
                    setDataSource(ctx, uri)
                    isLooping = true
                    prepare()
                    start()
                }
                this.ctx = ctx.applicationContext
                main.postDelayed(timeout, RING_MS)
                push(true)
            } catch (_: Exception) {
                stop(ctx)
            }
        } else stop(ctx)
    }

    fun stop(ctx: Context) {
        main.removeCallbacks(timeout)
        this.ctx = null
        player?.let { try { it.stop() } catch (_: Exception) {} ; it.release() }
        player = null
        if (savedVolume >= 0) {
            ctx.getSystemService(AudioManager::class.java)
                ?.setStreamVolume(AudioManager.STREAM_RING, savedVolume, 0)
            savedVolume = -1
        }
        push(false)
    }

    /** Mirror the real ring state so the desktop toggle settles after the cap. */
    private fun push(on: Boolean) {
        val send = LinkNotifier.broadcaster.get() ?: return
        try {
            send(JSONObject().put("t", "ring_state")
                .put("d", JSONObject().put("on", on)).toString())
        } catch (_: Exception) {}
    }
}
