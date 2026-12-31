//! Per-device identity, non-reversible account tags, and persisted trusted peers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{ConnectError, Result};
use crate::protocol::DevicePlatform;

/// Domain separator for deriving a non-reversible account tag from an Apple ID / token.
const ACCOUNT_DOMAIN: &[u8] = b"am-connect-v1-account\0";
/// Domain separator for deriving the public room rendezvous tag sent to mDNS / Relay.
const ROOM_DOMAIN: &[u8] = b"am-connect-v1-room\0";

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Derives a 32-byte non-reversible account tag from the account's stable identifier
/// (e.g., DSID or fallback `media-user-token`). Never persisted or sent directly.
pub fn compute_account_tag(account_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(ACCOUNT_DOMAIN);
    hasher.update(account_secret.as_bytes());
    hasher.finalize().into()
}

/// Derives the 16-byte hex room tag advertised over mDNS and to the Relay.
pub fn compute_room_tag(account_tag: &[u8; 32]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ROOM_DOMAIN);
    hasher.update(account_tag);
    let digest = hasher.finalize();
    hex_encode(&digest[..16])
}

/// Short 8-char room preview safe for logs/mDNS TXT.
pub fn short_room_tag(room_tag: &str) -> &str {
    &room_tag[..room_tag.len().min(8)]
}

/// Generates a deterministic 6-digit SAS confirmation PIN from an ephemeral shared secret
/// and both peers' public keys, so both users can visually confirm the exact same code.
pub fn derive_sas_pin(
    shared_secret: &[u8; 32],
    initiator_pub: &[u8; 32],
    responder_pub: &[u8; 32],
) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(shared_secret).expect("hmac key");
    mac.update(b"am-connect-v1-sas\0");
    mac.update(initiator_pub);
    mac.update(responder_pub);
    let digest = mac.finalize().into_bytes();
    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
    format!("{num:06}")
}

/// Generates a random 6-digit PIN string for challenge-response pairing.
pub fn generate_random_pin() -> String {
    let num = rand::random::<u32>() % 1_000_000;
    format!("{num:06}")
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Persistent Ed25519 identity of this installation.
#[derive(Clone, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub secret_key: [u8; 32],
    pub public_key: [u8; 32],
}

impl std::fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id)
            .field("public_key", &hex_encode(&self.public_key[..4]))
            .finish_non_exhaustive()
    }
}

impl DeviceIdentity {
    pub fn generate() -> Self {
        let mut secret = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut secret);
        let signing = SigningKey::from_bytes(&secret);
        let public_key = signing.verifying_key().to_bytes();
        Self {
            device_id: Uuid::new_v4().to_string(),
            secret_key: secret,
            public_key,
        }
    }

    pub fn load_or_create(path: &Path) -> Result<Self> {
        if let Ok(bytes) = std::fs::read(path) {
            if let Ok(plain) = am_platform::secret::unprotect(bytes) {
                if let Ok(id) = serde_json::from_slice::<Self>(&plain) {
                    return Ok(id);
                }
            }
        }
        let id = Self::generate();
        id.save(path)?;
        Ok(id)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let plain = serde_json::to_vec(self)?;
        let sealed = am_platform::secret::protect(plain)?;
        atomic_write(path, &sealed)?;
        Ok(())
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let signing = SigningKey::from_bytes(&self.secret_key);
        signing.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> Result<()> {
        let vk = VerifyingKey::from_bytes(public_key)
            .map_err(|e| ConnectError::Crypto(format!("invalid ed25519 key: {e}")))?;
        let sig = Signature::from_bytes(signature);
        vk.verify(message, &sig)
            .map_err(|e| ConnectError::Crypto(format!("signature verification failed: {e}")))
    }
}

/// One trusted, paired remote device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedPeer {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub public_key: [u8; 32],
    pub paired_at_ms: u64,
    pub last_seen_ms: u64,
}

