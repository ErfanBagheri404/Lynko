package com.lynko.app

import android.content.Context
import android.util.Base64
import android.util.Log
import java.io.ByteArrayOutputStream
import java.math.BigInteger
import java.security.KeyFactory
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.MessageDigest
import java.security.PrivateKey
import java.security.SecureRandom
import java.security.Signature
import java.security.cert.CertificateException
import java.security.cert.CertificateFactory
import java.security.cert.X509Certificate
import java.security.spec.ECGenParameterSpec
import java.security.spec.PKCS8EncodedKeySpec
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import javax.net.ssl.KeyManagerFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLParameters
import javax.net.ssl.X509TrustManager

/**
 * Phone-side TLS 1.3 identity and certificate pinning.
 *
 * Every install generates one self-signed ECDSA P-256 certificate and keeps
 * the key in private SharedPreferences (no world-readable external storage,
 * no new permissions). The desktop pins the certificate's SPKI SHA-256 at
 * pairing time; this side pins the desktop's client certificate fingerprint
 * on the successful pairing POST, then the link WebSocket requires it.
 */
object PhoneTls {
    private const val TAG = "lynko"
    private const val PREFS = "lynko_tls"
    private const val KEY_CERT = "cert_b64"
    private const val KEY_PRIV = "priv_b64"
    private const val PIN_PREFS = "lynko_pair"
    private const val KEY_DESKTOP_FP = "desktop_fp"

    class Identity(
        val certDer: ByteArray,
        val privateKey: PrivateKey,
        val x509: X509Certificate,
        val fingerprint: String,
    )

    @Volatile private var cached: Identity? = null

    fun identity(ctx: Context): Identity {
        cached?.let { return it }
        synchronized(this) {
            cached?.let { return it }
            val app = ctx.applicationContext
            val prefs = app.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
            val savedCert = prefs.getString(KEY_CERT, null)
            val savedPriv = prefs.getString(KEY_PRIV, null)
            if (!savedCert.isNullOrEmpty() && !savedPriv.isNullOrEmpty()) {
                try {
                    val certDer = Base64.decode(savedCert, Base64.NO_WRAP)
                    val privDer = Base64.decode(savedPriv, Base64.NO_WRAP)
                    val x509 = parseCert(certDer)
                    val key = KeyFactory.getInstance("EC")
                        .generatePrivate(PKCS8EncodedKeySpec(privDer))
                    val fp = sha256Hex(x509.publicKey.encoded)
                    return Identity(certDer, key, x509, fp).also { cached = it }
                } catch (e: Exception) {
                    Log.w(TAG, "stored TLS identity unreadable, regenerating: ${e.message}")
                }
            }
            val fresh = generate()
            prefs.edit()
                .putString(KEY_CERT, Base64.encodeToString(fresh.certDer, Base64.NO_WRAP))
                .putString(KEY_PRIV, Base64.encodeToString(fresh.privateKey.encoded, Base64.NO_WRAP))
                .apply()
            cached = fresh
            return fresh
        }
    }

    private fun parseCert(der: ByteArray): X509Certificate =
        CertificateFactory.getInstance("X.509")
            .generateCertificate(der.inputStream()) as X509Certificate

    private fun generate(): Identity {
        val kpg = KeyPairGenerator.getInstance("EC")
        kpg.initialize(ECGenParameterSpec("secp256r1"))
        val pair = kpg.generateKeyPair()
        val publicSpki = pair.public.encoded
        val now = System.currentTimeMillis()
        val notBefore = utc(now - 24L * 3600_000)
        val notAfter = utc(now + 10L * 365L * 24L * 3600_000)
        val serialBytes = ByteArray(16).also { SecureRandom().nextBytes(it) }
        serialBytes[0] = (serialBytes[0].toInt() and 0x7f).toByte()
        if (serialBytes.all { it == 0.toByte() }) serialBytes[15] = 1

        val sigAlg = der(0x30, oid(1, 2, 840, 10045, 4, 3, 2))
        val name = der(
            0x30,
            der(0x31, der(0x30, oid(2, 5, 4, 3), der(0x0c, "lynko".toByteArray(Charsets.UTF_8))))
        )
        val validity = der(0x30, utcTime(notBefore), utcTime(notAfter))
        val tbs = der(
            0x30,
            der(0xa0, integer(byteArrayOf(2))),
            integer(serialBytes),
            sigAlg,
            name,
            validity,
            name,
            publicSpki,
        )
        val signer = Signature.getInstance("SHA256withECDSA")
        signer.initSign(pair.private)
        signer.update(tbs)
        val signature = signer.sign()
        val certDer = der(0x30, tbs, sigAlg, der(0x03, byteArrayOf(0) + signature))
        val x509 = parseCert(certDer)
        return Identity(certDer, pair.private, x509, sha256Hex(publicSpki))
    }

    private fun utc(ms: Long): String {
        val fmt = SimpleDateFormat("yyMMddHHmmss'Z'", Locale.US)
        fmt.timeZone = TimeZone.getTimeZone("UTC")
        return fmt.format(Date(ms))
    }

    private fun utcTime(text: String): ByteArray =
        der(0x17, text.toByteArray(Charsets.US_ASCII))

    // ---- minimal DER encoding for the self-signed certificate ----

