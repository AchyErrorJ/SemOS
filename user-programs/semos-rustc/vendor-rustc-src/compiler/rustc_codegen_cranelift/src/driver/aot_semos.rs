//! SemOS-native AOT driver — Phase 5b iter 4 real codegen.
//!
//! Replaces upstream `driver::aot` (host-only: heavy `std::fs` /
//! `std::process::Command` / `std::thread::Builder` / jobserver use
//! plus the dropped `back::link` subsystem) with a single-task,
//! single-CGU driver that:
//!
//! 1. Builds one `ObjectModule` via the existing `make_module`-style
//!    plumbing (cranelift-object + cg_clif's `build_isa`).
//! 2. Walks `tcx.collect_and_partition_mono_items().codegen_units`
//!    and lowers every `MonoItem::Fn` via cg_clif's
//!    `base::codegen_fn` + `base::compile_fn`.
//! 3. Lowers every `MonoItem::Static` via `constant::codegen_static`.
//! 4. Generates the allocator shim and the `main` entry wrapper.
//! 5. Links the object with required members of the disk-staged sysroot and
//!    writes the resulting executable through `semos_std::fs::write`.
//!
//! Debug info (DWARF), global asm (no external assembler), incremental cache
//! work products, and multi-CGU parallelism remain outside this driver's scope.

use alloc::boxed::Box;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use cranelift_codegen::Context;
use cranelift_codegen::ir::Function;
use cranelift_module::default_libcall_names;
use cranelift_object::{ObjectBuilder, ObjectModule};
use rustc_codegen_ssa::{CodegenResults, CrateInfo};
use rustc_data_structures::fx::FxIndexMap;
use rustc_middle::dep_graph::{WorkProduct, WorkProductId};
use rustc_middle::mir::mono::MonoItem;
use rustc_middle::ty::TyCtxt;
use rustc_session::Session;
use rustc_session::config::{OutputFilenames, OutputType};

use crate::debuginfo::TypeDebugContext;
use crate::unwind_module::UnwindModule;

/// Opaque handle returned by `codegen_crate` and consumed by
/// `join_codegen`. Real codegen happens entirely inside `run_aot`;
/// `join` just unpacks the result.
pub(crate) struct OngoingCodegen {
    crate_info: CrateInfo,
}

impl OngoingCodegen {
    pub(crate) fn join(
        self,
        _sess: &Session,
        _outputs: &OutputFilenames,
    ) -> (CodegenResults, FxIndexMap<WorkProductId, WorkProduct>) {
        // The real machine code went to the SemOS VFS inside run_aot.
        // CodegenResults.modules is the rustc-driver-tracked list of
        // produced object files; we don't track them through the rustc
        // pipeline because semos-rustc emits the final ELF directly
        // (no separate object → link step).
        let results = CodegenResults {
            modules: Vec::new(),
            allocator_module: None,
            crate_info: self.crate_info,
        };
        let work_products = FxIndexMap::default();
        (results, work_products)
    }
}

