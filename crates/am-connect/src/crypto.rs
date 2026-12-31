//! Ephemeral X25519 key exchange, Ed25519 + account-HMAC authentication, and
//! ChaCha20-Poly1305 session encryption for both LAN and Relay peer frames.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

use crate::error::{ConnectError, Result};
use crate::identity::DeviceIdentity;
use crate::protocol::DevicePlatform;

const SESSION_AAD: &[u8] = b"am-connect-v1-frame";

/// Ephemeral keypair for a single peer session handshake.
pub struct EphemeralKeypair {
    secret: X25519Secret,
    pub public: [u8; 32],
    pub nonce: [u8; 16],
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let mut raw = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut raw);
        let secret = X25519Secret::from(raw);
        let public = X25519Public::from(&secret).to_bytes();
        let mut nonce = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut nonce);
        Self {
            secret,
            public,
            nonce,
        }
    }

    pub fn diffie_hellman(&self, peer_public: &[u8; 32]) -> [u8; 32] {
        let peer = X25519Public::from(*peer_public);
        self.secret.diffie_hellman(&peer).to_bytes()
    }
}

/// First handshake frame sent by initiator or responder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandshakeHello {
    pub device_id: String,
    pub name: String,
    pub platform: DevicePlatform,
    pub ed25519_pub: [u8; 32],
    pub x25519_pub: [u8; 32],
    pub nonce: [u8; 16],
    /// Signature over `("am-connect-v1-hello" || device_id || x25519_pub || nonce)`.
    pub signature: Vec<u8>,
    /// Optional account proof HMAC when `account_tag` is known:
    /// `HMAC-SHA256(account_tag, "am-connect-v1-acct" || device_id || x25519_pub || nonce)`
    pub account_proof: Option<[u8; 32]>,
}

impl HandshakeHello {
    pub fn build(
        identity: &DeviceIdentity,
        name: &str,
        platform: DevicePlatform,
        eph: &EphemeralKeypair,
        account_tag: Option<&[u8; 32]>,
    ) -> Self {
        let msg = hello_signing_bytes(&identity.device_id, &eph.public, &eph.nonce);
        let sig = identity.sign(&msg);
        let account_proof = account_tag
            .map(|tag| compute_account_proof(tag, &identity.device_id, &eph.public, &eph.nonce));
        Self {
            device_id: identity.device_id.clone(),
            name: name.to_string(),
            platform,
            ed25519_pub: identity.public_key,
            x25519_pub: eph.public,
            nonce: eph.nonce,
            signature: sig.to_vec(),
            account_proof,
        }
    }

    pub fn verify_identity(&self) -> Result<()> {
        let sig: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| ConnectError::Crypto("invalid signature length".into()))?;
        let msg = hello_signing_bytes(&self.device_id, &self.x25519_pub, &self.nonce);
        DeviceIdentity::verify(&self.ed25519_pub, &msg, &sig)
    }

    pub fn verify_same_account(&self, local_account_tag: Option<&[u8; 32]>) -> bool {
        let (Some(tag), Some(proof)) = (local_account_tag, self.account_proof) else {
            return false;
        };
        let expected = compute_account_proof(tag, &self.device_id, &self.x25519_pub, &self.nonce);
        constant_time_eq(&expected, &proof)
    }
}

fn hello_signing_bytes(device_id: &str, x25519_pub: &[u8; 32], nonce: &[u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + device_id.len() + 32 + 16);
    out.extend_from_slice(b"am-connect-v1-hello\0");
    out.extend_from_slice(device_id.as_bytes());
    out.extend_from_slice(x25519_pub);
    out.extend_from_slice(nonce);
    out
}

fn compute_account_proof(
    account_tag: &[u8; 32],
    device_id: &str,
    x25519_pub: &[u8; 32],
    nonce: &[u8; 16],
) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(account_tag).expect("hmac key");
    mac.update(b"am-connect-v1-acct\0");
    mac.update(device_id.as_bytes());
    mac.update(x25519_pub);
    mac.update(nonce);
    mac.finalize().into_bytes().into()
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// Encrypted bidirectional session using directional ChaCha20-Poly1305 keys.
pub struct PeerCipher {
    tx_key: [u8; 32],
    rx_key: [u8; 32],
    tx_seq: u64,
    rx_seq: u64,
}

