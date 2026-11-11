//! IEEE CRC-32 (reflected, poly 0xEDB88320) — vendored VERBATIM from
//! kernel-core/src/semantic/journal.rs (lines 75-110 of the 2026-11-02
//! tree: `crc_table`, `CRC_TABLE`, `Crc`, `crc32`), + one regression test.
//! Protects the SRBL record header (shared kernel/chainstub).

/// IEEE CRC-32 (reflected, poly 0xEDB88320), table built at compile time.
const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();

struct Crc(u32);
impl Crc {
    fn new() -> Self { Crc(0xFFFF_FFFF) }
    fn update(&mut self, data: &[u8]) {
        for &b in data {
            self.0 = CRC_TABLE[((self.0 ^ b as u32) & 0xFF) as usize] ^ (self.0 >> 8);
        }
    }
    fn finish(&self) -> u32 { !self.0 }
}
/// CRC32-IEEE (const-table). Shared by the self-rebuild slot record (M22a,
/// kernel-x86_64/src/rebuild.rs) — same "CRC the header, generation picks
/// the winner" pattern as the SemFS superblocks.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(data);
    c.finish()
}

#[cfg(test)]
mod tests {
    use super::{crc32, Crc};

    #[test]
    fn known_vector() {
        // CRC-32/IEEE of "123456789" — the canonical check value.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn streaming_matches_oneshot() {
        let mut data = [0u8; 300];
        for (idx, byte) in data.iter_mut().enumerate() {
            *byte = (idx % 251) as u8;
        }
        let mut c = Crc::new();
        for chunk in data.chunks(13) {
            c.update(chunk);
        }
        assert_eq!(c.finish(), crc32(&data));
    }
}
