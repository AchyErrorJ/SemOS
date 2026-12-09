use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use crate::sha1::Sha1;

pub type ObjectId = [u8; 20];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    pub tree: ObjectId,
    pub parent: Option<ObjectId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub id: ObjectId,
    pub directory: bool,
}

pub fn object_bytes(kind: &str, payload: &[u8]) -> Vec<u8> {
    let mut raw = format!("{} {}\0", kind, payload.len()).into_bytes();
    raw.extend_from_slice(payload);
    raw
}

pub fn hash_object(kind: &str, payload: &[u8]) -> ObjectId {
    let mut sha = Sha1::new();
    sha.update(&object_bytes(kind, payload));
    sha.finalize()
}

pub fn hex(id: &ObjectId) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(40);
    for &byte in id {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

pub fn parse_hex(text: &str) -> Option<ObjectId> {
    if text.len() != 40 {
        return None;
    }
    let mut id = [0u8; 20];
    for (i, out) in id.iter_mut().enumerate() {
        let hi = (text.as_bytes()[i * 2] as char).to_digit(16)?;
        let lo = (text.as_bytes()[i * 2 + 1] as char).to_digit(16)?;
        *out = ((hi << 4) | lo) as u8;
    }
    Some(id)
}

fn adler32(bytes: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in bytes {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

/// Valid zlib stream made of DEFLATE stored blocks. Git accepts this without
/// requiring a compression library on SemOS.
pub fn encode_loose(raw: &[u8]) -> Vec<u8> {
    let blocks = raw.len().max(1).div_ceil(65535);
    let mut out = Vec::with_capacity(raw.len() + blocks * 5 + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut off = 0usize;
    loop {
        let take = (raw.len() - off).min(65535);
        let final_block = off + take == raw.len();
        out.push(final_block as u8);
        let len = take as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(&raw[off..off + take]);
        off += take;
        if final_block {
            break;
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

pub fn decode_loose(stream: &[u8]) -> Option<Vec<u8>> {
    if stream.len() < 7 || stream[0] & 0x0f != 8
        || u16::from_be_bytes([stream[0], stream[1]]) % 31 != 0
    {
        return None;
    }
    let mut pos = 2usize;
    let mut raw = Vec::new();
    loop {
        if pos + 5 > stream.len() {
            return None;
        }
        let header = stream[pos];
        if header & 0x06 != 0 {
            return None;
        }
        let final_block = header & 1 != 0;
        let len = u16::from_le_bytes([stream[pos + 1], stream[pos + 2]]);
        let nlen = u16::from_le_bytes([stream[pos + 3], stream[pos + 4]]);
        if len != !nlen {
            return None;
        }
        pos += 5;
        let end = pos.checked_add(len as usize)?;
        if end > stream.len() {
            return None;
        }
        raw.extend_from_slice(&stream[pos..end]);
        pos = end;
        if final_block {
            break;
        }
    }
    if pos + 4 != stream.len()
        || u32::from_be_bytes(stream[pos..].try_into().ok()?) != adler32(&raw)
    {
        return None;
    }
    Some(raw)
}

pub fn commit_object(tree: &ObjectId, parent: Option<&ObjectId>, message: &str) -> Vec<u8> {
    let identity = "SemOS Agent <agent@semos> 0 +0000";
    let mut payload = format!("tree {}\n", hex(tree));
    if let Some(parent) = parent {
        payload.push_str(&format!("parent {}\n", hex(parent)));
    }
    payload.push_str(&format!("author {identity}\ncommitter {identity}\n\n"));
    payload.push_str(message);
    payload.push('\n');
    object_bytes("commit", payload.as_bytes())
}

pub fn parse_commit(raw: &[u8]) -> Option<Commit> {
    let body = raw.strip_prefix(b"commit ")?;
    let zero = body.iter().position(|&b| b == 0)?;
    let text = core::str::from_utf8(&body[zero + 1..]).ok()?;
    let mut tree = None;
    let mut parent = None;
    for line in text.lines() {
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("tree ") {
            tree = parse_hex(value);
        } else if let Some(value) = line.strip_prefix("parent ") {
            parent = parse_hex(value);
        }
    }
    Some(Commit { tree: tree?, parent })
}

pub fn tree_entries(raw: &[u8]) -> Option<Vec<TreeEntry>> {
    let body = raw.strip_prefix(b"tree ")?;
    let zero = body.iter().position(|&b| b == 0)?;
    let mut entries = Vec::new();
    let mut pos = zero + 1;
    while pos < body.len() {
        let nul = body[pos..].iter().position(|&b| b == 0)? + pos;
        let mode = core::str::from_utf8(&body[pos..nul]).ok()?;
        let name_start = mode.split_once(' ')?.1;
        if name_start.is_empty() || nul + 21 > body.len() {
            return None;
        }
        let id = body[nul + 1..nul + 21].try_into().ok()?;
        entries.push(TreeEntry { id, directory: mode.starts_with("40000") });
        pos = nul + 21;
    }
    if pos == body.len() { Some(entries) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_blob_vectors() {
        assert_eq!(hex(&hash_object("blob", b"")), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(hex(&hash_object("blob", b"hello\n")), "ce013625030ba8dba906f756967f9e9ca394464a");
        assert_eq!(hex(&hash_object("blob", b"hello")), "b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0");
    }

    #[test]
    fn loose_roundtrip_crosses_block_boundary() {
        let raw: Vec<u8> = (0..150_000).map(|i| (i % 251) as u8).collect();
        let encoded = encode_loose(&raw);
        assert_eq!(decode_loose(&encoded).unwrap(), raw);
        assert!(decode_loose(&encoded[..encoded.len() - 1]).is_none());
    }

    #[test]
    fn commit_roundtrip() {
        let tree = hash_object("tree", b"");
        let parent = hash_object("commit", b"parent");
        let raw = commit_object(&tree, Some(&parent), "initial test");
        assert_eq!(parse_commit(&raw), Some(Commit { tree, parent: Some(parent) }));
    }

    #[test]
    fn empty_tree_matches_git() {
        assert_eq!(hex(&hash_object("tree", b"")), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    }
}
