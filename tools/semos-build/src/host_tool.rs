use crate::net::python_repr;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn run(arguments: &[String]) -> io::Result<()> {
    let command = arguments
        .get(1)
        .ok_or_else(|| usage(arguments.first().map(String::as_str)))?;
    let command = command.as_str();
    let rest = &arguments[2..];
    match command {
        "peek" => peek(rest),
        "poke" => poke(rest),
        "extract-sector" => extract_sector(rest),
        "compare-sectors" => compare_sectors(rest),
        "fat-read-log" => fat_read_log(rest),
        "qemu-sendkeys" => qemu_sendkeys(rest),
        "udp-log" => udp_log(rest),
        "http-serve" => http_serve(rest),
        "git-mirror-size" => git_mirror_size(rest),
        "run-plan" => run_plan(rest),
        "check-paniclog" => check_paniclog(rest),
        _ => Err(usage(arguments.first().map(String::as_str))),
    }
}

fn usage(command: Option<&str>) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "usage: semos-build {} COMMAND [ARGS]",
            command.unwrap_or("COMMAND")
        ),
    )
}

fn value<'a>(arguments: &'a [String], index: usize, name: &'a str) -> io::Result<&'a str> {
    arguments
        .get(index + 1)
        .map(String::as_str)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("missing {name}")))
}

fn parse_u64(text: &str) -> io::Result<u64> {
    text.parse().map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn parse_u16(text: &str) -> io::Result<u16> {
    text.parse().map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn sector_offset(lba: u64) -> io::Result<u64> {
    lba.checked_mul(512).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("LBA {lba} is beyond a 64-bit byte offset"),
        )
    })
}

/// `hex` must contain whole bytes and is accepted with or without `0x`.
fn parse_hexbytes(text: &str) -> io::Result<Vec<u8>> {
    let hex = match text.strip_prefix("0x") {
        Some(hex) => hex,
        None => text,
    };
    if hex.len() % 2 != 0 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hex bytes must contain two hex digits per byte",
        ));
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16))
        .collect::<Result<_, _>>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_at(path: &Path, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut data = vec![0; length];
    let mut total = 0;
    while total < length {
        let read = file.read_at(&mut data[total..], offset + total as u64)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file ended before the requested byte range",
            ));
        }
        total += read;
    }
    Ok(data)
}

fn peek(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 {
        return Err(usage(None));
    }
    let offset = parse_u64(&arguments[1])?;
    let length = parse_u64(&arguments[2])? as usize;
    let data = read_at(Path::new(&arguments[0]), offset, length)?;
    println!("{}", python_repr(&data));
    Ok(())
}

fn poke(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 || !arguments[1].starts_with("--xor=") {
        return Err(usage(None));
    }
    let mask = parse_hexbytes(arguments[1].strip_prefix("--xor=").unwrap())?;
    let mut file = OpenOptions::new().read(true).write(true).open(&arguments[0])?;
    let offset = parse_u64(&arguments[2])?;
    file.seek(io::SeekFrom::Start(offset))?;
    let mut data = vec![0; mask.len()];
    file.read_exact(&mut data)?;
    for (byte, mask) in data.iter_mut().zip(mask) {
        *byte ^= mask;
    }
    file.seek(io::SeekFrom::Start(offset))?;
    file.write_all(&data)?;
    Ok(())
}

fn extract_sector(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 4 {
        return Err(usage(None));
    }
    let lba = parse_u64(&arguments[1])?;
    let length = parse_u64(&arguments[2])? as usize;
    let output = Path::new(&arguments[3]);
    let data = read_at(Path::new(&arguments[0]), sector_offset(lba)?, length)?;
    std::fs::write(output, &data)?;
    println!(
        "extracted {} bytes from LBA {} -> {}",
        data.len(),
        lba,
        output.display()
    );
    Ok(())
}

fn parse_lba_list(text: &str) -> io::Result<Vec<u64>> {
    let mut lbas = Vec::new();
    for lba in text.split(|character| character == ' ' || character == ',') {
        if lba.is_empty() {
            continue;
        }
        lbas.push(parse_u64(lba)?);
    }
    if lbas.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "at least one LBA required",
        ));
    }
    Ok(lbas)
}

