//! A DeepAI Code release bundle, read as the format it is: a zip whose
//! `app.asar` entry is deflated, and an asar header that names where each
//! file's bytes start. Nothing here makes a model call or sends a
//! credential.
//!
//! The proof helper is hashed from the asar *entry* the header names, not
//! from a literal found by scanning: the same name appears in the header,
//! in the JS that reads it, and in the tree copy outside the asar, and the
//! tree copy (641,056 B) is not the copy the app runs (616,892 B).

use std::io::Read;

/// The largest bundle read. DeepAI Code's release zip is about 400 MB; past
/// the cap it is a faulty or hostile endpoint, not a release.
pub(crate) const MAX_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

/// The largest `app.asar` inflated from the bundle. The 0.3.60 asar is 290
/// MB; a header that claims more than this is refused before it is held.
const MAX_ASAR_BYTES: u64 = 512 * 1024 * 1024;

/// Where the proof helper sits inside the asar, as the 0.3.60 bundle states
/// it. A release that moves the helper yields no hash: the path is fixed
/// and a tree-wide search would hash whatever else carries the name.
pub(crate) const HELPER_PATH: &str =
    "apps/desktop/prod-resources/resource-monitor/t3-resource-monitor";

/// The zip entry that holds the app, as a path suffix: the product name
/// before it varies, and the entry name is confirmed against the published
/// release rather than assumed. Two entries that end this way leave no
/// single app, so neither is read.
const ASAR_SUFFIX: &str = "Contents/Resources/app.asar";

/// What one read of a release bundle states: the lane value and the proof
/// helper's hash, both read from the one inflated `app.asar`. `Some` with
/// both fields empty means the bundle was read and carries neither, which
/// is not the same as a bundle that could not be read.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReleaseRead {
    /// The lane value, when the bundle carries it.
    pub lane: Option<String>,
    /// The helper's SHA-256, when the asar header names the helper entry.
    pub helper_sha256: Option<String>,
}

/// Reads the release: the zip's central directory, the `app.asar` entry
/// (deflated), its header, and the helper's bytes at the offset the header
/// names. `None` when any step is not the format it claims, so a faulty or
/// hostile bundle yields no hash rather than a guessed one.
pub(crate) fn read_release(bundle: &[u8]) -> Option<ReleaseRead> {
    let asar = asar_from_zip(bundle)?;
    let (base, json) = asar_layout(&asar)?;
    Some(ReleaseRead {
        // The lane is read from the same inflated bytes, so the bundle is
        // inflated once and the two reads cannot disagree.
        lane: crate::version_lane::lane_from_asar(&asar),
        helper_sha256: helper_sha256(&asar, base, json),
    })
}

/// The `app.asar` bytes out of the zip: the end-of-central-directory record,
/// the central entry that names it, its local header, and the method its
/// bytes use (deflate, or stored).
fn asar_from_zip(zip: &[u8]) -> Option<Vec<u8>> {
    let eocd = end_of_central_directory(zip)?;
    let total = u16_at(zip, eocd + 10)?;
    let cd_size = u32_at(zip, eocd + 12)? as usize;
    let cd_offset = u32_at(zip, eocd + 16)? as usize;
    // Zip64 states both in a record this reader does not walk; a bundle
    // that needs it is not the 0.3.60 format, so nothing is guessed.
    if total == u16::MAX || cd_offset == u32::MAX as usize || cd_size == u32::MAX as usize {
        return None;
    }
    let cd_end = cd_offset.checked_add(cd_size)?;
    if cd_end > zip.len() {
        return None;
    }
    let mut at = cd_offset;
    let mut found: Option<(usize, usize, usize, u16)> = None; // (local, csize, usize, method)
    for _ in 0..total {
        if u32_at(zip, at)? != 0x0201_4b50 {
            return None;
        }
        let flags = u16_at(zip, at + 8)?;
        let method = u16_at(zip, at + 10)?;
        let csize = u32_at(zip, at + 20)? as usize;
        let usize_size = u32_at(zip, at + 24)? as usize;
        let name_len = u16_at(zip, at + 28)? as usize;
        let extra_len = u16_at(zip, at + 30)? as usize;
        let comment_len = u16_at(zip, at + 32)? as usize;
        let local = u32_at(zip, at + 42)? as usize;
        let name = zip.get(at + 46..at + 46 + name_len)?;
        // An encrypted entry cannot be read without a password, and the
        // release has no password: such a bundle is not this release.
        if flags & 1 != 0 {
            return None;
        }
        if name.ends_with(ASAR_SUFFIX.as_bytes()) {
            // Two entries with the app's name leave no single answer.
            if found.is_some() {
                return None;
            }
            found = Some((local, csize, usize_size, method));
        }
        at = at
            .checked_add(46)?
            .checked_add(name_len)?
            .checked_add(extra_len)?
            .checked_add(comment_len)?;
        if at > cd_end {
            return None;
        }
    }
    let (local, csize, usize_size, method) = found?;
    if u32_at(zip, local)? != 0x0403_4b50 {
        return None;
    }
    let name_len = u16_at(zip, local + 26)? as usize;
    let extra_len = u16_at(zip, local + 28)? as usize;
    let data_start = local
        .checked_add(30)?
        .checked_add(name_len)?
        .checked_add(extra_len)?;
    let compressed = zip.get(data_start..data_start.checked_add(csize)?)?;
    let inflated = match method {
        // Stored: a zip may hold the asar uncompressed.
        0 => {
            if csize != usize_size {
                return None;
            }
            compressed.to_vec()
        }
        8 => {
            if usize_size as u64 > MAX_ASAR_BYTES {
                return None;
            }
            let mut out = Vec::with_capacity(usize_size.min(64 * 1024 * 1024));
            // One byte past the stated size is enough to refuse a header
            // that understates what the stream holds.
            let mut limited =
                flate2::read::DeflateDecoder::new(compressed).take(usize_size as u64 + 1);
            limited.read_to_end(&mut out).ok()?;
            out
        }
        _ => return None,
    };
    if inflated.len() != usize_size || inflated.len() as u64 > MAX_ASAR_BYTES {
        return None;
    }
    Some(inflated)
}

