extern crate alloc;
extern crate self as semos_std;

pub use std::println;

mod aot_semos {
    include!("../../../user-programs/semos-rustc/vendor-rustc-src/compiler/rustc_codegen_cranelift/src/driver/aot_semos_stubs.rs");
}

mod aot_semos_link {
    include!("../../../user-programs/semos-rustc/vendor-rustc-src/compiler/rustc_codegen_cranelift/src/driver/aot_semos_link.rs");
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        return Err(String::from(
            "usage: semos-kernel-link OUTPUT ROOT.o [DEPENDENCY.rlib ...]",
        ));
    }
    let output = &args[0];
    let root = std::fs::read(&args[1]).map_err(|error| format!("{}: {error}", args[1]))?;
    let mut archives = Vec::new();
    for path in &args[2..] {
        let bytes = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
        archives.push((path.clone(), bytes));
    }
    let elf = aot_semos_link::link_object_to_executable_at(&root, archives, 0x100_0000_0000)?;
    std::fs::write(output, &elf).map_err(|error| format!("{output}: {error}"))?;
    println!("wrote {} bytes to {}", elf.len(), output);
    Ok(())
}
