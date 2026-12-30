//! Encrypted Xiaomi / Lyra BLE advertising message parser (`0x038F` / tag `0xA2`).
//!
//! Wire format verified against Xiaomi HyperOS / Lyra `MessageCenter`:
//! - AD section `0xFF` (Manufacturer Specific Data):
//!   - `[0..2]`: company ID `0x038F` (little-endian: `8F 03`)
//!   - `[2]`: remaining payload length (`data.len() - 3`)
//!   - `[3]`: packet type `0x12` (command / message advertisement)
//!   - `[4..]`: Lyra advertisement header (`flags: u16 BE`, `device_type: u8`, `adv_id: u32 BE`,
//!     optional `uid_hash: [u8; 2]` when `flags & 1 != 0`, optional filter fields for bits `2`/`4`,
//!     followed by TLV records)
//! - Record tag `0xA2`:
//!   - `value[0]`: 1-byte `base_data` (usually `0x00`)
//!   - `value[1]`: version/flags byte (`0x00`)
//!   - `value[2..4]`: 2-byte `iv_short` (LE `u16`, used verbatim as 2-byte AES-256-GCM nonce)
//!   - `value[4..8]`: 4-byte truncated AES-256-GCM authentication tag
//!   - `value[8..]`: AES-256-GCM ciphertext (empty AAD), encrypted directly with the peer's
//!     32-byte `NetworkDevice.adv_key` (protobuf field 13)
//! - Decrypted plaintext: concatenated MessageCenter topic TLVs (`id`, `flags`, `base`, `extended`),
//!   where `id == 2` is `topic.name:universalClipboard`.

use crate::{
    Result,
    clipboard::ClipboardContent,
    protocol::messages::clipboard::{RawTopicItem, TopicAdvertisement, decode_raw_topics},
};
use anyhow::{Context, ensure};
use openssl::{cipher::Cipher, cipher_ctx::CipherCtx};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub const XIAOMI_COMPANY_ID: u16 = 0x038F;
pub const ADV_TYPE_MESSAGE: u8 = 0x12;
pub const RECORD_TAG_MESSAGE: u8 = 0xA2;
pub const TOPIC_ID_CLIPBOARD: u8 = 2;

/// Parsed encrypted `0xA2` envelope extracted from a `0x038F` manufacturer-data AD section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptedAdvMessage {
    pub flags: u16,
    pub device_type: u8,
    pub adv_id: u32,
    pub same_account: Option<bool>,
    pub iv: [u8; 2],
    pub tag: [u8; 4],
    pub ciphertext: Vec<u8>,
}

impl EncryptedAdvMessage {
    /// Uppercase 8-hex-digit device ID matching `Session::peer_short_id()` (e.g. `"11223344"`).
    pub fn short_id(&self) -> String {
        format!("{:08X}", self.adv_id)
    }

    pub fn iv_short(&self) -> u16 {
        u16::from_le_bytes(self.iv)
    }
}

/// Decoded clipboard topic carried inside an encrypted BLE advertisement.
#[derive(Clone, Debug)]
pub struct BleAdvClipboardEvent {
    pub device_id: String,
    pub msg_seq: u8,
    pub metadata: TopicAdvertisement,
    pub inline: Option<ClipboardContent>,
}

/// Parse a `0xFF` Manufacturer Specific Data payload (without the AD type byte).
/// Returns `Ok(None)` for non-Xiaomi or non-`0xA2` packets.
pub fn parse_encrypted_adv(
    mfg_data: &[u8],
    account_filter: Option<[u8; 2]>,
) -> Option<EncryptedAdvMessage> {
    if mfg_data.len() < 15 {
        return None;
    }
    let company_id = u16::from_le_bytes([mfg_data[0], mfg_data[1]]);
    if company_id != XIAOMI_COMPANY_ID || mfg_data[3] != ADV_TYPE_MESSAGE {
        return None;
    }
    let body = &mfg_data[4..];
    if body.len() < 7 {
        return None;
    }
    let flags = u16::from_be_bytes([body[0], body[1]]);
    let device_type = body[2];
    let adv_id = u32::from_be_bytes([body[3], body[4], body[5], body[6]]);
    let mut pos = 7;

    let same_account = if flags & 1 != 0 {
        if body.len() < pos + 2 {
            return None;
        }
        let matched = account_filter.map(|f| body[pos..pos + 2] == f);
        pos += 2;
        if matched == Some(false) {
            return None;
        }
        matched
    } else {
        None
    };

    for (flag, len) in [(2u16, 2usize), (4u16, 3usize)] {
        if flags & flag != 0 {
            pos += len;
        }
    }
    if pos >= body.len() {
        return None;
    }

    while pos < body.len() {
        let head = body[pos];
        pos += 1;
        let (tag, len) = if head < 0xA0 {
            (head >> 4, usize::from(head & 0x0F))
        } else {
            let len_byte = *body.get(pos)?;
            pos += 1;
            let len = if flags & 0x100 != 0 {
                usize::from(len_byte)
            } else {
                usize::from(len_byte >> 4)
            };
            (head, len)
        };
        let end = pos.checked_add(len)?;
        let value = body.get(pos..end)?;
        pos = end;

        if tag != RECORD_TAG_MESSAGE {
            continue;
        }
        // value = [base_data: 1B][ext_header: 1B][iv: 2B][tag4: 4B][ciphertext...]
        if value.len() < 8 {
            return None;
        }
        let extend = &value[1..];
        let iv: [u8; 2] = [extend[1], extend[2]];
        let gcm_tag: [u8; 4] = [extend[3], extend[4], extend[5], extend[6]];
        let ciphertext = extend[7..].to_vec();
        return Some(EncryptedAdvMessage {
            flags,
            device_type,
            adv_id,
            same_account,
            iv,
            tag: gcm_tag,
            ciphertext,
        });
    }
    None
}

