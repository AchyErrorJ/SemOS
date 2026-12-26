use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

const LBA: u32 = 16;
const JOURNAL_LBA: u32 = 8192;
const SECTOR: usize = 512;

struct Package {
    name: &'static str,
    version: &'static str,
    kind: &'static str,
    dependencies: &'static [&'static str],
    source_file: &'static str,
    expected: &'static [u8],
    intent: &'static [u8],
}

const COWSAY_OUT: &[u8] = b" ______\n< moo! >\n ------\n        \\   ^__^\n         \\  (oo)\\_______\n            (__)\\       )\\/\\\n                ||----w |\n                ||     ||\n";
const MOTD_OUT: &[u8] = b"message of the day:\nfortune: a journaled thought survives the crash\n";
const LIGHTS_OUT: &[u8] = b"lights: manual toggle (hub intent is the real action)\n";
const LIGHTS_INTENT: &[u8] = b"patterns=lights,light|action=udp:9002:$CMD|reply=lights command sent";

fn packages() -> Vec<Package> {
    vec![
        Package { name: "fortune", version: "1.0.0", kind: "lib", dependencies: &[], source_file: "fortune.rs", expected: b"", intent: b"" },
        Package { name: "cowsay", version: "1.0.0", kind: "bin", dependencies: &[], source_file: "cowsay.rs", expected: COWSAY_OUT, intent: b"" },
        Package { name: "motd", version: "1.0.0", kind: "bin", dependencies: &["fortune"], source_file: "motd.rs", expected: MOTD_OUT, intent: b"" },
        Package { name: "lights", version: "1.0.0", kind: "bin", dependencies: &[], source_file: "lights.rs", expected: LIGHTS_OUT, intent: LIGHTS_INTENT },
    ]
}

pub fn make_registry_image(image: &Path, package_root: &Path, _repo_root: &Path) -> io::Result<()> {
    if !image.exists() {
        File::create(image)?.set_len(32 * 1024 * 1024)?;
        println!("created fresh 32 MiB disk: {}", image.display());
    }
    let package_directory = package_root.to_path_buf();
    let mut payload = b"SEMOS-REGISTRY 1\n".to_vec();
    let packages = packages();
    for package in &packages {
        let source = fs::read(package_directory.join(package.source_file))?;
        let dependencies = if package.dependencies.is_empty() {
            "-".to_owned()
        } else {
            package.dependencies.join(",")
        };
        payload.extend_from_slice(
            format!(
                "pkg {} {} kind={} deps={} bytes={} expect={} intentbytes={}\n",
                package.name,
                package.version,
                package.kind,
                dependencies,
                source.len(),
                package.expected.len(),
                package.intent.len()
            )
            .as_bytes(),
        );
        payload.extend_from_slice(&source);
        payload.extend_from_slice(package.expected);
        payload.extend_from_slice(package.intent);
    }
    payload.extend_from_slice(b"end\n");
    let mut blob = Vec::with_capacity(8 + 8 + payload.len());
    blob.extend_from_slice(b"SEMREG01");
    blob.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    blob.extend_from_slice(&payload);
    let padded_sectors = (blob.len() + SECTOR - 1) / SECTOR;
    if LBA + padded_sectors as u32 >= JOURNAL_LBA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "payload too large: would reach journal region",
        ));
    }
    let mut output = OpenOptions::new().read(true).write(true).open(image)?;
    output.seek(SeekFrom::Start(LBA as u64 * SECTOR as u64))?;
    output.write_all(&blob)?;
    output.write_all(&vec![0; padded_sectors * SECTOR - blob.len()])?;
    output.flush()?;
    println!(
        "registry: {} packages, {} payload bytes -> LBA {} ({} sectors)",
        packages.len(),
        payload.len(),
        LBA,
        padded_sectors
    );
    Ok(())
}
