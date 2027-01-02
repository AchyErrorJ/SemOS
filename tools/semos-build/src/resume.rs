use crate::fsutil;
use crate::shell;
use crate::tar;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn run(arguments: &[String]) -> io::Result<()> {
    let plan_path = value(arguments, "--plan")?;
    let mirror = PathBuf::from(value(arguments, "--mirror")?);
    let generated = PathBuf::from(value(arguments, "--generated")?);
    let output = PathBuf::from(value(arguments, "--output")?);
    let reuse_root = arguments.iter().any(|argument| argument == "--reuse-root");

    let mut artifacts = BTreeMap::new();
    if mirror.is_dir()
        && Command::new("git")
            .arg(format!("--git-dir={}", mirror.display()))
            .arg("cat-file")
            .arg("-e")
            .arg("master")
            .output()
            .map(|result| result.status.success())
            .unwrap_or(false)
    {
        let commits = Command::new("git")
            .arg(format!("--git-dir={}", mirror.display()))
            .arg("rev-list")
            .arg("--all")
            .arg("--reverse")
            .output()?;
        let commits = String::from_utf8_lossy(&commits.stdout).trim().to_owned();
        for commit in commits.lines().filter(|line| !line.is_empty()) {
            let archive = Command::new("git")
                .arg(format!("--git-dir={}", mirror.display()))
                .arg("archive")
                .arg("--format=tar")
                .arg(commit)
                .output()?;
            for entry in tar::Reader::new(&archive.stdout)? {
                let entry = entry?;
                let header = entry.header();
                if header.is_directory() {
                    continue;
                }
                let name = Path::new(header.path()).file_name();
                if name.is_some_and(|name| name.to_string_lossy().ends_with(".rlib")) {
                    let name = name.unwrap().to_string_lossy().to_string();
                    artifacts.insert(name, entry.data().to_vec());
                }
            }
        }
    }

    let mut commands = Vec::new();
    let mut checkpoint_replays = Vec::new();
    for raw in fs::read_to_string(&plan_path)?.lines() {
        let fields = shell::shlex_split(raw).map_err(|error| invalid_input(&error))?;
        if fields.first().map(String::as_str) == Some("semos-rustc") {
            let Some(stem) = artifact_name(raw) else {
                commands.push(raw.to_owned());
                continue;
            };
            let reusable = !matches!(
                stem.as_str(),
                "libkernel_core-selfdev" | "libsemantic_os_x86_64-selfdev"
            );
            if (reuse_root || reusable) && artifacts.contains_key(&format!("{stem}.rlib"))
            {
                checkpoint_replays.push(stem);
                continue;
            }
        }
        commands.push(raw.to_owned());
    }

    let mut plan = vec![String::from("sem-git clone /checkpoint 10.0.2.2:9419")];
    for stem in &checkpoint_replays {
        plan.push(format!("cp /src/checkpoint-import/{stem}.rlib /src/deps/{stem}.rlib"));
    }
    let mut remaining = 0;
    let mut committed = 0;
    for raw in commands {
        plan.push(raw.clone());
        let fields = shell::shlex_split(&raw).map_err(|error| invalid_input(&error))?;
        if fields.first().map(String::as_str) != Some("semos-rustc") {
            continue;
        }
        remaining += 1;
        let stem = artifact_name(&raw).unwrap_or_default();
        if stem != "libsemantic_os_x86_64-selfdev" {
            plan.push(format!("cp /src/deps/{stem}.rlib /checkpoint/{stem}.rlib"));
        }
        if remaining % 5 == 0 {
            committed += 1;
            plan.push(format!("sem-git commit /checkpoint --no-push checkpoint {committed}"));
        }
    }
    if remaining % 5 != 0 {
        plan.push(String::from("sem-git commit /checkpoint --no-push checkpoint final"));
    }

    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::File::create(&output)?;
    let mut archive = tar::Writer::new(std::io::BufWriter::new(file));
    let mut generated_count = 0;
    let entries: Vec<(String, Vec<u8>)> = once_plan_entries(&plan)
        .into_iter()
        .chain(generated_entries(&generated)?)
        .chain(artifact_entries(&artifacts, reuse_root))
        .collect();
    for (name, data) in entries {
        if name.starts_with("out/") {
            generated_count += 1;
        }
        archive.append(tar::Header::file(name, data.len() as u64, 0o644), &data)?;
    }
    archive.finish()?.flush()?;

    println!("checkpoint artifacts: {}", artifacts.len());
    println!("generated build files: {generated_count}");
    println!("remaining crate invocations: {remaining}");
    println!(
        "resume archive: {} ({} bytes)",
        output.display(),
        fs::metadata(&output)?.len()
    );
    Ok(())
}

fn value<'a>(arguments: &'a [String], name: &str) -> io::Result<&'a str> {
    arguments
        .iter()
        .position(|argument| argument == name)
        .and_then(|index| arguments.get(index + 1))
        .map(String::as_str)
        .or_else(|| {
            arguments
                .iter()
                .find_map(|argument| argument.strip_prefix(&format!("{name}=")))
        })
        .ok_or_else(|| invalid_input(&format!("missing {name}")))
}

fn once_plan_entries(plan: &[String]) -> Vec<(String, Vec<u8>)> {
    let mut data = plan.join("\n").into_bytes();
    data.push(b'\n');
    vec![(String::from("kernel-image-resume.plan"), data)]
}

fn generated_entries(root: &Path) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut entries = Vec::new();
    for path in fsutil::collect_files(root)? {
        let relative = fsutil::relative_path(&path, root);
        entries.push((
            format!("out/{}", relative.display()),
            fs::read(&path)?,
        ));
    }
    Ok(entries)
}

fn artifact_entries(artifacts: &BTreeMap<String, Vec<u8>>, reuse_root: bool) -> Vec<(String, Vec<u8>)> {
    artifacts
        .iter()
        .filter(|(name, _)| reuse_root || name.as_str() != "libsemantic_os_x86_64-selfdev.rlib")
        .map(|(name, data)| (format!("checkpoint-import/{name}"), data.clone()))
        .collect()
}

fn artifact_name(command: &str) -> Option<String> {
    let arguments = shell::shlex_split(command).ok()?;
    if arguments.first().map(String::as_str) != Some("semos-rustc") {
        return None;
    }
    let crate_name = argument_after(&arguments, "--crate-name")?;
    let mut extra = String::new();
    for index in 0..arguments.len().saturating_sub(1) {
        if arguments[index] == "-C" {
            if let Some(value) = arguments[index + 1].strip_prefix("extra-filename=") {
                extra = value.to_owned();
            }
        }
    }
    Some(format!("lib{crate_name}{extra}"))
}

fn argument_after(arguments: &[String], name: &str) -> Option<String> {
    arguments
        .iter()
        .position(|argument| argument == name)
        .and_then(|index| arguments.get(index + 1))
        .cloned()
}

fn invalid_input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_owned())
}