/// Decrypt an [`EncryptedAdvMessage`] using the peer's 32-byte AES-256-GCM `adv_key`
/// and return the raw decrypted MessageCenter topic TLV buffer.
pub fn decrypt_adv_message(msg: &EncryptedAdvMessage, key: &[u8; 32]) -> Result<Vec<u8>> {
    let mut ctx = CipherCtx::new().context("allocate OpenSSL CipherCtx")?;
    ctx.decrypt_init(Some(Cipher::aes_256_gcm()), None, None)
        .context("init AES-256-GCM decrypt")?;
    ctx.set_iv_length(msg.iv.len())
        .context("set 2-byte AES-GCM IV length")?;
    ctx.decrypt_init(None, Some(key), Some(&msg.iv))
        .context("set AES-256-GCM key and 2-byte IV")?;
    ctx.set_tag(&msg.tag)
        .context("set 4-byte truncated AES-GCM tag")?;

    let mut plain = vec![0u8; msg.ciphertext.len() + 16];
    let n1 = ctx
        .cipher_update(&msg.ciphertext, Some(&mut plain))
        .context("AES-256-GCM decrypt update")?;
    let n2 = ctx
        .cipher_final(&mut plain[n1..])
        .context("AES-256-GCM tag verification failed")?;
    plain.truncate(n1 + n2);
    Ok(plain)
}

/// Decode MessageCenter topics from a decrypted advertisement plaintext buffer.
pub fn decode_adv_topics(plaintext: &[u8]) -> Result<Vec<RawTopicItem>> {
    decode_raw_topics(plaintext)
}

/// Decrypt a `0x038F` / `0xA2` packet and extract any `universalClipboard` (topic 2) events.
pub fn decode_clipboard_from_adv(
    msg: &EncryptedAdvMessage,
    key: &[u8; 32],
) -> Result<Vec<BleAdvClipboardEvent>> {
    let plain = decrypt_adv_message(msg, key)?;
    let topics = decode_adv_topics(&plain)?;
    let device_id = msg.short_id();
    let mut out = Vec::new();
    for item in topics {
        if item.id != TOPIC_ID_CLIPBOARD {
            continue;
        }
        let Some(metadata) = TopicAdvertisement::from_raw_topic(&item) else {
            continue;
        };
        let inline = crate::features::clipboard::fetch::inline_content(&metadata);
        out.push(BleAdvClipboardEvent {
            device_id: device_id.clone(),
            msg_seq: item.msg_seq(),
            metadata,
            inline,
        });
    }
    Ok(out)
}

/// Compute the 2-byte account filter hash used in Xiaomi Lyra BLE advertisements.
pub fn account_filter(uid: &str) -> [u8; 2] {
    Sha256::digest(uid.as_bytes())[..2].try_into().unwrap()
}

/// Deduplication cache for repeated BLE advertising broadcasts of the same MessageCenter event.
#[derive(Default)]
pub struct AdvMessageDedup {
    last_by_device: HashMap<String, (u8, [u8; 32])>,
}

impl AdvMessageDedup {
    /// Returns `true` if this event has NOT been seen as the most recent event for `device_id`.
    pub fn should_deliver(&mut self, event: &BleAdvClipboardEvent) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(event.metadata.mimes.as_slice());
        hasher.update([0xff]);
        hasher.update(event.metadata.extended.as_slice());
        let digest: [u8; 32] = hasher.finalize().into();
        let key = (event.msg_seq, digest);
        if self.last_by_device.get(&event.device_id) == Some(&key) {
            return false;
        }
        self.last_by_device.insert(event.device_id.clone(), key);
        true
    }
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedAdvKeys {
    /// Map of uppercase 8-hex `peer_short_id` -> hex-encoded 32-byte `adv_key`.
    keys: BTreeMap<String, String>,
}