fn compare_sectors(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 {
        return Err(usage(None));
    }
    let disk = Path::new(&arguments[0]);
    let lbas = parse_lba_list(&arguments[1])?;
    let expected = std::fs::read(&arguments[2])?;
    if expected.len() < lbas.len() * 512 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected file is shorter than the selected sectors",
        ));
    }
    let mut actual = Vec::new();
    for lba in &lbas {
        actual.extend(read_at(disk, sector_offset(*lba)?, 512)?);
    }
    if actual != expected[..actual.len()] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sectors differ from the expected bytes",
        ));
    }
    println!("sectors verified");
    Ok(())
}

fn fat_read_log(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 1 {
        return Err(usage(None));
    }
    let path = Path::new(&arguments[0]);
    let sectors_per_cluster = read_at(path, 13, 1)?[0] as u64;
    let reserved = u16::from_le_bytes(read_at(path, 14, 2)?.try_into().unwrap()) as u64;
    let fat_count = read_at(path, 16, 1)?[0] as u64;
    let fat_size = u32::from_le_bytes(read_at(path, 36, 4)?.try_into().unwrap()) as u64;
    let data_start = (reserved + fat_count * fat_size) * 512;
    let cluster_offset = data_start + sectors_per_cluster * 512;
    let header = read_at(path, cluster_offset, 512)?;
    let record = read_at(path, cluster_offset + 512, 160)?;
    println!("header: {}", python_repr(&header[..80]));
    println!("record1: {}", python_repr(&record));
    Ok(())
}

fn qemu_sendkeys(arguments: &[String]) -> io::Result<()> {
    if arguments.len() < 2 {
        return Err(usage(None));
    }
    let socket_path = &arguments[0];
    let mut blank = [0; 4096];
    for key in &arguments[1..] {
        let mut stream = UnixStream::connect(socket_path)?;
        stream.read_exact(&mut blank)?;
        stream.write_all(format!("sendkey {key}\n").as_bytes())?;
        stream.flush()?;
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

fn udp_log(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 {
        return Err(usage(None));
    }
    let port = parse_u16(&arguments[0])?;
    let output = Path::new(&arguments[1]);
    let seconds = parse_u64(&arguments[2])?;
    let socket = UdpSocket::bind(("0.0.0.0", port))?;
    socket.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut output = OpenOptions::new().create(true).append(true).open(output)?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut buffer = [0; 65535];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buffer) {
            Ok((length, _)) => output.write_all(&buffer[..length])?,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn check_paniclog(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 1 {
        return Err(usage(None));
    }
    let path = Path::new(&arguments[0]);
    let length = std::fs::metadata(path)?.len();
    let offset = length.checked_sub(130 * 512).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "disk is shorter than the paniclog area",
        )
    })?;
    let header = read_at(path, offset, 512)?;
    if &header[..8] != b"PANICLOG" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected paniclog header {}", python_repr(&header[..16])),
        ));
    }
    if !header.windows(29).any(|window| window == b"SEMOS_DELIBERATE_TRIAL_PANIC") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "deliberate panic reason is missing",
        ));
    }
    println!("host PANICLOG header and reason verified");
    Ok(())
}

fn git_mirror_size(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 1 {
        return Err(usage(None));
    }
    let objects = Path::new(&arguments[0]).join("objects");
    println!("mirror_repo_bytes {}", directory_size(&objects)?);
    Ok(())
}

fn directory_size(path: &Path) -> io::Result<u64> {
    if !path.is_dir() {
        return Ok(0);
    }
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let path = entry?.path();
        if path.is_dir() {
            total += directory_size(&path)?;
        } else if path.is_file() {
            total += std::fs::metadata(path)?.len();
        }
    }
    Ok(total)
}

fn http_serve(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 {
        return Err(usage(None));
    }
    let port = parse_u16(&arguments[0])?;
    let directory = PathBuf::from(&arguments[1]);
    let path = arguments[2].to_owned();
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            continue;
        };
        let directory = directory.clone();
        let requested_path = path.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = http_session(stream, directory, &requested_path);
        });
    }
    Ok(())
}

