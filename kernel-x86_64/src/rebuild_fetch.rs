//! Streamed, hash-verified kernel downloads into the self-rebuild drop zone.

use kernel_core::drivers::BlockDevice;
use kernel_core::net::tcp::TcpStream;
use semos_srbl::{
    Sha256, DROP_ZONE_CAPACITY_BYTES, DROP_ZONE_LBA, SECTOR, SLOT_CAPACITY_SECTORS,
};

const SRBI_MAGIC: &[u8; 4] = b"SRBI";
const HEADER_CAP: usize = 16 * 1024;
const IO_CHUNK: usize = 8192;
const IDLE_TIMEOUT_TICKS: u64 = 30 * 62;
const CONNECT_TIMEOUT_TICKS: u64 = 10 * 62;
const MAX_IMAGE_LEN: u64 = if (SLOT_CAPACITY_SECTORS * SECTOR as u64) < DROP_ZONE_CAPACITY_BYTES {
    SLOT_CAPACITY_SECTORS * SECTOR as u64
} else {
    DROP_ZONE_CAPACITY_BYTES
};

pub fn fetch(disk: &'static dyn BlockDevice, spec: &str) -> Result<(), &'static str> {
    crate::keyboard::clear_abort();
    invalidate_header(disk)?;
    match download(disk, spec) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = invalidate_header(disk);
            Err(error)
        }
    }
}

fn invalidate_header(disk: &dyn BlockDevice) -> Result<(), &'static str> {
    disk.write_blocks(DROP_ZONE_LBA, &[0u8; SECTOR])
        .map_err(|_| "could not invalidate the drop-zone header")
}

pub fn candidate_ready(disk: &dyn BlockDevice) -> bool {
    let mut header = [0u8; SECTOR];
    disk.read_blocks(DROP_ZONE_LBA, &mut header).is_ok()
        && &header[..4] == SRBI_MAGIC
        && u64::from_le_bytes(header[8..16].try_into().unwrap()) > 0
}

struct Download<'a> {
    disk: &'a dyn BlockDevice,
    pending: [u8; IO_CHUNK],
    pending_len: usize,
    written: u64,
    received: u64,
    hasher: Sha256,
    first: [u8; 4],
    first_len: usize,
}

impl<'a> Download<'a> {
    fn new(disk: &'a dyn BlockDevice) -> Self {
        Self {
            disk,
            pending: [0; IO_CHUNK],
            pending_len: 0,
            written: 0,
            received: 0,
            hasher: Sha256::new(),
            first: [0; 4],
            first_len: 0,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<(), &'static str> {
        if bytes.is_empty() {
            return Ok(());
        }
        let first_missing = 4 - self.first_len;
        let take = first_missing.min(bytes.len());
        self.first[self.first_len..self.first_len + take].copy_from_slice(&bytes[..take]);
        self.first_len += take;
        self.received = self.received.checked_add(bytes.len() as u64).ok_or("download length overflow")?;
        self.hasher.update(bytes);

        while !bytes.is_empty() {
            let take = (IO_CHUNK - self.pending_len).min(bytes.len());
            self.pending[self.pending_len..self.pending_len + take].copy_from_slice(&bytes[..take]);
            self.pending_len += take;
            bytes = &bytes[take..];
            if self.pending_len == IO_CHUNK {
                self.write_pending(IO_CHUNK)?;
                if self.written % (1024 * 1024) == 0 {
                    crate::println!("rebuild: fetch: {} bytes downloaded", self.written);
                }
            }
        }
        Ok(())
    }

    fn write_pending(&mut self, padded: usize) -> Result<(), &'static str> {
        let lba = DROP_ZONE_LBA + 1 + self.written / SECTOR as u64;
        self.disk
            .write_blocks(lba, &self.pending[..padded])
            .map_err(|_| "drop-zone write failed")?;
        self.written += self.pending_len as u64;
        self.pending_len = 0;
        Ok(())
    }

    fn finish(mut self, expected_len: u64, expected_hash: [u8; 32], expected_hash_len: usize, tag: &[u8]) -> Result<(), &'static str> {
        if self.received != expected_len || self.written + self.pending_len as u64 != expected_len {
            return Err("short or inconsistent download");
        }
        if self.first_len != 4 || self.first != *b"\x7fELF" {
            return Err("payload is not an ELF");
        }
        if self.pending_len > 0 {
            let padded = self.pending_len.div_ceil(SECTOR) * SECTOR;
            self.pending[self.pending_len..padded].fill(0);
            self.write_pending(padded)?;
        }
        let actual_hash = self.hasher.finalize();
        if actual_hash[..expected_hash_len] != expected_hash[..expected_hash_len] {
            return Err("SHA-256 mismatch");
        }

        let mut header = [0u8; SECTOR];
        header[..4].copy_from_slice(SRBI_MAGIC);
        header[8..16].copy_from_slice(&expected_len.to_le_bytes());
        header[16..16 + tag.len()].copy_from_slice(tag);
        self.disk
            .write_blocks(DROP_ZONE_LBA, &header)
            .map_err(|_| "could not commit the drop-zone header")?;
        self.disk.flush().map_err(|_| "drop-zone flush failed")?;
        crate::print!("rebuild: fetch verified {} bytes, sha256 ", expected_len);
        for byte in &actual_hash[..8] {
            crate::print!("{:02x}", byte);
        }
        crate::println!("… — `rebuild stage-kernel` to stage it");
        Ok(())
    }
}

