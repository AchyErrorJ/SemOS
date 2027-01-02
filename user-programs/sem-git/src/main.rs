#![no_std]
#![no_main]

use sem_git_core::{
    commit_object, decode_loose, encode_loose, hash_object, hex, object_bytes,
    parse_commit, parse_hex, tree_entries, Commit, ObjectId,
};
use semos_std::arch::{
    syscall0, syscall1, syscall3, syscall4, SYS_CLOSE, SYS_OPEN, SYS_READDIR, SYS_TIME,
};
use semos_std::io::{Read, Write};
use semos_std::net::TcpStream;
use semos_std::string::String;
use semos_std::vec::Vec;
use semos_std::{env, format, fs, main, println, process};

const REF: &str = "refs/heads/master";
const EMPTY_QUEUE: &[u8] = b"empty\n";

main!(fn main() {
    let args = env::args();
    let status = match run(&args) {
        Ok(()) => 0,
        Err(error) => {
            println!("sem-git: {}", error);
            1
        }
    };
    process::exit(status);
});

fn run(args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        usage();
        return Err("missing command".into());
    }
    match args[1].as_str() {
        "init" if args.len() == 3 => init(&args[2]),
        "clone" if args.len() == 4 => clone(&args[2], &args[3]),
        "hash-object" if args.len() == 4 => {
            let payload = read(&args[3])?;
            let id = write_object(&args[2], "blob", &payload)?;
            println!("{}", hex(&id));
            Ok(())
        }
        "write-tree" if args.len() == 3 => {
            let id = write_tree(&args[2], &args[2], true)?;
            println!("{}", hex(&id));
            Ok(())
        }
        "commit" if args.len() >= 4 => {
            let (push_after, first) = if args[3] == "--no-push" { (false, 4) } else { (true, 3) };
            if first >= args.len() {
                return Err("commit message must be nonempty".into());
            }
            let mut message = String::new();
            for (index, word) in args[first..].iter().enumerate() {
                if index != 0 { message.push(' '); }
                message.push_str(word);
            }
            commit(&args[2], &message, push_after)
        }
        "log" if args.len() == 3 => log(&args[2]),
        "remote" if args.len() == 4 => write(&remote_path(&args[2]), args[3].as_bytes()),
        "push" if args.len() == 3 => push(&args[2]),
        "status" if args.len() == 3 => status(&args[2]),
        _ => {
            usage();
            Err("invalid arguments".into())
        }
    }
}

fn usage() {
    println!("usage:");
    println!("  sem-git init REPO");
    println!("  sem-git clone REPO HOST:PORT");
    println!("  sem-git hash-object REPO FILE");
    println!("  sem-git write-tree REPO");
    println!("  sem-git commit REPO [--no-push] MESSAGE");
    println!("  sem-git log REPO");
    println!("  sem-git remote REPO HOST:PORT");
    println!("  sem-git push REPO");
    println!("  sem-git status REPO");
}

fn read(path: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|_| format!("cannot read {}", path))
}

fn write(path: &str, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes).map_err(|_| format!("cannot write {}", path))
}

fn mkdir(path: &str) -> Result<(), String> {
    let _ = fs::create_dir(path);
    match fs::stat(path) {
        Some(stat) if stat.is_dir() => Ok(()),
        _ => Err(format!("cannot create directory {}", path)),
    }
}

fn join(parent: &str, child: &str) -> String {
    if parent.ends_with('/') {
        format!("{}{}", parent, child)
    } else {
        format!("{}/{}", parent, child)
    }
}

fn git_path(repo: &str, relative: &str) -> String {
    join(&join(repo, ".git"), relative)
}

fn remote_path(repo: &str) -> String {
    git_path(repo, "remote")
}

fn ref_path(repo: &str) -> String {
    git_path(repo, REF)
}

fn outgoing_path(repo: &str) -> String {
    git_path(repo, "outgoing")
}

fn object_path(repo: &str, id: &ObjectId) -> String {
    let text = hex(id);
    git_path(repo, &format!("objects/{}/{}", &text[..2], &text[2..]))
}

fn init(repo: &str) -> Result<(), String> {
    for path in [
        String::from(repo),
        join(repo, ".git"),
        git_path(repo, "objects"),
        git_path(repo, "refs"),
        git_path(repo, "refs/heads"),
    ] {
        mkdir(&path)?;
    }
    if fs::stat(&git_path(repo, "HEAD")).is_none() {
        write(&git_path(repo, "HEAD"), b"ref: refs/heads/master\n")?;
    }
    if fs::stat(&outgoing_path(repo)).is_none() {
        write(&outgoing_path(repo), EMPTY_QUEUE)?;
    }
    println!("initialized SemOS Git repository in {}/.git", repo);
    Ok(())
}

