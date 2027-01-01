//! Local TLS identity helpers shared by the desktop and the simulator.
//!
//! Lynko pins the TLS certificate's SubjectPublicKeyInfo (SPKI) SHA-256
//! fingerprint. Certificates are self-signed ECDSA P-256 and live only on
//! the two paired devices; trust comes from the pairing PIN plus the
//! six-digit security code derived from the phone's fingerprint.

use sha2::{Digest, Sha256};

/// A freshly generated local identity. `key_pkcs8` is PKCS#8 DER; the
/// certificate is X.509 DER with an ECDSA P-256 key and SHA-256 signature.
#[derive(Debug, Clone)]
pub struct LocalIdentity {
    pub cert_der: Vec<u8>,
    pub key_pkcs8: Vec<u8>,
}

impl LocalIdentity {
    pub fn generate() -> Result<Self, String> {
        let certified = rcgen::generate_simple_self_signed(vec!["lynko".to_string()])
            .map_err(|e| format!("generate TLS identity: {e}"))?;
        Ok(Self {
            cert_der: certified.cert.der().to_vec(),
            key_pkcs8: certified.key_pair.serialize_der(),
        })
    }

    /// Lowercase hex SHA-256 of the certificate's SPKI.
    pub fn fingerprint(&self) -> String {
        spki_sha256(&self.cert_der).unwrap_or_default()
    }
}

/// SHA-256 over the DER-encoded SubjectPublicKeyInfo of an X.509 certificate.
pub fn spki_sha256(cert_der: &[u8]) -> Result<String, String> {
    let spki = extract_spki(cert_der)?;
    Ok(hex_encode(&Sha256::digest(spki)))
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Return the full DER TLV (tag + length + value) of the certificate's SPKI.
pub fn extract_spki(cert_der: &[u8]) -> Result<&[u8], String> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let (tag, tbs_start, tbs_end, _) = read_tlv(cert_der, 0)?;
    if tag != 0x30 {
        return Err("certificate is not a DER sequence".into());
    }
    let (tag, start, end, _) = read_tlv(cert_der, tbs_start)?;
    if tag != 0x30 || end > tbs_end {
        return Err("tbsCertificate is not a DER sequence".into());
    }
    let mut pos = start;
    // Optional [0] EXPLICIT version.
    let (t, _, _, next) = read_tlv(cert_der, pos)?;
    if t == 0xa0 {
        pos = next;
    }
    // serialNumber, signature, issuer, validity, subject — then
    // subjectPublicKeyInfo.
    for _ in 0..5 {
        let (_, _, _, next) = read_tlv(cert_der, pos)?;
        pos = next;
    }
    let (tag, _, _, next) = read_tlv(cert_der, pos)?;
    if tag != 0x30 || next > end {
        return Err("subjectPublicKeyInfo is not a DER sequence".into());
    }
    Ok(&cert_der[pos..next])
}

/// Parse one DER TLV at `pos`: (tag, content_start, content_end, next_pos).
fn read_tlv(buf: &[u8], pos: usize) -> Result<(u8, usize, usize, usize), String> {
    let tag = *buf.get(pos).ok_or("truncated DER tag")?;
    let first = *buf.get(pos + 1).ok_or("truncated DER length")?;
    let (len, header) = if first & 0x80 == 0 {
        (first as usize, 2)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 {
            return Err("unsupported DER length".into());
        }
        let mut len = 0usize;
        for i in 0..count {
            let b = *buf.get(pos + 2 + i).ok_or("truncated DER length")?;
            len = (len << 8) | b as usize;
        }
        (len, 2 + count)
    };
    let start = pos.checked_add(header).ok_or("DER offset overflow")?;
    let end = start.checked_add(len).ok_or("DER length overflow")?;
    if end > buf.len() {
        return Err("truncated DER value".into());
    }
    Ok((tag, start, end, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_identity_has_spki_fingerprint() {
        let id = LocalIdentity::generate().unwrap();
        assert!(id.cert_der.starts_with(&[0x30]));
        assert!(id.key_pkcs8.starts_with(&[0x30]));
        let spki = extract_spki(&id.cert_der).unwrap();
        assert_eq!(spki[0], 0x30);
        let fp = id.fingerprint();
        assert_eq!(fp.len(), 64);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(spki_sha256(&id.cert_der).unwrap(), fp);
    }

    #[test]
    fn rejects_garbage_certificates() {
        assert!(spki_sha256(&[]).is_err());
        assert!(spki_sha256(b"not a cert").is_err());
        assert!(spki_sha256(&[0x30, 0x82, 0xff, 0xff]).is_err());
    }

    #[test]
    fn identities_are_unique() {
        let a = LocalIdentity::generate().unwrap();
        let b = LocalIdentity::generate().unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }
}
