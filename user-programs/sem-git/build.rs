fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let link_script = format!("{manifest_dir}/link.ld");
    println!("cargo:rerun-if-changed={link_script}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-link-arg=-T{link_script}");
    println!("cargo:rustc-link-arg=-no-pie");
}