fn split_object(raw: &[u8]) -> Result<(&str, &[u8]), String> {
    let zero = raw.iter().position(|&b| b == 0).ok_or("object header has no NUL")?;
    let header = core::str::from_utf8(&raw[..zero]).map_err(|_| "object header is not UTF-8")?;
    let (kind, len) = header.split_once(' ').ok_or("malformed object header")?;
    let declared: usize = len.parse().map_err(|_| "invalid object length")?;
    let payload = &raw[zero + 1..];
    if payload.len() != declared || !matches!(kind, "blob" | "tree" | "commit") {
        return Err("object type/length mismatch".into());
    }
    Ok((kind, payload))
}

fn store_raw(repo: &str, raw: &[u8]) -> Result<ObjectId, String> {
    let (kind, payload) = split_object(raw)?;
    let id = hash_object(kind, payload);
    let path = object_path(repo, &id);
    if fs::stat(&path).is_some() {
        return Ok(id);
    }
    let text = hex(&id);
    mkdir(&git_path(repo, &format!("objects/{}", &text[..2])))?;
    write(&path, &encode_loose(raw))?;
    Ok(id)
}

fn write_object(repo: &str, kind: &str, payload: &[u8]) -> Result<ObjectId, String> {
    store_raw(repo, &object_bytes(kind, payload))
}

fn read_raw(repo: &str, id: &ObjectId) -> Result<Vec<u8>, String> {
    let path = object_path(repo, id);
    let stream = read(&path)?;
    let raw = decode_loose(&stream).ok_or_else(|| format!("invalid loose object {}", hex(id)))?;
    let (kind, payload) = split_object(&raw)?;
    if hash_object(kind, payload) != *id {
        return Err(format!("object hash mismatch {}", hex(id)));
    }
    Ok(raw)
}

fn read_names(path: &str) -> Result<Vec<String>, String> {
    const O_DIRECTORY: u64 = 1 << 1;
    let fd = unsafe { syscall3(SYS_OPEN, path.as_ptr() as u64, path.len() as u64, O_DIRECTORY) };
    if fd == u64::MAX {
        return Err(format!("cannot open directory {}", path));
    }
    let mut names = Vec::new();
    let mut index = 0u64;
    loop {
        let mut buffer = [0u8; 256];
        let n = unsafe {
            syscall4(SYS_READDIR, fd, index, buffer.as_mut_ptr() as u64, buffer.len() as u64)
        };
        if n == 0 || n == u64::MAX {
            break;
        }
        if let Ok(name) = core::str::from_utf8(&buffer[..n as usize]) {
            if name != "." && name != ".." {
                names.push(String::from(name));
            }
        }
        index += 1;
    }
    unsafe { syscall1(SYS_CLOSE, fd) };
    names.sort();
    Ok(names)
}

#[derive(Clone)]
struct Entry {
    name: String,
    directory: bool,
    id: ObjectId,
}

fn write_tree(repo: &str, directory: &str, root: bool) -> Result<ObjectId, String> {
    let mut entries = Vec::new();
    for name in read_names(directory)? {
        if root && name == ".git" {
            continue;
        }
        let path = join(directory, &name);
        let stat = fs::stat(&path).ok_or_else(|| format!("cannot stat {}", path))?;
        let directory = stat.is_dir();
        let id = if directory {
            write_tree(repo, &path, false)?
        } else {
            write_object(repo, "blob", &read(&path)?)?
        };
        entries.push(Entry { name, directory, id });
    }
    entries.sort_by(|a, b| {
        let mut ak = a.name.clone();
        let mut bk = b.name.clone();
        if a.directory { ak.push('/'); }
        if b.directory { bk.push('/'); }
        ak.cmp(&bk)
    });
    let mut payload = Vec::new();
    for entry in entries {
        payload.extend_from_slice(if entry.directory { b"40000 " } else { b"100644 " });
        payload.extend_from_slice(entry.name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&entry.id);
    }
    write_object(repo, "tree", &payload)
}

fn head(repo: &str) -> Result<Option<ObjectId>, String> {
    let path = ref_path(repo);
    if fs::stat(&path).is_none() {
        return Ok(None);
    }
    let text = read(&path)?;
    let text = core::str::from_utf8(&text).map_err(|_| "HEAD ref is not UTF-8")?;
    parse_hex(text.trim()).map(Some).ok_or_else(|| "HEAD ref is malformed".into())
}

