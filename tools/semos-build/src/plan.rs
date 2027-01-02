use crate::ar;
use crate::fsutil::{collect_files, normalized_path, relative_path, repo_root};
use crate::shell::shlex_join;
use crate::source::{image_assets, macro_prelude_source, no_proc_macro_source};
use crate::tar::{Header, Writer};
use std::os::unix::fs::PermissionsExt;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

const SYSROOT_CRATES: [&str; 3] = ["core", "alloc", "compiler_builtins"];
pub const ENV_KEYS: [&str; 11] = [
    "OUT_DIR",
    "CARGO_CRATE_NAME",
    "CARGO_MANIFEST_DIR",
    "CARGO_MANIFEST_PATH",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_PKG_NAME",
    "CARGO_PKG_VERSION",
    "CARGO_PKG_VERSION_MAJOR",
    "CARGO_PKG_VERSION_MINOR",
    "CARGO_PKG_VERSION_PATCH",
    "CARGO_PKG_VERSION_PRE",
];

#[derive(Debug)]
pub struct Invocation {
    pub crate_name: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub source: PathBuf,
    pub package: PathBuf,
    pub package_name: String,
}

pub struct PlanOptions {
    pub image_mode: bool,
    pub root: String,
}

pub fn build_plan_log(work: &Path, log: &Path, project: &Path, image_mode: bool) -> io::Result<()> {
    if work.exists() {
        fs::remove_dir_all(work)?;
    }
    let file = File::create(log)?;
    let mut command = Command::new("cargo");
    command
        .arg("-Zbuild-std=core,alloc,compiler_builtins")
        .arg("build")
        .arg("--release")
        .arg("--target")
        .arg("x86_64-unknown-none")
        .arg("-vv");
    if image_mode {
        command.arg("--features").arg("autocompile");
    }
    let status = command
        .current_dir(project)
        .stdout(file.try_clone()?)
        .stderr(file)
        .env_remove("RUSTFLAGS")
        .env("RUSTFLAGS", "--cfg curve25519_dalek_backend=\"serial\" --cfg polyval_force_soft")
        .env("CARGO_TARGET_DIR", work)
        .status()?;
    if !status.success() {
        return Err(io::Error::new(io::ErrorKind::Other, "cargo build failed"));
    }
    Ok(())
}

pub fn parse_invocations(log: &Path, project: &Path) -> io::Result<Vec<Invocation>> {
    let text = fs::read_to_string(log)?;
    let mut invocations = Vec::new();
    for line in text.lines() {
        let Some(command_start) = line.find("/bin/rustc ") else {
            continue;
        };
        let arguments = crate::shell::shlex_split(
            line[command_start + "/bin/rustc ".len()..].trim_end_matches('`'),
        )
        .map_err(|error| invalid_plan(error.as_str()))?;
        if !arguments.contains(&String::from("--crate-name"))
            || !arguments.contains(&String::from("--target"))
        {
            continue;
        }
        let target_index = arguments
            .iter()
            .position(|arg| arg == "--target")
            .expect("target argument");
        if arguments.get(target_index + 1).map(String::as_str) != Some("x86_64-unknown-none") {
            continue;
        }
        let crate_index = arguments
            .iter()
            .position(|arg| arg == "--crate-name")
            .expect("crate-name argument");
        let crate_name = arguments[crate_index + 1].clone();
        if matches!(crate_name.as_str(), "core" | "alloc" | "compiler_builtins") {
            continue;
        }
        let source_argument = arguments
            .iter()
            .find(|arg| arg.ends_with(".rs"))
            .ok_or_else(|| invalid_plan("rustc source is missing"))?;
        let mut source = PathBuf::from(source_argument);
        if source.is_relative() {
            source = project.join(source);
        }
        let package = source
            .ancestors()
            .find(|path| path.join("Cargo.toml").is_file())
            .ok_or_else(|| invalid_plan("could not locate package"))?
            .to_path_buf();
        let package_name = package
            .file_name()
            .ok_or_else(|| invalid_plan("package has no name"))?
            .to_string_lossy()
            .into_owned();
        let mut invocation = Invocation {
            crate_name,
            args: arguments,
            env: BTreeMap::new(),
            source,
            package_name,
            package,
        };
        for key in ENV_KEYS {
            if let Some(start) = find_value(line, key) {
                let mut end = start;
                while end < line.len() && !line.as_bytes()[end].is_ascii_whitespace() {
                    end += 1;
                }
                let mapping = &line[start..end];
                let value = mapping
                    .get(key.len() + 1..)
                    .unwrap_or_default()
                    .trim_matches(['\'', '"'])
                    .to_owned();
                invocation.env.insert(key.to_owned(), value);
            }
        }
        if let Some(manifest_dir) = invocation.env.get("CARGO_MANIFEST_DIR").cloned() {
            invocation.package = PathBuf::from(manifest_dir);
            let directory_name = invocation
                .package
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
            let registry_root = home_registry();
            if registry_root.as_ref().is_some_and(|root| invocation.package.starts_with(root)) {
                if let (Some(package), Some(version)) = (
                    invocation.env.get("CARGO_PKG_NAME"),
                    invocation.env.get("CARGO_PKG_VERSION"),
                ) {
                    invocation.package_name = format!("{package}-{version}");
                }
            } else if let Some(name) = directory_name {
                invocation.package_name = name;
            }
        } else {
            invocation.env.insert(
                "CARGO_MANIFEST_DIR".to_owned(),
                invocation.package.to_string_lossy().into_owned(),
            );
        }
        invocations.push(invocation);
    }
    let last_matches = invocations
        .last()
        .map(|inv| inv.crate_name == "kernel_core" || inv.crate_name == "semantic_os_x86_64")
        .unwrap_or(false);
    if !last_matches {
        return Err(invalid_plan("build plan does not end in expected crate"));
    }
    Ok(invocations)
}

