use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct Progress {
    current: u64,
    total: u64,
    crate_name: String,
}

pub fn run(arguments: &[String]) -> io::Result<()> {
    let mut log = String::from("out/kernel-image-build.log");
    let mut width = 24;
    let mut index = 0;
    while index < arguments.len() {
        if arguments[index] == "--width" {
            index += 1;
            width = arguments
                .get(index)
                .and_then(|value| value.parse().ok())
                .unwrap_or(width);
        } else if let Some(value) = arguments[index].strip_prefix("--width=") {
            width = value.parse().unwrap_or(width);
        } else {
            log.clone_from(&arguments[index]);
        }
        index += 1;
    }

    let log_start = metadata_changed(Path::new(&log)).unwrap_or_else(now_seconds);
    let mut total_override = None;
    loop {
        let data = fs::read(&log)?;
        let progress = latest_progress(&data, total_override);
        let passed = line_exists(&data, b"KERNEL_IMAGE_BUILD_PASS");
        let failed = line_exists(&data, b"KERNEL_IMAGE_BUILD_FAIL");
        let oom = find(&data, b"pool OOM").is_some();
        if let Some(total) = progress.as_ref().map(|progress| progress.total) {
            total_override = Some(total);
        }

        let timestamp = current_timestamp()?;
        if let Some(progress) = &progress {
            let total = progress.total.max(1);
            let percent = 100.0 * progress.current as f64 / total as f64;
            let elapsed = now_seconds() - log_start;
            let elapsed = if elapsed < 1.0 { 1.0 } else { elapsed };
            let rate = progress.current as f64 / elapsed;
            let eta = if rate == 0.0 {
                "--".to_owned()
            } else {
                format!("{}s", ((total - progress.current) as f64 / rate) as i64)
            };
            println!(
                "{timestamp} {} {}/{} {:.1}% {} ETA {eta}",
                format_bar(progress.current, total, width),
                progress.current,
                total,
                percent,
                progress.crate_name
            );
        } else {
            println!("{timestamp} waiting for first crate");
        }

        if passed {
            println!("KERNEL IMAGE BUILD: PASS");
            return Ok(());
        }
        if failed || oom {
            println!("KERNEL IMAGE BUILD: FAIL");
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "kernel image build failed",
            ));
        }
        thread::sleep(Duration::from_secs(10));
    }
}

fn latest_progress(data: &[u8], total_override: Option<u64>) -> Option<Progress> {
    let pattern = b"[kernel-image-plan] ";
    let mut latest = None;
    let mut cursor = 0;
    while let Some(match_start) = find(&data[cursor..], pattern) {
        let start = cursor + match_start;
        let numbers_start = start + pattern.len();
        let current = read_number(&data[numbers_start..])?;
        let slash = numbers_start + current.to_string().len();
        if data.get(slash) != Some(&b'/') {
            cursor = numbers_start;
            continue;
        }
        let total = read_number(&data[slash + 1..])?;
        let crate_start = slash + 1 + total.to_string().len() + 1;
        let crate_name = non_space(&data[crate_start..])?;
        latest = Some(Progress {
            current,
            total: total_override.unwrap_or(total),
            crate_name,
        });
        cursor = crate_start;
    }
    latest
}

fn find(data: &[u8], needle: &[u8]) -> Option<usize> {
    data.windows(needle.len()).position(|window| window == needle)
}

fn line_exists(data: &[u8], needle: &[u8]) -> bool {
    let mut cursor = 0;
    while let Some(match_start) = find(&data[cursor..], needle) {
        let start = cursor + match_start;
        let end = start + needle.len();
        let at_start = start == 0 || data.get(start - 1) == Some(&b'\n');
        let at_end = end == data.len() || data.get(end) == Some(&b'\n');
        if at_start && at_end {
            return true;
        }
        cursor = end;
    }
    false
}

fn read_number(data: &[u8]) -> Option<u64> {
    let end = data
        .iter()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(data.len());
    std::str::from_utf8(&data[..end]).ok()?.parse().ok()
}

fn non_space(data: &[u8]) -> Option<String> {
    let end = data
        .iter()
        .position(|byte| *byte == b' ' || *byte == b'\n' || *byte == b'\r')
        .unwrap_or(data.len());
    std::str::from_utf8(&data[..end]).ok().map(str::to_owned)
}

fn format_bar(current: u64, total: u64, width: usize) -> String {
    let total = total.max(1);
    let filled = width * current as usize / total as usize;
    format!(
        "[{}{}]",
        "=".repeat(filled),
        " ".repeat(width.saturating_sub(filled))
    )
}

fn metadata_changed(path: &Path) -> Option<f64> {
    let metadata = fs::metadata(path).ok()?;
    Some(std::os::unix::fs::MetadataExt::ctime(&metadata) as f64)
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn current_timestamp() -> io::Result<String> {
    let output = Command::new("date")
        .arg("+%H:%M:%S")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(io::Error::new(io::ErrorKind::Other, "date command failed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