/// SemOS-target entry that replaces `cg_clif::driver::aot::run_aot`.
pub(crate) fn run_aot(tcx: TyCtxt<'_>) -> Box<OngoingCodegen> {
    semos_std::println!("[aot_semos] run_aot reached — codegen starting");
    let isa = crate::build_isa(tcx.sess, false);
    let builder = match ObjectBuilder::new(
        isa,
        String::from("semos_rustc_output"),
        default_libcall_names(),
    ) {
        Ok(b) => b,
        Err(_) => tcx.dcx().fatal("aot_semos: ObjectBuilder::new failed"),
    };
    let mut module: UnwindModule<ObjectModule> = UnwindModule::new(ObjectModule::new(builder), true);

    let cgus = tcx.collect_and_partition_mono_items(()).codegen_units;
    for cgu in cgus.iter() {
        let mono_items = cgu.items_in_deterministic_order(tcx);
        super::predefine_mono_items(tcx, &mut module, &mono_items);

        let mut type_dbg = TypeDebugContext::default();
        let mut ctx = Context::new();
        let mut global_asm = String::new();
        let mut codegened: Vec<crate::base::CodegenedFunction> = Vec::new();

        for (mono_item, _data) in &mono_items {
            match mono_item {
                MonoItem::Fn(instance) => {
                    let f = crate::base::codegen_fn(
                        tcx,
                        cgu.name(),
                        None,
                        &mut type_dbg,
                        Function::new(),
                        &mut module,
                        *instance,
                    );
                    codegened.push(f);
                }
                MonoItem::Static(def_id) => {
                    let _ = crate::constant::codegen_static(tcx, &mut module, *def_id);
                }
                MonoItem::GlobalAsm(_item_id) => {}
            }
        }

        for f in codegened {
            crate::base::compile_fn(
                &tcx.prof,
                tcx.output_filenames(()),
                false,
                &mut ctx,
                &mut module,
                None,
                &mut global_asm,
                f,
            );
        }
    }

    crate::allocator::codegen(tcx, &mut module);
    crate::main_shim::maybe_create_entry_wrapper(tcx, &mut module, false, true);

    let product = module.finish();
    let rel_bytes = match product.object.write() {
        Ok(b) => b,
        Err(e) => tcx
            .dcx()
            .fatal(alloc::format!("aot_semos: ObjectProduct::write failed: {:?}", e)),
    };
    use rustc_session::config::OutFileName;
    let target_cpu = tcx
        .sess
        .opts
        .cg
        .target_cpu
        .clone()
        .unwrap_or_else(|| tcx.sess.target.cpu.to_string());
    let crate_info = CrateInfo::new(tcx, target_cpu);
    let is_rlib = tcx.crate_types().contains(&rustc_session::config::CrateType::Rlib);
    let (artifact, artifact_kind) = if is_rlib {
        let metadata = match tcx.output_filenames(()).path(OutputType::Metadata) {
            OutFileName::Real(path) => semos_std::fs::read(path.as_str()).unwrap_or_else(|_| {
                tcx.dcx().fatal("aot_semos: rlib output requires --emit=metadata,link")
            }),
            OutFileName::Stdout => tcx.dcx().fatal("aot_semos: metadata stdout is not supported"),
        };
        (make_rlib(&rel_bytes, &metadata), "rlib")
    } else {
        let mut extra_archives = Vec::new();
        let rlib_paths = crate_info
            .used_crate_source
            .items()
            .filter_map(|(_, source)| source.rlib.as_ref())
            .into_sorted_stable_ord();
        for path in rlib_paths {
            let name = path.as_str();
            if !name.starts_with("/sysroot/") {
                let bytes = semos_std::fs::read(name).unwrap_or_else(|_| {
                    tcx.dcx().fatal(alloc::format!("aot_semos: cannot read extern {}", name))
                });
                extra_archives.push((name.to_string(), bytes));
            }
        }
        let elf = match super::aot_semos_link::link_object_to_executable(&rel_bytes, extra_archives) {
            Ok(b) => b,
            Err(e) => tcx.dcx().fatal(alloc::format!("aot_semos: link failed: {}", e)),
        };
        (elf, "ELF")
    };

    let out_file_name = if is_rlib {
        if let Some(output) = tcx.output_filenames(()).single_output_file.clone() {
            output
        } else {
            match tcx.output_filenames(()).path(OutputType::Exe) {
                OutFileName::Real(mut path) => {
                    let crate_name = tcx.crate_name(rustc_hir::def_id::LOCAL_CRATE);
                    path.set_file_name(alloc::format!(
                        "lib{}{}.rlib",
                        crate_name,
                        tcx.sess.opts.cg.extra_filename
                    ));
                    OutFileName::Real(path)
                }
                OutFileName::Stdout => OutFileName::Stdout,
            }
        }
    } else {
        tcx.output_filenames(()).path(OutputType::Exe)
    };
    match out_file_name {
        OutFileName::Real(ref path_buf) => {
            semos_std::println!(
                "[aot_semos] writing {} bytes of {} to {}",
                artifact.len(), artifact_kind, path_buf.as_str());
            if let Err(e) = semos_std::fs::write(path_buf.as_str(), &artifact) {
                tcx.dcx().fatal(alloc::format!(
                    "aot_semos: fs::write({}) failed: {:?}",
                    path_buf.as_str(),
                    e
                ));
            }
            semos_std::println!("[aot_semos] {} write OK", artifact_kind);
        }
        OutFileName::Stdout => {
            tcx.dcx().fatal("aot_semos: -o - (stdout) not supported on SemOS target");
        }
    }

    Box::new(OngoingCodegen { crate_info })
}