fn rust_values(line: &str) -> Option<()> {
    line.find("CONFIG values")
        .or_else(|| line.find("system values"))
        .map(|_| ())
}

fn find_value(line: &str, probe: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(found) = line[start..].find(probe) {
        let position = start + found;
        let before = line[..position].bytes().next_back();
        let after = line[position + probe.len()..].bytes().next();
        let boundary_before = before.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_');
        let boundary_after = after == Some(b'=');
        if boundary_before && boundary_after {
            return Some(position);
        }
        start = position + 1;
        if start >= line.len() {
            break;
        }
    }
    None
}

pub fn generate_plan(invocations: &[Invocation], options: &PlanOptions) -> (String, String, String) {
    let mut lines = Vec::new();
    let plan_name = if options.image_mode { "kernel-image" } else { "kernel-core" };
    for (index, invocation) in invocations.iter().enumerate() {
        lines.push(format!(
            "echo [{plan_name}-plan] {}/{} {}",
            index + 1,
            invocations.len(),
            invocation.crate_name
        ));
        let mut environment = invocation.env.clone();
        if options.image_mode && invocation.crate_name == "semantic_os_x86_64" {
            for key in ["SEMOS_BUILD_TAG", "SEMOS_BUILD_DATE", "SEMOS_RUSTC_VERSION", "SEMOS_NETLOG_TARGET"] {
                if let Ok(value) = std::env::var(key) {
                    environment.insert(key.to_string(), value);
                }
            }
        }
        for (key, value) in &environment {
            let mapped_value = match key.as_str() {
                "OUT_DIR" => map_out(invocation, options),
                "CARGO_MANIFEST_DIR" => map_package(invocation, options),
                "CARGO_MANIFEST_PATH" => format!("{}/Cargo.toml", map_package(invocation, options)),
                _ => value.clone(),
            };
            lines.push(shlex_join(&["env", &format!("{key}={mapped_value}")]));
        }
        lines.push(rustc_command(invocation, options));
    }
    let plan_name_pass = if options.image_mode {
        "KERNEL_IMAGE_BUILD_PASS"
    } else {
        "KERNEL_CORE_BUILD_PASS"
    };
    lines.push(format!("echo {plan_name_pass}"));

    let mut export_lines = Vec::new();
    let mut final_rlib_name = None;
    for invocation in invocations {
        let extension = if options.image_mode { "rlib" } else { "rmeta" };
        let filename = format!("{}.{extension}", artifact_stem(invocation));
        export_lines.push(shlex_join(&[
            "cp",
            &format!("{}/deps/{filename}", options.root),
            &format!("/tmp/{filename}"),
        ]));
        final_rlib_name = Some(format!("{}.rlib", artifact_stem(invocation)));
    }
    if !options.image_mode {
        if let Some(rlib_name) = final_rlib_name {
            export_lines.push(shlex_join(&[
                "cp",
                &format!("{}/deps/{rlib_name}", options.root),
                &format!("/tmp/{rlib_name}"),
            ]));
        }
    }
    export_lines.push(format!("echo ok > /tmp/{plan_name}-export.ok"));

    (
        lines.join("\n") + "\n",
        export_lines.join("\n") + "\n",
        format!("{plan_name_pass}\n"),
    )
}

