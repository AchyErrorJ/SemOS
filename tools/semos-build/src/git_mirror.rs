use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

const MAX_BODY: usize = 256 * 1024 * 1024;

pub fn git_mirror_server(arguments: &[String]) -> std::io::Result<()> {
    let (repository, bind, port) = parse_arguments(arguments)?;
    init_repository(&repository)?;
    let listener = TcpListener::bind((bind.as_str(), port))?;
    println!("SemOS Git mirror {} on {}:{}", repository.display(), bind, port);
    for stream in listener.incoming() {
        if let Ok(stream) = stream {
            let repository = repository.clone();
            thread::spawn(move || {
                let _ = serve(stream, repository);
            });
        }
    }
    Ok(())
}

fn parse_arguments(arguments: &[String]) -> std::io::Result<(PathBuf, String, u16)> {
    let (mut repository, mut bind, mut port) = (None, "127.0.0.1".to_string(), 9418u16);
    let mut index = 0;
    while index < arguments.len() {
        let name = arguments[index].as_str();
        let value = arguments.get(index + 1).ok_or_else(|| missing_value(name))?;
        match name {
            "--repo" => repository = Some(PathBuf::from(value)),
            "--bind" => bind = value.clone(),
            "--port" => port = parse_u16(value)?,
            _ => return Err(std::io::Error::new(ErrorKind::InvalidInput, format!("unknown option {name}"))),
        }
        index += 2;
    }
    let repository = repository.ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "--repo is required"))?;
    Ok((repository, bind, port))
}

fn missing_value(name: &str) -> std::io::Error { std::io::Error::new(ErrorKind::InvalidInput, format!("missing value for {name}")) }
fn parse_u16(value: &str) -> std::io::Result<u16> { value.parse().map_err(|error| std::io::Error::new(ErrorKind::InvalidData, error)) }

fn init_repository(repository: &Path) -> std::io::Result<()> {
    if !repository.join("HEAD").exists() {
        git(None, ["init", "--bare", "--quiet", &repository.to_string_lossy()])?;
    }
    Ok(())
}

fn git<'a>(repository: Option<&Path>, arguments: impl IntoIterator<Item = &'a str>) -> std::io::Result<()> {
    let mut command = Command::new("git");
    if let Some(repository) = repository { command.arg("--git-dir").arg(repository); }
    if !command.args(arguments).status()?.success() { return Err(std::io::Error::new(ErrorKind::Other, "git command failed")); }
    Ok(())
}

