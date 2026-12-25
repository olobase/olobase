//! Encryption of secrets kept in the database (OIDC client secrets), so that
//! a database dump or backup does not reveal them. The key comes from the
//! configuration (`OLOBASE_SECRET_KEY`), never from the database.

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

/// AES-256-GCM with a key derived from the configured secret.
pub struct SecretBox {
    key: LessSafeKey,
}

impl SecretBox {
    pub fn new(secret: &str) -> Self {
        let digest: [u8; 32] = Sha256::digest(secret.as_bytes()).into();
        let key = UnboundKey::new(&AES_256_GCM, &digest).expect("32-byte key");
        Self {
            key: LessSafeKey::new(key),
        }
    }

    /// `nonce || ciphertext || tag`. `context` is bound to the ciphertext
    /// (e.g. the provider ID), so it cannot be moved to another row.
    pub fn seal(&self, plain: &str, context: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .expect("system random source");
        let mut data = plain.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                &mut data,
            )
            .expect("AES-GCM seals");
        let mut out = nonce.to_vec();
        out.extend(data);
        out
    }

    /// The plain text, or `None` if the key or context is wrong.
    pub fn open(&self, sealed: &[u8], context: &[u8]) -> Option<String> {
        if sealed.len() < NONCE_LEN {
            return None;
        }
        let (nonce, data) = sealed.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut data = data.to_vec();
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(context), &mut data)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let b = SecretBox::new("a-secret-key-a-secret-key-a-secret");
        let sealed = b.seal("client-secret", b"p1");
        assert_eq!(b.open(&sealed, b"p1").as_deref(), Some("client-secret"));
        assert_eq!(b.open(&sealed, b"p2"), None);
        assert_eq!(SecretBox::new("another key").open(&sealed, b"p1"), None);
        assert_ne!(b.seal("client-secret", b"p1"), sealed);
    }
}
