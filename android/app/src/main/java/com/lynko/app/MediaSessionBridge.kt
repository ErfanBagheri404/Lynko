package com.lynko.app

import android.content.ComponentName
import android.content.Context
import android.media.MediaMetadata
import android.media.session.MediaController
import android.media.session.MediaSessionManager
import android.media.session.PlaybackState
import org.json.JSONObject

/** Now-playing + transport controls for the active media session (PR #21).
 *
 *  getActiveSessions() needs the notification-listener grant, which Lynko
 *  already holds for the notification mirror. When it is revoked (MIUI does
 *  that on reinstall) this returns an object with `error` set instead of
 *  throwing into the socket handler.
 */
object MediaSessionBridge {
    private fun active(ctx: Context): MediaController? = try {
        val mgr = ctx.getSystemService(MediaSessionManager::class.java)
        val comp = ComponentName(ctx, LynkoNotificationListener::class.java)
        // Several apps can hold a session; the playing one is the one the user
        // means, even when a paused session was registered first.
        val all = mgr.getActiveSessions(comp).filter { it.playbackState != null }
        all.firstOrNull { it.playbackState?.state == PlaybackState.STATE_PLAYING } ?: all.firstOrNull()
    } catch (_: Exception) {
        null
    }

    fun state(ctx: Context): JSONObject {
        val c = active(ctx) ?: return JSONObject()
            .put("playing", false)
            .put("error", "no active media session (notification access?)")
        val md = c.metadata
        val ps = c.playbackState
        return JSONObject()
            .put("playing", ps?.state == PlaybackState.STATE_PLAYING)
            .put("title", md?.getString(MediaMetadata.METADATA_KEY_TITLE) ?: "")
            .put("artist", md?.getString(MediaMetadata.METADATA_KEY_ARTIST) ?: "")
            .put("album", md?.getString(MediaMetadata.METADATA_KEY_ALBUM) ?: "")
            .put("app", c.packageName)
            .put("position", (ps?.position ?: 0L).coerceAtLeast(0L))
            .put("duration", md?.getLong(MediaMetadata.METADATA_KEY_DURATION) ?: 0L)
    }

    /** Returns false when no session exists. */
    fun control(ctx: Context, action: String): Boolean {
        val c = active(ctx) ?: return false
        val tc = c.transportControls
        when (action) {
            // TransportControls has no playPause(); decide from live state.
            "toggle" -> if (c.playbackState?.state == PlaybackState.STATE_PLAYING) tc.pause() else tc.play()
            "play" -> tc.play()
            "pause" -> tc.pause()
            "next" -> tc.skipToNext()
            "prev" -> tc.skipToPrevious()
            else -> return false
        }
        return true
    }
}
