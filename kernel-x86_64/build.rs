use std::env;
use std::process::Command;

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn git_stdout(args: &[&str]) -> Option<String> {
    command_stdout("git", args)
}

fn git_build_tag() -> String {
    let hash = git_stdout(&["rev-parse", "--short=12", "HEAD"])
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    if dirty { format!("{hash}-dirty") } else { hash }
}

fn rust_toolchain_version() -> String {
    if let Ok(toolchain_toml) = std::fs::read_to_string("rust-toolchain.toml") {
        for line in toolchain_toml.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("channel") {
                if let Some((_, value)) = rest.split_once('=') {
                    return value.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    if let Ok(toolchain) = env::var("RUSTUP_TOOLCHAIN") {
        if !toolchain.trim().is_empty() {
            return toolchain;
        }
    }
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    command_stdout(&rustc, &["--version"]).unwrap_or_else(|| "unknown".to_string())
}

fn main() {
    println!("cargo:rerun-if-env-changed=SEMOS_BUILD_TAG");
    println!("cargo:rerun-if-env-changed=SEMOS_BUILD_DATE");
    println!("cargo:rerun-if-env-changed=SEMOS_SOURCE_TEST_HASH");
    println!("cargo:rerun-if-env-changed=SEMOS_NETLOG_TARGET");
    let tag = env::var("SEMOS_BUILD_TAG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(git_build_tag);
    let date = env::var("SEMOS_BUILD_DATE").unwrap_or_else(|_| "reproducible".to_string());
    let rustc = rust_toolchain_version();

    println!("cargo:rustc-env=SEMOS_BUILD_TAG={tag}");
    println!("cargo:rustc-env=SEMOS_BUILD_DATE={date}");
    println!("cargo:rustc-env=SEMOS_RUSTC_VERSION={rustc}");

    println!("cargo:rerun-if-env-changed=KIMI_API_KEY");
    println!("cargo:rerun-if-env-changed=KIMI_BASE_URL");
    println!("cargo:rerun-if-env-changed=KIMI_MODEL");
    println!("cargo:rerun-if-env-changed=ANTHROPIC_KEY");
    println!("cargo:rerun-if-env-changed=ANTHROPIC_BASE_URL");
    println!("cargo:rerun-if-env-changed=ANTHROPIC_MODEL");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=rust-toolchain.toml");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../kernel-core/Cargo.toml");
    println!("cargo:rerun-if-changed=../kernel-core/src");
    if let Some(git_dir) = git_stdout(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={git_dir}/HEAD");
        println!("cargo:rerun-if-changed={git_dir}/index");
    } else {
        println!("cargo:rerun-if-changed=../.git/HEAD");
        println!("cargo:rerun-if-changed=../.git/index");
    }
}
