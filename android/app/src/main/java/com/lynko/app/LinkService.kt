package com.lynko.app

import android.app.AlarmManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.os.Build
import android.os.IBinder
import android.os.SystemClock
import android.util.Log
import fi.iki.elonen.NanoHTTPD
import org.java_websocket.WebSocket
import org.java_websocket.handshake.ClientHandshake
import org.java_websocket.server.SSLParametersWebSocketServerFactory
import org.java_websocket.server.WebSocketServer
import org.json.JSONArray
import org.json.JSONObject
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.NetworkInterface
import java.util.Collections
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicReference

/**
 * Phone-side link: NanoHTTPD pairing server (:7912) + Java-WebSocket link
 * server (:7913). Protocol mirrors lynko-core: JSON {t, d} commands/events,
 * "LV1"+JPEG binary frames for screen, "LF1" chunk header for files.
 */
private const val DISCOVERY_PORT = 7915
private const val UDP_BEACON_INTERVAL_MS = 3000L

class LinkService : Service() {

    companion object {
        const val TAG = "lynko"
        const val PAIR_PORT = 7912
        const val LINK_PORT = 7913
        const val CHANNEL_ID = "lynko_link"
        /** 4-digit pairing PIN. Persisted in SharedPreferences so a remembered
                 *  pairing survives a process restart. It used to be a fresh
                 *  SecureRandom val per launch, which meant every app restart
                 *  silently invalidated the desktop's stored pairing — the user's
                 *  "I had to forget and pair again" bug. [ensurePin] fills it once. */
                @Volatile var PIN: String = ""
                private val PIN_PREFS = "lynko_pair"
                private const val PIN_KEY = "pair_pin"

                /** Idempotent: generate + persist the PIN only on first run. */
                /** Re-read the locale bundle and repaint the tray notification. */
                fun refreshLocale(ctx: Context) {
                    try {
                        ctx.startService(Intent(ctx, LinkService::class.java)
                            .putExtra("refresh_locale", true))
                    } catch (_: Exception) {}
                }

                fun ensurePin(ctx: Context): String {
                    if (PIN.length == 4) return PIN
                    synchronized(this) {
                        if (PIN.length == 4) return PIN
                        val prefs = ctx.applicationContext
                            .getSharedPreferences(PIN_PREFS, Context.MODE_PRIVATE)
                        val existing = prefs.getString(PIN_KEY, "") ?: ""
                        PIN = if (existing.length == 4) existing else java.security.SecureRandom().let { sr ->
                            buildString { repeat(4) { append(sr.nextInt(10)) } }
                        }.also { prefs.edit().putString(PIN_KEY, it).apply() }
                        return PIN
                    }
                }

                /** Stable per-install id used for the mDNS service name.
                 *  The service name used to be Build.MODEL, so two identical
                 *  phones on one LAN collided and Android NSD silently renamed
                 *  the second ("POCO X3 (2)"). The desktop keys devices by mDNS
                 *  fullname, so that rename moved the device id out from under
                 *  a stored pairing — the other half of "had to pair again".
                 *  A random per-install suffix keeps the name unique AND stable
                 *  across restarts, so a pairing sticks. The model name still
                 *  reaches the desktop as the pretty_name display label. */
                @Volatile var DEVICE_ID: String = ""
                private const val DEVICE_ID_KEY = "device_id"

                fun ensureDeviceId(ctx: Context): String {
                    if (DEVICE_ID.isNotEmpty()) return DEVICE_ID
                    synchronized(this) {
                        if (DEVICE_ID.isNotEmpty()) return DEVICE_ID
                        val prefs = ctx.applicationContext
                            .getSharedPreferences(PIN_PREFS, Context.MODE_PRIVATE)
                        val existing = prefs.getString(DEVICE_ID_KEY, "") ?: ""
                        DEVICE_ID = if (existing.isNotEmpty()) existing else java.security.SecureRandom().let { sr ->
                            buildString { repeat(4) { append("0123456789abcdef"[sr.nextInt(16)]) } }
                        }.also { prefs.edit().putString(DEVICE_ID_KEY, it).apply() }
                        return DEVICE_ID
                    }
                }

        // Set false synchronously on stop: stopService() tears down on the
        // main looper a beat later, and a UI that waits for onDestroy shows
        // the OLD state (the "stopped but button still says Stop" bug).
        @Volatile
        var running: Boolean = false
        @Volatile var connectedClients: Int = 0

        /** Live instance for the UI to talk to (Screen tab local mirror). */
        @Volatile var instance: LinkService? = null

        fun requestLocalMirrorStart() { instance?.startLocalMirror() }
        fun requestLocalMirrorStop() { instance?.stopLocalMirror() }
    }

    private var pairingServer: TlsPairingServer? = null
    @Volatile private var linkServer: LinkServer? = null
    private var transferServer: TransferServer? = null
    private var projection: android.media.projection.MediaProjection? = null
    private val screenSession = AtomicReference<ScreenSession?>(null)
    private val audioSession = AtomicReference<AudioSession?>(null)
    /** One 3-lane QoS writer per live link connection. */
    private val qosByConn = ConcurrentHashMap<WebSocket, QosConnection>()

    /** ALL binary link traffic funnels through this lock — screen frames and
     * audio chunks arrive from different threads and concurrent ws.send()
     * interleaves the writes, corrupting the frame stream (client drops). */
    private val sendLock = Any()

    /** Send backpressure: if the WS layer is holding more than this many
     * unsent bytes, drop the frame instead of queueing it. Java-WebSocket
     * queues unbounded by default; over Wi-Fi, full-res frames at 15 fps
     * outpace the link and the socket dies (buffer overflow). A dropped
     * screen frame is invisible — the next one carries the full picture. */
    private val lastSendAt = java.util.concurrent.atomic.AtomicLong(0)
    private val mediaDropped = java.util.concurrent.atomic.AtomicLong(0)
    private var bcastCount = 0

    // Idle watchdog: if all desktop clients disconnect while mirroring, hold
    // the capture pipeline alive for 60 s so a VPN-toggle / Wi-Fi blip
    // reconnect resumes instantly. After 60 s with no client, tear down
    // to release the projection and battery.
    private val captureWatchdog = android.os.Handler(android.os.Looper.getMainLooper())
    private val captureIdleStop = Runnable {
        val s = screenSession.getAndSet(null) ?: return@Runnable
        s.stop()
        stopLocalMirror()
        Log.i(TAG, "capture idle stop — no desktop for 60 s")
    }
    private fun scheduleCaptureIdleStop() {
        captureWatchdog.removeCallbacksAndMessages(null)
        captureWatchdog.postDelayed(captureIdleStop, 60_000)
    }

    /** Low-latency Wi-Fi lock, held only while mirroring. MIUI parks the
     *  Wi-Fi radio in power-save between bursts, which is exactly the
     *  "sometimes the mirror lags a beat" symptom on a healthy LAN: frames
     *  queue at the radio, then arrive 3-at-a-time. WIFI_MODE_FULL_LOW_LATENCY
     *  (API 29+) keeps the radio attentive; falls back to FULL_PERFORMANCE.
     *  Dropped the moment the mirror stops — never held idle. */
    private var wifiLock: android.net.wifi.WifiManager.WifiLock? = null

