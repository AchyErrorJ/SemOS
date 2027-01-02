mod ar;
mod disk;
mod fat;
mod fsutil;
mod git_mirror;
mod hub;
mod host_tool;
mod net;
mod m22b;
mod plan;
mod progress;
mod registry;
mod resume;
mod shell;
mod source;
mod sysroot;
mod tar;

use plan::PlanOptions;
use std::path::{Path, PathBuf};
use std::process::exit;

fn main() {
    if let Err(error) = run() {
        eprintln!("semos-build: {error}");
        exit(1);
    }
}

fn run() -> std::io::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("make-rebuild-disk") => {
            let disk = arguments
                .get(1)
                .ok_or_else(|| usage("make-rebuild-disk DISK"))?;
            disk::make_rebuild_disk(Path::new(disk), None)
        }
        Some("make-kernel-core-plan") => make_kernel_plan(&arguments, false),
        Some("make-kernel-image-plan") => make_kernel_plan(&arguments, true),
        Some("make-kernel-image-runtime") => make_runtime(&arguments),
        Some("kernel-image-progress") => progress::run(&arguments[1..]),
        Some("make-kernel-image-resume") => resume::run(&arguments[1..]),
        Some("make-registry-image") => {
            let image = arguments
                .get(1)
                .ok_or_else(|| usage("make-registry-image DISK"))?;
            let repo = std::env::current_dir()?;
            let package_root = repo
                .join("user-programs")
                .join("semos-rustc")
                .join("test-sources")
                .join("pkg");
            let _ = repo;
            registry::make_registry_image(Path::new(image), &package_root, &repo)
        }
        Some("pack-sysroot-blob") => {
            let output = arguments
                .get(1)
                .ok_or_else(|| usage("pack-sysroot-blob OUTPUT [NAME=FILE...]"))?;
            sysroot::pack_sysroot_blob(Path::new(output), &arguments[2..])?;
            Ok(())
        }
        Some("make-fat-image") => make_fat_image(&arguments),
        Some("extract-semos-uefi") => m22b::extract_uefi(&arguments),
        Some("make-m22b-image") => m22b::make_image(&arguments),
        Some("write-m22b-dropzone") => m22b::write_dropzone(&arguments),
        Some("netlisten-host") => net::netlisten_host(),
        Some("hub-shim") => hub::hub_shim(),
        Some("git-mirror-server") => git_mirror::git_mirror_server(&arguments[1..]),
        Some("raw") => host_tool::run(&arguments),
        Some("help" | "--help") => {
            println!("usage: semos-build COMMAND [OPTIONS]");
            Ok(())
        }
        _ => Err(usage("semos-build COMMAND [OPTIONS]")),
    }
}

fn make_kernel_plan(arguments: &[String], image_mode: bool) -> std::io::Result<()> {
    let mut skip_cargo = false;
    let mut root = String::from("/src");
    let mut custom_plan = None;
    let mut custom_archive = None;
    let mut argument_index = 1;
    while let Some(argument) = arguments.get(argument_index) {
        let argument = argument.as_str();
        let mut pending_value = 0;
        if argument == "--skip-cargo" {
            skip_cargo = true;
        } else if argument == "--root" {
            pending_value = 1;
        } else if argument == "--plan" {
            pending_value = 2;
        } else if argument == "--archive" {
            pending_value = 3;
        } else if let Some(value) = argument.strip_prefix("--root=") {
            root = value.to_owned();
        } else if let Some(value) = argument.strip_prefix("--plan=") {
            custom_plan = Some(PathBuf::from(value));
        } else if let Some(value) = argument.strip_prefix("--archive=") {
            custom_archive = Some(PathBuf::from(value));
        }
        if pending_value != 0 {
            argument_index += 1;
            let value = arguments
                .get(argument_index)
                .map(String::as_str)
                .ok_or_else(|| usage("--root VALUE --plan VALUE --archive VALUE"))?;
            match pending_value {
                1 => root = value.to_owned(),
                2 => custom_plan = Some(PathBuf::from(value)),
                3 => custom_archive = Some(PathBuf::from(value)),
                _ => unreachable!(),
            }
        }
        argument_index += 1;
    }

    let repo = std::env::current_dir()?;
    let out_dir = repo.join("out");
    let work = PathBuf::from(if image_mode {
        "/tmp/semos-kernel-image-serial-plan"
    } else {
        "/tmp/semos-kernel-serial-plan"
    });
    let log = PathBuf::from(if image_mode {
        "/tmp/semos-kernel-image-serial-plan.log"
    } else {
        "/tmp/semos-kernel-serial-plan.log"
    });
    let project = if image_mode {
        repo.join("kernel-x86_64")
    } else {
        repo.join("kernel-core")
    };
    if !skip_cargo {
        plan::build_plan_log(&work, &log, &project, image_mode)?;
    }

    let invocations = plan::parse_invocations(&log, &project)?;
    let options = PlanOptions { image_mode, root };
    let (plan, export, _) = plan::generate_plan(&invocations, &options);
    let plan_name = if image_mode { "kernel-image" } else { "kernel-core" };
    let plan_path = custom_plan.unwrap_or_else(|| out_dir.join(format!("{plan_name}.plan")));
    if let Some(parent) = plan_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&plan_path, plan)?;
    let export_path = plan_path.with_file_name(format!("{plan_name}-export.plan"));
    std::fs::write(&export_path, export)?;

    let archive_path = custom_archive
        .unwrap_or_else(|| out_dir.join(format!("semos-{plan_name}-source.tar")));
    if let Some(parent) = archive_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    plan::write_kernel_archive(
        &archive_path,
        &plan_path,
        &export_path,
        &invocations,
        &options,
    )?;
    println!("planned {} crates", invocations.len());
    println!(
        "archive: {} ({} bytes)",
        archive_path.display(),
        std::fs::metadata(&archive_path)?.len()
    );
    println!("plan: {}", plan_path.display());
    Ok(())
}

fn make_runtime(arguments: &[String]) -> std::io::Result<()> {
    let mut deps = None;
    let mut output = None;
    for argument in arguments.iter().skip(1) {
        if let Some(value) = argument.strip_prefix("--deps=") {
            deps = Some(PathBuf::from(value));
        } else if let Some(value) = argument.strip_prefix("--output=") {
            output = Some(PathBuf::from(value));
        }
    }
    let deps = deps.ok_or_else(|| usage("--deps=DEPS --output=OUTPUT"))?;
    let output = output.ok_or_else(|| usage("--deps=DEPS --output=OUTPUT"))?;
    let repo = std::env::current_dir()?;
    let (assembly, arguments) = plan::make_runtime_archive(&deps, &output, &repo)?;
    println!("{assembly}");
    println!("{arguments}");
    println!(
        "runtime archive: {} ({} bytes)",
        output.display(),
        std::fs::metadata(&output)?.len()
    );
    Ok(())
}

fn usage(text: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("usage: {text}"))
}

fn make_fat_image(arguments: &[String]) -> std::io::Result<()> {
    let mut lfn_mode = false;
    let mut positional = Vec::new();
    for argument in arguments.iter().skip(1) {
        if argument == "--lfn" {
            lfn_mode = true;
        } else {
            positional.push(argument);
        }
    }
    if positional.len() < 2 {
        return Err(usage("make-fat-image OUTPUT SOURCE [NAME] [--lfn]"));
    }
    let output = PathBuf::from(&positional[0]);
    let source = PathBuf::from(&positional[1]);
    let fat_name = positional.get(2).map(|value| value.as_str());
    fat::make_fat_image(&output, &source, fat_name, lfn_mode)
}