/// The end-of-central-directory record: the last 64 KiB may carry it after
/// the archive comment, so the signature is searched from the end and the
/// comment length must fit the file.
fn end_of_central_directory(zip: &[u8]) -> Option<usize> {
    const TAIL: usize = 65_557;
    let start = zip.len().saturating_sub(TAIL);
    let tail = &zip[start..];
    let mut at = tail.len();
    while let Some(position) = tail[..at]
        .windows(4)
        .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
    {
        let record = start + position;
        let comment_len = u16_at(zip, record + 20)? as usize;
        if record.checked_add(22)?.checked_add(comment_len)? <= zip.len() {
            return Some(record);
        }
        at = position;
        if at == 0 {
            break;
        }
    }
    None
}

/// The asar header: a pickle preamble (`4`), the header size, the payload
/// size, the JSON length, the JSON, and padding to the data base. The base
/// is `8 + header size` (the preamble and the size field are not part of
/// the header); the 0.3.60 header states 5,701,628 and the data starts at
/// 5,701,636, which is also the 4-byte alignment of the JSON's end.
fn asar_layout(asar: &[u8]) -> Option<(usize, &[u8])> {
    if u32_at(asar, 0)? != 4 {
        return None;
    }
    let header_size = u32_at(asar, 4)? as usize;
    let payload_size = u32_at(asar, 8)? as usize;
    let json_len = u32_at(asar, 12)? as usize;
    if payload_size < 4usize.checked_add(json_len)? {
        return None;
    }
    let json_end = 16usize.checked_add(json_len)?;
    let base = 8usize.checked_add(header_size)?;
    // The padding after the JSON is what makes the base 4-byte aligned; a
    // header whose sizes do not agree with that is not this format.
    if base < json_end || base - json_end > 3 || base > asar.len() {
        return None;
    }
    if !asar[json_end..base].iter().all(|&b| b == 0) {
        return None;
    }
    Some((base, &asar[16..json_end]))
}

/// The helper's bytes at the offset the header names, hashed in place.
/// `None` when the header names no helper entry (the release may have
/// dropped it), when the entry is not packed in the asar, or when the
/// entry's range does not fit the inflated bytes.
fn helper_sha256(asar: &[u8], base: usize, json: &[u8]) -> Option<String> {
    let header: serde_json::Value = serde_json::from_slice(json).ok()?;
    let mut node = &header;
    for segment in HELPER_PATH.split('/') {
        node = node.get("files")?.get(segment)?;
    }
    // An `unpacked` file lives beside the asar; its bytes are not here.
    if node.get("unpacked").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    let size = node.get("size").and_then(serde_json::Value::as_u64)?;
    let offset = match node.get("offset")? {
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok()?,
        serde_json::Value::Number(number) => number.as_u64()?,
        _ => return None,
    };
    if size == 0 {
        return None;
    }
    let start = base.checked_add(offset as usize)?;
    let end = start.checked_add(size as usize)?;
    let bytes = asar.get(start..end)?;
    use sha2::{Digest, Sha256};
    Some(hex(&Sha256::digest(bytes)))
}