fn append_outgoing(repo: &str, id: &ObjectId) -> Result<(), String> {
    let path = outgoing_path(repo);
    let mut queue = if fs::stat(&path).is_some() { read(&path)? } else { Vec::new() };
    if queue.is_empty() || queue.as_slice() == EMPTY_QUEUE {
        queue.clear();
    }
    queue.extend_from_slice(hex(id).as_bytes());
    queue.push(b'\n');
    write(&path, &queue)
}

fn commit(repo: &str, message: &str, push_after: bool) -> Result<(), String> {
    if message.is_empty() || message.contains('\0') {
        return Err("commit message must be nonempty and contain no NUL".into());
    }
    let tree = write_tree(repo, repo, true)?;
    let parent = head(repo)?;
    let raw = commit_object(&tree, parent.as_ref(), message);
    let id = store_raw(repo, &raw)?;
    write(&ref_path(repo), format!("{}\n", hex(&id)).as_bytes())?;
    append_outgoing(repo, &id)?;
    println!("{} {}", hex(&id), message);
    if push_after && fs::stat(&remote_path(repo)).is_some() {
        if let Err(error) = push(repo) {
            println!("push deferred: {}", error);
        }
    }
    Ok(())
}

fn commit_message(raw: &[u8]) -> String {
    let Ok(text) = core::str::from_utf8(raw) else {
        return String::new();
    };
    text.split("\n\n").nth(1).unwrap_or("").trim().into()
}

fn log(repo: &str) -> Result<(), String> {
    let mut current = head(repo)?;
    let mut count = 0usize;
    while let Some(id) = current {
        if count >= 1024 {
            return Err("history exceeds 1024 commits".into());
        }
        let raw = read_raw(repo, &id)?;
        let parsed = parse_commit(&raw).ok_or("invalid commit object")?;
        println!("commit {}", hex(&id));
        println!("    {}", commit_message(&raw));
        current = parsed.parent;
        count += 1;
    }
    if count == 0 {
        println!("no commits");
    }
    Ok(())
}

fn status(repo: &str) -> Result<(), String> {
    match head(repo)? {
        Some(id) => println!("HEAD {}", hex(&id)),
        None => println!("HEAD unborn"),
    }
    let queue = if fs::stat(&outgoing_path(repo)).is_some() {
        read(&outgoing_path(repo))?
    } else {
        Vec::new()
    };
    let pending = if queue.is_empty() || queue.as_slice() == EMPTY_QUEUE {
        0
    } else {
        queue.iter().filter(|&&b| b == b'\n').count()
    };
    println!("outgoing {}", pending);
    Ok(())
}

fn get(host: &str, port: u16, path: &str) -> Result<(u16, Vec<u8>), String> {
    let mut stream = TcpStream::connect(host, port).map_err(|_| "TCP connect failed")?;
    let header = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        path, host
    );
    stream.write_all(header.as_bytes()).map_err(|_| "HTTP header write failed")?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).map_err(|_| "HTTP response read failed")?;
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("invalid mirror response")?;
    let status = core::str::from_utf8(&response[..header_end])
        .ok()
        .and_then(|text| text.lines().next())
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or("mirror response has no status")?;
    Ok((status, response[header_end + 4..].to_vec()))
}

fn fetch_object(repo: &str, host: &str, port: u16, id: &ObjectId) -> Result<usize, String> {
    if fs::stat(&object_path(repo, id)).is_some() {
        return Ok(0);
    }
    let text = hex(id);
    let (status, loose) = get(host, port, &format!("/objects/{}", text))?;
    if status != 200 {
        return Err(format!("mirror object {} returned HTTP {}", text, status));
    }
    let raw = decode_loose(&loose).ok_or("mirror object is not a supported loose object")?;
    let zero = raw.iter().position(|&byte| byte == 0).ok_or("invalid mirror object")?;
    let header = core::str::from_utf8(&raw[..zero]).map_err(|_| "invalid mirror object header")?;
    let (kind, _) = header.split_once(' ').ok_or("invalid mirror object kind")?;
    if hash_object(kind, &raw[zero + 1..]) != *id {
        return Err("mirror object hash mismatch".into());
    }
    mkdir(&git_path(repo, &format!("objects/{}", &text[..2])))?;
    write(&object_path(repo, id), &loose)?;
    let mut fetched = 1;
    if let Some(Commit { tree, parent }) = parse_commit(&raw) {
        fetched += fetch_object(repo, host, port, &tree)?;
        if let Some(parent) = parent {
            fetched += fetch_object(repo, host, port, &parent)?;
        }
    } else if let Some(entries) = tree_entries(&raw) {
        for entry in entries {
            fetched += fetch_object(repo, host, port, &entry.id)?;
        }
    }
    Ok(fetched)
}

