package com.lynko.app

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.Build
import android.provider.Telephony
import android.telephony.SmsManager
import org.json.JSONArray
import org.json.JSONObject

/** SMS over the control link (Companion, PR #21).
 *
 *  Read paths go straight to the `sms` provider. Sending uses the default SIM
 *  through SmsManager. Opening a thread marks its inbox rows read, like the
 *  system messaging app. Display names come from ContactNames (``""`` when the
 *  number is unknown or READ_CONTACTS is denied; the desktop then shows it raw).
 */
object SmsSidecar {
    private var rx: BroadcastReceiver? = null

    /** Newest thread per address, newest first. */
    fun threads(ctx: Context): JSONArray {
        val out = JSONArray()
        val cols = arrayOf(
            Telephony.Sms._ID, Telephony.Sms.THREAD_ID, Telephony.Sms.ADDRESS,
            Telephony.Sms.BODY, Telephony.Sms.DATE, Telephony.Sms.TYPE,
            Telephony.Sms.READ,
        )
        ctx.contentResolver.query(
            Telephony.Sms.CONTENT_URI, cols, null, null, "${Telephony.Sms.DATE} DESC",
        )?.use { c ->
            val seen = HashSet<Long>()
            val unread = unreadCounts(ctx)
            while (c.moveToNext()) {
                val threadId = c.getLong(1)
                if (!seen.add(threadId)) continue
                val ts = c.getLong(4)
                out.put(threadJson(ctx, threadId, c.getString(2) ?: "", c.getString(3) ?: "", ts, unread[threadId] ?: 0))
            }
        }
        return out
    }

    /** Oldest → newest so the desktop can append without re-sorting. */
    fun messages(ctx: Context, threadId: Long, limit: Int): JSONArray {
        val out = JSONArray()
        val cols = arrayOf(
            Telephony.Sms._ID, Telephony.Sms.ADDRESS, Telephony.Sms.BODY,
            Telephony.Sms.DATE, Telephony.Sms.TYPE,
        )
        ctx.contentResolver.query(
            Telephony.Sms.CONTENT_URI, cols, "${Telephony.Sms.THREAD_ID}=?",
            arrayOf(threadId.toString()), "${Telephony.Sms.DATE} DESC LIMIT $limit",
        )?.use { c ->
            while (c.moveToNext()) {
                val msg = JSONObject()
                    .put("id", c.getLong(0))
                    .put("address", c.getString(1) ?: "")
                    .put("name", ContactNames.of(ctx, c.getString(1) ?: ""))
                    .put("body", c.getString(2) ?: "")
                    .put("ts", c.getLong(3))
                    .put("outgoing", isOutgoing(c.getInt(4)))
                out.put(msg)
            }
        }
        // Best effort: only the default SMS app may write the provider. A
        // failed update leaves the badge on the desktop, which mirrors the
        // clear locally when a thread is opened.
        try {
            ctx.contentResolver.update(
                Telephony.Sms.CONTENT_URI,
                android.content.ContentValues().apply { put(Telephony.Sms.READ, 1) },
                "${Telephony.Sms.THREAD_ID}=? AND ${Telephony.Sms.READ}=0",
                arrayOf(threadId.toString()),
            )
        } catch (_: Exception) {
        }
        // Reverse into ascending order without a second query.
        val asc = JSONArray()
        for (i in out.length() - 1 downTo 0) asc.put(out.get(i))
        return asc
    }

    /** Returns null on success, else the failure reason. Delivery is not tracked. */
    fun send(ctx: Context, address: String, body: String): String? = try {
        val sms = if (Build.VERSION.SDK_INT >= 31)
            ctx.getSystemService(SmsManager::class.java)
        else @Suppress("DEPRECATION") SmsManager.getDefault()
        val parts = sms.divideMessage(body)
        if (parts.size > 1) sms.sendMultipartTextMessage(address, null, parts, null, null)
        else sms.sendTextMessage(address, null, body, null, null)
        null
    } catch (e: Exception) {
        e.message ?: e.javaClass.simpleName
    }

    private fun isOutgoing(type: Int) =
        type == Telephony.Sms.MESSAGE_TYPE_SENT || type == Telephony.Sms.MESSAGE_TYPE_OUTBOX

    private fun threadJson(ctx: Context, id: Long, address: String, snippet: String, ts: Long, unread: Int) =
        JSONObject()
            .put("id", id)
            .put("address", address)
            .put("name", ContactNames.of(ctx, address))
            .put("snippet", snippet)
            .put("ts", ts)
            .put("unread", unread)

    /** Inbox unread count per thread, one query instead of one per thread. */
    private fun unreadCounts(ctx: Context): Map<Long, Int> {
        val out = HashMap<Long, Int>()
        ctx.contentResolver.query(
            Telephony.Sms.CONTENT_URI, arrayOf(Telephony.Sms.THREAD_ID),
            "${Telephony.Sms.READ}=0 AND ${Telephony.Sms.TYPE}=?",
            arrayOf(Telephony.Sms.MESSAGE_TYPE_INBOX.toString()), null,
        )?.use { c -> while (c.moveToNext()) out.merge(c.getLong(0), 1) { a, b -> a + b } }
        return out
    }

    /** Push inbound SMS while a desktop is linked. Idempotent. */
    fun start(ctx: Context) {
        if (rx != null) return
        val r = object : BroadcastReceiver() {
            override fun onReceive(c: Context, i: Intent) {
                val send = LinkNotifier.broadcaster.get() ?: return
                // Multipart SMS arrives as one intent with N part-sized bodies;
                // join them so the desktop shows one bubble, not one per 160 chars.
                val parts = Telephony.Sms.Intents.getMessagesFromIntent(i) ?: return
                val first = parts.firstOrNull() ?: return
                val body = parts.joinToString("") { it.displayMessageBody ?: it.messageBody ?: "" }
                send(envelope(c, first.originatingAddress ?: "", body, first.timestampMillis))
            }
        }
        try {
            val filter = IntentFilter(Telephony.Sms.Intents.SMS_RECEIVED_ACTION)
            if (Build.VERSION.SDK_INT >= 33)
                ctx.registerReceiver(r, filter, Context.RECEIVER_EXPORTED)
            else @Suppress("DEPRECATION") ctx.registerReceiver(r, filter)
            rx = r
        } catch (_: Exception) {
            rx = null
        }
    }

    fun stop(ctx: Context) {
        val r = rx ?: return
        rx = null
        try { ctx.unregisterReceiver(r) } catch (_: Exception) {}
    }

    private fun envelope(ctx: Context, address: String, body: String, ts: Long): String {
        // The provider assigns the thread id and the broadcast can land before
        // the inbox write. getOrCreateThreadId is the same lookup the messaging
        // app does, so the id matches the thread the desktop would open.
        val threadId = try {
            Telephony.Threads.getOrCreateThreadId(ctx, address)
        } catch (_: Exception) { 0L }
        val msg = JSONObject()
            .put("id", ts) // provider id is only assigned once the inbox write lands
            .put("address", address)
            .put("name", ContactNames.of(ctx, address))
            .put("body", body)
            .put("ts", ts)
            .put("outgoing", false)
        val thread = JSONObject()
            .put("id", threadId)
            .put("address", address)
            .put("name", ContactNames.of(ctx, address))
            .put("snippet", body)
            .put("ts", ts)
            .put("unread", 1)
        return JSONObject()
            .put("t", "sms_incoming")
            .put("d", JSONObject().put("thread", thread).put("message", msg))
            .toString()
    }
}