pub fn rustc_command(invocation: &Invocation, options: &PlanOptions) -> String {
    let mut output = vec![String::from("semos-rustc")];
    let args = &invocation.args;
    let project = if options.image_mode {
        repo_root().join("kernel-x86_64")
    } else {
        repo_root().join("kernel-core")
    };
    let mut index = 0;
    while index < args.len() {
        let argument = &args[index];
        if argument.ends_with(".rs") {
            output.push(mapped_source(invocation, options, &project));
            index += 1;
        } else if argument.starts_with("--edition=") {
            output.push(argument.clone());
            index += 1;
        } else if argument.starts_with("--emit=") {
            output.push(String::from("--emit=metadata,link"));
            index += 1;
        } else if argument.starts_with("--error-format=") || argument.starts_with("--json=") {
            index += 1;
        } else if matches!(
            argument.as_str(),
            "--error-format" | "--json"
        ) {
            index += 2;
        } else if matches!(
            argument.as_str(),
            "--extern"
                | "--crate-type"
                | "-L"
                | "--out-dir"
                | "--emit"
                | "--edition"
                | "-C"
                | "-Z"
        ) && index + 1 < args.len() {
            let value = &args[index + 1];
            index += 2;
            if argument == "-Z" {
                continue;
            }
            if argument == "--edition" {
                output.push(argument.clone());
                output.push(value.clone());
            } else if argument == "--crate-type" {
                output.push(argument.clone());
                if options.image_mode && invocation.crate_name == "semantic_os_x86_64" {
                    output.push(String::from("lib"));
                } else {
                    output.push(value.clone());
                }
            } else if argument == "--extern" {
                if let Some(extern_value) = extern_value(value, invocation, options) {
                    output.push(argument.clone());
                    output.push(extern_value);
                }
            } else if argument == "-L" {
                output.push(argument.clone());
                output.push(format!("dependency={}/deps", options.root));
            } else if argument == "--out-dir" {
                output.push(argument.clone());
                output.push(format!("{}/deps", options.root));
            } else if argument == "--emit" {
                output.push(argument.clone());
                output.push(String::from("metadata,link"));
            } else if argument == "-C"
                && value.starts_with("extra-filename=")
                && ["kernel_core", "semantic_os_x86_64"]
                    .contains(&invocation.crate_name.as_str())
            {
                output.push(argument.clone());
                output.push(String::from("extra-filename=-selfdev"));
            } else if options.image_mode && argument == "-C" && value == "lto" {
                continue;
            } else if options.image_mode
                && invocation.crate_name == "semantic_os_x86_64"
                && argument == "-C"
                && value.starts_with("debuginfo=")
            {
                output.push(argument.clone());
                output.push(String::from("debuginfo=0"));
            } else if argument == "-C"
                && (value.starts_with("opt-level=") || value == "linker-plugin-lto")
            {
                if value.starts_with("opt-level=") {
                    output.push(argument.clone());
                    output.push(String::from("opt-level=0"));
                }
            } else {
                output.push(argument.clone());
                output.push(value.clone());
            }
        } else if argument == "-Z" || argument == "--edition" {
            unreachable!("handled two-token argument")
        } else {
            output.push(argument.clone());
            index += 1;
        }
    }
    if !output.iter().any(|argument| argument == "polyval_force_soft") {
        output.push(String::from("--cfg"));
        output.push(String::from("polyval_force_soft"));
    }
    shlex_join(&output)
}

fn extern_value(value: &str, invocation: &Invocation, options: &PlanOptions) -> Option<String> {
    if value.starts_with("noprelude:") {
        return None;
    }
    let (name, path) = value.split_once('=')?;
    if options.image_mode
        && invocation.crate_name == "x86_64"
        && ["dep_const_fn", "rustversion"].contains(&name)
    {
        return None;
    }
    let crate_name = if name == "ecdsa_core" {
        name.rsplit_once("_core").map(|(prefix, _)| prefix)?
    } else {
        name
    };
    if SYSROOT_CRATES.contains(&crate_name) {
        return None;
    }
    Some(format!("{name}={}", mapped_artifact(path, options)))
}

