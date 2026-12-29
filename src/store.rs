//! The on-disk store: serialisation, encryption and atomic saving.
//!
//! File layout: `MAGIC`, a mode byte, then
//! * mode 0: the plain payload
//! * mode 1: Argon2 parameters, salt, nonce, then the payload sealed with
//!   XChaCha20-Poly1305. Everything before the ciphertext is authenticated.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

use crate::richtext::RichTextDoc;

const MAGIC: &[u8; 8] = b"OCSTORE1";
const PLAIN: u8 = 0;
const SEALED: u8 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
/// magic, mode, three u32 KDF parameters, salt, nonce
const SEALED_HEADER_LEN: usize = 8 + 1 + 12 + SALT_LEN + NONCE_LEN;

#[derive(Clone, PartialEq, Debug)]
pub enum Content {
    Text(Arc<str>),
    /// An encoded image file, kept byte for byte as it was received.
    Image(Arc<[u8]>),
    /// Formatted rich text created in the editor.
    RichText(Arc<RichTextDoc>),
}

impl Content {
    pub fn len(&self) -> usize {
        match self {
            Content::Text(t) => t.len(),
            Content::Image(b) => b.len(),
            Content::RichText(d) => d.approx_bytes(),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Item {
    pub id: u64,
    /// Seconds since the Unix epoch.
    pub created: u64,
    pub content: Content,
}

/// A derived key and the inputs needed to derive it again from the password.
pub struct Vault {
    kdf: [u32; 3],
    salt: [u8; SALT_LEN],
    key: Zeroizing<[u8; 32]>,
}

impl Vault {
    pub fn new(password: &str) -> Result<Self, String> {
        let mut salt = [0; SALT_LEN];
        getrandom::fill(&mut salt).map_err(|e| format!("No randomness available: {e}"))?;
        // Argon2id with 64 MiB, 3 passes, 4 lanes (RFC 9106, second recommendation).
        Self::derive(password, [64 * 1024, 3, 4], salt)
    }

    fn derive(password: &str, kdf: [u32; 3], salt: [u8; SALT_LEN]) -> Result<Self, String> {
        let [mem, passes, lanes] = kdf;
        // The parameters come from the file, so don't let a bad one exhaust memory.
        if mem > 1024 * 1024 || passes > 64 || lanes > 64 {
            return Err("The store file has invalid encryption parameters.".into());
        }
        let params = Params::new(mem, passes, lanes, Some(32)).map_err(|e| e.to_string())?;
        let mut key = Zeroizing::new([0; 32]);
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(password.as_bytes(), &salt, &mut *key)
            .map_err(|e| e.to_string())?;
        Ok(Self { kdf, salt, key })
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new(&Key::from(*self.key))
    }
}

pub enum Loaded {
    Items(Vec<Item>),
    /// Encrypted; pass the bytes to [`unlock`].
    Locked(Vec<u8>),
}

pub enum LoadError {
    Io(String),
    Corrupt,
}

pub fn store_path(dir: &Path) -> PathBuf {
    dir.join("store.dat")
}

pub fn load(dir: &Path) -> Result<Loaded, LoadError> {
    let bytes = match fs::read(store_path(dir)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Loaded::Items(vec![])),
        Err(e) => return Err(LoadError::Io(e.to_string())),
    };
    match bytes.strip_prefix(MAGIC) {
        Some([PLAIN, payload @ ..]) => parse(payload).map(Loaded::Items).ok_or(LoadError::Corrupt),
        Some([SEALED, ..]) if bytes.len() >= SEALED_HEADER_LEN + TAG_LEN => {
            Ok(Loaded::Locked(bytes))
        }
        _ => Err(LoadError::Corrupt),
    }
}

/// Decrypts bytes returned by [`load`]. Slow by design; call off the UI thread.
pub fn unlock(sealed: &[u8], password: &str) -> Result<(Vec<Item>, Vault), String> {
    let (header, body) = sealed
        .split_at_checked(SEALED_HEADER_LEN)
        .ok_or("The store file is damaged.")?;
    let mut r = Reader(&header[MAGIC.len() + 1..]);
    let mut fields = || Some(([r.u32()?, r.u32()?, r.u32()?], r.array()?, r.array()?));
    let (kdf, salt, nonce): (_, _, [u8; NONCE_LEN]) =
        fields().ok_or("The store file is damaged.")?;
    let vault = Vault::derive(password, kdf, salt)?;
    let mut buf = Zeroizing::new(body.to_vec());
    vault
        .cipher()
        .decrypt_in_place(&XNonce::from(nonce), header, &mut *buf)
        .map_err(|_| "Wrong password, or the store file is damaged.")?;
    let items = parse(&buf).ok_or("The store file is damaged.")?;
    Ok((items, vault))
}

fn encode(items: &[Item], vault: Option<&Vault>) -> Result<Vec<u8>, String> {
    enum Encoded<'a> {
        Borrowed(&'a [u8]),
        Owned(Vec<u8>),
    }
    impl Encoded<'_> {
        fn as_slice(&self) -> &[u8] {
            match self {
                Encoded::Borrowed(b) => b,
                Encoded::Owned(v) => v,
            }
        }
    }
    let encoded_items: Vec<(u64, u64, u8, Encoded<'_>)> = items
        .iter()
        .map(|item| {
            let (kind, data) = match &item.content {
                Content::Text(t) => (0, Encoded::Borrowed(t.as_bytes())),
                Content::Image(b) => (1, Encoded::Borrowed(&b[..])),
                Content::RichText(doc) => (2, Encoded::Owned(doc.encode_bytes())),
            };
            (item.id, item.created, kind, data)
        })
        .collect();

    let payload_len = 8
        + encoded_items
            .iter()
            .map(|(_, _, _, d)| 25 + d.as_slice().len())
            .sum::<usize>();
    let write_payload = |out: &mut Vec<u8>| {
        out.extend((encoded_items.len() as u64).to_le_bytes());
        for (id, created, kind, data) in &encoded_items {
            let data = data.as_slice();
            out.extend(id.to_le_bytes());
            out.extend(created.to_le_bytes());
            out.push(*kind);
            out.extend((data.len() as u64).to_le_bytes());
            out.extend(data);
        }
    };
    let mut out = Vec::with_capacity(SEALED_HEADER_LEN + payload_len + TAG_LEN);
    out.extend(MAGIC);
    let Some(vault) = vault else {
        out.push(PLAIN);
        write_payload(&mut out);
        return Ok(out);
    };
    let mut nonce = [0; NONCE_LEN];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    out.push(SEALED);
    vault.kdf.iter().for_each(|p| out.extend(p.to_le_bytes()));
    out.extend(vault.salt);
    out.extend(nonce);
    // Sized up front so that no plaintext is left behind by a reallocation.
    let mut body = Zeroizing::new(Vec::with_capacity(payload_len + TAG_LEN));
    write_payload(&mut body);
    vault
        .cipher()
        .encrypt_in_place(&XNonce::from(nonce), &out, &mut *body)
        .map_err(|_| "Encryption failed.")?;
    out.extend(&body[..]);
    Ok(out)
}

/// Replaces the store file atomically: a crash leaves either the old or new one.
pub fn save(dir: &Path, items: &[Item], vault: Option<&Vault>) -> Result<(), String> {
    let bytes = encode(items, vault)?;
    let tmp = dir.join("store.tmp");
    let write = || {
        fs::create_dir_all(dir)?;
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, store_path(dir))
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

fn parse(payload: &[u8]) -> Option<Vec<Item>> {
    let mut r = Reader(payload);
    let count = r.u64()?;
    let mut items = Vec::new();
    for _ in 0..count {
        let (id, created, [kind]) = (r.u64()?, r.u64()?, r.array()?);
        let len = usize::try_from(r.u64()?).ok()?;
        let data = r.take(len)?;
        let content = match kind {
            0 => Content::Text(std::str::from_utf8(data).ok()?.into()),
            1 => Content::Image(data.into()),
            2 => Content::RichText(Arc::new(RichTextDoc::decode_bytes(data)?)),
            _ => return None,
        };
        items.push(Item {
            id,
            created,
            content,
        });
    }
    r.0.is_empty().then_some(items)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }
}

/// A snapshot to write. Cheap to make, since item contents are shared.
pub struct SaveJob {
    pub revision: u64,
    pub items: Vec<Item>,
    pub vault: Option<Arc<Vault>>,
}

/// Saves on a background thread, skipping snapshots that are already outdated.
/// `done` receives the revision that was written, or failed to be.
pub fn spawn_saver(
    dir: PathBuf,
    done: impl Fn(u64, Result<(), String>) + Send + 'static,
) -> Sender<SaveJob> {
    let (tx, rx): (_, Receiver<SaveJob>) = channel();
    std::thread::spawn(move || {
        while let Ok(mut job) = rx.recv() {
            while let Ok(newer) = rx.try_recv() {
                job = newer;
            }
            done(job.revision, save(&dir, &job.items, job.vault.as_deref()));
        }
    });
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<Item> {
        let mut rich = RichTextDoc::new("bold note", vec![]);
        rich.modify_range(0, 4, |s| s.bold = true);
        vec![
            Item {
                id: 7,
                created: 1,
                content: Content::Text("héllo secret-text 日本".into()),
            },
            Item {
                id: 9,
                created: 2,
                content: Content::Image(vec![0u8, 1, 2, 255].into()),
            },
            Item {
                id: 3,
                created: 3,
                content: Content::Text("".into()),
            },
            Item {
                id: 11,
                created: 4,
                content: Content::RichText(Arc::new(rich)),
            },
        ]
    }

    #[test]
    fn plain_round_trip_and_truncation() {
        let bytes = encode(&items(), None).unwrap();
        assert_eq!(parse(&bytes[9..]).unwrap(), items());
        for n in 9..bytes.len() {
            assert!(parse(&bytes[9..n]).is_none(), "accepted a file cut at {n}");
        }
    }

    #[test]
    fn sealed_round_trip_wrong_password_and_tampering() {
        let vault = Vault::derive("pässword", [64, 1, 1], [5; SALT_LEN]).unwrap();
        let bytes = encode(&items(), Some(&vault)).unwrap();
        assert!(!bytes.windows(11).any(|w| w == b"secret-text"));
        assert_eq!(unlock(&bytes, "pässword").unwrap().0, items());
        assert!(unlock(&bytes, "password").is_err());
        // One flipped bit anywhere after the KDF parameters must be rejected.
        for i in 21..bytes.len() {
            let mut bad = bytes.clone();
            bad[i] ^= 1;
            assert!(
                unlock(&bad, "pässword").is_err(),
                "accepted a change at {i}"
            );
        }
        // Same content, fresh nonce.
        assert_ne!(bytes, encode(&items(), Some(&vault)).unwrap());
    }

    #[test]
    fn hostile_kdf_parameters_are_refused() {
        let vault = Vault::derive("x", [64, 1, 1], [0; SALT_LEN]).unwrap();
        let mut bytes = encode(&[], Some(&vault)).unwrap();
        bytes[9..13].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(unlock(&bytes, "x").is_err());
    }
}