fn http_session(mut stream: TcpStream, directory: PathBuf, path: &str) -> io::Result<()> {
    let mut buffer = [0; 4096];
    let read = stream.read(&mut buffer)?;
    let request = String::from_utf8_lossy(&buffer[..read]);
    if !request.starts_with("GET ") {
        respond_http(&mut stream, 405, b"Method not allowed")?;
        return Ok(());
    }
    let request_path = request.split_whitespace().nth(1).unwrap_or("/");
    let request_path = request_path.split('?').next().unwrap_or_default().trim();
    let served_path = if request_path == "/" {
        directory.join(path)
    } else {
        directory.join(request_path.trim_start_matches('/'))
    };
    match std::fs::read(served_path) {
        Ok(data) => respond_http(&mut stream, 200, &data),
        Err(_) => respond_http(&mut stream, 404, b"Not found"),
    }
}

fn respond_http(stream: &mut TcpStream, status: u16, body: &[u8]) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    stream.write_all(format!("HTTP/1.0 {status} {reason}\r\n").as_bytes())?;
    stream.write_all(b"content-type: application/octet-stream\r\n")?;
    if status == 200 {
        stream.write_all(format!("content-length: {}\r\n", body.len()).as_bytes())?;
    }
    stream.write_all(b"connection: close\r\n\r\n")?;
    stream.write_all(body)
}

fn run_plan(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 4 {
        return Err(usage(None));
    }
    let plan = Path::new(&arguments[0]);
    let root = Path::new(&arguments[1]);
    let image_mode = arguments[2] == "image";
    let output = Path::new(&arguments[3]);
    let mut log = File::create(output)?;
    let sysroot = Path::new("user-programs/rustc-host/sysroot-test/target/x86_64-unknown-none/release/deps");
    let compiler = "user-programs/rustc-host/target/x86_64-unknown-linux-gnu/release/rustc-host";
    let mut environment_variables = std::collections::BTreeMap::new();
    for raw in std::fs::read_to_string(plan)?.split('\n') {
        if raw.is_empty() {
            continue;
        }
        let arguments = crate::shell::shlex_split(raw)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if arguments[0] == "echo" {
            writeln!(log, "{raw}")?;
            continue;
        }
        if arguments[0] == "env" {
            if let Some((name, value)) = arguments[1].split_once('=') {
                environment_variables.insert(name.to_owned(), mapped(value, root, sysroot));
            }
            continue;
        } else if arguments[0] != "semos-rustc" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, raw.to_string()));
        }
        let mut command = Command::new(compiler);
        command
            .env("RUSTC_BOOTSTRAP", "1")
            .arg("--extern")
            .arg(format!("core={}", sysroot.join("libcore-53344cc650ffcdf9.rmeta").display()))
            .arg("--extern")
            .arg(format!("compiler_builtins={}", sysroot.join("libcompiler_builtins-fb74582bf62b1baa.rmeta").display()))
            .arg("--extern")
            .arg(format!("alloc={}", sysroot.join("liballoc-custom.rmeta").display()))
            .arg("-L")
            .arg(format!("dependency={}", sysroot.display()))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for entry in &environment_variables {
            command.env(entry.0, entry.1);
        }
        for argument in &arguments[1..] {
            command.arg(mapped(argument, root, sysroot));
        }
        let output = command.output()?;
        log.write_all(&output.stdout)?;
        log.write_all(&output.stderr)?;
        if !output.status.success() {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("command failed: {raw}"),
            ));
        }
    }
    writeln!(
        log,
        "HOST KERNEL {} PLAN PASS",
        if image_mode { "IMAGE" } else { "CORE" }
    )?;
    Ok(())
}

fn mapped(value: &str, root: &Path, sysroot: &Path) -> String {
    if let Some(suffix) = value.strip_prefix("/src/") {
        root.join(suffix).to_string_lossy().into_owned()
    } else if let Some(suffix) = value.strip_prefix("/sysroot/") {
        sysroot.join(suffix).to_string_lossy().into_owned()
    } else if let Some((name, value)) = value.split_once('=') {
        format!("{name}={}", mapped(value, root, sysroot))
    } else {
        value.to_owned()
    }
}