fn mapped_artifact(value: &str, options: &PlanOptions) -> String {
    let mut name = Path::new(value)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| value.to_owned());
    if let Some(stem) = name.strip_suffix(".rlib") {
        name = format!("{stem}.rmeta");
    }
    if options.image_mode && name.starts_with("libkernel_core-") {
        name = String::from("libkernel_core-selfdev.rmeta");
    }
    if name.starts_with("libcompiler_builtins-") {
        return format!("/sysroot/{name}");
    }
    format!("{}/deps/{name}", options.root)
}

fn artifact_stem(invocation: &Invocation) -> String {
    let mut extra = String::new();
    for index in 0..invocation.args.len().saturating_sub(1) {
        if invocation.args[index] == "-C" {
            if let Some(value) = invocation.args[index + 1].strip_prefix("extra-filename=") {
                extra = value.to_owned();
            }
        }
    }
    let extra = if ["kernel_core", "semantic_os_x86_64"].contains(&invocation.crate_name.as_str()) {
        String::from("-selfdev")
    } else {
        extra
    };
    format!("lib{}{extra}", invocation.crate_name)
}

pub fn make_runtime_archive(deps: &Path, output: &Path, repo: &Path) -> io::Result<(String, String)> {
    let root_archive = deps.join("libsemantic_os_x86_64-selfdev.rlib");
    if !root_archive.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing {}", root_archive.display()),
        ));
    }
    let mut command = vec![
        String::from("semos-kernel-link"),
        String::from("/tmp/semantic-os-x86_64-onbox"),
        String::from("/src/deps/libsemantic_os_x86_64-selfdev.rlib"),
    ];
    let mut assembly_files = Vec::new();
    for path in collect_files(deps)? {
        if path.extension().is_some_and(|extension| extension != "rlib") {
            continue;
        }
        let archive = ar::read(&path)?;
        if path != root_archive {
            command.push(format!("/src/deps/{}", path.file_name().unwrap().to_string_lossy()));
        }
        for name in archive.names() {
            if !name.ends_with(".asm.o") {
                continue;
            }
            let arcname = format!(
                "runtime-import/asm/{:03}-{}.o",
                assembly_files.len(),
                path.file_stem().unwrap().to_string_lossy()
            );
            assembly_files.push((arcname.clone(), archive.read_member(name).unwrap().to_vec()));
            command.push(format!("/src/{arcname}"));
        }
    }
    let plan = (shlex_join(&command) + "\n").into_bytes();
    if !output.parent().unwrap().exists() {
        fs::create_dir_all(output.parent().unwrap())?;
    }
    let file = File::create(output)?;
    let mut archive = Writer::new(BufWriter::new(file));
    archive.append(Header::file("kernel-image-link.plan", plan.len() as u64, 0o644), &plan)?;
    for (name, data) in &assembly_files {
        archive.append(Header::file(name, data.len() as u64, 0o644), data)?;
    }
    archive.finish()?.flush()?;
    let _ = repo;
    Ok((
        format!("assembly objects: {}", assembly_files.len()),
        format!("link plan arguments: {}", command.len()),
    ))
}