/// Pre-assembled machine code for well-known external syscall symbols. The
/// SysV arg registers (rdi/rsi/rdx) already match the SemOS syscall ABI for
/// <=3 args, so each stub just loads the syscall number into eax and issues
/// `syscall`, then returns (rax already holds the kernel's return value).
pub(crate) fn known_stub(name: &str) -> Option<&'static [u8]> {
    match name {
        // sys_write(fd, buf, len): use SYS_FWRITE = 13, not SYS_WRITE = 0.
        // SemOS SYS_WRITE is a 2-arg convenience syscall; SYS_FWRITE matches
        // this POSIX-shaped three-argument external ABI.
        "sys_write" => Some(&[0xB8, 0x0D, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        "sys_exit" => Some(&[0xB8, 0x02, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        "sys_mmap_anon" => Some(&[0xB8, 0x27, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        "sys_open" => Some(&[0xB8, 0x0A, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        "sys_close" => Some(&[0xB8, 0x0B, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        "sys_fread" => Some(&[0xB8, 0x0C, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xC3]),
        // memset(dst=rdi, val=esi, n=rdx) -> dst.
        "memset" => Some(&[
            0x49, 0x89, 0xF8, 0x89, 0xF0, 0x48, 0x89, 0xD1, 0xFC, 0xF3, 0xAA, 0x4C, 0x89, 0xC0,
            0xC3,
        ]),
        // memcpy(dst=rdi, src=rsi, n=rdx) -> dst.
        "memcpy" => Some(&[
            0x49, 0x89, 0xF8, 0x48, 0x89, 0xD1, 0xFC, 0xF3, 0xA4, 0x4C, 0x89, 0xC0, 0xC3,
        ]),
        // memcmp(a=rdi, b=rsi, n=rdx) -> i32.
        "memcmp" => Some(&[
            0x48, 0x85, 0xD2, 0x74, 0x13, 0x48, 0x89, 0xD1, 0xFC, 0xF3, 0xA6, 0x74, 0x0B, 0x0F,
            0xB6, 0x47, 0xFF, 0x0F, 0xB6, 0x56, 0xFF, 0x29, 0xD0, 0xC3, 0x31, 0xC0, 0xC3,
        ]),
        // memmove chooses backward copying for overlapping dst > src ranges and
        // always restores the direction flag before returning the destination.
        "memmove" => Some(&[
            0x49, 0x89, 0xF8, 0x48, 0x39, 0xF7, 0x76, 0x13, 0x48, 0x8D, 0x7C, 0x17, 0xFF,
            0x48, 0x8D, 0x74, 0x16, 0xFF, 0x48, 0x89, 0xD1, 0xFD, 0xF3, 0xA4, 0xFC, 0xEB,
            0x06, 0x48, 0x89, 0xD1, 0xFC, 0xF3, 0xA4, 0x4C, 0x89, 0xC0, 0xC3,
        ]),
        "strlen" => Some(&[
            0x31, 0xC0, 0x80, 0x3C, 0x07, 0x00, 0x74, 0x05, 0x48, 0xFF, 0xC0, 0xEB, 0xF5,
            0xC3,
        ]),
        _ => None,
    }
}


fn append_archive_member(archive: &mut Vec<u8>, name: &str, bytes: &[u8]) {
    let bsd_name = name.len() > 15;
    let stored_size = bytes.len() + if bsd_name { name.len() } else { 0 };
    let header_name = if bsd_name {
        alloc::format!("#1/{}", name.len())
    } else {
        alloc::format!("{}/", name)
    };
    let header = alloc::format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        header_name, 0, 0, 0, "100644", stored_size
    );
    archive.extend_from_slice(header.as_bytes());
    if bsd_name {
        archive.extend_from_slice(name.as_bytes());
    }
    archive.extend_from_slice(bytes);
    if stored_size & 1 != 0 {
        archive.push(b'\n');
    }
}

fn make_rlib(object: &[u8], metadata: &[u8]) -> Vec<u8> {
    let mut archive = Vec::with_capacity(8 + 120 + object.len() + metadata.len());
    archive.extend_from_slice(b"!<arch>\n");
    append_archive_member(&mut archive, "lib.rmeta", metadata);
    append_archive_member(&mut archive, "semos_rustc_output.o", object);
    archive
}
