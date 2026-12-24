use semosbian::{validate_size_mib, MountInfo, Runtime, DEFAULT_IMAGE_SIZE};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;

const USAGE: &str = "Usage:\n  semosbian --image IMAGE format [--size-mib N]\n  semosbian --image IMAGE info\n  semosbian --image IMAGE mkdir PATH\n  semosbian --image IMAGE write PATH [TEXT]\n  semosbian --image IMAGE read PATH\n  semosbian --image IMAGE list [PATH]\n  semosbian --image IMAGE remove PATH\n\nwrite reads raw bytes from stdin when TEXT is omitted; read writes raw bytes to stdout.";

fn main() {
    if let Err(error) = run() {
        eprintln!("semosbian: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    match args.next().as_deref() {
        Some(flag) if flag == "--image" => {}
        _ => return Err(USAGE.into()),
    }
    let image = PathBuf::from(next(&mut args, "missing IMAGE")?);
    let command = next(&mut args, "missing command")?
        .into_string()
        .map_err(|_| USAGE)?;

    match command.as_str() {
        "format" => {
            let size = match args.next() {
                None => DEFAULT_IMAGE_SIZE,
                Some(flag) if flag == "--size-mib" => {
                    let value = next(&mut args, "missing --size-mib value")?
                        .into_string()
                        .map_err(|_| USAGE)?;
                    validate_size_mib(value.parse()?)?
                }
                _ => return Err(USAGE.into()),
            };
            finish_args(args)?;
            print_info(&Runtime::format(image, size)?);
        }
        "info" => {
            finish_args(args)?;
            print_info(&Runtime::open(image)?);
        }
        "mkdir" => {
            let path = path_arg(next(&mut args, "missing PATH")?)?;
            finish_args(args)?;
            let runtime = Runtime::open(image)?;
            runtime.mkdir(&path)?;
            runtime.flush()?;
        }
        "write" => {
            let path = path_arg(next(&mut args, "missing PATH")?)?;
            let content = match args.next() {
                Some(text) => {
                    let text = text.into_string().map_err(|_| USAGE)?;
                    finish_args(args)?;
                    text.into_bytes()
                }
                None => {
                    let mut content = Vec::new();
                    io::stdin().read_to_end(&mut content)?;
                    content
                }
            };
            let runtime = Runtime::open(image)?;
            runtime.write_file(&path, &content)?;
            runtime.flush()?;
        }
        "read" => {
            let path = path_arg(next(&mut args, "missing PATH")?)?;
            finish_args(args)?;
            let content = Runtime::open(image)?.read_file(&path)?;
            io::stdout().lock().write_all(&content)?;
        }
        "list" => {
            let path = match args.next() {
                Some(path) => path_arg(path)?,
                None => "/".to_owned(),
            };
            finish_args(args)?;
            for name in Runtime::open(image)?.list(&path)? {
                println!("{name}");
            }
        }
        "remove" => {
            let path = path_arg(next(&mut args, "missing PATH")?)?;
            finish_args(args)?;
            let runtime = Runtime::open(image)?;
            runtime.remove(&path)?;
            runtime.flush()?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn next(
    args: &mut impl Iterator<Item = OsString>,
    message: &'static str,
) -> Result<OsString, io::Error> {
    args.next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, message))
}

fn path_arg(path: OsString) -> Result<String, io::Error> {
    path.into_string().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "SemFS paths must be valid UTF-8",
        )
    })
}

fn finish_args(mut args: impl Iterator<Item = OsString>) -> Result<(), io::Error> {
    if args.next().is_some() {
        Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE))
    } else {
        Ok(())
    }
}

fn print_info(runtime: &Runtime) {
    println!("image_bytes={}", runtime.image_bytes());
    println!("block_count={}", runtime.block_count());
    println!("journal_lba={}", semosbian::SEMFS_SB_LBA + 2);
    println!("journal_sectors={}", runtime.journal_sectors());
    match runtime.mount_info() {
        MountInfo::Formatted => {
            println!("mount=formatted");
            println!("records=0");
            println!("torn=false");
        }
        MountInfo::Mounted { records, torn } => {
            println!("mount=mounted");
            println!("records={records}");
            println!("torn={torn}");
        }
    }
}
