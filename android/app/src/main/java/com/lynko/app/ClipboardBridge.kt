package com.lynko.app

import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.Build

object ClipboardBridge {
    /** Plain text only, and never a clip the app marked sensitive (passwords,
     *  OTP autofill). Android 13+ sets EXTRA_IS_SENSITIVE on those. */
    fun read(ctx: Context): String {
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val clip = cm.primaryClip ?: return ""
        if (clip.itemCount == 0) return ""
        val sensitive = if (Build.VERSION.SDK_INT >= 33) {
            clip.description.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true
        } else false
        if (sensitive) return ""
        return clip.getItemAt(0)?.text?.toString() ?: ""
    }

    fun write(ctx: Context, text: String) {
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(android.content.ClipData.newPlainText("lynko", text))
    }
}