fn clone(repo: &str, hostport: &str) -> Result<(), String> {
    let (host, port) = hostport.rsplit_once(':').ok_or("remote must be HOST:PORT")?;
    let port = port.parse().map_err(|_| "remote port is invalid")?;
    init(repo)?;
    write(&remote_path(repo), hostport.as_bytes())?;
    let (status, body) = get(host, port, "/refs/heads/master")?;
    if status == 404 {
        println!("remote mirror is empty");
        return Ok(());
    }
    if status != 200 {
        return Err(format!("mirror HEAD returned HTTP {}", status));
    }
    let text = core::str::from_utf8(&body).map_err(|_| "mirror HEAD is not UTF-8")?;
    let tip = parse_hex(text.trim()).ok_or("mirror HEAD is malformed")?;
    let fetched = fetch_object(repo, host, port, &tip)?;
    write(&ref_path(repo), format!("{}\n", hex(&tip)).as_bytes())?;
    println!("cloned {} objects", fetched);
    Ok(())
}

fn gather(repo: &str, id: &ObjectId, ids: &mut Vec<ObjectId>) -> Result<(), String> {
    if ids.contains(id) {
        return Ok(());
    }
    ids.push(*id);
    let raw = read_raw(repo, id)?;
    if let Some(Commit { tree, parent }) = parse_commit(&raw) {
        gather(repo, &tree, ids)?;
        if let Some(parent) = parent {
            gather(repo, &parent, ids)?;
        }
    } else if let Some(entries) = tree_entries(&raw) {
        for entry in entries {
            gather(repo, &entry.id, ids)?;
        }
    }
    Ok(())
}

fn remote(repo: &str) -> Result<(String, u16), String> {
    let bytes = read(&remote_path(repo))?;
    let text = core::str::from_utf8(&bytes).map_err(|_| "remote is not UTF-8")?.trim();
    let (host, port) = text.rsplit_once(':').ok_or("remote must be HOST:PORT")?;
    let port = port.parse().map_err(|_| "remote port is invalid")?;
    Ok((host.into(), port))
}

fn post(host: &str, port: u16, path: &str, body: &[u8]) -> Result<(), String> {
    let mut stream = TcpStream::connect(host, port).map_err(|_| "TCP connect failed")?;
    let header = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        path, host, body.len()
    );
    stream.write_all(header.as_bytes()).map_err(|_| "HTTP header write failed")?;
    stream.write_all(body).map_err(|_| "HTTP body write failed")?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).map_err(|_| "HTTP response read failed")?;
    if response.starts_with(b"HTTP/1.1 200") || response.starts_with(b"HTTP/1.0 200") {
        Ok(())
    } else {
        let first = response.split(|&b| b == b'\n').next().unwrap_or(&[]);
        Err(format!("mirror rejected object: {}", String::from_utf8_lossy(first)))
    }
}

fn push(repo: &str) -> Result<(), String> {
    let Some(tip) = head(repo)? else {
        return Err("no commit to push".into());
    };
    let queue = read(&outgoing_path(repo))?;
    let queue = core::str::from_utf8(&queue).map_err(|_| "outgoing queue is not UTF-8")?;
    if queue.trim().is_empty() || queue.trim() == "empty" {
        println!("push up to date");
        return Ok(());
    }
    let (host, port) = remote(repo)?;
    let mut ids = Vec::new();
    for line in queue.lines() {
        let id = parse_hex(line).ok_or("outgoing queue has a malformed commit")?;
        gather(repo, &id, &mut ids)?;
    }
    let started = unsafe { syscall0(SYS_TIME) };
    let mut object_bytes = 0usize;
    for id in &ids {
        let loose = read(&object_path(repo, id))?;
        let path = format!("/objects/{}", hex(id));
        post(&host, port, &path, &loose)?;
        object_bytes += loose.len();
    }
    post(&host, port, "/refs/heads/master", hex(&tip).as_bytes())?;
    write(&outgoing_path(repo), EMPTY_QUEUE)?;
    let elapsed = unsafe { syscall0(SYS_TIME) }.wrapping_sub(started);
    println!(
        "pushed {} objects, {} payload bytes in {} ms",
        ids.len(), object_bytes, elapsed.saturating_mul(1000) / 62
    );
    Ok(())
}
