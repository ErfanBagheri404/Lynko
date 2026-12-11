package com.lynko.app

import android.content.ContentUris
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.util.Base64
import android.util.Size
import org.json.JSONArray
import org.json.JSONObject
import java.io.ByteArrayOutputStream

/** Gallery thumbnails for the Companion tab (PR #21). Metadata pages from
 *  MediaStore; bytes are fetched one image at a time so the control link never
 *  carries more than one photo per frame.
 */
object GalleryBridge {
    private val cols = arrayOf(
        MediaStore.Images.Media._ID, MediaStore.Images.Media.DISPLAY_NAME,
        MediaStore.Images.Media.MIME_TYPE, MediaStore.Images.Media.SIZE,
        MediaStore.Images.Media.WIDTH, MediaStore.Images.Media.HEIGHT,
        MediaStore.Images.Media.DATE_ADDED,
    )
    private val dir = "${MediaStore.Images.Media.DATE_ADDED} DESC"

    fun list(ctx: Context, offset: Int, limit: Int): JSONObject {
        val items = JSONArray()
        ctx.contentResolver.query(
            MediaStore.Images.Media.EXTERNAL_CONTENT_URI, cols, null, null, null,
        )?.use { c ->
            val total = c.count
            // CursorWindow-backed: move to offset, then read `limit` rows.
            if (offset > 0 && !c.moveToPosition(offset - 1)) return JSONObject().put("items", items).put("total", total)
            var n = 0
            while (n < limit && c.moveToNext()) {
                items.put(JSONObject()
                    .put("id", c.getLong(0).toString())
                    .put("name", c.getString(1) ?: "")
                    .put("mime", c.getString(2) ?: "")
                    .put("size", if (c.isNull(3)) 0L else c.getLong(3))
                    .put("width", if (c.isNull(4)) 0 else c.getInt(4))
                    .put("height", if (c.isNull(5)) 0 else c.getInt(5))
                    .put("ts", c.getLong(6) * 1000L))
                n++
            }
            return JSONObject().put("items", items).put("total", total)
        }
        return JSONObject().put("items", items).put("total", 0)
    }

    /** {"mime","data_b64"} on success, {"error"} otherwise. */
    fun fetch(ctx: Context, id: String, full: Boolean): JSONObject {
        val mediaId = id.toLongOrNull() ?: return JSONObject().put("error", "bad id")
        val uri = ContentUris.withAppendedId(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, mediaId)
        return try {
            if (full) {
                val bytes = ctx.contentResolver.openInputStream(uri)?.use { it.readBytes() }
                    ?: return JSONObject().put("error", "cannot open image")
                JSONObject()
                    .put("mime", ctx.contentResolver.getType(uri) ?: "image/jpeg")
                    .put("data_b64", Base64.encodeToString(bytes, Base64.NO_WRAP))
            } else {
                val bmp = thumb(ctx, uri) ?: return JSONObject().put("error", "cannot decode image")
                val out = ByteArrayOutputStream()
                bmp.compress(Bitmap.CompressFormat.JPEG, 80, out)
                JSONObject()
                    .put("mime", "image/jpeg")
                    .put("data_b64", Base64.encodeToString(out.toByteArray(), Base64.NO_WRAP))
            }
        } catch (e: Exception) {
            JSONObject().put("error", e.message ?: e.javaClass.simpleName)
        }
    }

    private fun thumb(ctx: Context, uri: Uri): Bitmap? =
        if (Build.VERSION.SDK_INT >= 29) {
            try { ctx.contentResolver.loadThumbnail(uri, Size(512, 512), null) }
            catch (_: Exception) { decodeSampled(ctx, uri) }
        } else decodeSampled(ctx, uri)

    private fun decodeSampled(ctx: Context, uri: Uri): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        ctx.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, bounds) }
        var sample = 1
        while (bounds.outWidth / (sample * 2) >= 512) sample *= 2
        val opts = BitmapFactory.Options().apply { inSampleSize = sample }
        return ctx.contentResolver.openInputStream(uri)?.use { BitmapFactory.decodeStream(it, null, opts) }
    }
}
