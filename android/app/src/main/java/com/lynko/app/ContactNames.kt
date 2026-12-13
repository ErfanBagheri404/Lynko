package com.lynko.app

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.net.Uri
import android.provider.ContactsContract

/** Display names for SMS addresses.
 *
 *  PhoneLookup is the same resolver the system messaging app uses, so the name
 *  matches what the user sees on the phone. Cached per address: a thread list
 *  is one lookup per distinct number, not one per row per redraw. Missing
 *  READ_CONTACTS or an unknown number returns "" and the desktop falls back to
 *  the raw address.
 */
object ContactNames {
    private val cache = HashMap<String, String>()

    fun of(ctx: Context, address: String): String {
        if (address.isBlank()) return ""
        if (ctx.checkSelfPermission(Manifest.permission.READ_CONTACTS) !=
            PackageManager.PERMISSION_GRANTED
        ) return ""
        cache[address]?.let { return it }
        val name = try {
            ctx.contentResolver.query(
                Uri.withAppendedPath(ContactsContract.PhoneLookup.CONTENT_FILTER_URI, Uri.encode(address)),
                arrayOf(ContactsContract.PhoneLookup.DISPLAY_NAME), null, null, null,
            )?.use { c -> if (c.moveToFirst()) c.getString(0) ?: "" else "" } ?: ""
        } catch (_: Exception) {
            ""
        }
        // Only hits are cached: a later grant or an added contact resolves.
        if (name.isNotBlank()) cache[address] = name
        return name
    }
}