/// Lowercase hex, so the state file reads the same on every platform.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0xf) as usize] as char);
    }
    out
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let two = bytes.get(at..at + 2)?;
    Some(u16::from_le_bytes([two[0], two[1]]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at + 4)?;
    Some(u32::from_le_bytes([four[0], four[1], four[2], four[3]]))
}

/// A release bundle for tests: a real zip with a deflated `app.asar`, the
/// asar header naming the helper entry, the helper's bytes in the data
/// section, and the tree copy outside the asar with different bytes — the
/// two copies the real bundle carries.
#[cfg(any(test, feature = "test-release-bundle"))]
pub mod fixture {
    use super::HELPER_PATH;
    use std::io::Write;

    /// The lane constant as the minified app states it.
    pub const LANE: &str = "8";

    /// A bundle whose asar carries `helper` at the helper path. `None`
    /// leaves the entry out of the header, as a release that dropped it.
    pub fn release_zip(helper: Option<&[u8]>) -> Vec<u8> {
        release_zip_named(LANE, helper)
    }

    /// The same, with the lane value the app sends.
    pub fn release_zip_named(lane: &str, helper: Option<&[u8]>) -> Vec<u8> {
        let asar = asar_bytes(lane, helper);
        // The tree copy the Finder shows, not the one the app runs.
        let tree = b"TREE-COPY-THAT-THE-APP-DOES-NOT-RUN".to_vec();
        zip(&[
            (
                "DeepAI Code.app/Contents/Resources/app.asar",
                asar.as_slice(),
                true,
            ),
            (
                "Contents/Resources/resource-monitor/t3-resource-monitor",
                tree.as_slice(),
                true,
            ),
        ])
    }

    /// The asar bytes: header JSON, padding, then the data section. The
    /// helper sits at the start of the data and a JS statement names it
    /// after, so a scanner that takes the last literal hashes `;`.
    fn asar_bytes(lane: &str, helper: Option<&[u8]>) -> Vec<u8> {
        let data = {
            let mut bytes = Vec::new();
            if let Some(helper) = helper {
                bytes.extend_from_slice(helper);
            }
            bytes.extend_from_slice(b"\nlet m = require(");
            bytes.extend_from_slice(HELPER_PATH.as_bytes());
            bytes.extend_from_slice(b");\n");
            bytes
        };
        // The helper sits at the first byte of the data section, so the
        // header states offset 0: an asar's offsets are relative to the data
        // base, which is where the padding after the JSON ends.
        let json = header_json(lane, helper.map(|bytes| bytes.len()), 0);
        let pad = (4 - json.len() % 4) % 4;
        // The header size counts the fields it follows: the payload length,
        // the JSON length, the JSON and its padding. The real 0.3.60 asar
        // states 5,701,628 with a 5,701,619-byte JSON and one byte of
        // padding, which is exactly that sum.
        let header_size = 8 + json.len() + pad;
        let payload_size = 4 + json.len() + pad;
        let mut out = Vec::new();
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&(header_size as u32).to_le_bytes());
        out.extend_from_slice(&(payload_size as u32).to_le_bytes());
        out.extend_from_slice(&(json.len() as u32).to_le_bytes());
        out.extend_from_slice(json.as_bytes());
        out.resize(16 + json.len() + pad, 0);
        out.extend_from_slice(&data);
        out
    }

    fn header_json(lane: &str, size: Option<usize>, offset: u64) -> String {
        let leaf = match size {
            Some(size) => serde_json::json!({"size": size, "offset": format!("{offset:012}")}),
            None => serde_json::json!({}),
        };
        let header = serde_json::json!({
            "files": {
                "apps": {"files": {
                    "desktop": {"files": {
                        "prod-resources": {"files": {
                            "resource-monitor": {"files": {
                                "t3-resource-monitor": leaf
                            }}
                        }}
                    }}
                }}
            },
            "X-DeepAI-Code-Theos": lane,
        });
        serde_json::to_string(&header).unwrap()
    }

    /// A zip with the given entries; `deflate` writes method 8, else stored.
    fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for &(name, data, deflate_entry) in entries {
            let local_offset = out.len() as u32;
            let payload = if deflate_entry {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(data).unwrap();
                encoder.finish().unwrap()
            } else {
                data.to_vec()
            };
            let method: u16 = if deflate_entry { 8 } else { 0 };
            let crc = crc32(data);
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&payload);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&[0; 4]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }
}