fn atomic_write(path: &Path, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    fs::write(path, data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn hex(data: &[u8]) -> String { data.iter().map(|byte| format!("{byte:02x}")).collect() }
fn sha1_git(kind: &[u8], data: &[u8]) -> String {
    let mut state = Sha1::new();
    state.update(kind);
    state.update(b" ");
    state.update(data.len().to_string().as_bytes());
    state.update(b"\0");
    state.update(data);
    hex(&state.finish())
}

fn validate_object(oid: &str, compressed: &[u8]) -> std::io::Result<()> {
    let raw = inflate(compressed)?;
    let Some((kind, length, payload_start)) = object_header(&raw) else { return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid Git object header")); };
    if !matches!(kind.as_slice(), b"blob" | b"tree" | b"commit") { return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid Git object type")); }
    let data = &raw[payload_start..];
    let actual = sha1_git(&kind, data);
    if actual != oid || length != data.len() { return Err(std::io::Error::new(ErrorKind::Other, format!("object hash mismatch: expected {oid}, got {actual}"))); }
    Ok(())
}

fn object_header(raw: &[u8]) -> Option<(Vec<u8>, usize, usize)> {
    let end = raw.iter().position(|byte| *byte == 0)?;
    let header = raw[..end].split(|byte| *byte == b' ').collect::<Vec<_>>();
    if header.len() != 2 { return None; }
    let length = String::from_utf8_lossy(header[1]).parse().ok()?;
    Some((header[0].to_vec(), length, end + 1))
}

fn store_object(repository: &Path, oid: &str, compressed: &[u8]) -> std::io::Result<()> {
    validate_object(oid, compressed)?;
    let path = object_path(repository, oid);
    if path.exists() {
        return Ok(());
    }
    atomic_write(&path, compressed, 0o444)
}

fn object_path(repository: &Path, oid: &str) -> PathBuf { repository.join("objects").join(&oid[..2]).join(&oid[2..]) }
fn is_oid(text: &str) -> bool { text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit()) }

fn push_objects(repository: &Path, body: &[u8]) -> std::io::Result<usize> {
    if body.len() < 32 || !body.starts_with(b"SGITP01\0") { return Err(std::io::Error::new(ErrorKind::Other, "invalid push bundle header")); }
    let count = u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
    let mut offset = 12;
    for _ in 0..count {
        if offset + 24 > body.len() { return Err(std::io::Error::new(ErrorKind::Other, "truncated push object header")); }
        let oid = hex(&body[offset..offset + 20]);
        let length = u32::from_le_bytes(body[offset + 20..offset + 24].try_into().unwrap()) as usize;
        offset += 24;
        if length == 0 || offset + length > body.len() { return Err(std::io::Error::new(ErrorKind::Other, "truncated push object body")); }
        store_object(repository, &oid, &body[offset..offset + length])?;
        offset += length;
    }
    if offset + 20 != body.len() { return Err(std::io::Error::new(ErrorKind::Other, "push bundle has no unique tip")); }
    update_ref(repository, "refs/heads/master", &hex(&body[offset..]))?;
    Ok(count)
}

fn update_ref(repository: &Path, name: &str, oid: &str) -> std::io::Result<()> {
    let compressed = fs::read(object_path(repository, oid))?;
    let raw = inflate(&compressed)?;
    let Some((kind, _, _)) = object_header(&raw) else { return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid Git object header")); };
    if kind != b"commit" { return Err(std::io::Error::new(ErrorKind::Other, "ref target is not a commit")); }
    git(Some(repository), ["fsck", "--no-dangling"])?;
    let target = repository.join(name.trim_start_matches('/'));
    if target.exists() {
        let previous = fs::read_to_string(&target)?.trim().to_string();
        if is_oid(&previous) { git(Some(repository), ["merge-base", "--is-ancestor", &previous, oid])?; }
    }
    atomic_write(&target, &format!("{oid}\n").as_bytes(), 0o644)
}

fn repository_size(repository: &Path) -> u64 { directory_size(&repository.join("objects")) }

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0; };
    entries.flatten().map(|entry| entry.metadata().map(|metadata| metadata.len()).unwrap_or(0)).sum()
}

fn serve(mut stream: TcpStream, repository: PathBuf) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(4 * 60 * 60))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(4 * 60 * 60))).ok();
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0; 65536];
    loop {
        if read_request(&mut stream, &mut buffer, &mut chunk)?.is_none() { return Ok(()); }
        let Some(header_end) = find(buffer.as_slice(), b"\r\n\r\n") else { continue; };
        let request = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let headers_end = header_end + 4;
        buffer.drain(..headers_end);
        let headers = parse_headers(&request);
        let method = request.split_whitespace().next().unwrap_or_default();
        let path = request.split_whitespace().nth(1).unwrap_or_default();
        let length = headers.get("content-length").and_then(|value| value.parse::<usize>().ok()).unwrap_or(0);
        let body = match read_body(&mut stream, &mut buffer, &mut chunk, length)? { Some(value) => value, None => return Ok(()) };
        let response = if method == "GET" { handle_get(&repository, path) } else if method == "POST" { handle_post(&repository, path, &body) } else { Err(std::io::Error::new(ErrorKind::Other, "unknown endpoint")) };
        let (status, response_body) = match response {
            Ok(value) => value,
            Err(error) => { println!("rejected {path}: {error}"); (if method == "GET" { 404 } else { 400 }, error.to_string().into_bytes()) }
        };
        respond(&mut stream, status, &response_body)?;
    }
}