/// Persistent per-device `adv_key` store shared between CLI and GUI under `data_dir()/adv_keys.json`.
#[derive(Clone)]
pub struct AdvKeyStore {
    path: PathBuf,
    keys: Arc<Mutex<BTreeMap<String, [u8; 32]>>>,
}

impl AdvKeyStore {
    pub fn open_default() -> Self {
        let path = crate::paths::data_dir().join("adv_keys.json");
        Self::open(path)
    }

    pub fn open(path: PathBuf) -> Self {
        let mut map = BTreeMap::new();
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<PersistedAdvKeys>(&raw)
        {
            for (dev_id, hex_key) in parsed.keys {
                if let Ok(bytes) = hex::decode(hex_key.trim())
                    && let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice())
                {
                    map.insert(dev_id.to_ascii_uppercase(), arr);
                }
            }
        }
        Self {
            path,
            keys: Arc::new(Mutex::new(map)),
        }
    }

    pub fn get(&self, short_id: &str) -> Option<[u8; 32]> {
        self.keys
            .lock()
            .unwrap()
            .get(&short_id.to_ascii_uppercase())
            .copied()
    }

    pub fn insert(&self, short_id: &str, key: [u8; 32]) -> Result<()> {
        let id = short_id.trim().to_ascii_uppercase();
        ensure!(!id.is_empty(), "empty peer short_id for adv_key");
        let snapshot = {
            let mut map = self.keys.lock().unwrap();
            if map.get(&id) == Some(&key) {
                return Ok(());
            }
            map.insert(id, key);
            map.clone()
        };
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create dir {}", parent.display()))?;
        }
        let persisted = PersistedAdvKeys {
            keys: snapshot
                .into_iter()
                .map(|(k, v)| (k, hex::encode(v)))
                .collect(),
        };
        let json = serde_json::to_string_pretty(&persisted)?;
        std::fs::write(&self.path, json)
            .with_context(|| format!("write {}", self.path.display()))?;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.keys.lock().unwrap().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_vector() -> ([u8; 32], Vec<u8>) {
        let key: [u8; 32] = hex::decode(
            "101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f",
        )
        .unwrap()
        .try_into()
        .unwrap();
        let mfg = hex::decode(
            "8f03241203c10111223344aabba21800003412edfd8ba1155924c70c085f63ed43ebe58cc9dc64",
        )
        .unwrap();
        (key, mfg)
    }

    #[test]
    fn parses_decrypts_and_decodes_synthetic_clipboard_adv() {
        let (key, mfg) = synthetic_vector();
        let msg = parse_encrypted_adv(&mfg, Some([0xAA, 0xBB])).expect("should parse 0x038F/0xA2");
        assert_eq!(msg.short_id(), "11223344");
        assert_eq!(msg.device_type, 1);
        assert_eq!(msg.same_account, Some(true));
        assert_eq!(msg.iv_short(), 0x1234);
        assert_eq!(msg.tag, [0xED, 0xFD, 0x8B, 0xA1]);

        let events = decode_clipboard_from_adv(&msg, &key).expect("should decrypt with valid tag");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].device_id, "11223344");
        assert_eq!(events[0].msg_seq, 11);
        assert_eq!(events[0].metadata.sequence, 3);
        assert!(!events[0].metadata.advanced);
        assert_eq!(events[0].metadata.mimes, vec![0xEC]);
        let inline = events[0].inline.as_ref().expect("inline UTF-8 text");
        assert_eq!(inline.text.as_deref(), Some("hello"));
    }

    #[test]
    fn rejects_wrong_account_and_tampered_tag() {
        let (key, mut mfg) = synthetic_vector();
        assert!(parse_encrypted_adv(&mfg, Some([0x00, 0x01])).is_none());

        // Flip 1 bit inside the 4-byte GCM tag.
        mfg[18] ^= 0x01;
        let tampered = parse_encrypted_adv(&mfg, Some([0xAA, 0xBB])).unwrap();
        assert!(decrypt_adv_message(&tampered, &key).is_err());
    }

    #[test]
    fn dedup_suppresses_repeated_broadcast_only() {
        let (key, mfg) = synthetic_vector();
        let msg = parse_encrypted_adv(&mfg, None).unwrap();
        let mut events = decode_clipboard_from_adv(&msg, &key).unwrap();
        let ev1 = events.pop().unwrap();
        let mut dedup = AdvMessageDedup::default();
        assert!(dedup.should_deliver(&ev1));
        assert!(!dedup.should_deliver(&ev1));

        let mut ev2 = ev1.clone();
        ev2.msg_seq = 12;
        assert!(dedup.should_deliver(&ev2));
    }
}
