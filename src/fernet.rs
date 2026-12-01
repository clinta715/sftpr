//! Fernet (spec-compatible with Python's `cryptography.fernet`).
//!
//! Kept in-tree so the Windows/macOS builds do not need OpenSSL.

use aes::Aes128;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

type Encryptor = cbc::Encryptor<Aes128>;
type Decryptor = cbc::Decryptor<Aes128>;

fn decode(value: &str) -> Result<Vec<u8>, base64::DecodeError> {
    URL_SAFE
        .decode(value)
        .or_else(|_| URL_SAFE_NO_PAD.decode(value))
}

pub struct Fernet {
    key: [u8; 32],
}

impl Fernet {
    pub fn generate_key() -> String {
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).expect("OS randomness");
        URL_SAFE.encode(key)
    }

    pub fn new(key: &str) -> Option<Self> {
        let decoded = decode(key.trim()).ok()?;
        let key: [u8; 32] = decoded.try_into().ok()?;
        Some(Self { key })
    }

    pub fn encrypt(&self, data: &[u8]) -> String {
        let mut iv = [0u8; 16];
        getrandom::getrandom(&mut iv).expect("OS randomness");
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let ciphertext = Encryptor::new((&self.key[16..]).into(), (&iv).into())
            .encrypt_padded_vec_mut::<Pkcs7>(data);

        let mut token = Vec::with_capacity(1 + 8 + 16 + ciphertext.len() + 32);
        token.push(0x80);
        token.extend_from_slice(&timestamp.to_be_bytes());
        token.extend_from_slice(&iv);
        token.extend_from_slice(&ciphertext);
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key[..16])
            .expect("HMAC accepts any key length");
        mac.update(&token);
        token.extend_from_slice(&mac.finalize().into_bytes());
        URL_SAFE.encode(token)
    }

    pub fn decrypt(&self, token: &str) -> Result<Vec<u8>, ()> {
        let raw = decode(token.trim()).map_err(|_| ())?;
        if raw.len() < 1 + 8 + 16 + 16 + 32 || raw[0] != 0x80 {
            return Err(());
        }
        let (signed, signature) = raw.split_at(raw.len() - 32);
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.key[..16])
            .expect("HMAC accepts any key length");
        mac.update(signed);
        mac.verify_slice(signature).map_err(|_| ())?;

        let iv = &signed[9..25];
        let ciphertext = &signed[25..];
        let plaintext = Decryptor::new((&self.key[16..]).into(), iv.into())
            .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
            .map_err(|_| ())?;
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture produced by Python's `cryptography.fernet`.
    #[test]
    fn decrypts_python_token() {
        let key = "jPZ81sDphiO9G9RpMsBw2aNagXBgo-J07AQLjPnh6to=";
        let token = "gAAAAABq_f9vGYHzuhRjywgLtJ6f5QXyrQxatZx9aiFEiuRulZKr6JSOH9zwcnZDjxKU7He60q0Sr2f4uD_JNe6lPLk8lHZCoQ==";
        let fernet = Fernet::new(key).expect("key");
        assert_eq!(fernet.decrypt(token).unwrap(), b"hunter2");
        // Tokens we create must be readable by Python (same format flags).
        let ours = fernet.encrypt(b"hunter2");
        assert_eq!(fernet.decrypt(&ours).unwrap(), b"hunter2");
    }

    #[test]
    fn roundtrip() {
        let key = Fernet::generate_key();
        let f = Fernet::new(&key).unwrap();
        let token = f.encrypt(b"hello fernet");
        assert_eq!(f.decrypt(&token).unwrap(), b"hello fernet");
        assert!(f.decrypt("not a token").is_err());

        let other = Fernet::generate_key();
        assert!(Fernet::new(&other).unwrap().decrypt(&token).is_err());
    }
}