pub fn write_kernel_archive(
    archive_path: &Path,
    plan_path: &Path,
    export_path: &Path,
    invocations: &[Invocation],
    options: &PlanOptions,
) -> io::Result<()> {
    let file = File::create(archive_path)?;
    let mut archive = Writer::new(BufWriter::new(file));
    let mut packages: Vec<(PathBuf, PathBuf)> = Vec::new();
    for invocation in invocations {
        let package_path = invocation.package.clone();
        if packages
            .iter()
            .any(|(known_package, _)| known_package == &invocation.package)
        {
            continue;
        }
        packages.push((package_path.clone(), invocation.package.clone()));
        for path in collect_files(&package_path)? {
            let relative = relative_path(&path, &package_path);
            if relative
                .components()
                .next()
                .map(|component| component.as_os_str() == "target" || component.as_os_str() == ".git")
                .unwrap_or(true)
            {
                continue;
            }
            let arcname = if options.image_mode {
                let package_name = format!(
                    "{}/{}",
                    map_package(invocation, options),
                    relative.display()
                );
                package_name
                    .trim_start_matches(&format!("{}/", options.root))
                    .to_string()
            } else {
                format!("registry/{}/{}", invocation.package_name, relative.display())
            };
            if options.image_mode && invocation.package_name == "x86_64-0.15.4" && path.extension().is_some_and(|extension| extension == "rs") {
                let source = no_proc_macro_source(&fs::read_to_string(&path)?);
                archive.append(Header::file(arcname, source.len() as u64, 0o644), &source)?;
            } else if path == invocation.source {
                    let source = macro_prelude_source(&fs::read_to_string(&path)?);
                archive.append(Header::file(arcname, source.len() as u64, 0o644), &source)?;
            } else {
                let data = fs::read(&path)?;
                let mode = fs::metadata(&path)?.permissions().mode() & 0o7777;
                archive.append(Header::file(arcname, data.len() as u64, mode), &data)?;
            }
        }
        if let Some(value) = env_value(invocation, "OUT_DIR") {
            let out_dir = PathBuf::from(value);
            if out_dir.is_dir() {
                for path in collect_files(&out_dir)? {
                    let relative = relative_path(&path, &out_dir);
                    let arcname = format!("out/{}/{}", invocation.package_name, relative.display());
                    let data = fs::read(&path)?;
                    let mode = fs::metadata(&path)?.permissions().mode() & 0o7777;
                    archive.append(Header::file(arcname, data.len() as u64, mode), &data)?;
                }
            }
        }
    }
    if options.image_mode {
        let normalized_repo = normalized_path(&repo_root());
        for asset in image_assets_in_package(&repo_root().join("kernel-x86_64").join("src"), &normalized_repo) {
            let asset = &asset;
            let data = fs::read(&asset)?;
            let arcname = relative_path(&asset, &normalized_path(&repo_root()))
                .display()
                .to_string();
            let mode = fs::metadata(&asset)?.permissions().mode() & 0o7777;
            archive.append(Header::file(arcname, data.len() as u64, mode), &data)?;
        }
    }
    for directory in ["deps", "out"] {
        archive.append(Header::directory(directory, 0o755), &[])?;
    }
    let plan = fs::read(plan_path)?;
    let archive_plan_name = if options.image_mode { "kernel-image.plan" } else { "kernel-core.plan" };
    let plan_mode = fs::metadata(plan_path)?.permissions().mode() & 0o7777;
    archive.append(Header::file(archive_plan_name, plan.len() as u64, plan_mode), &plan)?;
    let export = fs::read(export_path)?;
    let export_name = if options.image_mode {
        "kernel-image-export.plan"
    } else {
        "kernel-core-export.plan"
    };
    let export_mode = fs::metadata(export_path)?.permissions().mode() & 0o7777;
    archive.append(Header::file(export_name, export.len() as u64, export_mode), &export)?;
    archive.finish()?.flush()?;
    Ok(())
}

fn env_value(invocation: &Invocation, key: &str) -> Option<String> {
    invocation.env.get(key).cloned()
}

fn map_package(invocation: &Invocation, options: &PlanOptions) -> String {
    let repo = repo_root();
    if options.image_mode {
        if let Ok(relative) = invocation.package.strip_prefix(&repo) {
            if let Some(first) = relative.components().next() {
                let first = first.as_os_str().to_string_lossy();
                if first == "kernel-x86_64" || first == "tools" {
                    return format!("{}/{}", options.root, relative.display());
                }
            }
        }
    }
    format!("{}/registry/{}", options.root, invocation.package_name)
}

fn map_out(invocation: &Invocation, options: &PlanOptions) -> String {
    format!("{}/out/{}", options.root, invocation.package_name)
}

fn mapped_source(invocation: &Invocation, options: &PlanOptions, project: &Path) -> String {
    if let Ok(relative) = invocation.source.strip_prefix(&invocation.package) {
        format!(
            "{}/{}",
            map_package(invocation, options),
            relative.display()
        )
    } else if let Ok(relative) = invocation.source.strip_prefix(project) {
        format!("{}/kernel-core/{}", options.root, relative.display())
    } else {
        invocation.source.to_string_lossy().into_owned()
    }
}

fn image_assets_in_package(source_root: &Path, repo: &Path) -> Vec<PathBuf> {
    let mut assets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if let Ok(files) = collect_files(source_root) {
        for path in files {
            if path.extension().is_some_and(|extension| extension != "rs") {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&path) {
                for asset in image_assets(&text) {
                    let asset_path = path.parent().unwrap().join(asset);
                    let asset_path = normalized_path(&asset_path);
                    if seen.insert(asset_path.clone()) && asset_path.is_file() && asset_path.strip_prefix(repo).is_ok() {
                        assets.push(asset_path);
                    }
                }
            }
        }
    }
    assets
}

fn invalid_plan(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn home_registry() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| {
        let mut path = PathBuf::from(home);
        path.push(".cargo/registry/src");
        path
    })
}
