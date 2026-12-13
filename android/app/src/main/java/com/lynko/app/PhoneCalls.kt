@file:Suppress("DEPRECATION") // PhoneStateListener fallback below API 31

package com.lynko.app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.CallLog
import android.telecom.TelecomManager
import android.telephony.PhoneStateListener
import android.telephony.TelephonyCallback
import android.telephony.TelephonyManager
import org.json.JSONArray

/** Call log + dial/end for the Companion tab (PR #21).
 *
 *  Answer is deliberately unsupported: there is no public API to pick up an
 *  incoming call (only privileged/system dialers can). Ceiling noted; the
 *  desktop surfaces "answer not supported" from the returned state.
 */
object PhoneCalls {
    fun log(ctx: Context, limit: Int): JSONArray {
        val out = JSONArray()
        val cols = arrayOf(
            CallLog.Calls._ID, CallLog.Calls.NUMBER, CallLog.Calls.CACHED_NAME,
            CallLog.Calls.DATE, CallLog.Calls.TYPE, CallLog.Calls.DURATION,
        )
        ctx.contentResolver.query(
            CallLog.Calls.CONTENT_URI, cols, null, null,
            "${CallLog.Calls.DATE} DESC",
        )?.use { c ->
            // Some CallLog providers reject LIMIT in the sort clause; stop early.
            while (out.length() < limit && c.moveToNext()) {
                out.put(org.json.JSONObject()
                    .put("id", c.getLong(0))
                    .put("number", c.getString(1) ?: "")
                    .put("name", c.getString(2) ?: "")
                    .put("ts", c.getLong(3))
                    .put("kind", kind(c.getInt(4)))
                    .put("duration", c.getLong(5)))
            }
        }
        return out
    }

    private fun kind(type: Int) = when (type) {
        CallLog.Calls.INCOMING_TYPE -> "in"
        CallLog.Calls.OUTGOING_TYPE -> "out"
        CallLog.Calls.MISSED_TYPE -> "missed"
        CallLog.Calls.REJECTED_TYPE -> "rejected"
        CallLog.Calls.BLOCKED_TYPE -> "blocked"
        CallLog.Calls.VOICEMAIL_TYPE -> "voicemail"
        else -> "out"
    }

    /** "dialing" | "ended" | error text. `answer` is not possible in-app. */
    fun act(ctx: Context, action: String, number: String?): String { return when (action) {
        "dial" -> {
            val n = number?.trim().orEmpty()
            if (n.isEmpty()) return "missing number"
            try {
                ctx.startActivity(Intent(Intent.ACTION_CALL, Uri.fromParts("tel", n, null))
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                "dialing"
            } catch (e: Exception) {
                // No CALL_PHONE grant → fall back to the dialer, which the user
                // confirms with one tap. Keeps the feature useful after a deny.
                try {
                    ctx.startActivity(Intent(Intent.ACTION_DIAL, Uri.fromParts("tel", n, null))
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                    "dialer opened"
                } catch (e2: Exception) {
                    e.message ?: "dial failed"
                }
            }
        }
        "end" -> try {
            val tm = ctx.getSystemService(TelecomManager::class.java)
            @Suppress("DEPRECATION") val ok = tm?.endCall() ?: false
            if (ok) "ended" else "end not permitted"
        } catch (e: Exception) {
            e.message ?: "end failed"
        }
        "answer" -> "answer not supported"
        else -> "unknown action $action"
    } }

    /** Live call state ("idle" | "ringing" | "offhook") while a desktop is
     *  linked, so the phone panel settles without polling. Registration is
     *  idempotent; the callback fires on the main looper, which is where
     *  `emit` may be called from. */
    private var watcher: Any? = null

    fun watch(ctx: Context, emit: (String) -> Unit) {
        if (watcher != null) return
        val app = ctx.applicationContext
        val tm = app.getSystemService(TelephonyManager::class.java) ?: return
        val push: (Int) -> Unit = { st -> emit(state(st)) }
        runCatching {
            if (Build.VERSION.SDK_INT >= 31) {
                val cb = object : TelephonyCallback(), TelephonyCallback.CallStateListener {
                    override fun onCallStateChanged(state: Int) = push(state)
                }
                tm.registerTelephonyCallback(app.mainExecutor, cb)
                watcher = cb
            } else {
                val l = object : PhoneStateListener() {
                    override fun onCallStateChanged(state: Int, number: String?) = push(state)
                }
                tm.listen(l, PhoneStateListener.LISTEN_CALL_STATE)
                watcher = l
            }
        }
    }

    fun unwatch(ctx: Context) {
        val w = watcher ?: return
        watcher = null
        runCatching {
            val tm = ctx.applicationContext.getSystemService(TelephonyManager::class.java) ?: return
            if (w is TelephonyCallback) tm.unregisterTelephonyCallback(w)
            else if (w is PhoneStateListener) tm.listen(w, PhoneStateListener.LISTEN_NONE)
        }
    }

    private fun state(st: Int) = when (st) {
        TelephonyManager.CALL_STATE_RINGING -> "ringing"
        TelephonyManager.CALL_STATE_OFFHOOK -> "offhook"
        else -> "idle"
    }
}