    private fun acquireWifiLowLatency() {
        if (wifiLock?.isHeld == true) return
        try {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE)
                as android.net.wifi.WifiManager
            val lock = if (Build.VERSION.SDK_INT >= 29) {
                wm.createWifiLock(
                    android.net.wifi.WifiManager.WIFI_MODE_FULL_LOW_LATENCY,
                    "lynko:mirror"
                )
            } else {
                @Suppress("DEPRECATION")
                wm.createWifiLock(
                    android.net.wifi.WifiManager.WIFI_MODE_FULL_HIGH_PERF,
                    "lynko:mirror"
                )
            }
            lock.setReferenceCounted(false)
            lock.acquire()
            wifiLock = lock
        } catch (e: Exception) {
            Log.w(TAG, "wifi low-latency lock unavailable: ${e.message}")
        }
    }

    private fun releaseWifiLowLatency() {
        try { wifiLock?.release() } catch (_: Exception) {}
        wifiLock = null
    }

    /** Screen wake lock, held only while mirroring. The compositor stops
     *  feeding the VirtualDisplay when the screen times out (2 min default
     *  on MIUI) — the mirror then freezes on the last frame and the desktop
     *  shows "waiting for frames" forever. A partial wake lock is NOT
     *  enough: it keeps the CPU alive but not the display compositor.
     *  SCREEN_BRIGHT_WAKE_LOCK is deprecated-but-functional and the only
     *  option a Service has (FLAG_KEEP_SCREEN_ON needs a visible Activity).
     *  Released the moment the mirror stops — never held idle. */
    private var screenLock: android.os.PowerManager.WakeLock? = null

    private fun screenLockHeld(): Boolean = screenLock?.isHeld == true

    /** CPU companion lock. MIUI ignores SCREEN_BRIGHT_WAKE_LOCK (screen still
     *  times out), but a PARTIAL_WAKE_LOCK does keep the CPU + WS + capture
     *  thread alive through sleep — so on unlock (SCREEN_ON → rebuild) frames
     *  resume instantly instead of the link dying. Held with the screen lock,
     *  released with it. */
    private var cpuLock: android.os.PowerManager.WakeLock? = null

    private fun acquireScreenWakeLock() {
        if (screenLockHeld()) return
        try {
            val pm = applicationContext.getSystemService(Context.POWER_SERVICE)
                as android.os.PowerManager
            @Suppress("DEPRECATION")
            val lock = pm.newWakeLock(
                android.os.PowerManager.SCREEN_BRIGHT_WAKE_LOCK
                        or android.os.PowerManager.ON_AFTER_RELEASE,
                "lynko:mirror"
            )
            lock.setReferenceCounted(false)
            lock.acquire()
            screenLock = lock
            val cpu = pm.newWakeLock(android.os.PowerManager.PARTIAL_WAKE_LOCK, "lynko:cpu")
            cpu.setReferenceCounted(false)
            cpu.acquire()
            cpuLock = cpu
        } catch (e: Exception) {
            Log.w(TAG, "screen wake lock unavailable: ${e.message}")
        }
    }

    private fun releaseScreenWakeLock() {
        try { screenLock?.release() } catch (_: Exception) {}
        screenLock = null
        try { cpuLock?.release() } catch (_: Exception) {}
        cpuLock = null
    }

    private fun broadcastBinary(frame: ByteArray) {
        val isJpeg = frame.size > 3 && frame[0] == 'L'.code.toByte()
        val server = linkServer ?: run {
            if (isJpeg) Log.w(TAG, "bcast: linkServer NULL inst=${System.identityHashCode(this)}")
            return
        }
        val conns = server.connections.toList()
        if (conns.isEmpty()) {
            if (isJpeg) Log.w(TAG, "bcast: conns=0 srv=${System.identityHashCode(server)} inst=${System.identityHashCode(this)}")
            return
        }
        bcastCount++
        if (bcastCount % 60 == 1 || bcastCount == 1) Log.i(TAG, "bcast n=$bcastCount size=${frame.size} conns=${conns.size} srv=${System.identityHashCode(server)} inst=${System.identityHashCode(this)}")
        val isScreen = frame.size > 3 && frame[0] == 'L'.code.toByte() &&
            frame[1] == 'V'.code.toByte() && frame[2] == '1'.code.toByte()
        // Hand frames to the per-connection 3-lane writer. Media (LV1/LA1)
        // goes through the drop-oldest queue (capacity 8) so a slow link
        // degrades to lower FPS instead of queueing latency or blocking the
        // capture thread; control frames always jump ahead of it.
        for (ws in conns) {
            if (!ws.isOpen) continue
            val qos = qosByConn[ws]
            if (qos != null) {
                qos.sendBinaryAuto(frame)
            } else {
                // onOpen installs a writer before any frame is produced; this
                // fallback only covers a connection that is mid-teardown.
                synchronized(sendLock) { try { ws.send(frame) } catch (_: Exception) {} }
            }
        }
        lastSendAt.set(System.currentTimeMillis())
        if (isScreen) screenSession.get()?.noteClean()
    }



    override fun onCreate() {
        super.onCreate()
        // The FGS can outlive (and out-start) the UI activity; load the locale
        // bundle so notification text is localized even when MainActivity is gone.
        Loc.init(this)
        startForeground()
        // PIN must exist before any server/advertise touches it — pair auth
        // compares against it and the TXT record publishes it.
        ensurePin(this)
        ensureDeviceId(this)
        // Pin to the physical WLAN *before* creating any socket, then watch
        // for network changes. On VPN toggle, all three servers are
        // recreated on wlan0 (restartServers), and the desktop reconnects
        // immediately (delay=ZERO in Rust).
        VpnGuard.attach(this) { restartServers() }
        UsbState.attach(this)
        UsbState.onChange = { reAdvertise() }
        running = true
        instance = this
        try { PhoneTls.identity(this) } catch (e: Exception) { Log.e(TAG, "TLS identity failed", e) }
        startServers()
        advertise()
        startUdpDiscovery()
        Log.i(TAG, "link service up: pair=$PAIR_PORT link=$LINK_PORT (TLS 1.3 pinned)")
        // Repaint the phone card the moment the service is REALLY up —
        // startLinkService() returns before onCreate runs, so its renderState
        // still saw running=false ("Not running"). This poke makes the card
        // flip to "Waiting" as soon as the ports are actually listening.
        try { PhoneState.onChange?.invoke() } catch (_: Exception) {}
    }

    /** Create all three listener servers. Optional forceLink = recreate the link
     *  socket even when the port is already served (used by the VpnGuard rebind,
     *  where the old sockets are being torn down on purpose). Without it the
     *  start is idempotent: a second LinkService instance in the same process
     *  (MIUI task-swipe restart, START_STICKY recreate) must NOT race the
     *  previous instance's still-bound 7913 — that race is a permanent
     *  EADDRINUSE storm. The healthy listener serves the desktop; use it. */
    private fun startServers(forceLink: Boolean = false) {
        startPairAndTransferServers()
        if (!forceLink && isLinkServed()) {
            Log.i(TAG, "7913 already served — dropping duplicate link bind")
            return
        }
        // Java-WebSocket binds on its own thread; a TIME_WAIT port is fatal
        // there too (isReuseAddr below covers it), so wrap start and retry
        // via scheduleLinkRebind instead of letting the process die.
        try {
        LinkServer(LINK_PORT).also {
            // Screen+audio bursts can exceed the default 60s idle window on
            // slow links; widen it so the server never drops a live desktop.
            it.connectionLostTimeout = 300
            // Nagle is fatal for a mirror: JPEG frames leave the encoder as
            // one 24KB buffer, but between them the link goes quiet, and the
            // next burst's first small writes (JSON events, WS ping/pong,
            // partial frames) get held for an ACK round-trip before TCP lets
            // them out. On Wi-Fi that's 40-200ms of invisible stall per
            // burst — exactly the "lots of delay" symptom. Ship packets the
            // moment they exist.
            it.isTcpNoDelay = true
            // Rebind insurance: after a quick destroy→restart (task-swipe,
            // MIUI kill, START_STICKY recreate) the old socket sits in
            // TIME_WAIT and the new bind dies with "Address already in use" —
            // killing 7913 forever while 7912/7914 survive. SO_REUSEADDR lets
            // the fresh listener take the port immediately.
            it.isReuseAddr = true
            // WSS with mutual TLS 1.3. setWebSocketFactory must run before
            // start(); if TLS cannot initialize we never fall back to plain ws.
            val identity = PhoneTls.identity(this@LinkService)
            val ssl = PhoneTls.serverSslContext(this@LinkService, identity, requirePinned = true)
            it.setWebSocketFactory(
                SSLParametersWebSocketServerFactory(ssl, PhoneTls.serverSslParameters())
            )
            it.start()
        }
        } catch (e: Exception) {
            Log.e(TAG, "link server failed to bind :$LINK_PORT — retrying", e)
            scheduleLinkRebind()
        }
    }

    /** Pairing + transfer servers only — called from VPN rebind so the live
     *  link server (and its WebSocket connection) is never killed mid-mirror. */
    private fun startPairAndTransferServers() {
        // Always drop the previous instances first: NanoHTTPD.stop() is
        // asynchronous, so a blind replacement races the old socket and the
        // bind fails on the server's own thread — where EADDRINUSE is an
        // uncaught exception that kills the whole app (logcat: "Unable to
        // create service LinkService: BindException").
        try { pairingServer?.stop() } catch (_: Exception) {}
        try { transferServer?.stop() } catch (_: Exception) {}
        pairingServer = null
        transferServer = null
        pairingServer = startTlsPairingServer()
        // LocalSend Protocol v2.2 receive server — exact official endpoints
        // under /api/localsend/v2/* (prepare-upload / upload / cancel /
        // prepare-download / download / register / info).
        transferServer = startNano(TransferServer.DEFAULT_PORT, daemon = true) {
            TransferServer(
            appContext = this,
            port = TransferServer.DEFAULT_PORT,
            deviceName = android.os.Build.MODEL ?: "Android",
            pin = PinStore.current(this),
            onConsentRequest = { session, answer ->
                // Receive-side LocalSend session: consent gate == waiting, the
                // ShareTabView progress panel paints the rest.
                val ts = Transfers.start("receive")
                ts.sessionId = session.id
                ts.alias = session.senderAlias
                ts.files = session.files.map { TransferFile(it.id, it.name, it.size) }
                ts.sessionTotal = session.files.sumOf { it.size }
                ts.status = SessionStatus.waiting
                ts.notifyChange()
                // Launch a real Activity — a dialog from a Service context
                // would throw (no window token). Result releases the latch.
                val latch = java.util.concurrent.CountDownLatch(1)
                android.os.Handler(android.os.Looper.getMainLooper()).post {
                    val i = android.content.Intent(this, TransferConsentActivity::class.java)
                        .addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK)
                        .putExtra(TransferConsentActivity.EXTRA_ALIAS, session.senderAlias)
                        .putExtra(TransferConsentActivity.EXTRA_COUNT, session.files.size)
                        .putExtra(TransferConsentActivity.EXTRA_SIZE, run {
                            val kb = session.files.sumOf { it.size } / 1024
                            if (kb > 1024) "${kb / 1024} MB" else "$kb KB"
                        })
                        .putExtra(TransferConsentActivity.EXTRA_NAMES,
                            ArrayList(session.files.map { it.name }))
                        .putExtra(TransferConsentActivity.EXTRA_SIZES,
                            session.files.map { it.size }.toLongArray())
                        .putExtra("sessionId", session.id)
                    startActivity(i)
                    TransferConsentHub.pending[session.id] = { ok ->
                        answer(ok)
                        if (!ok && ts.status == SessionStatus.waiting) {
                            ts.status = SessionStatus.declined
                            ts.notifyChange()
                        }
                        latch.countDown()
                    }
                }
                latch.await(90, java.util.concurrent.TimeUnit.SECONDS)
                TransferConsentHub.pending.remove(session.id)
            },
            onProgress = { fileId, written, total ->
                Log.d(TAG, "tx $fileId: $written/$total")
                val ts = Transfers.current
                if (ts.direction == "receive" && ts.visible) {
                    ts.files.firstOrNull { it.id == fileId }?.let {
                        if (it.status == FileStatus.queue) it.status = FileStatus.sending
                        it.written = written
                    }
                    ts.onBytes(ts.files.sumOf { it.written }, ts.sessionTotal)
                }
            },
            onFileDone = { fileId, ok, path, shaOk ->
                Log.i(TAG, "tx done $fileId ok=$ok sha=$shaOk path=$path")
                val ts = Transfers.current
                if (ts.direction == "receive") {
                    val f = ts.files.firstOrNull { it.id == fileId }
                    f?.let {
                        it.status = if (ok) FileStatus.finished else FileStatus.failed
                        if (ok) it.written = it.size
                    }
                    if (ok && path != null && f != null)
                        HistoryStore.add(this, f.name, f.size, incoming = true)
                    ts.notifyChange()
                }
            },
            onSessionDone = { accepted, rejected ->
                Log.i(TAG, "tx session done accepted=$accepted rejected=$rejected")
                val ts = Transfers.current
                if (ts.direction == "receive" && !ts.terminal) ts.finish()
            },
            )
        }
    }

    /** Start the pinned TLS 1.3 pairing listener (:7912), retrying briefly on EADDRINUSE. */
    private fun startTlsPairingServer(): TlsPairingServer? {
        var last: Exception? = null
        repeat(8) {
            try {
                val identity = PhoneTls.identity(this)
                val server = TlsPairingServer(PAIR_PORT, this, identity) { method, path, body, peerFp ->
                    handlePairRequest(method, path, body, peerFp)
                }
                server.start()
                return server
            } catch (e: Exception) {
                last = e
                try { Thread.sleep(80) } catch (_: InterruptedException) { return null }
            }
        }
        Log.e(TAG, "pair TLS port $PAIR_PORT still busy — pairing server NOT started: $last")
        return null
    }

    /** Start a NanoHTTPD listener, retrying briefly on EADDRINUSE. Returns
     *  null instead of throwing, because an escaping BindException kills the
     *  whole process (logcat: "Unable to create service LinkService"). The
     *  exception arrives on the CALLING thread — NanoHTTPD.start() waits for
     *  the bind and rethrows — which is why onCreate's startServers() needed
     *  this guard, not just the rebind path.
     *
     *  LynkoNanoSocketFactory adds SO_REUSEADDR, which NanoHTTPD's default
     *  factory lacks: a quick stop→start lands in TIME_WAIT and the rebind
     *  dies even though the port is logically free. */
    private inline fun <T : NanoHTTPD> startNano(port: Int, daemon: Boolean = false, make: () -> T): T? {
        var last: Exception? = null
        repeat(12) {
            try {
                val s = make()
                s.setServerSocketFactory(LynkoNanoSocketFactory)
                s.start(NanoHTTPD.SOCKET_READ_TIMEOUT, daemon)
                return s
            } catch (e: Exception) {
                last = e
                try { Thread.sleep(60) } catch (_: InterruptedException) { return null }
            }
        }
        Log.e(TAG, "port $port still busy after ~700ms — server NOT started: $last")
        return null
    }

    /** VpnGuard rebind: network topology changed (VPN up/down, WLAN rejoin).
     *  ALL server sockets must be recreated — Android reroutes the old listen
     *  sockets to tun0 when VPN starts, so new desktop SYNs hit the tunnel
     *  and fail. The live WS connection dies (unavoidable), but the desktop
     *  reconnects immediately (delay=ZERO) and hits the fresh listener on
     *  wlan0. The capture pipeline (screenSession) stays alive — onClose no
     *  longer stops it — so frames resume on the new connection with zero
     *  consent dialog. */
    private fun restartServers() {
        // VpnGuard fires on every VPN/WLAN capability change; restarting
        // twice in a row only races the previous stop() and needlessly
        // kills the live WS. One restart serves all of them — it reads the
        // current network at start time.
        val now = System.currentTimeMillis()
        if (now - lastRestartAt < 1500L) { Log.i(TAG, "restart debounced"); return }
        lastRestartAt = now
        Log.i(TAG, "vpn rebind: restarting all servers on physical Wi-Fi")
        // Background: awaitPortFree may sleep up to ~1s and WS stop() blocks —
        // neither belongs on the main thread (VpnGuard callbacks land there).
        Thread {
            try { pairingServer?.stop() } catch (_: Exception) {}
            try { transferServer?.stop() } catch (_: Exception) {}
            try { linkServer?.stop() } catch (_: Exception) {}
            pairingServer = null
            transferServer = null
            linkServer = null
            // stop() is async on all three servers, so the ports linger for
            // a beat. Bind immediately and SO_REUSEADDR can't help because
            // the old socket is still in the kernel table. Give them 400ms.
            Thread.sleep(400)
            startServers(forceLink = true)
            advertise()
            restartUdpDiscovery()
        }.start()
    }
    @Volatile private var lastRestartAt = 0L

    /** Self-heal for a dead 7913 listener: recreate + rebind with backoff
     *  (max ~2min total), then give up loudly. Runs off the main thread —
     *  WebSocketServer.stop() can block and must never run there. */
    @Volatile private var linkRebindAttempts = 0

    /** Is 7913 answerable right now? A loopback dial succeeding means SOMEONE
     *  (our own healthy instance, a healthier predecessor) listens — binding a
     *  second server is always fatal EADDRINUSE and the desktop dials fine. */
    private fun isLinkServed(): Boolean {
        // A socket dial is network I/O: on the main thread it throws
        // NetworkOnMainThreadException, which this method used to swallow as
        // "not served". Every onCreate therefore raced a duplicate bind and
        // the loser took the server field (see onStart). Probe off-thread.
        if (android.os.Looper.myLooper() == android.os.Looper.getMainLooper()) {
            var served = false
            Thread { served = probeLink() }.apply { start(); join(500) }
            return served
        }
        return probeLink()
    }

    private fun probeLink(): Boolean {
        return try {
            java.net.Socket().use { s ->
                s.connect(java.net.InetSocketAddress("127.0.0.1", LINK_PORT), 250)
                true
            }
        } catch (e: Exception) {
            // Swallowing this made the EADDRINUSE storm undebuggable: a probe
            // that fails while the port is bound is itself the bug.
            Log.w(TAG, "7913 probe failed: ${e.javaClass.simpleName}: ${e.message}")
            false
        }
    }

    /** Can anyone bind 7913 right now? The dial probe above can fail even while
     *  a listener owns the port (VPN reroute, MIUI firewall); binding is the
     *  ground truth. Rebinding a bound port only ever yields EADDRINUSE — and
     *  the churn tears down the listener that is actually serving desktops. */
    private fun isLinkPortFree(): Boolean {
        return try {
            java.net.ServerSocket().use { s ->
                s.reuseAddress = true
                s.bind(java.net.InetSocketAddress(LINK_PORT))
            }
            true
        } catch (_: Exception) { false }
    }

    private fun scheduleLinkRebind() {
        // Budget is generous (30) and resets on any successful dial (onOpen).
        // 8 was too few: a VPN flap or MIUI doze can outlast ~30s of backoff,
        // and once spent the listener stayed dead for the whole process life.
        if (linkRebindAttempts >= 30) { Log.e(TAG, "link rebind exhausted — 7913 stays down"); return }
        linkRebindAttempts++
        val delay = minOf(1500L * linkRebindAttempts, 15000L)
        Log.w(TAG, "link listener dead — rebind #$linkRebindAttempts in ${delay}ms")
        android.os.Handler(android.os.Looper.getMainLooper()).postDelayed({
            Thread {
                try {
                    // Re-examine before binding: the desktop may have dialed the
                    // surviving listener in the backoff window — then 7913 is
                    // healthy and a second server is pure EADDRINUSE poison.
                    if (isLinkServed()) {
                        linkRebindAttempts = 0
                        Log.i(TAG, "rebind canceled — 7913 is already served")
                        return@Thread
                    }
                    // Bound but not answerable: rebinding can never succeed, and
                    // each attempt stops the listener the desktop is using. Give
                    // up for this process rather than loop EADDRINUSE forever.
                    // ceiling: a truly dead listener that still holds the port
                    // needs a process restart (no API to evict it).
                    if (!isLinkPortFree()) {
                        linkRebindAttempts = 0
                        Log.w(TAG, "rebind aborted — 7913 bound but not dialable")
                        return@Thread
                    }
                    try { linkServer?.stop() } catch (_: Exception) {}
                    linkServer = null
                    LinkServer(LINK_PORT).also {
                        it.connectionLostTimeout = 300
                        it.isReuseAddr = true
                        it.start()
                    }
                } catch (e: Exception) {
                    Log.e(TAG, "link rebind failed", e)
                    scheduleLinkRebind()
                }
            }.start()
        }, delay)
    }

    private fun startForeground() {
        val nm = getSystemService(NotificationManager::class.java)
        if (Build.VERSION.SDK_INT >= 26) {
            nm.createNotificationChannel(
                NotificationChannel(CHANNEL_ID, Loc.t("app", "name"), NotificationManager.IMPORTANCE_LOW).apply {
                    // VISIBILITY_PUBLIC keeps the notification visible on the lock screen.
                    // MIUI's LockScreenClean kills processes whose FGS notification is
                    // hidden (VISIBILITY_SECRET/-1000) — adj 900 = cached background.
                    lockscreenVisibility = Notification.VISIBILITY_PUBLIC
                    setShowBadge(false)
                }
            )
        }
        // Tap the notification → opens MainActivity
        val launch = PendingIntent.getActivity(
            this, 0,
            Intent(this, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP
            },
            PendingIntent.FLAG_ONE_SHOT or PendingIntent.FLAG_IMMUTABLE
        )
        val notif: Notification =
            if (Build.VERSION.SDK_INT >= 26) {
                Notification.Builder(this, CHANNEL_ID)
                    .setContentTitle(Loc.t("app", "name"))
                    .setContentText(Loc.t("phone", "notif_waiting"))
                    .setSmallIcon(android.R.drawable.stat_notify_sync)
                    .setContentIntent(launch)
                    .setOngoing(true)
                    .build()
            } else {
                @Suppress("DEPRECATION")
                Notification.Builder(this)
                    .setContentTitle(Loc.t("app", "name"))
                    .setContentText(Loc.t("phone", "notif_waiting"))
                    .setSmallIcon(android.R.drawable.stat_notify_sync)
                    .setContentIntent(launch)
                    .setOngoing(true)
                    .build()
            }
        if (Build.VERSION.SDK_INT >= 29) startForeground(1, notif,
            android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE or
                (if (ScreenPermission.isGranted) android.content.pm.ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION else 0))
        else startForeground(1, notif)
    }

    /** Capabilities in the mDNS TXT / UDP beacon comma format. */
    private fun advertisedCaps(): String = buildString {
        append("screen,audio,input,text,clip,files,notif,batt")
        if (granted(android.Manifest.permission.READ_SMS)) append(",msg")
        if (granted(android.Manifest.permission.READ_CALL_LOG)) append(",calls")
        if (granted(
                if (Build.VERSION.SDK_INT >= 33) android.Manifest.permission.READ_MEDIA_IMAGES
                else android.Manifest.permission.READ_EXTERNAL_STORAGE)) append(",photos")
        if (LinkNotifier.listener.get() != null) append(",media")
        append(",ring")
    }

    private fun advertise() {
        // NsdManager mDNS advertiser for _lynko._tcp
        val nsd = getSystemService(android.net.nsd.NsdManager::class.java)
        val serviceInfo = android.net.nsd.NsdServiceInfo().apply {
            // Stable unique name for the mDNS KEY (desktop keys devices by this
            // fullname). Build.MODEL collided between identical phones and made
            // NSD rename the loser, moving the device id and breaking pairings.
            serviceName = "lynko-${ensureDeviceId(this@LinkService)}"
            serviceType = "_lynko._tcp."
            port = LINK_PORT
            setAttribute("v", "1")
            // Companion flags follow the live grants: a desktop that discovers
            // the phone can grey out Messages before the user taps it.
            val caps = advertisedCaps()
            setAttribute("cap", caps)
            // Duplicate under "caps" too: the first desktop builds read "cap",
            // newer builds read either. Both keys cost nothing in a TXT record.
            setAttribute("caps", caps)
            // TLS certificate SPKI pin hint for the desktop. The authoritative
            // pin is still taken from the certificate presented during pairing.
            setAttribute("fp", PhoneTls.identity(this@LinkService).fingerprint)
            // Human-readable label; the desktop already prefers this over the
            // raw mDNS fullname when displaying a discovered device.
            setAttribute("pretty_name", android.os.Build.MODEL.ifBlank { "Android" })
            // The pairing PIN is deliberately NOT advertised. mDNS TXT records
            // are readable by every host on the LAN, so publishing it turned a
            // 4-digit secret into a public one and let any device auto-pair.
            // The desktop asks the user for the PIN shown on the phone.
            setAttribute("usb", if (UsbState.connected) "1" else "0")
        }
        // Named listener (stash the handle) so reAdvertise() can unregister
        // cleanly when USB state flips mid-run.
        advertiseListener = object : android.net.nsd.NsdManager.RegistrationListener {
            override fun onServiceRegistered(info: android.net.nsd.NsdServiceInfo) {
                Log.i(TAG, "mDNS registered: ${info.serviceName}")
            }
            override fun onRegistrationFailed(info: android.net.nsd.NsdServiceInfo, e: Int) {
                Log.e(TAG, "mDNS register failed: $e")
            }
            override fun onServiceUnregistered(info: android.net.nsd.NsdServiceInfo) {
                Log.i(TAG, "mDNS unregistered")
            }
            override fun onUnregistrationFailed(info: android.net.nsd.NsdServiceInfo, e: Int) {
                Log.e(TAG, "mDNS unregister failed: $e")
            }
        }
        try {
            nsd.registerService(
                serviceInfo,
                android.net.nsd.NsdManager.PROTOCOL_DNS_SD,
                advertiseListener
            )
        } catch (e: Exception) {
            Log.e(TAG, "mDNS advertise error", e)
        }
    }

    /** USB cable plugged/unplugged mid-run: the `usb` TXT flag is stale, so
     *  unregister and re-advertise with the fresh state. Desktop re-resolves
     *  within seconds via mDNS; no socket restart needed (WiFi link is
     *  unaffected by the cable). */
    private var advertiseListener: android.net.nsd.NsdManager.RegistrationListener? = null
    private fun reAdvertise() {
        val nsd = try {
            getSystemService(android.net.nsd.NsdManager::class.java)
        } catch (_: Exception) { null } ?: return
        try {
            advertiseListener?.let { nsd.unregisterService(it) }
        } catch (_: Exception) {}
        advertiseListener = null
        advertise()
    }

    // ---- UDP broadcast discovery fallback (mDNS may be filtered on AP isolation / guest Wi-Fi) ----

    private val udpRunning = java.util.concurrent.atomic.AtomicBoolean(false)
    private var udpThread: Thread? = null
    @Volatile private var udpSocket: DatagramSocket? = null

    private fun startUdpDiscovery() {
        if (!udpRunning.compareAndSet(false, true)) return
        try {
            val sock = DatagramSocket(null).apply {
                reuseAddress = true
                broadcast = true
                soTimeout = 1000
                bind(InetSocketAddress(DISCOVERY_PORT))
            }
            udpSocket = sock
            udpThread = Thread({ udpLoop(sock) }, "lynko-udp-discovery").apply {
                isDaemon = true
                start()
            }
            Log.i(TAG, "UDP discovery beacon on :$DISCOVERY_PORT")
        } catch (e: Exception) {
            udpRunning.set(false)
            Log.w(TAG, "UDP discovery unavailable on :$DISCOVERY_PORT: ${e.message}")
        }
    }

    private fun stopUdpDiscovery() {
        udpRunning.set(false)
        try { udpSocket?.close() } catch (_: Exception) {}
        udpSocket = null
        try { udpThread?.interrupt() } catch (_: Exception) {}
        udpThread = null
    }

    private fun restartUdpDiscovery() {
        stopUdpDiscovery()
        startUdpDiscovery()
    }

    private fun udpBeaconPayload(): ByteArray {
        val id = ensureDeviceId(this)
        val fp = try { PhoneTls.identity(this).fingerprint } catch (_: Exception) { "" }
        val obj = JSONObject()
            .put("v", 1)
            .put("role", "phone")
            .put("device_id", id)
            .put("mdns_id", "lynko-$id._lynko._tcp.local.")
            .put("name", Build.MODEL?.ifBlank { "Android" } ?: "Android")
            .put("pair_port", PAIR_PORT)
            .put("link_port", LINK_PORT)
            .put("transfer_port", 7914)
            .put("caps", advertisedCaps())
            .put("fp", fp)
        return obj.toString().toByteArray(Charsets.UTF_8)
    }

    private fun udpBroadcastTargets(): List<InetAddress> {
        val out = ArrayList<InetAddress>()
        out.add(InetAddress.getByName("255.255.255.255"))
        try {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return out
            for (iface in Collections.list(ifaces)) {
                if (!iface.isUp || iface.isLoopback) continue
                for (ia in iface.interfaceAddresses) {
                    ia.broadcast?.let { b -> if (!out.contains(b)) out.add(b) }
                }
            }
        } catch (_: Exception) {}
        return out
    }

    private fun udpLoop(sock: DatagramSocket) {
        var lastSent = 0L
        var lastCapKey = ""
        var payload = udpBeaconPayload()
        while (udpRunning.get() && !sock.isClosed) {
            val now = android.os.SystemClock.elapsedRealtime()
            val capKey = "${LinkNotifier.listener.get() != null}|${UsbState.connected}|${advertisedCaps()}"
            if (capKey != lastCapKey) {
                lastCapKey = capKey
                payload = udpBeaconPayload()
            }
            if (now - lastSent >= UDP_BEACON_INTERVAL_MS) {
                for (target in udpBroadcastTargets()) {
                    try {
                        sock.send(DatagramPacket(payload, payload.size, target, DISCOVERY_PORT))
                    } catch (_: Exception) {}
                }
                lastSent = now
            }
            try {
                val buf = ByteArray(2048)
                val packet = DatagramPacket(buf, buf.size)
                sock.receive(packet)
                val text = String(packet.data, packet.offset, packet.length, Charsets.UTF_8)
                val json = try { JSONObject(text) } catch (_: Exception) { null } ?: continue
                if (json.optInt("v", 0) != 1 || json.optString("role") != "desktop") continue
                val src = packet.address ?: continue
                // Answer a desktop beacon directly: broadcast filtering on some
                // APs is one-way, but unicast replies still get through.
                try {
                    sock.send(DatagramPacket(payload, payload.size, src, DISCOVERY_PORT))
                } catch (_: Exception) {}
            } catch (_: java.net.SocketTimeoutException) {
            } catch (_: Exception) {
            }
        }
    }

    /** Pairing request over TLS 1.3. GET /pair proves liveness without pairing. */
    private fun handlePairRequest(method: String, path: String, body: String, peerFp: String?): TlsPairingServer.Reply {
        Log.i(TAG, "pair TLS: $method $path peer=${peerFp?.take(12) ?: "none"}…")
        if (path == "/debug") {
            val dbg = if ((applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0) DevLog.dump() else "debug build only"
            return TlsPairingServer.Reply(200, "text/plain", dbg)
        }
        if (path != "/pair") {
            return TlsPairingServer.Reply(404, "text/plain", "not found")
        }
        val json = try { JSONObject(body) } catch (_: Exception) { JSONObject() }
        val pin = json.optString("pin")
        val identity = PhoneTls.identity(this)
        if (method == "GET" || pin != PIN) {
            return TlsPairingServer.Reply(
                200, "application/json",
                pairResponseJson(false, "bad pin", identity.fingerprint).toString(),
            )
        }
        val desktopFp = PhoneTls.validFingerprint(peerFp)
        if (desktopFp == null) {
            return TlsPairingServer.Reply(
                200, "application/json",
                pairResponseJson(false, "client certificate required", identity.fingerprint).toString(),
            )
        }
        PhoneTls.pinDesktop(this, desktopFp)
        Log.i(TAG, "paired by desktop over TLS 1.3, pinned desktop ${desktopFp.take(12)}…")
        return TlsPairingServer.Reply(
            200, "application/json",
            pairResponseJson(true, null, identity.fingerprint).toString(),
        )
    }

    private fun pairCapabilitiesJson(): JSONObject = JSONObject()
        .put("screen_capture", true)
        .put("input_injection", true)
        .put("text_input", true)
        .put("clipboard_sync", true)
        .put("file_transfer", true)
        .put("notifications", true)
        .put("audio_capture", true)
        .put("battery_status", true)
        // Companion grants: the desktop hides a tab instead of sending a
        // command the phone answers with silence.
        .put("messages", granted(android.Manifest.permission.READ_SMS))
        .put("calls", granted(android.Manifest.permission.READ_CALL_LOG))
        .put("photos", granted(
            if (Build.VERSION.SDK_INT >= 33) android.Manifest.permission.READ_MEDIA_IMAGES
            else android.Manifest.permission.READ_EXTERNAL_STORAGE))
        .put("media", LinkNotifier.listener.get() != null)
        .put("ring", true)

    private fun pairResponseJson(ok: Boolean, error: String?, fingerprint: String): JSONObject =
        JSONObject()
            .put("ok", ok)
            .put("error", error ?: JSONObject.NULL)
            .put("device_name", Build.MODEL ?: "Android")
            .put("capabilities", pairCapabilitiesJson())
            .put("link_port", LINK_PORT)
            .put("transfer_port", 7914)
            .put("fingerprint", fingerprint)
            .put("usb", UsbState.connected)

    /** WS link server: JSON commands in, JSON events + LV1 frames out. */
    inner class LinkServer(port: Int) : WebSocketServer(InetSocketAddress(port)) {
        override fun onOpen(conn: WebSocket, handshake: ClientHandshake) {
                    Log.i(TAG, "desktop connected: ${handshake.resourceDescriptor} srv=${System.identityHashCode(this)} inst=${System.identityHashCode(this@LinkService)}")
                    // A good dial means 7913 is healthy again: clear the rebind budget
                    // so one bad spell (VPN flap, doze) can't latch the listener dead
                    // for the rest of the process life ("7913 stays down" black mirror).
                    linkRebindAttempts = 0
                    connectedClients++
                    val qos = QosConnection(conn) {
                        val total = mediaDropped.incrementAndGet()
                        screenSession.get()?.noteDrop()
                        if (total % 30 == 1L) Log.w(TAG, "link saturated — dropped $total media frames total")
                    }
                    qosByConn[conn] = qos
            PhoneState.setLink(true)
            PhoneState.broadcaster = { json -> qos.sendControl(json.toString()) }
            LinkNotifier.broadcaster.set { json -> qos.sendControl(json) }
            // Clipboard sync phone→desktop (2s poll fallback covers MIUI).
            // QosConnection drops frames after close; sending on the poll
            // thread can never throw WebsocketNotConnectedException and kill
            // the process (accessibility svc included). Guarded queue + closed.
            ClipSync.start(applicationContext) { json -> qos.sendControl(json) }
            // Companion SMS push: one receiver for the whole process, registered
            // only while a desktop is linked (no idle battery cost).
            SmsSidecar.start(applicationContext)
            // Live call state: the phone panel flips to ringing/offhook on its
            // own instead of waiting for the desktop to re-poll call_log.
            PhoneCalls.watch(applicationContext) { st ->
                broadcastEvent("call_state", JSONObject()
                    .put("state", st).put("number", "").put("name", ""))
            }
            // Reconnect after a blip: cancel the capture idle watchdog —
            // the surviving screenSession is already pushing frames to this
            // new connection — and re-pin the radio for the fresh session.
            captureWatchdog.removeCallbacksAndMessages(null)
            if (screenSession.get() != null) { acquireWifiLowLatency(); acquireScreenWakeLock() }
        }
        override fun onClose(conn: WebSocket, code: Int, reason: String?, remote: Boolean) {
            Log.i(TAG, "desktop disconnected")
            qosByConn.remove(conn)?.close()
            connectedClients = (connectedClients - 1).coerceAtLeast(0)
            if (connectedClients == 0) { PhoneState.setLink(false); PhoneState.broadcaster = null }
            LinkNotifier.broadcaster.set(null)
            // "Do not disturb" is a per-session mirror setting: a dead link
            // must not leave the phone silently swallowing notifications for
            // the NEXT session.
            LinkNotifier.dnd.set(false)
            SmsSidecar.stop(applicationContext)
            PhoneCalls.unwatch(applicationContext)
            // A find-my-phone ring must never outlive the link, or the user
            // cannot silence it from the desktop. Restores ring volume too.
            DevRing.stop(applicationContext)
            PhoneAudio.unmute(applicationContext)
            releaseWifiLowLatency()
            releaseScreenWakeLock()
            ClipSync.stop()
            // VPN/TCP blip guard: DO NOT stop the capture pipeline here. The
            // VirtualDisplay + MediaProjection survive the disconnect; a
            // reconnecting desktop resumes frames instantly with no consent
            // dialog. Stop only happens via explicit stop_screen, Stop, or
            // process teardown. A 60s idle watchdog (see scheduleCaptureIdleStop)
            // releases the pipeline if nobody reconnects.
            scheduleCaptureIdleStop()
        }
        override fun onMessage(conn: WebSocket, message: String) {
            try {
                val json = JSONObject(message)
                val t = json.getString("t")
                val d = json.opt("d")
                handleCommand(t, d, conn)
            } catch (e: Exception) {
                Log.e(TAG, "bad command: ${e.message}")
            }
        }
        override fun onMessage(conn: WebSocket, message: java.nio.ByteBuffer) {
            // file chunks from desktop: LF1 magic
            if (message.remaining() > 3) {
                val magic = ByteArray(3).also { message.get(it) }.decodeToString()
                if (magic == "LF1") {
                    val idLen = message.get().toInt()
                    val idBytes = ByteArray(idLen).also { message.get(it) }
                    val id = String(idBytes)
                    val data = ByteArray(message.remaining()).also { message.get(it) }
                    FileRx.writeChunk(applicationContext, id, data)
                }
            }
        }
        override fun onError(conn: WebSocket?, ex: Exception) {
            Log.e(TAG, "link error", ex)
            // Server-level fatal (conn == null): the selector thread is dead
            // and 7913 will refuse every desktop dial forever. Rebind with
            // backoff instead of sitting dead — this was the permanent 10061.
            if (conn == null) scheduleLinkRebind()
        }
        override fun onStart() {
            Log.i(TAG, "link server started on $port")
            // Publish the field ONLY from a server that actually owns 7913.
            // start() binds on the WS thread, so assigning the field before
            // the bind resolved handed it to the loser of an EADDRINUSE race:
            // the desktop stayed connected to the winner while every frame
            // went to the loser (bcast conns=0 -> black mirror, taps fine).
            linkServer = this
            linkRebindAttempts = 0
        }
    }

    private fun handleCommand(t: String, d: Any?, conn: WebSocket) {
        when (t) {
            // Desktop identity for the share-sheet peer picker. The phone
            // otherwise only has the socket's IP address to show.
            "hello" -> {
                (d as? JSONObject)?.optString("alias")?.takeIf { it.isNotBlank() }?.let {
                    PeerInfo.alias = it
                    MainActivity.refreshSharePeers()
                }
            }
            // share_offer / share_chunk / share_end are now HTTP-based (LocalSend v2.2).
            "status_get" -> sendEvent(conn, "battery", JSONObject()
                .put("pct", BatteryLevel.read(applicationContext))
                .put("charging", BatteryLevel.isCharging(applicationContext)))
            "start_screen" -> startScreenCapture(conn)
            "set_quality" -> {
                val o = d as? JSONObject
                val maxWidth = o?.optInt("max_width", 0) ?: 0
                val quality = o?.optInt("quality", 0) ?: 0
                ScreenSession.applyQuality(maxWidth, quality)
                sendEvent(conn, "log", JSONObject().put("msg", "quality applied"))
            }
            "stop_screen" -> {
                stopLocalMirror()
                sendEvent(conn, "log", JSONObject().put("msg", "screen stopped"))
            }
            "tap" -> {
                val x = (d as? JSONObject)?.optDouble("x") ?: 0.5
                val y = (d as? JSONObject)?.optDouble("y") ?: 0.5
                if (InputInjector.tap(applicationContext, x.toFloat(), y.toFloat())) {
                    sendEvent(conn, "log", JSONObject().put("msg", "tap received"))
                } else {
                    sendEvent(conn, "input_error", JSONObject()
                        .put("kind", "accessibility")
                        .put("hint", "enable Lynko in Settings > Accessibility"))
                }
            }
            "swipe" -> {
                val o = d as? JSONObject
                if (o != null) {
                    if (InputInjector.swipe(
                        applicationContext,
                        o.optDouble("x1", 0.0).toFloat(), o.optDouble("y1", 0.0).toFloat(),
                        o.optDouble("x2", 1.0).toFloat(), o.optDouble("y2", 1.0).toFloat()
                    )) {
                        sendEvent(conn, "log", JSONObject().put("msg", "swipe received"))
                    } else {
                        sendEvent(conn, "input_error", JSONObject()
                            .put("kind", "accessibility")
                            .put("hint", "enable Lynko in Settings > Accessibility"))
                    }
                }
            }
            "drag_start" -> {
                val o = d as? JSONObject
                if (o != null && !InputInjector.dragStart(applicationContext,
                        o.optDouble("x", 0.5).toFloat(), o.optDouble("y", 0.5).toFloat(),
                        o.optLong("dt", 0L))) {
                    sendEvent(conn, "input_error", JSONObject()
                        .put("kind", "accessibility")
                        .put("hint", "enable Lynko in Settings > Accessibility"))
                }
            }
            "drag_move" -> {
                val o = d as? JSONObject
                if (o != null) InputInjector.dragMove(applicationContext,
                    o.optDouble("x", 0.5).toFloat(), o.optDouble("y", 0.5).toFloat(),
                    o.optLong("dt", 0L))
            }
            "drag_end" -> {
                val o = d as? JSONObject
                if (o != null) InputInjector.dragEnd(applicationContext,
                    o.optDouble("x", 0.5).toFloat(), o.optDouble("y", 0.5).toFloat())
            }
            "key" -> {
                val name = (d as? JSONObject)?.optString("key", "") ?: ""
                // Nav keys: accessibility global action. Editing keys: the
                // focused field (no IME switch needed). ENTER/DEL handled by
                // the field actions below; others fall through to nav.
                val ok = when (name) {
                    "ENTER", "Enter", "Return" -> InputInjector.enter()
                    "DEL", "BACKSPACE", "Backspace" -> InputInjector.backspace()
                    else -> InputInjector.navKey(name)
                }
                if (ok) {
                    sendEvent(conn, "log", JSONObject().put("msg", "key: $name"))
                } else {
                    val editing = name.equals("ENTER", true) || name.equals("Enter", true) ||
                        name.equals("Return", true) || name.equals("DEL", true) ||
                        name.equals("BACKSPACE", true) || name.equals("Backspace", true)
                    sendEvent(conn, "input_error", JSONObject()
                        .put("kind", if (editing) "field" else "accessibility")
                        .put("hint", if (editing)
                            "tap a text field in the mirror first, then type" else "enable Lynko in Settings > Accessibility"))
                }
            }
            "text" -> {
                val text = (d as? JSONObject)?.optString("text") ?: ""
                if (InputInjector.typeText(applicationContext, text)) {
                    sendEvent(conn, "log", JSONObject().put("msg", "text (${text.length} chars)"))
                } else {
                    sendEvent(conn, "input_error", JSONObject()
                        .put("kind", "field")
                        .put("hint", "tap a text field in the mirror first, then type"))
                }
            }
            "copy" -> sendEvent(conn, "clipboard", JSONObject().put("text", ClipboardBridge.read(applicationContext)))
            "file_begin" -> {
                val o = d as? JSONObject
                FileRx.begin(
                    o?.optString("id") ?: "",
                    o?.optString("name") ?: "file.bin",
                )
            }
            "file_end" -> {
                val id = (d as? JSONObject)?.optString("id") ?: ""
                val path = FileRx.finalize(applicationContext, id)
                sendEvent(conn, "file_done", JSONObject()
                    .put("id", id)
                    .put("ok", path != null)
                    .put("path", path ?: JSONObject.NULL)
                    .put("error", if (path != null) JSONObject.NULL else "unknown id"))
            }
            "paste" -> {
                val text = (d as? JSONObject)?.optString("text") ?: ""
                ClipSync.markLocal(text)
                ClipboardBridge.write(applicationContext, text)
                sendEvent(conn, "log", JSONObject().put("msg", "clipboard written"))
            }
            "notif_reply" -> {
                val o = d as? JSONObject
                val pkg = o?.optString("app") ?: ""
                // Desktop (serde snake_case) sends "notif_id"; older builds
                // sent camelCase "notifId". Read either so replies survive
                // both ends at any version mix.
                val notifId = when {
                    o?.has("notif_id") == true -> o.optInt("notif_id", -1)
                    o != null -> o.optInt("notifId", -1)
                    else -> -1
                }
                val text = o?.optString("text") ?: ""
                val err = if (pkg.isBlank() || text.isBlank() || notifId < 0)
                    "invalid reply request"
                else NotifReply.reply(pkg, notifId, text)
                if (err == null) {
                    sendEvent(conn, "log", JSONObject().put("msg", "reply sent to $pkg"))
                } else {
                    sendEvent(conn, "input_error", JSONObject().put("kind", "reply").put("hint", err))
                }
            }
            // Desktop card dismissal (core Command serializes t="signal",
            // d={kind,...}): cancel the matching Android notification.
            "signal" -> {
                val o = d as? JSONObject
                if (o?.optString("kind") == "notif_dismiss") {
                    val app = o.optString("app")
                    // Desktop sends serde snake_case; older builds camelCase.
                    val id = if (o.has("notif_id")) o.optInt("notif_id", -1) else o.optInt("notifId", -1)
                    // false = no listener connected / unknown notification.
                    // The desktop already dropped its card — nothing to bounce
                    // back, so stay quiet instead of erroring.
                    if (LinkNotifier.cancel(app, id)) {
                        sendEvent(conn, "log", JSONObject().put("msg", "notification dismissed"))
                    }
                }
            }
            "start_audio" -> startAudioCapture(conn)
            "stop_audio" -> {
                audioSession.getAndSet(null)?.stop()
                sendEvent(conn, "log", JSONObject().put("msg", "audio stopped"))
            }
            // Samsung Flow parity: Smart View bar "Do not disturb" — while on,
            // phone notifications stop reaching the desktop.
            "dnd" -> {
                val on = (d as? JSONObject)?.optBoolean("on", false) ?: false
                LinkNotifier.dnd.set(on)
                sendEvent(conn, "log", JSONObject().put("msg", "dnd $on"))
            }
            // Samsung Flow parity: Favorites picker needs the phone's apps.
            "list_apps" -> {
                val apps = JSONArray()
                for ((pkg, label) in AppCatalog.list(applicationContext)) {
                    apps.put(JSONObject().put("package", pkg).put("label", label))
                }
                sendEvent(conn, "app_list", JSONObject().put("apps", apps))
            }
            // Samsung Flow parity: launch a favorite app on the phone.
            "launch_app" -> {
                val pkg = (d as? JSONObject)?.optString("package", "") ?: ""
                val ok = AppCatalog.launch(applicationContext, pkg)
                sendEvent(conn, "log", JSONObject()
                    .put("msg", if (ok) "launched $pkg" else "cannot launch $pkg"))
            }
            // ---- Companion tab (PR #21) -----------------------------------
            // All run on the WS reader thread; provider queries are fast and
            // the desktop pages them (limit/offset), so no worker is needed.
            "sms_threads" -> sendEvent(conn, "sms_threads",
                JSONObject().put("items", SmsSidecar.threads(applicationContext)))
            "sms_messages" -> {
                val o = d as? JSONObject
                val threadId = o?.optLong("thread_id", 0L) ?: 0L
                val limit = (o?.optInt("limit", 50) ?: 50).coerceIn(1, 500)
                sendEvent(conn, "sms_messages", JSONObject()
                    .put("thread_id", threadId)
                    .put("items", SmsSidecar.messages(applicationContext, threadId, limit)))
            }
            "sms_send" -> {
                val o = d as? JSONObject
                val address = o?.optString("address", "").orEmpty()
                val body = o?.optString("body", "").orEmpty()
                if (address.isBlank() || body.isBlank()) {
                    sendEvent(conn, "sms_sent", JSONObject()
                        .put("address", address).put("ok", false).put("error", "address/body required"))
                } else {
                    val err = SmsSidecar.send(applicationContext, address, body)
                    sendEvent(conn, "sms_sent", JSONObject()
                        .put("address", address).put("ok", err == null)
                        .put("error", err ?: JSONObject.NULL))
                }
            }
            "call_log" -> {
                val limit = ((d as? JSONObject)?.optInt("limit", 50) ?: 50).coerceIn(1, 500)
                sendEvent(conn, "call_log",
                    JSONObject().put("items", PhoneCalls.log(applicationContext, limit)))
            }
            "call_action" -> {
                val o = d as? JSONObject
                val action = o?.optString("action", "").orEmpty()
                val number = o?.optString("number", "")?.takeIf { it.isNotBlank() }
                val state = PhoneCalls.act(applicationContext, action, number)
                sendEvent(conn, "call_state", JSONObject()
                    .put("state", state).put("number", number ?: "").put("name", ""))
            }
            "media_get" -> sendEvent(conn, "media_state", MediaSessionBridge.state(applicationContext))
            "media_control" -> {
                val action = (d as? JSONObject)?.optString("action", "") ?: ""
                if (!MediaSessionBridge.control(applicationContext, action)) {
                    sendEvent(conn, "log", JSONObject().put("msg", "no media session for $action"))
                }
                // Echo the fresh snapshot either way so the desktop UI settles.
                sendEvent(conn, "media_state", MediaSessionBridge.state(applicationContext))
            }
            "photo_list" -> {
                val o = d as? JSONObject
                val offset = (o?.optInt("offset", 0) ?: 0).coerceAtLeast(0)
                val limit = (o?.optInt("limit", 50) ?: 50).coerceIn(1, 200)
                sendEvent(conn, "photos", GalleryBridge.list(applicationContext, offset, limit))
            }
            "photo_fetch" -> {
                val o = d as? JSONObject
                val id = o?.optString("id", "") ?: ""
                val full = o?.optBoolean("full", false) ?: false
                val body = GalleryBridge.fetch(applicationContext, id, full)
                sendEvent(conn, "photo_data", JSONObject()
                    .put("id", id).put("full", full)
                    .put("mime", body.optString("mime", ""))
                    .put("data_b64", body.optString("data_b64", ""))
                    .put("error", body.optString("error", "").ifBlank { JSONObject.NULL }))
            }
            "ring" -> {
                val on = (d as? JSONObject)?.optBoolean("on", false) ?: false
                DevRing.set(applicationContext, on)
                sendEvent(conn, "ring_state", JSONObject().put("on", on))
            }
            "device_info" -> sendEvent(conn, "device_info", DeviceFacts.read(applicationContext))
            else -> sendEvent(conn, "log", JSONObject().put("msg", "unknown command: $t"))
        }
    }

    private fun granted(perm: String) =
        checkSelfPermission(perm) == android.content.pm.PackageManager.PERMISSION_GRANTED

    /** Every open socket, not one: a second desktop must also see a live call. */
    private fun broadcastEvent(type: String, payload: JSONObject) {
        linkServer?.connections?.toList()?.forEach { sendEvent(it, type, payload) }
    }

    private fun sendEvent(conn: WebSocket, type: String, payload: JSONObject) {
        // The socket can close while a command handler runs — send() then
        // throws and takes the process down with it. Drop the event instead.
        val text = JSONObject().put("t", type).put("d", payload).toString()
        val qos = qosByConn[conn]
        if (qos != null) {
            // Large payloads (photo_data) take the backpressured bulk lane;
            // everything else stays in the priority control lane.
            qos.sendTextAuto(text)
            return
        }
        if (!conn.isOpen) return
        try {
            synchronized(sendLock) { conn.send(text) }
        } catch (_: Exception) {}
    }

    /** Create the MediaProjection ONCE per consent grant; re-creating from the
     * same consent token throws ("don't re-use resultData"). Audio and screen
     * both read from this single instance. */
    private fun obtainProjection(create: Boolean): android.media.projection.MediaProjection? {
        if (projection != null) return projection
        if (!create) return null
        val resultData = ScreenPermission.resultData
        if (resultData == null) {
            // Consent was never granted or was revoked — request again.
            // This posts to the main thread since the WS handler isn't there.
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                ScreenPermission.requestFromService(this@LinkService)
            }
            return null
        }
        val mpm = getSystemService(android.media.projection.MediaProjectionManager::class.java)
        projection = try {
            mpm.getMediaProjection(ScreenPermission.resultCode, resultData)
        } catch (e: Exception) {
            Log.e(TAG, "media projection failed — will re-request", e)
            ScreenPermission.invalidate() // clear stale token
            null
        }
        if (projection == null) {
            // Token expired — re-request consent.
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                ScreenPermission.requestFromService(this@LinkService)
            }
            return null
        }
        val grantedProjection = projection
        projection?.registerCallback(object : android.media.projection.MediaProjection.Callback() {
            override fun onStop() {
                Log.i(TAG, "projection stopped remotely")
                if (projection === grantedProjection) stopLocalMirror()
            }
        }, android.os.Handler(android.os.Looper.getMainLooper()))
        return projection
    }

    private fun startScreenCapture(conn: WebSocket) {
        Log.i(TAG, "startScreenCapture inst=${System.identityHashCode(this)} server=${System.identityHashCode(linkServer)}")
        if (screenSession.get() != null) return
        // Requires MediaProjection consent — captured via MainActivity flow.
        val proj = obtainProjection(create = true)
        if (proj == null) {
            sendEvent(conn, "log", JSONObject().put("msg", "screen permission not granted on phone"))
            return
        }
        val old = screenSession.getAndSet(null)
        old?.stop()
        val session = ScreenSession(applicationContext, proj,
            onFatal = { message ->
                android.os.Handler(mainLooper).post {
                    Log.e(TAG, message)
                    stopLocalMirror()
                    ScreenPermission.requestFromService(this@LinkService)
                }
            },
            onLive = { PhoneState.setMirror(true) }
        ) { jpeg ->
            val frame = ByteArray(3 + jpeg.size)
            "LV1".toByteArray().copyInto(frame)
            jpeg.copyInto(frame, 3)
            broadcastBinary(frame)
            // Route to phone-local preview (Screen tab) — null when hidden,
            // zero overhead.
            ScreenPreview.sink?.invoke(jpeg)
        }
        try {
            session.start()
        } catch (e: Exception) {
            Log.e(TAG, "screen start failed — resetting projection + re-consent", e)
            projection?.stop()
            projection = null
            ScreenPermission.invalidate()
            session.stop()
            screenSession.set(null)
            android.os.Handler(android.os.Looper.getMainLooper()).post {
                ScreenPermission.requestFromService(this@LinkService)
            }
            sendEvent(conn, "log", JSONObject().put("msg", "screen consent expired — re-consent on phone"))
            return
        }
        screenSession.set(session)
        acquireWifiLowLatency()
        acquireScreenWakeLock()
        // Mute the phone speaker so playback is heard ONLY on the desktop.
        // AudioPlaybackCapture taps the pipeline BEFORE the volume stage, so
        // this does NOT silence the captured stream — the old comment claiming
        // otherwise was wrong and left the phone playing out of both ends.
        PhoneAudio.muteForMirror(applicationContext)
        sendEvent(conn, "log", JSONObject().put("msg", "screen streaming"))
    }

    private fun startAudioCapture(conn: WebSocket) {
        if (checkSelfPermission(android.Manifest.permission.RECORD_AUDIO) != android.content.pm.PackageManager.PERMISSION_GRANTED) {
            sendEvent(conn, "log", JSONObject().put("msg", Loc.t("phone", "audio_unavailable")))
            return
        }
        if (android.os.Build.VERSION.SDK_INT < 29) {
            sendEvent(conn, "log", JSONObject().put("msg", "audio capture needs Android 10+"))
            return
        }
        val proj = obtainProjection(create = true)
        if (proj == null) {
            sendEvent(conn, "log", JSONObject().put("msg", "screen permission required for audio capture"))
            return
        }
        val old = audioSession.getAndSet(null)
        old?.stop()
        val session = AudioSession(
            proj,
            sendBinary = { frame -> broadcastBinary(frame) },
        )
        try {
            session.start()
        } catch (e: Exception) {
            Log.e(TAG, "audio start failed", e)
            session.stop()
            audioSession.set(null)
            sendEvent(conn, "log", JSONObject().put("msg", "Audio unavailable: ${e.message}"))
            return
        }
        audioSession.set(session)
        sendEvent(conn, "log", JSONObject().put("msg", "audio streaming"))
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // START_STICKY: if the system kills us (memory / MIUI task-swipe),
        // recreate the service so the desktop link + mDNS survive.
        if (intent?.getBooleanExtra("refresh_locale", false) == true) Loc.init(this)
        startForeground()
        PhoneState.attach(applicationContext)
        if (intent?.getBooleanExtra("start_mirror", false) == true) startLocalMirror()
        return START_STICKY
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        // MIUI kills on task-swipe: schedule a 1s auto-restart (allowed via
        // AlarmManager exact trigger even when background-start is blocked).
        super.onTaskRemoved(rootIntent)
        try {
            val pi = PendingIntent.getService(
                this, 1, Intent(this, LinkService::class.java),
                PendingIntent.FLAG_ONE_SHOT or PendingIntent.FLAG_IMMUTABLE
            )
            val am = getSystemService(AlarmManager::class.java)
            am.set(AlarmManager.ELAPSED_REALTIME_WAKEUP,
                SystemClock.elapsedRealtime() + 1000, pi)
        } catch (e: Exception) {
            Log.w(TAG, "auto-restart not possible: ${e.message}")
        }
    }

    override fun onDestroy() {
        Log.w(TAG, "link service destroyed — pair/link/transfer ports closed")
        running = false
        PhoneState.detach()
        try { PhoneState.onChange?.invoke() } catch (_: Exception) {}
        PhoneAudio.unmute(applicationContext)
        VpnGuard.detach()
        UsbState.detach()
        stopUdpDiscovery()
        pairingServer?.stop()
        transferServer?.stop()
        linkServer?.stop()
        screenSession.getAndSet(null)?.stop()
        audioSession.getAndSet(null)?.stop()
        stopLocalMirror()
        instance = null
        super.onDestroy()
    }

    /**
     * Screen tab → service: start a LOCAL mirror (no desktop WS needed).
     * Wired like the desktop's start_stream: MediaProjection consent must
     * already exist (Home tab grants it). The captured JPEGs go to BOTH the
     * desktop WS (if linked) and the phone preview sink.
     */
    fun startLocalMirror() {
        Log.i(TAG, "startLocalMirror inst=${System.identityHashCode(this)} server=${System.identityHashCode(linkServer)}")
        if (screenSession.get() != null) return
        val proj = obtainProjection(create = true)
        if (proj == null) {
            Log.w(TAG, "local mirror: screen consent not granted")
            return
        }
        val old = screenSession.getAndSet(null)
        old?.stop()
        val session = ScreenSession(applicationContext, proj,
            onFatal = { message ->
                android.os.Handler(mainLooper).post {
                    Log.e(TAG, message)
                    stopLocalMirror()
                    ScreenPermission.requestFromService(this@LinkService)
                }
            },
            onLive = { PhoneState.setMirror(true) }
        ) { jpeg ->
            val frame = ByteArray(3 + jpeg.size)
            "LV1".toByteArray().copyInto(frame)
            jpeg.copyInto(frame, 3)
            broadcastBinary(frame)
            ScreenPreview.sink?.invoke(jpeg)
        }
        try {
            session.start()
        } catch (e: Exception) {
            Log.e(TAG, "local mirror start failed", e)
            projection?.stop()
            projection = null
            ScreenPermission.invalidate()
            session.stop()
            screenSession.set(null)
            return
        }
        screenSession.set(session)
        acquireWifiLowLatency()
        acquireScreenWakeLock()
        PhoneAudio.muteForMirror(applicationContext)
        Log.i(TAG, "local mirror streaming")
    }

    /** Screen tab → service: stop the mirror pipeline. */
    fun stopLocalMirror() {
        captureWatchdog.removeCallbacksAndMessages(null)
        screenSession.getAndSet(null)?.stop()
        audioSession.getAndSet(null)?.stop()
        val oldProjection = projection
        projection = null
        ScreenPermission.invalidate()
        try { oldProjection?.stop() } catch (_: Exception) {}
        PhoneState.setMirror(false)
        releaseWifiLowLatency()
        releaseScreenWakeLock()
        PhoneAudio.unmute(applicationContext)
        Log.i(TAG, "local mirror stopped")
    }

    fun sharePeers(): List<WebSocket> = linkServer?.connections?.filter { it.isOpen }.orEmpty()

    override fun onBind(intent: Intent?): IBinder? = null
}