    private fun der(tag: Int, vararg parts: ByteArray): ByteArray {
        val body = ByteArrayOutputStream()
        for (p in parts) body.write(p)
        val content = body.toByteArray()
        val out = ByteArrayOutputStream()
        out.write(tag)
        out.write(derLength(content.size))
        out.write(content)
        return out.toByteArray()
    }

    private fun derLength(len: Int): ByteArray {
        if (len < 0x80) return byteArrayOf(len.toByte())
        val bytes = BigInteger.valueOf(len.toLong()).toByteArray().let {
            if (it.isNotEmpty() && it[0] == 0.toByte()) it.copyOfRange(1, it.size) else it
        }
        return byteArrayOf((0x80 or bytes.size).toByte()) + bytes
    }

    private fun integer(value: ByteArray): ByteArray {
        var trimmed = value.dropWhile { it == 0.toByte() }.toByteArray()
        if (trimmed.isEmpty()) trimmed = byteArrayOf(0)
        val positive = if ((trimmed[0].toInt() and 0x80) != 0) {
            byteArrayOf(0) + trimmed
        } else {
            trimmed
        }
        return der(0x02, positive)
    }

    private fun oid(vararg arcs: Int): ByteArray {
        val out = ByteArrayOutputStream()
        out.write(40 * arcs[0] + arcs[1])
        for (i in 2 until arcs.size) {
            var v = arcs[i]
            var buf = ByteArrayOutputStream()
            buf.write(v and 0x7f)
            v = v ushr 7
            while (v > 0) {
                buf.write((v and 0x7f) or 0x80)
                v = v ushr 7
            }
            val raw = buf.toByteArray()
            for (j in raw.indices.reversed()) out.write(raw[j].toInt())
        }
        return der(0x06, out.toByteArray())
    }

    // ---- fingerprints and pairing SAS ----

    fun sha256Hex(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }

    /** SPKI SHA-256 of a DER certificate (the same value the desktop pins). */
    fun certFingerprint(certDer: ByteArray): String =
        sha256Hex(parseCert(certDer).publicKey.encoded)

    fun validFingerprint(value: String?): String? {
        val v = value?.trim()?.lowercase() ?: return null
        return v.takeIf { it.length == 64 && it.all { c -> c in "0123456789abcdef" } }
    }

    /** Six-digit code from the phone fingerprint; must match core::pairing_security_code. */
    fun securityCode(fingerprint: String): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest(("lynko-sas-v1:" + fingerprint.trim().lowercase()).toByteArray(Charsets.UTF_8))
        val n = ((digest[0].toInt() and 0xff) shl 24) or
            ((digest[1].toInt() and 0xff) shl 16) or
            ((digest[2].toInt() and 0xff) shl 8) or
            (digest[3].toInt() and 0xff)
        val v = n.toLong().and(0xffffffffL) % 1_000_000L
        return "%03d %03d".format(v / 1000, v % 1000)
    }

    fun pinnedDesktopFp(ctx: Context): String? =
        validFingerprint(
            ctx.applicationContext.getSharedPreferences(PIN_PREFS, Context.MODE_PRIVATE)
                .getString(KEY_DESKTOP_FP, null)
        )

    fun pinDesktop(ctx: Context, fingerprint: String) {
        val prefs = ctx.applicationContext.getSharedPreferences(PIN_PREFS, Context.MODE_PRIVATE)
        prefs.edit().putString(KEY_DESKTOP_FP, fingerprint.lowercase()).apply()
    }

    // ---- SSL contexts ----

    /**
     * Trust manager for the phone's server sockets. Pairing accepts any client
     * certificate (the desktop pin is recorded when the PIN succeeds); the
     * link requires the exact pinned desktop certificate.
     */
    fun trustManager(ctx: Context, requirePinned: Boolean): X509TrustManager =
        object : X509TrustManager {
            override fun checkClientTrusted(chain: Array<X509Certificate>, authType: String) {
                if (chain.isEmpty()) throw CertificateException("client certificate required")
                val fp = sha256Hex(chain[0].publicKey.encoded)
                if (requirePinned) {
                    val pinned = pinnedDesktopFp(ctx)
                        ?: throw CertificateException("no paired desktop certificate pinned")
                    if (!pinned.equals(fp, ignoreCase = true)) {
                        throw CertificateException("desktop certificate pin mismatch")
                    }
                }
            }

            override fun checkServerTrusted(chain: Array<X509Certificate>, authType: String) {}
            override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
        }

    fun serverSslContext(ctx: Context, identity: Identity, requirePinned: Boolean): SSLContext {
        val ks = KeyStore.getInstance(KeyStore.getDefaultType())
        ks.load(null, null)
        ks.setKeyEntry("lynko", identity.privateKey, charArrayOf(), arrayOf(identity.x509))
        val kmf = KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm())
        kmf.init(ks, charArrayOf())
        val tls = try {
            SSLContext.getInstance("TLSv1.3")
        } catch (_: Exception) {
            SSLContext.getInstance("TLS")
        }
        tls.init(kmf.keyManagers, arrayOf(trustManager(ctx, requirePinned)), SecureRandom())
        return tls
    }

    fun serverSslParameters(): SSLParameters = SSLParameters().apply {
        protocols = arrayOf("TLSv1.3")
        needClientAuth = true
    }
}
