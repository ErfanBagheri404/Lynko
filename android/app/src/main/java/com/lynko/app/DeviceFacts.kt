package com.lynko.app

import android.bluetooth.BluetoothManager
import android.content.Context
import android.net.wifi.WifiManager
import android.os.Build
import org.json.JSONObject

/** Read-only device facts for the Companion header (PR #21). */
object DeviceFacts {
    fun read(ctx: Context): JSONObject {
        val wm = ctx.applicationContext.getSystemService(WifiManager::class.java)
        @Suppress("DEPRECATION")
        val ssid = try { wm?.connectionInfo?.ssid?.trim('"') ?: "" } catch (_: Exception) { "" }
        val ip = try {
            @Suppress("DEPRECATION")
            val raw = wm?.connectionInfo?.ipAddress ?: 0
            // ipAddress is little-endian: byte 0 is the first octet.
            if (raw == 0) "" else listOf(0, 8, 16, 24).joinToString(".") {
                ((raw shr it) and 0xFF).toString()
            }
        } catch (_: Exception) { "" }
        val bt = try {
            val bm = ctx.getSystemService(BluetoothManager::class.java)
            bm?.adapter?.isEnabled == true
        } catch (_: Exception) { false }
        return JSONObject()
            .put("model", "${Build.MANUFACTURER} ${Build.MODEL}".trim())
            .put("wifi", if (ssid.isNullOrBlank() || ssid == "<unknown ssid>") "" else ssid)
            .put("bt", if (bt) "on" else "off")
            .put("ip", ip)
    }
}