impl PeerCipher {
    pub fn derive(
        shared_secret: &[u8; 32],
        init_nonce: &[u8; 16],
        resp_nonce: &[u8; 16],
        is_initiator: bool,
    ) -> Self {
        let key_i2r = derive_dir_key(shared_secret, init_nonce, resp_nonce, b"i2r");
        let key_r2i = derive_dir_key(shared_secret, init_nonce, resp_nonce, b"r2i");
        let (tx_key, rx_key) = if is_initiator {
            (key_i2r, key_r2i)
        } else {
            (key_r2i, key_i2r)
        };
        Self {
            tx_key,
            rx_key,
            tx_seq: 0,
            rx_seq: 0,
        }
    }

    pub fn seal(&mut self, plaintext: &[u8]) -> Result<String> {
        let seq = self.tx_seq;
        self.tx_seq = self
            .tx_seq
            .checked_add(1)
            .ok_or_else(|| ConnectError::Crypto("nonce overflow".into()))?;
        let nonce_bytes = seq_nonce(seq);
        let cipher = ChaCha20Poly1305::new((&self.tx_key).into());
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: SESSION_AAD,
                },
            )
            .map_err(|_| ConnectError::Crypto("encryption failed".into()))?;
        let mut frame = Vec::with_capacity(8 + ciphertext.len());
        frame.extend_from_slice(&seq.to_be_bytes());
        frame.extend_from_slice(&ciphertext);
        Ok(B64.encode(frame))
    }

    pub fn open(&mut self, encoded: &str) -> Result<Vec<u8>> {
        let raw = B64
            .decode(encoded)
            .map_err(|e| ConnectError::Crypto(format!("invalid frame base64: {e}")))?;
        if raw.len() < 8 {
            return Err(ConnectError::Crypto("truncated sealed frame".into()));
        }
        let seq = u64::from_be_bytes(raw[..8].try_into().expect("8 bytes"));
        if seq < self.rx_seq {
            return Err(ConnectError::Crypto(
                "replayed or out-of-order frame".into(),
            ));
        }
        self.rx_seq = seq + 1;
        let nonce_bytes = seq_nonce(seq);
        let cipher = ChaCha20Poly1305::new((&self.rx_key).into());
        cipher
            .decrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &raw[8..],
                    aad: SESSION_AAD,
                },
            )
            .map_err(|_| ConnectError::Crypto("decryption failed".into()))
    }
}

fn seq_nonce(seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..12].copy_from_slice(&seq.to_be_bytes());
    nonce
}

fn derive_dir_key(
    shared_secret: &[u8; 32],
    init_nonce: &[u8; 16],
    resp_nonce: &[u8; 16],
    dir: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"am-connect-v1-key\0");
    hasher.update(shared_secret);
    hasher.update(init_nonce);
    hasher.update(resp_nonce);
    hasher.update(dir);
    hasher.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::compute_account_tag;

    #[test]
    fn handshake_and_cipher_round_trip() {
        let id_a = DeviceIdentity::generate();
        let id_b = DeviceIdentity::generate();
        let eph_a = EphemeralKeypair::generate();
        let eph_b = EphemeralKeypair::generate();
        let acct = compute_account_tag("user-123");

        let hello_a =
            HandshakeHello::build(&id_a, "PC", DevicePlatform::Windows, &eph_a, Some(&acct));
        let hello_b =
            HandshakeHello::build(&id_b, "Phone", DevicePlatform::Android, &eph_b, Some(&acct));

        hello_a.verify_identity().unwrap();
        hello_b.verify_identity().unwrap();
        assert!(hello_a.verify_same_account(Some(&acct)));
        assert!(!hello_a.verify_same_account(Some(&compute_account_tag("other-user"))));

        let sec_a = eph_a.diffie_hellman(&hello_b.x25519_pub);
        let sec_b = eph_b.diffie_hellman(&hello_a.x25519_pub);
        assert_eq!(sec_a, sec_b);

        let mut cipher_a = PeerCipher::derive(&sec_a, &eph_a.nonce, &hello_b.nonce, true);
        let mut cipher_b = PeerCipher::derive(&sec_b, &hello_a.nonce, &eph_b.nonce, false);

        let sealed = cipher_a.seal(br#"{"cmd":"play"}"#).unwrap();
        let opened = cipher_b.open(&sealed).unwrap();
        assert_eq!(opened, br#"{"cmd":"play"}"#);
        // Replay rejected
        assert!(cipher_b.open(&sealed).is_err());
    }
}
