use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("semosbian-conformance-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn image(&self) -> PathBuf {
        self.0.join("state.semfs")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(image: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_semosbian"))
        .arg("--image")
        .arg(image)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn success(image: &Path, args: &[&str], input: &[u8]) -> Output {
    let output = run(image, args, input);
    assert!(
        output.status.success(),
        "command {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn semfs_survives_reopen_replay_update_and_unlink() {
    let dir = TestDir::new();
    let image = dir.image();

    let formatted = success(&image, &["format"], b"");
    assert!(String::from_utf8_lossy(&formatted.stdout).contains("mount=formatted"));

    // Interchange contract: both A/B superblocks stay at the bare-metal 4 MiB
    // boundary and point to the same 16 MiB journal region.
    let mut file = std::fs::File::open(&image).unwrap();
    let mut superblock = [0u8; 512];
    for lba in [semosbian::SEMFS_SB_LBA, semosbian::SEMFS_SB_LBA + 1] {
        file.seek(SeekFrom::Start(lba * 512)).unwrap();
        file.read_exact(&mut superblock).unwrap();
        assert_eq!(&superblock[..4], b"SFSB");
        assert_eq!(
            u64::from_le_bytes(superblock[16..24].try_into().unwrap()),
            semosbian::SEMFS_SB_LBA + 2
        );
        assert_eq!(
            u64::from_le_bytes(superblock[24..32].try_into().unwrap()),
            semosbian::JOURNAL_LOG_CAP
        );
    }

    success(&image, &["mkdir", "/notes"], b"");

    // Larger than the 256-byte inline limit: this exercises the explicit
    // kernel heap during both the initial write and journal replay.
    let original: Vec<u8> = (0..16_385).map(|index| (index % 251) as u8).collect();
    success(&image, &["write", "/notes/payload.bin"], &original);

    // Every command is a fresh process, so this read must come from replayed
    // on-disk records rather than the previous command's in-memory registry.
    let read = success(&image, &["read", "/notes/payload.bin"], b"");
    assert_eq!(read.stdout, original);
    let listed = success(&image, &["list", "/notes"], b"");
    assert_eq!(listed.stdout, b"payload.bin\n");

    let updated: Vec<u8> = (0..8_193).map(|index| (255 - index % 256) as u8).collect();
    success(&image, &["write", "/notes/payload.bin"], &updated);
    let reread = success(&image, &["read", "/notes/payload.bin"], b"");
    assert_eq!(reread.stdout, updated);

    let info = success(&image, &["info"], b"");
    let info = String::from_utf8(info.stdout).unwrap();
    assert!(info.contains("mount=mounted"), "{info}");
    assert!(info.contains("torn=false"), "{info}");
    let records: usize = info
        .lines()
        .find_map(|line| line.strip_prefix("records="))
        .unwrap()
        .parse()
        .unwrap();
    // Root, directory + parent link, file + parent link, and the content update.
    assert_eq!(records, 6, "unexpected replayed record count");

    success(&image, &["remove", "/notes/payload.bin"], b"");
    assert_eq!(success(&image, &["list", "/notes"], b"").stdout, b"");
    let missing = run(&image, &["read", "/notes/payload.bin"], b"");
    assert!(!missing.status.success());
}

#[test]
fn format_does_not_replace_an_existing_file() {
    let dir = TestDir::new();
    let image = dir.image();
    std::fs::write(&image, b"not a SemOSbian image").unwrap();

    let output = run(&image, &["format"], b"");
    assert!(!output.status.success());
    assert_eq!(std::fs::read(&image).unwrap(), b"not a SemOSbian image");
}
