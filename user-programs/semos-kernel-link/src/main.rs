#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use semos_std::{fs, println};

mod aot_semos {
    include!("../../../user-programs/semos-rustc/vendor-rustc-src/compiler/rustc_codegen_cranelift/src/driver/aot_semos_stubs.rs");
}

mod aot_semos_link {
    include!("../../../user-programs/semos-rustc/vendor-rustc-src/compiler/rustc_codegen_cranelift/src/driver/aot_semos_link.rs");
}

fn run() -> Result<(), String> {
    let args: Vec<String> = semos_std::env::args().into_iter().skip(1).collect();
    if args.len() < 2 {
        return Err(String::from(
            "usage: semos-kernel-link OUTPUT ROOT.rlib [DEPENDENCY.rlib ...]",
        ));
    }
    let output = &args[0];
    println!("[kernel-link] reading {} input archives", args.len() - 1);
    let root = fs::read(&args[1]).map_err(|error| alloc::format!("{}: {:?}", args[1], error))?;
    println!("[kernel-link] root loaded: {} bytes", root.len());
    let mut archives = Vec::new();
    for (index, path) in args[2..].iter().enumerate() {
        if path == &args[1] {
            continue;
        }
        let bytes = fs::read(path).map_err(|error| alloc::format!("{}: {:?}", path, error))?;
        println!("[kernel-link] input {}: {} ({} bytes)", index + 1, path, bytes.len());
        archives.push((path.clone(), bytes));
    }
    println!("[kernel-link] linking {} archives", archives.len() + 1);
    let elf = aot_semos_link::link_object_to_executable_at(&root, archives, 0x100_0000_0000)?;
    println!("[kernel-link] output ready: {} bytes", elf.len());
    fs::write(output, &elf).map_err(|error| alloc::format!("{}: {:?}", output, error))?;
    println!("wrote {} bytes to {}", elf.len(), output);
    Ok(())
}

semos_std::main!(fn main() {
    if let Err(error) = run() {
        println!("semos-kernel-link: {}", error);
        semos_std::process::exit(1);
    }
});