/// Persisted store of paired remote devices.
#[derive(Debug, Clone)]
pub struct TrustedStore {
    path: PathBuf,
    peers: HashMap<String, TrustedPeer>,
}

impl TrustedStore {
    pub fn load(path: PathBuf) -> Self {
        let peers = std::fs::read(&path)
            .ok()
            .and_then(|bytes| am_platform::secret::unprotect(bytes).ok())
            .and_then(|plain| serde_json::from_slice::<Vec<TrustedPeer>>(&plain).ok())
            .map(|list| {
                list.into_iter()
                    .map(|p| (p.device_id.clone(), p))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();
        Self { path, peers }
    }

    pub fn save(&self) -> Result<()> {
        let list: Vec<&TrustedPeer> = self.peers.values().collect();
        let plain = serde_json::to_vec(&list)?;
        let sealed = am_platform::secret::protect(plain)?;
        atomic_write(&self.path, &sealed)?;
        Ok(())
    }

    pub fn is_trusted(&self, device_id: &str, public_key: &[u8; 32]) -> bool {
        self.peers
            .get(device_id)
            .is_some_and(|peer| &peer.public_key == public_key)
    }

    pub fn get(&self, device_id: &str) -> Option<&TrustedPeer> {
        self.peers.get(device_id)
    }

    pub fn list(&self) -> Vec<TrustedPeer> {
        let mut out: Vec<_> = self.peers.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn upsert(&mut self, peer: TrustedPeer) -> Result<()> {
        self.peers.insert(peer.device_id.clone(), peer);
        self.save()
    }

    pub fn touch(&mut self, device_id: &str, name: &str, platform: DevicePlatform) {
        if let Some(peer) = self.peers.get_mut(device_id) {
            peer.name = name.to_string();
            peer.platform = platform;
            peer.last_seen_ms = now_unix_ms();
            let _ = self.save();
        }
    }

    pub fn remove(&mut self, device_id: &str) -> Result<bool> {
        let removed = self.peers.remove(device_id).is_some();
        if removed {
            self.save()?;
        }
        Ok(removed)
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Best default human-readable device name for this machine.
pub fn default_device_name() -> String {
    let raw = gethostname::gethostname().to_string_lossy().into_owned();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        match DevicePlatform::current() {
            DevicePlatform::Windows => "Windows PC".into(),
            DevicePlatform::Linux => "Linux PC".into(),
            DevicePlatform::MacOs => "Mac".into(),
            DevicePlatform::Android => "Android Device".into(),
            DevicePlatform::TvOs => "Apple TV".into(),
            DevicePlatform::Unknown => "Apple Music Device".into(),
        }
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_tag_is_deterministic_and_opaque() {
        let t1 = compute_account_tag("123456789");
        let t2 = compute_account_tag("123456789");
        let t3 = compute_account_tag("987654321");
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);
        let room1 = compute_room_tag(&t1);
        assert_eq!(room1.len(), 32);
        assert_ne!(room1, "123456789");
    }

    #[test]
    fn identity_sign_and_verify_round_trip() {
        let id = DeviceIdentity::generate();
        let sig = id.sign(b"hello connect");
        DeviceIdentity::verify(&id.public_key, b"hello connect", &sig).unwrap();
        assert!(DeviceIdentity::verify(&id.public_key, b"tampered", &sig).is_err());
    }

    #[test]
    fn trusted_store_persists_and_verifies_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("peers.dat");
        let mut store = TrustedStore::load(path.clone());
        let peer = TrustedPeer {
            device_id: "dev-1".into(),
            name: "Living Room".into(),
            platform: DevicePlatform::Linux,
            public_key: [7u8; 32],
            paired_at_ms: 100,
            last_seen_ms: 100,
        };
        store.upsert(peer.clone()).unwrap();

        let reloaded = TrustedStore::load(path);
        assert!(reloaded.is_trusted("dev-1", &[7u8; 32]));
        assert!(!reloaded.is_trusted("dev-1", &[8u8; 32]));
        assert_eq!(reloaded.list().len(), 1);
    }
}
