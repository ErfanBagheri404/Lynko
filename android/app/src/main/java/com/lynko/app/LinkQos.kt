package com.lynko.app

import org.java_websocket.WebSocket
import java.util.ArrayDeque
import java.util.concurrent.LinkedBlockingDeque
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.Semaphore
import java.util.concurrent.TimeUnit

/** Outbound lane assigned to a link frame. */
enum class QosLane { CONTROL, MEDIA, BULK }

/**
 * Three-lane policy mirroring core/src/qos.rs: control (input, clipboard,
 * replies) always ahead of realtime media (LV1/LA1), which keeps only the
 * newest frames; bulk (LF1 chunks, large photo_data) is bounded and
 * backpressured.
 */
object QosPolicy {
    const val CONTROL_CAPACITY = 128
    const val MEDIA_CAPACITY = 8
    const val BULK_CAPACITY = 16

    fun laneForText(text: String): QosLane {
        val head = text.substring(0, minOf(text.length, 96))
        val tag = Regex("\"t\"\\s*:\\s*\"([^\"]+)\"").find(head)?.groupValues?.getOrNull(1)
        return when (tag) {
            "photo_data", "file_begin", "file_end" -> QosLane.BULK
            else -> QosLane.CONTROL
        }
    }

    fun laneForBinary(data: ByteArray): QosLane {
        if (data.size >= 3) {
            val magic = String(data, 0, 3, Charsets.US_ASCII)
            if (magic == "LV1" || magic == "LA1") return QosLane.MEDIA
            if (magic == "LF1") return QosLane.BULK
        }
        return QosLane.CONTROL
    }
}

/**
 * Per-connection lane queues drained by one writer thread. A single writer
 * keeps frame boundaries intact (Java-WebSocket send() is not safe to call
 * concurrently for large frames) and enforces strict priority:
 * control > newest media > bulk.
 */
class QosConnection(
    private val conn: WebSocket,
    private val onMediaDrop: () -> Unit = {},
) {
    private sealed class Frame {
        class Text(val value: String) : Frame()
        class Binary(val value: ByteArray) : Frame()
    }

    private val control = LinkedBlockingDeque<Frame>(QosPolicy.CONTROL_CAPACITY)
    private val bulk = LinkedBlockingQueue<Frame>(QosPolicy.BULK_CAPACITY)
    private val mediaLock = Any()
    private val media = ArrayDeque<Frame>()
    private val permits = Semaphore(0)

    @Volatile private var closed = false
    @Volatile var mediaDropped: Long = 0
        private set
    @Volatile var bulkRejected: Long = 0
        private set

    private val writer = Thread({ writerLoop() }, "lynko-qos-${conn.hashCode()}").apply {
        isDaemon = true
        start()
    }

    /** Control-lane JSON. Waits briefly if the queue is saturated, never sits behind media/bulk. */
    fun sendControl(text: String): Boolean {
        if (closed) return false
        val queued = try {
            control.offer(Frame.Text(text), 250, TimeUnit.MILLISECONDS)
        } catch (_: InterruptedException) {
            return false
        }
        if (queued) permits.release()
        return queued
    }

    /** Route JSON by the same tag rules as the desktop (photo_data/file markers are bulk). */
    fun sendTextAuto(text: String) {
        if (QosPolicy.laneForText(text) == QosLane.BULK) sendBulk(Frame.Text(text))
        else sendControl(text)
    }

    /** Media lane: drop the oldest queued frame instead of growing latency. */
    fun sendMedia(bytes: ByteArray) {
        if (closed) return
        val dropped = synchronized(mediaLock) {
            val evict = media.size >= QosPolicy.MEDIA_CAPACITY
            if (evict) media.removeFirst()
            media.addLast(Frame.Binary(bytes))
            evict
        }
        if (dropped) {
            mediaDropped++
            onMediaDrop()
        }
        permits.release()
    }

    fun sendBinaryAuto(bytes: ByteArray) {
        when (QosPolicy.laneForBinary(bytes)) {
            QosLane.MEDIA -> sendMedia(bytes)
            QosLane.BULK -> sendBulk(Frame.Binary(bytes))
            QosLane.CONTROL -> sendControl(Frame.Binary(bytes))
        }
    }

    private fun sendControl(frame: Frame) {
        if (closed) return
        if (control.offer(frame)) permits.release()
    }

    private fun sendControl(bytes: ByteArray) {
        if (closed) return
        if (control.offer(Frame.Binary(bytes))) permits.release()
    }

    /** Bulk lane: blocks the producer when 16 frames are pending (backpressure, no drops here). */
    private fun sendBulk(frame: Frame) {
        if (closed) return
        try {
            bulk.put(frame)
            permits.release()
        } catch (_: InterruptedException) {
        }
    }

    fun sendBulkBytes(bytes: ByteArray) = sendBulk(Frame.Binary(bytes))

    private fun next(): Frame? {
        control.pollFirst()?.let { return it }
        synchronized(mediaLock) {
            if (media.isNotEmpty()) return media.removeFirst()
        }
        return bulk.poll()
    }

    private fun writerLoop() {
        try {
            while (!closed) {
                permits.acquire()
                if (closed) break
                val frame = next() ?: continue
                if (!conn.isOpen) break
                try {
                    when (frame) {
                        is Frame.Text -> conn.send(frame.value)
                        is Frame.Binary -> conn.send(frame.value)
                    }
                } catch (_: Exception) {
                    break
                }
            }
        } catch (_: InterruptedException) {
        }
    }

    fun close() {
        closed = true
        writer.interrupt()
        control.clear()
        bulk.clear()
        synchronized(mediaLock) { media.clear() }
    }
}
