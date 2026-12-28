//! Session tokens, encrypted at rest. The ciphertext sits in the settings table; the key sits in
//! the operating system's credential store (Windows Credential Manager, the Secret Service on
//! Linux). A copied database, a backup or a synced folder therefore holds nothing usable.
//!
//! Only the key goes in the store because Windows caps a credential at 2,560 bytes, which a
//! token can exceed. There is no plain-text fallback: without a store, nothing is saved.

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::aead::{Aead, Generate, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use tokio::sync::Mutex;

use crate::db::Db;
use crate::error::{AppError, Result};

const SERVICE: &str = "anime-manager";
const KEY_NAME: &str = "streaming-session-key";
const PREFIX: &str = "enc1:";
const NONCE_LEN: usize = 24;

type Load = fn(bool) -> Result<Option<Key>>;

pub struct Vault {
    /// Read once, then kept: every read can prompt the user to unlock their keyring.
    key: Mutex<Option<Key>>,
    load: Load,
}

fn unavailable(e: impl std::fmt::Display) -> AppError {
    AppError::Io(format!(
        "the system credential store is not available, so sessions cannot be kept safely. Unlock or set up \
         Windows Credential Manager or your desktop's keyring, then restart the app ({e})"
    ))
}

fn unreadable() -> AppError {
    AppError::Io("the saved session could not be decrypted on this machine. Disconnect and sign in again.".into())
}

/// The key from the credential store, made on first use when `create` is set.
fn system_key(create: bool) -> Result<Option<Key>> {
    stored_key(KEY_NAME, create)
}

fn stored_key(name: &str, create: bool) -> Result<Option<Key>> {
    let entry = keyring::v1::Entry::new(SERVICE, name).map_err(unavailable)?;
    match entry.get_secret() {
        Ok(raw) => match Key::try_from(raw.as_slice()) {
            Ok(key) => return Ok(Some(key)),
            Err(_) if !create => return Err(unreadable()),
            Err(_) => {}
        },
        Err(keyring::v1::Error::NoEntry) if !create => return Ok(None),
        Err(keyring::v1::Error::NoEntry) => {}
        Err(e) => return Err(unavailable(e)),
    }
    let key = Key::generate();
    entry.set_secret(&key).map_err(unavailable)?;
    Ok(Some(key))
}

impl Vault {
    pub fn system() -> Self {
        Self { key: Mutex::new(None), load: system_key }
    }

    #[cfg(test)]
    pub fn with_loader(load: Load) -> Self {
        Self { key: Mutex::new(None), load }
    }

    async fn cipher(&self, create: bool) -> Result<XChaCha20Poly1305> {
        let mut held = self.key.lock().await;
        if held.is_none() {
            let load = self.load;
            // The store may wait on an unlock prompt, and its Linux client blocks on D-Bus.
            *held = tauri::async_runtime::spawn_blocking(move || load(create))
                .await
                .map_err(|e| AppError::Io(e.to_string()))??;
        }
        held.as_ref().map(XChaCha20Poly1305::new).ok_or_else(unreadable)
    }

    /// Fail now if sessions cannot be kept, before any credentials are sent anywhere.
    pub async fn ready(&self) -> Result<()> {
        self.cipher(true).await.map(|_| ())
    }

    pub async fn set(&self, db: &Db, name: &str, value: &str) -> Result<()> {
        let nonce = XNonce::generate();
        // Bound to the setting's name, so one sealed value cannot stand in for another.
        let sealed = self
            .cipher(true)
            .await?
            .encrypt(&nonce, Payload { msg: value.as_bytes(), aad: name.as_bytes() })
            .map_err(|_| AppError::Io("could not encrypt the session".into()))?;
        db.set_setting(name, &format!("{PREFIX}{}", B64.encode([nonce.as_slice(), &sealed].concat())))
    }

    pub async fn get(&self, db: &Db, name: &str) -> Result<Option<String>> {
        let Some(stored) = db.get_setting(name)? else { return Ok(None) };
        let raw = stored.strip_prefix(PREFIX).and_then(|s| B64.decode(s).ok()).ok_or_else(unreadable)?;
        let (nonce, sealed) = raw.split_at_checked(NONCE_LEN).ok_or_else(unreadable)?;
        let nonce = XNonce::try_from(nonce).map_err(|_| unreadable())?;
        let plain = self
            .cipher(false)
            .await?
            .decrypt(&nonce, Payload { msg: sealed, aad: name.as_bytes() })
            .map_err(|_| unreadable())?;
        String::from_utf8(plain).map(Some).map_err(|_| unreadable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> Result<Option<Key>> {
        Ok(Some(Key::from([byte; 32])))
    }

    #[tokio::test]
    async fn a_value_reads_back_and_is_not_stored_in_the_clear() {
        let db = Db::open_memory().unwrap();
        let v = Vault::with_loader(|_| key(1));
        v.set(&db, "a", "secret-token").await.unwrap();
        let stored = db.get_setting("a").unwrap().unwrap();
        assert!(stored.starts_with(PREFIX) && !stored.contains("secret-token"));
        assert_eq!(v.get(&db, "a").await.unwrap().as_deref(), Some("secret-token"));
        v.set(&db, "a", "secret-token").await.unwrap();
        assert_ne!(db.get_setting("a").unwrap().unwrap(), stored, "a nonce is never reused");
        assert_eq!(v.get(&db, "absent").await.unwrap(), None);
    }

    #[tokio::test]
    async fn another_key_another_name_or_plain_text_is_refused() {
        let db = Db::open_memory().unwrap();
        let v = Vault::with_loader(|_| key(1));
        v.set(&db, "a", "secret-token").await.unwrap();
        for other in [Vault::with_loader(|_| key(2)), Vault::with_loader(|_| Ok(None))] {
            assert!(other.get(&db, "a").await.is_err());
        }
        db.set_setting("b", &db.get_setting("a").unwrap().unwrap()).unwrap();
        db.set_setting("c", "plain").unwrap();
        db.set_setting("d", "enc1:AAAA").unwrap();
        for name in ["b", "c", "d"] {
            assert!(v.get(&db, name).await.is_err(), "{name}");
        }
    }

    #[tokio::test]
    async fn nothing_is_saved_without_a_credential_store() {
        let db = Db::open_memory().unwrap();
        let v = Vault::with_loader(|_| Err(unavailable("locked")));
        assert!(v.ready().await.is_err());
        assert!(v.set(&db, "a", "secret-token").await.is_err());
        assert_eq!(db.get_setting("a").unwrap(), None);
    }

    /// Uses the real credential store under a name of its own, so it is run by hand:
    /// `cargo test system_store -- --ignored`.
    #[test]
    #[ignore]
    fn system_store_returns_the_same_key() {
        const NAME: &str = "streaming-session-key-test";
        assert_eq!(stored_key(NAME, false).unwrap(), None);
        let made = stored_key(NAME, true).unwrap();
        let read = stored_key(NAME, false).unwrap();
        keyring::v1::Entry::new(SERVICE, NAME).unwrap().delete_credential().unwrap();
        assert!(made.is_some());
        assert_eq!(made, read);
        assert_eq!(stored_key(NAME, false).unwrap(), None);
    }
}
