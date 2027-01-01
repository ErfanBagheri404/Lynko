//! UDP broadcast discovery fallback for networks where mDNS is filtered.
//!
//! Phones broadcast a beacon every few seconds and answer a desktop beacon
//! with a unicast beacon, so a desktop that just started finds them quickly.
//! The beacon carries the phone's TLS SPKI fingerprint (`fp`) so the desktop
//! can remember which certificate to expect before pairing.

use serde::{Deserialize, Serialize};

/// UDP port used for broadcast beacons on both sides.
pub const DISCOVERY_PORT: u16 = 7915;
/// Beacon schema version.
pub const BEACON_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryBeacon {
    pub v: u8,
    /// `"phone"` or `"desktop"`.
    pub role: String,
    /// Stable short device id (phone: `ensureDeviceId()`).
    pub device_id: String,
    /// mDNS full service instance name, so UDP and mDNS map to one Device.
    pub mdns_id: String,
    pub name: String,
    pub pair_port: u16,
    pub link_port: u16,
    #[serde(default)]
    pub transfer_port: u16,
    /// Capabilities in the same comma format as the mDNS TXT `cap=` value.
    #[serde(default)]
    pub caps: String,
    /// Hex SHA-256 of the TLS certificate's SubjectPublicKeyInfo.
    #[serde(default)]
    pub fp: String,
}

impl DiscoveryBeacon {
    pub fn new(role: &str, device_id: &str, mdns_id: &str, name: &str) -> Self {
        Self {
            v: BEACON_VERSION,
            role: role.to_string(),
            device_id: device_id.to_string(),
            mdns_id: mdns_id.to_string(),
            name: name.to_string(),
            pair_port: crate::PAIR_PORT,
            link_port: crate::LINK_PORT,
            transfer_port: 0,
            caps: String::new(),
            fp: String::new(),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Parse and sanity-check a datagram. Rejects wrong versions, unknown
    /// roles, empty ids/names and zero ports before they reach the device map.
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() > 2048 {
            return None;
        }
        let b: Self = serde_json::from_slice(data).ok()?;
        if b.v != BEACON_VERSION {
            return None;
        }
        if b.role != "phone" && b.role != "desktop" {
            return None;
        }
        if b.device_id.is_empty() || b.name.is_empty() || b.mdns_id.is_empty() {
            return None;
        }
        if b.pair_port == 0 || b.link_port == 0 {
            return None;
        }
        if b.device_id.len() > 64 || b.name.len() > 128 || b.mdns_id.len() > 160 {
            return None;
        }
        if b.fp.len() > 128 || b.caps.len() > 256 {
            return None;
        }
        Some(b)
    }
}

/// Six-digit short authentication string shown on both screens during
/// pairing. Both sides hash the phone's TLS certificate SPKI fingerprint, so
/// a man-in-the-middle with a different certificate produces a different
/// code. Formatted as `"123 456"`.
pub fn pairing_security_code(spki_hex: &str) -> String {
    use sha2::{Digest, Sha256};
    let normalized = spki_hex.trim().to_ascii_lowercase();
    let mut h = Sha256::new();
    h.update(b"lynko-sas-v1:");
    h.update(normalized.as_bytes());
    let digest = h.finalize();
    let n = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DiscoveryBeacon {
        let mut b =
            DiscoveryBeacon::new("phone", "d1a7", "lynko-d1a7._lynko._tcp.local.", "Pixel 8");
        b.caps = "screen,clip,files".into();
        b.fp = "ab".repeat(32);
        b
    }

    #[test]
    fn beacon_roundtrip() {
        let b = sample();
        let parsed = DiscoveryBeacon::from_bytes(&b.to_bytes()).unwrap();
        assert_eq!(parsed, b);
    }

    #[test]
    fn beacon_rejects_bad_packets() {
        assert!(DiscoveryBeacon::from_bytes(b"not json").is_none());
        let mut b = sample();
        b.v = 2;
        assert!(DiscoveryBeacon::from_bytes(&b.to_bytes()).is_none());
        let mut b = sample();
        b.role = "tablet".into();
        assert!(DiscoveryBeacon::from_bytes(&b.to_bytes()).is_none());
        let mut b = sample();
        b.name.clear();
        assert!(DiscoveryBeacon::from_bytes(&b.to_bytes()).is_none());
        let mut b = sample();
        b.link_port = 0;
        assert!(DiscoveryBeacon::from_bytes(&b.to_bytes()).is_none());
        assert!(DiscoveryBeacon::from_bytes(&vec![b' '; 4096]).is_none());
    }

    #[test]
    fn security_code_is_stable_and_grouped() {
        let a = pairing_security_code("abcdef");
        let b = pairing_security_code("  ABCDEF ");
        assert_eq!(a, b);
        assert_eq!(a.len(), 7);
        assert_eq!(a.as_bytes()[3], b' ');
        assert!(a.chars().filter(|c| *c != ' ').all(|c| c.is_ascii_digit()));
        assert_ne!(a, pairing_security_code("abcdee"));
    }
}