fn read_request(stream: &mut TcpStream, buffer: &mut Vec<u8>, chunk: &mut [u8]) -> std::io::Result<Option<()>> {
    while find(buffer.as_slice(), b"\r\n\r\n").is_none() {
        match stream.read(chunk) {
            Ok(0) => return Ok(None),
            Ok(count) => buffer.extend(&chunk[..count]),
            Err(error) => return Err(error),
        }
    }
    Ok(Some(()))
}

fn read_body(stream: &mut TcpStream, buffer: &mut Vec<u8>, chunk: &mut [u8], length: usize) -> std::io::Result<Option<Vec<u8>>> {
    while buffer.len() < length {
        match stream.read(chunk) {
            Ok(0) => return Ok(None),
            Ok(count) => buffer.extend(&chunk[..count]),
            Err(error) => return Err(error),
        }
    }
    let body = buffer[..length].to_vec();
    buffer.drain(..length);
    Ok(Some(body))
}

fn find(data: &[u8], target: &[u8]) -> Option<usize> { data.windows(target.len()).position(|window| window == target) }

fn parse_headers(request: &str) -> BTreeMap<String, String> {
    request.split("\r\n").skip(1).filter_map(|line| line.split_once(':')).map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string())).collect()
}

fn handle_get(repository: &Path, path: &str) -> std::io::Result<(u16, Vec<u8>)> {
    if let Some(oid) = path.strip_prefix("/objects/") {
        if !is_oid(oid) { return Err(std::io::Error::new(ErrorKind::Other, "invalid object id")); }
        let raw = inflate(&fs::read(object_path(repository, oid))?)?;
        return Ok((200, store_zlib(&raw)));
    }
    if let Some(file) = path.strip_prefix('/') { return Ok((200, fs::read(repository.join(Path::new(file)))?)); }
    Err(std::io::Error::new(ErrorKind::NotFound, format!("no file {path}")))
}

fn handle_post(repository: &Path, path: &str, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
    let response = if path == "/push" {
        if body.len() > MAX_BODY { return Err(std::io::Error::new(ErrorKind::Other, "invalid Content-Length")); }
        let count = push_objects(repository, body)?;
        format!("pushed_objects={count} repo_bytes={}", repository_size(repository))
    } else if let Some(oid) = path.strip_prefix("/objects/") {
        if !is_oid(oid) { return Err(std::io::Error::new(ErrorKind::Other, "invalid object id")); }
        store_object(repository, oid, body)?;
        format!("object {oid}")
    } else if path == "/refs/heads/master" {
        let oid = String::from_utf8_lossy(body).trim().to_string();
        if !is_oid(&oid) { return Err(std::io::Error::new(ErrorKind::Other, "invalid ref target")); }
        update_ref(repository, path, &oid)?;
        format!("master={oid} repo_bytes={}", repository_size(repository))
    } else { return Err(std::io::Error::new(ErrorKind::Other, "unknown endpoint")); };
    Ok((200, response.into_bytes()))
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let reason = match status { 200 => "OK", 400 => "Bad Request", 404 => "Not Found", _ => "Error" };
    write!(stream, "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n", body.len())?;
    stream.write_all(body)
}