fn download(disk: &'static dyn BlockDevice, spec: &str) -> Result<(), &'static str> {
    let mut fields = spec.split_whitespace();
    let url = fields.next().ok_or("missing URL")?;
    let tag = fields.next().ok_or("missing build tag")?;
    let hash = fields.next().ok_or("missing SHA-256")?;
    if fields.next().is_some() || tag.is_empty() || tag.len() > 16 {
        return Err("usage: rebuild fetch <http-url> <tag> <sha256>");
    }
    let expected_hash = parse_hash(hash)?;
    let rest = url.strip_prefix("http://").ok_or("only http:// URLs are supported")?;
    let (hostport, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.find(':') {
        Some(index) => (
            &hostport[..index],
            hostport[index + 1..].parse::<u16>().map_err(|_| "invalid port")?,
        ),
        None => (hostport, 80),
    };
    if host.is_empty() {
        return Err("empty host");
    }
    let ip = kernel_core::net::resolve(host).ok_or("DNS resolution failed")?;
    crate::println!("rebuild: fetch: connecting to {}:{}…", ip, port);
    let mut stream = TcpStream::connect(ip, port).map_err(|_| "TCP connect failed")?;
    let deadline = kernel_core::platform::ticks() + CONNECT_TIMEOUT_TICKS;
    while !stream.is_established() {
        if stream.is_closed() {
            return Err("TCP connection rejected");
        }
        if kernel_core::platform::ticks() >= deadline {
            return Err("TCP connect timed out");
        }
        if cancelled() {
            return Err("aborted by user");
        }
        kernel_core::net::poll();
    }

    let request = alloc::format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: semos-rebuild\r\nConnection: close\r\n\r\n",
        path,
        hostport
    );
    let mut sent = 0usize;
    while sent < request.len() {
        if cancelled() {
            return Err("aborted by user");
        }
        match stream.write(&request.as_bytes()[sent..]) {
            Ok(0) => { kernel_core::net::poll(); },
            Ok(n) => sent += n,
            Err(_) => return Err("HTTP request write failed"),
        }
    }

    let mut response = alloc::vec![0u8; HEADER_CAP];
    let mut used = 0usize;
    let header_end;
    let mut chunk = [0u8; IO_CHUNK];
    let mut last_progress = kernel_core::platform::ticks();
    loop {
        if cancelled() {
            return Err("aborted by user");
        }
        if kernel_core::platform::ticks().saturating_sub(last_progress) > IDLE_TIMEOUT_TICKS {
            return Err("HTTP response timed out");
        }
        match stream.read(&mut chunk) {
            Ok(0) => { kernel_core::net::poll(); },
            Ok(n) => {
                last_progress = kernel_core::platform::ticks();
                if used + n > response.len() {
                    return Err("HTTP headers too large");
                }
                response[used..used + n].copy_from_slice(&chunk[..n]);
                used += n;
                if let Some(index) = find_header_end(&response[..used]) {
                    header_end = index;
                    break;
                }
            }
            Err(_) => return Err("connection closed before HTTP headers completed"),
        }
    }

    let body_start = header_end + 4;
    let headers = &response[..body_start];
    if !(headers.starts_with(b"HTTP/1.1 200 ") || headers.starts_with(b"HTTP/1.0 200 ")) {
        return Err("HTTP status is not 200 OK");
    }
    if kernel_core::net::http::is_chunked(headers) {
        return Err("chunked responses are not supported; use a Content-Length server");
    }
    let expected_len = kernel_core::net::http::content_length(headers)
        .ok_or("missing or invalid Content-Length")? as u64;
    if expected_len < 4 || expected_len > MAX_IMAGE_LEN {
        return Err("candidate length is zero or exceeds drop-zone capacity");
    }
    crate::println!("rebuild: fetch: downloading {} bytes…", expected_len);

    let mut download = Download::new(disk);
    download.push(&response[body_start..used])?;
    if download.received > expected_len {
        return Err("response exceeds Content-Length");
    }
    while download.received < expected_len {
        if cancelled() {
            return Err("aborted by user");
        }
        if kernel_core::platform::ticks().saturating_sub(last_progress) > IDLE_TIMEOUT_TICKS {
            return Err("download stalled");
        }
        match stream.read(&mut chunk) {
            Ok(0) => { kernel_core::net::poll(); },
            Ok(n) => {
                last_progress = kernel_core::platform::ticks();
                download.push(&chunk[..n])?;
                if download.received > expected_len {
                    return Err("response exceeds Content-Length");
                }
            }
            Err(_) => return Err("connection closed before the candidate completed"),
        }
    }
    download.finish(expected_len, expected_hash.0, expected_hash.1, tag.as_bytes())
}

fn cancelled() -> bool {
    crate::keyboard::abort_requested()
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_hash(text: &str) -> Result<([u8; 32], usize), &'static str> {
    if text.len() < 12 || text.len() > 64 || text.len() % 2 != 0 {
        return Err("SHA-256 prefix must be 12-64 hexadecimal characters");
    }
    let mut hash = [0u8; 32];
    for (index, output) in hash.iter_mut().take(text.len() / 2).enumerate() {
        let high = hex(text.as_bytes()[index * 2])?;
        let low = hex(text.as_bytes()[index * 2 + 1])?;
        *output = high << 4 | low;
    }
    Ok((hash, text.len() / 2))
}

fn hex(byte: u8) -> Result<u8, &'static str> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err("SHA-256 contains a non-hexadecimal character"),
    }
}