struct Sha1 { state: [u32; 5], buffer: [u8; 64], buffer_length: usize, length: u64 }
impl Sha1 {
    fn new() -> Self { Self { state: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0], buffer: [0; 64], buffer_length: 0, length: 0 } }
    fn update(&mut self, mut data: &[u8]) {
        self.length += data.len() as u64;
        while !data.is_empty() {
            let take = (64 - self.buffer_length).min(data.len());
            self.buffer[self.buffer_length..self.buffer_length + take].copy_from_slice(&data[..take]);
            self.buffer_length += take;
            if self.buffer_length == 64 { self.block(); }
            data = &data[take..];
        }
    }
    fn block(&mut self) {
        let mut words = [0u32; 80];
        for index in 0..16 { words[index] = u32::from_be_bytes(self.buffer[index * 4..index * 4 + 4].try_into().unwrap()); }
        for index in 16..80 { words[index] = (words[index - 3] ^ words[index - 8] ^ words[index - 14] ^ words[index - 16]).rotate_left(1); }
        let mut state = self.state;
        for (index, word) in words.iter().enumerate() {
            let (a, b, c, d, e) = (state[0], state[1], state[2], state[3], state[4]);
            let function = match index / 20 { 0 => (b & c) | (!b & d), 1 => b ^ c ^ d, 2 => (b & c) | (b & d) | (c & d), _ => b ^ c ^ d };
            let constant = match index / 20 { 0 => 0x5a827999, 1 => 0x6ed9eba1, 2 => 0x8f1bbcdc, _ => 0xca62c1d6 };
            let value = a.rotate_left(5).wrapping_add(function).wrapping_add(e).wrapping_add(constant).wrapping_add(*word);
            state = [value, a, b.rotate_left(30), c, d];
        }
        for index in 0..5 { self.state[index] = self.state[index].wrapping_add(state[index]); }
        self.buffer_length = 0;
    }
    fn finish(mut self) -> [u8; 20] {
        let bits = self.length * 8;
        self.update(&[0x80]);
        while self.length % 64 != 56 { self.update(&[0]); }
        self.update(&bits.to_be_bytes());
        let mut output = [0; 20];
        for (index, value) in self.state.iter().enumerate() { output[index * 4..index * 4 + 4].copy_from_slice(&value.to_be_bytes()); }
        output
    }
}

fn inflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    if data.len() < 6 || data[0] != 0x78 { return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid zlib header")); }
    let mut output = Vec::new();
    let mut cursor = 2;
    while cursor < data.len() {
        if cursor + 5 > data.len() { return Err(std::io::Error::new(ErrorKind::InvalidData, "truncated deflate block")); }
        let control = data[cursor];
        let final_block = control & 1 == 1;
        let block_type = (control >> 1) & 3;
        if block_type != 0 { return Err(std::io::Error::new(ErrorKind::InvalidData, "unsupported deflate block")); }
        let length = u16::from_le_bytes([data[cursor + 1], data[cursor + 2]]) as usize;
        let complement = u16::from_le_bytes([data[cursor + 3], data[cursor + 4]]) as usize;
        cursor += 5;
        if length != (!complement & 0xffff) { return Err(std::io::Error::new(ErrorKind::InvalidData, "invalid stored block length")); }
        if cursor + length + 4 > data.len() { return Err(std::io::Error::new(ErrorKind::InvalidData, "truncated stored block")); }
        output.extend_from_slice(&data[cursor..cursor + length]);
        cursor += length;
        if final_block { break; }
    }
    if output.len() == 0 { return Err(std::io::Error::new(ErrorKind::InvalidData, "empty deflate stream")); }
    Ok(output)
}

fn store_zlib(data: &[u8]) -> Vec<u8> {
    let mut output = vec![0x78, 0x01];
    let mut offset = 0;
    loop {
        let end = (offset + 65535).min(data.len());
        let chunk = &data[offset..end];
        let length = chunk.len() as u16;
        let complement = !length;
        output.push(if end == data.len() { 1 } else { 0 });
        output.extend_from_slice(&length.to_le_bytes());
        output.extend_from_slice(&complement.to_le_bytes());
        output.extend_from_slice(chunk);
        offset = end;
        if offset == data.len() { break; }
    }
    output.extend_from_slice(&adler32(data).to_be_bytes());
    output
}

fn adler32(data: &[u8]) -> u32 {
    let (mut low, mut high) = (1u32, 0u32);
    for byte in data {
        low = (low + *byte as u32) % 65521;
        high = (high + low) % 65521;
    }
    (high << 16) | low
}
