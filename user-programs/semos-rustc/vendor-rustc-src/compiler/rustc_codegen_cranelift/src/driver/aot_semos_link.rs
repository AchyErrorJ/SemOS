use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::aot_semos::known_stub;

const SHF_ALLOC: u64 = 0x2;
const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHT_NOBITS: u32 = 8;
const SHN_ABS: u16 = 0xfff1;
const STB_WEAK: u8 = 2;
const ALLOC_ERROR_HANDLER: &str = "_RNvCs79Q5KpjPgLQ_7___rustc26___rust_alloc_error_handler";
const DEFAULT_ALLOC_ERROR_HANDLER: &str = "_RNvCs79Q5KpjPgLQ_7___rustc25___rdl_alloc_error_handler";

const R_X86_64_64: u32 = 1;
const R_X86_64_PC32: u32 = 2;
const R_X86_64_PLT32: u32 = 4;
const R_X86_64_GOTPCREL: u32 = 9;
const R_X86_64_32: u32 = 10;
const R_X86_64_32S: u32 = 11;
const R_X86_64_GOTPCRELX: u32 = 41;
const R_X86_64_REX_GOTPCRELX: u32 = 42;

#[inline]
fn rd_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

#[inline]
fn rd_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[inline]
fn rd_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(value)
}

struct InputSection {
    name: String,
    kind: u32,
    flags: u64,
    file_off: usize,
    size: usize,
    align: usize,
    out_index: Option<usize>,
}

struct InputSymbol {
    name: String,
    shndx: u16,
    value: u64,
    binding: u8,
}

struct InputRelocation {
    target: usize,
    offset: usize,
    symbol: usize,
    kind: u32,
    addend: i64,
}

struct InputObject {
    name: String,
    bytes: Vec<u8>,
    sections: Vec<InputSection>,
    symbols: Vec<InputSymbol>,
    relocations: Vec<InputRelocation>,
}

struct AllocSec {
    name: String,
    size: usize,
    is_nobits: bool,
    out_off: usize,
    vaddr: u64,
}

fn parse_object(name: String, bytes: Vec<u8>) -> Result<InputObject, String> {
    if bytes.len() < 64 || &bytes[0..4] != b"\x7fELF" {
        return Err(alloc::format!("{}: not an ELF file", name));
    }
    if bytes[4] != 2 || bytes[5] != 1 {
        return Err(alloc::format!("{}: expected 64-bit little-endian ELF", name));
    }
    if rd_u16(&bytes, 16) != 1 || rd_u16(&bytes, 18) != 0x3e {
        return Err(alloc::format!("{}: expected an x86-64 ET_REL object", name));
    }

    let shoff = rd_u64(&bytes, 40) as usize;
    let shentsize = rd_u16(&bytes, 58) as usize;
    let shnum = rd_u16(&bytes, 60) as usize;
    if shoff == 0 || shnum == 0 || shentsize < 64 || shoff + shnum * shentsize > bytes.len() {
        return Err(alloc::format!("{}: invalid section table", name));
    }
    let sh = |index: usize| shoff + index * shentsize;

    let mut sections = Vec::with_capacity(shnum);
    for index in 0..shnum {
        let header = sh(index);
        sections.push(InputSection {
            name: String::new(),
            kind: rd_u32(&bytes, header + 4),
            flags: rd_u64(&bytes, header + 8),
            file_off: rd_u64(&bytes, header + 24) as usize,
            size: rd_u64(&bytes, header + 32) as usize,
            align: rd_u64(&bytes, header + 48).max(1) as usize,
            out_index: None,
        });
    }
    let shstrndx = rd_u16(&bytes, 62) as usize;
    if shstrndx >= sections.len() {
        return Err(alloc::format!("{}: invalid section-name table", name));
    }
    let names_off = sections[shstrndx].file_off;
    let names_size = sections[shstrndx].size;
    if names_off + names_size > bytes.len() {
        return Err(alloc::format!("{}: truncated section-name table", name));
    }
    for (index, section) in sections.iter_mut().enumerate() {
        let name_offset = names_off + rd_u32(&bytes, sh(index)) as usize;
        if name_offset >= names_off + names_size {
            return Err(alloc::format!("{}: invalid section name", name));
        }
        let mut name_end = name_offset;
        while name_end < names_off + names_size && bytes[name_end] != 0 {
            name_end += 1;
        }
        section.name = String::from_utf8_lossy(&bytes[name_offset..name_end]).into_owned();
    }

    let symtab = (0..shnum)
        .find(|&index| sections[index].kind == SHT_SYMTAB)
        .ok_or_else(|| alloc::format!("{}: no symbol table", name))?;
    let symtab_header = sh(symtab);
    let strtab = rd_u32(&bytes, symtab_header + 40) as usize;
    if strtab >= sections.len() {
        return Err(alloc::format!("{}: invalid string table", name));
    }
    let strtab_off = sections[strtab].file_off;
    let strtab_size = sections[strtab].size;
    let sym_off = sections[symtab].file_off;
    let sym_ent = rd_u64(&bytes, symtab_header + 56).max(24) as usize;
    let sym_count = sections[symtab].size / sym_ent;
    if sym_off + sym_count * sym_ent > bytes.len() || strtab_off + strtab_size > bytes.len() {
        return Err(alloc::format!("{}: invalid symbol table", name));
    }

    let mut symbols = Vec::with_capacity(sym_count);
    for index in 0..sym_count {
        let offset = sym_off + index * sym_ent;
        let name_offset = strtab_off + rd_u32(&bytes, offset) as usize;
        if name_offset >= strtab_off + strtab_size {
            return Err(alloc::format!("{}: invalid symbol name", name));
        }
        let mut name_end = name_offset;
        while name_end < strtab_off + strtab_size && bytes[name_end] != 0 {
            name_end += 1;
        }
        symbols.push(InputSymbol {
            name: String::from_utf8_lossy(&bytes[name_offset..name_end]).into_owned(),
            binding: bytes[offset + 4] >> 4,
            shndx: rd_u16(&bytes, offset + 6),
            value: rd_u64(&bytes, offset + 8),
        });
    }

    let mut relocations = Vec::new();
    for index in 0..shnum {
        if sections[index].kind != SHT_RELA {
            continue;
        }
        let header = sh(index);
        let target = rd_u32(&bytes, header + 44) as usize;
        let offset = sections[index].file_off;
        let entry_size = rd_u64(&bytes, header + 56).max(24) as usize;
        let count = sections[index].size / entry_size;
        if target >= sections.len() || offset + count * entry_size > bytes.len() {
            return Err(alloc::format!("{}: invalid relocation section", name));
        }
        for relocation in 0..count {
            let entry = offset + relocation * entry_size;
            let info = rd_u64(&bytes, entry + 8);
            let symbol = (info >> 32) as usize;
            if symbol >= symbols.len() {
                return Err(alloc::format!("{}: invalid relocation symbol", name));
            }
            relocations.push(InputRelocation {
                target,
                offset: rd_u64(&bytes, entry) as usize,
                symbol,
                kind: info as u32,
                addend: rd_u64(&bytes, entry + 16) as i64,
            });
        }
    }

    Ok(InputObject { name, bytes, sections, symbols, relocations })
}

fn archive_number(field: &[u8]) -> Result<usize, String> {
    core::str::from_utf8(field)
        .map_err(|_| String::from("non-UTF-8 archive header"))?
        .trim()
        .parse::<usize>()
        .map_err(|_| String::from("invalid archive header number"))
}

fn parse_archive(
    archive_name: &str,
    archive: &[u8],
    objects: &mut Vec<InputObject>,
) -> Result<(), String> {
    if archive.len() < 8 || &archive[..8] != b"!<arch>\n" {
        return Err(alloc::format!("{}: not a regular ar archive", archive_name));
    }
    let mut offset = 8usize;
    let mut long_names = Vec::new();
    while offset + 60 <= archive.len() {
        let header = &archive[offset..offset + 60];
        if &header[58..60] != b"`\n" {
            return Err(alloc::format!("{}: invalid archive member header", archive_name));
        }
        let raw_name = core::str::from_utf8(&header[..16])
            .map_err(|_| alloc::format!("{}: non-UTF-8 member name", archive_name))?
            .trim();
        let stored_size = archive_number(&header[48..58])?;
        let data_start = offset + 60;
        let data_end = data_start
            .checked_add(stored_size)
            .filter(|&end| end <= archive.len())
            .ok_or_else(|| alloc::format!("{}: truncated archive member", archive_name))?;
        let stored = &archive[data_start..data_end];
        let mut member_data = stored;
        let mut member_name = String::new();

        if let Some(length) = raw_name.strip_prefix("#1/") {
            let name_len = length
                .parse::<usize>()
                .map_err(|_| alloc::format!("{}: invalid BSD member name", archive_name))?;
            if name_len > stored.len() {
                return Err(alloc::format!("{}: truncated BSD member name", archive_name));
            }
            member_name = String::from_utf8_lossy(&stored[..name_len]).into_owned();
            member_data = &stored[name_len..];
        } else if raw_name == "//" {
            long_names = stored.to_vec();
        } else if raw_name.starts_with('/') && raw_name.len() > 1 {
            if raw_name[1..].bytes().all(|byte| byte.is_ascii_digit()) {
                let name_offset = raw_name[1..]
                    .parse::<usize>()
                    .map_err(|_| alloc::format!("{}: invalid GNU member name", archive_name))?;
                if name_offset >= long_names.len() {
                    return Err(alloc::format!("{}: missing GNU long-name table", archive_name));
                }
                let mut end = name_offset;
                while end < long_names.len() && long_names[end] != b'/' && long_names[end] != 0 {
                    end += 1;
                }
                member_name = String::from_utf8_lossy(&long_names[name_offset..end]).into_owned();
            }
        } else {
            member_name = raw_name.trim_end_matches('/').to_string();
        }

        if member_data.starts_with(b"\x7fELF") {
            let object_name = alloc::format!("{}({})", archive_name, member_name);
            objects.push(parse_object(object_name, member_data.to_vec())?);
        }
        offset = data_end + (stored_size & 1);
    }
    Ok(())
}

#[cfg(target_os = "none")]
fn append_sysroot_objects(objects: &mut Vec<InputObject>) -> Result<(), String> {
    use semos_std::arch::{SYS_SYSROOT_INFO, syscall3};

    let mut index = 0u64;
    loop {
        let mut name = [0u8; 128];
        let length = unsafe {
            syscall3(SYS_SYSROOT_INFO, index, name.as_mut_ptr() as u64, name.len() as u64)
        };
        if length == u64::MAX {
            break;
        }
        let name_len = name.iter().position(|&byte| byte == 0).unwrap_or(name.len());
        let file_name = core::str::from_utf8(&name[..name_len])
            .map_err(|_| String::from("invalid UTF-8 in sysroot file name"))?;
        if file_name.ends_with(".rlib") {
            let path = alloc::format!("/sysroot/{}", file_name);
            let bytes = semos_std::fs::read(&path)
                .map_err(|_| alloc::format!("failed to read {}", path))?;
            parse_archive(file_name, &bytes, objects)?;
        }
        index += 1;
    }
    Ok(())
}

fn is_got(kind: u32) -> bool {
    matches!(kind, R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX)
}

fn defined_symbol(objects: &[InputObject], name: &str) -> Option<(usize, usize)> {
    for (object_index, object) in objects.iter().enumerate() {
        if let Some(symbol_index) = object
            .symbols
            .iter()
            .position(|symbol| symbol.shndx != 0 && symbol.name == name)
        {
            return Some((object_index, symbol_index));
        }
    }
    None
}

fn jump_stub(target: u64) -> Vec<u8> {
    let mut code = alloc::vec![0x48, 0xb8];
    code.extend_from_slice(&target.to_le_bytes());
    code.extend_from_slice(&[0xff, 0xe0]);
    code
}

fn interrupt_body_symbol(
    objects: &[InputObject],
    wrapper_name: &str,
) -> Option<(usize, usize, bool)> {
    for (has_error_code, suffix) in [(false, ""), (true, "_err")] {
        let body_name = alloc::format!("{}__semos_interrupt_body{}", wrapper_name, suffix);
        for (object_index, object) in objects.iter().enumerate() {
            if let Some(symbol_index) = object.symbols.iter().position(|symbol| {
                symbol.shndx != 0 && symbol.name == body_name
            }) {
                return Some((object_index, symbol_index, has_error_code));
            }
        }
    }
    None
}

fn interrupt_wrapper(body_address: u64, has_error_code: bool) -> Vec<u8> {
    let mut code = Vec::new();
    code.extend_from_slice(&[0x50, 0x51, 0x52, 0x53, 0x55, 0x56, 0x57]);
    for register in 0x50..=0x57 {
        code.extend_from_slice(&[0x41, register]);
    }
    code.extend_from_slice(&[
        0x49, 0x89, 0xe6,
        0x4c, 0x8d, 0xa4, 0x24, 120, 0, 0, 0,
        0x48, 0x83, 0xe4, 0xf0,
        0x48, 0x83, 0xec, 48,
    ]);
    for index in 0..if has_error_code { 6 } else { 5 } {
        let offset = index * 8;
        code.extend_from_slice(&[0x49, 0x8b, 0x44, 0x24, offset]);
        code.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, offset]);
    }
    code.extend_from_slice(&[0x48, 0xb8]);
    code.extend_from_slice(&body_address.to_le_bytes());
    code.extend_from_slice(&[0xff, 0xd0, 0x4c, 0x89, 0xf4]);
    for register in (0x58..=0x5f).rev() {
        code.extend_from_slice(&[0x41, register]);
    }
    code.extend_from_slice(&[0x5f, 0x5e, 0x5d, 0x5b, 0x5a, 0x59, 0x58]);
    if has_error_code {
        code.extend_from_slice(&[0x48, 0x83, 0xc4, 8]);
    }
    code.extend_from_slice(&[0x48, 0xcf]);
    code
}

fn symbol_address(
    objects: &[InputObject],
    sections: &[AllocSec],
    globals: &BTreeMap<String, (usize, usize)>,
    stubs: &BTreeMap<String, u64>,
    object_index: usize,
    symbol_index: usize,
) -> Option<u64> {
    let object = &objects[object_index];
    let symbol = &object.symbols[symbol_index];
    if symbol.shndx == SHN_ABS {
        return Some(symbol.value);
    }
    if symbol.shndx != 0 {
        let section = object.sections.get(symbol.shndx as usize)?;
        let output = sections.get(section.out_index?)?;
        return Some(output.vaddr + symbol.value);
    }
    if let Some(&(global_object, global_symbol)) = globals.get(&symbol.name) {
        if (global_object, global_symbol) != (object_index, symbol_index) {
            return symbol_address(
                objects,
                sections,
                globals,
                stubs,
                global_object,
                global_symbol,
            );
        }
    }
    if let Some(&address) = stubs.get(&symbol.name) {
        return Some(address);
    }
    if symbol.binding == STB_WEAK { Some(0) } else { None }
}

pub(crate) fn link_object_to_executable_at(
    root: &[u8],
    extra_archives: Vec<(String, Vec<u8>)>,
    link_base: u64,
) -> Result<Vec<u8>, String> {
    let mut objects = Vec::new();
    if root.starts_with(b"!<arch>\n") {
        parse_archive("semos_rustc_output", root, &mut objects)?;
    } else {
        objects.push(parse_object(String::from("semos_rustc_output"), root.to_vec())?);
    }
    let root_object = objects
        .iter()
        .position(|object| {
            object.symbols.iter().any(|symbol| {
                symbol.name == "_start" && symbol.shndx != 0 && symbol.binding != 0
            })
        })
        .ok_or_else(|| String::from("no defined `_start` symbol in root input"))?;
    for (name, bytes) in extra_archives {
        if bytes.starts_with(b"\x7fELF") {
            objects.push(parse_object(name, bytes)?);
        } else {
            parse_archive(&name, &bytes, &mut objects)?;
        }
    }
    #[cfg(target_os = "none")]
    append_sysroot_objects(&mut objects)?;

    let mut globals = BTreeMap::<String, (usize, usize)>::new();
    for (object_index, object) in objects.iter().enumerate() {
        for (symbol_index, symbol) in object.symbols.iter().enumerate() {
            if symbol.shndx == 0 || symbol.binding == 0 || symbol.name.is_empty() {
                continue;
            }
            match globals.get(&symbol.name).copied() {
                None => {
                    globals.insert(symbol.name.clone(), (object_index, symbol_index));
                }
                Some((old_object, old_symbol)) => {
                    let old_binding = objects[old_object].symbols[old_symbol].binding;
                    if old_binding == STB_WEAK && symbol.binding != STB_WEAK {
                        globals.insert(symbol.name.clone(), (object_index, symbol_index));
                    }
                }
            }
        }
    }

    let mut selected = alloc::vec![false; objects.len()];
    selected[root_object] = true;
    loop {
        let mut changed = false;
        for (object_index, object) in objects.iter().enumerate() {
            if !selected[object_index] {
                continue;
            }
            for relocation in &object.relocations {
                let symbol = &object.symbols[relocation.symbol];
                if symbol.shndx == 0 {
                    if let Some(&(dependency, _)) = globals.get(&symbol.name) {
                        if !selected[dependency] {
                            selected[dependency] = true;
                            changed = true;
                        }
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    let mut needed_stubs = BTreeMap::<String, Vec<u8>>::new();
    let mut got_slots = BTreeMap::<(usize, usize), usize>::new();
    for (object_index, object) in objects.iter().enumerate() {
        if !selected[object_index] {
            continue;
        }
        for relocation in &object.relocations {
            if is_got(relocation.kind) {
                let next = got_slots.len();
                got_slots.entry((object_index, relocation.symbol)).or_insert(next);
            }
            let symbol = &object.symbols[relocation.symbol];
            if symbol.shndx != 0 || globals.contains_key(&symbol.name) {
                continue;
            }
            if let Some(bytes) = known_stub(&symbol.name) {
                needed_stubs.insert(symbol.name.clone(), bytes.to_vec());
            } else if symbol.name == ALLOC_ERROR_HANDLER
                && defined_symbol(&objects, DEFAULT_ALLOC_ERROR_HANDLER).is_some()
            {
                needed_stubs.insert(symbol.name.clone(), jump_stub(0));
            } else if let Some((_, _, has_error_code)) = interrupt_body_symbol(&objects, &symbol.name) {
                needed_stubs.insert(
                    symbol.name.clone(),
                    interrupt_wrapper(0, has_error_code),
                );
            } else if !symbol.name.is_empty() && !is_got(relocation.kind) && symbol.binding != STB_WEAK {
                return Err(alloc::format!(
                    "{}: unresolved external symbol `{}`",
                    object.name, symbol.name
                ));
            }
        }
    }

    let headers_end = 64 + 56;
    let mut cursor = (headers_end + 15) & !15;
    let mut alloc_secs = Vec::<AllocSec>::new();
    for nobits_pass in [false, true] {
        if nobits_pass {
            let stub_base = (cursor + 15) & !15;
            cursor = stub_base;
            for bytes in needed_stubs.values() {
                cursor += bytes.len();
            }
            cursor = (cursor + 7) & !7;
            cursor += got_slots.len() * 8;
        }
        for (object_index, object) in objects.iter_mut().enumerate() {
            if !selected[object_index] {
                continue;
            }
            for section in &mut object.sections {
                if section.flags & SHF_ALLOC == 0 || (section.kind == SHT_NOBITS) != nobits_pass {
                    continue;
                }
                cursor = (cursor + section.align - 1) & !(section.align - 1);
                section.out_index = Some(alloc_secs.len());
                alloc_secs.push(AllocSec {
                    name: section.name.clone(),
                    size: section.size,
                    is_nobits: section.kind == SHT_NOBITS,
                    out_off: cursor,
                    vaddr: link_base + cursor as u64,
                });
                cursor += section.size;
            }
        }
    }

    let progbits_end = alloc_secs
        .iter()
        .filter(|section| !section.is_nobits)
        .map(|section| section.out_off + section.size)
        .max()
        .unwrap_or(headers_end);
    let stub_base = (progbits_end + 15) & !15;
    let mut stub_addresses = BTreeMap::<String, u64>::new();
    let mut stub_blob = Vec::new();
    for (name, bytes) in &needed_stubs {
        stub_addresses.insert(
            name.clone(),
            link_base + (stub_base + stub_blob.len()) as u64,
        );
        if name == ALLOC_ERROR_HANDLER {
            let (object_index, symbol_index) =
                defined_symbol(&objects, DEFAULT_ALLOC_ERROR_HANDLER).unwrap();
            let target = symbol_address(
                &objects,
                &alloc_secs,
                &globals,
                &stub_addresses,
                object_index,
                symbol_index,
            )
            .ok_or_else(|| String::from("default alloc-error handler is not loaded"))?;
            let wrapper = jump_stub(target);
            assert_eq!(wrapper.len(), bytes.len());
            stub_blob.extend_from_slice(&wrapper);
        } else if let Some((object_index, symbol_index, has_error_code)) =
            interrupt_body_symbol(&objects, name)
        {
            let body_address = symbol_address(
                &objects,
                &alloc_secs,
                &globals,
                &stub_addresses,
                object_index,
                symbol_index,
            )
            .ok_or_else(|| alloc::format!("interrupt body `{}` is not loaded", name))?;
            let wrapper = interrupt_wrapper(body_address, has_error_code);
            assert_eq!(wrapper.len(), bytes.len());
            stub_blob.extend_from_slice(&wrapper);
        } else {
            stub_blob.extend_from_slice(bytes);
        }
    }
    let got_base = (stub_base + stub_blob.len() + 7) & !7;
    let got_vaddr = link_base + got_base as u64;
    let file_backed_end = got_base + got_slots.len() * 8;
    let memsz = cursor;

    if alloc_secs.is_empty() {
        return Err(String::from("no SHF_ALLOC sections to load"));
    }
    let mut out = alloc::vec![0u8; file_backed_end];
    for object in &objects {
        for (section_index, section) in object.sections.iter().enumerate() {
            if let Some(output_index) = section.out_index {
                let output = &alloc_secs[output_index];
                if !output.is_nobits && output.size > 0 {
                    if section.file_off + section.size > object.bytes.len() {
                        return Err(alloc::format!("{}: truncated section {}", object.name, section_index));
                    }
                    out[output.out_off..output.out_off + output.size]
                        .copy_from_slice(&object.bytes[section.file_off..section.file_off + section.size]);
                }
            }
        }
    }
    out[stub_base..stub_base + stub_blob.len()].copy_from_slice(&stub_blob);

    for (&(object, symbol), &slot) in &got_slots {
        let address = symbol_address(&objects, &alloc_secs, &globals, &stub_addresses, object, symbol)
            .ok_or_else(|| {
                alloc::format!("GOT symbol `{}` unresolved", objects[object].symbols[symbol].name)
            })?;
        let offset = got_base + slot * 8;
        out[offset..offset + 8].copy_from_slice(&address.to_le_bytes());
    }

    let (_, entry_symbol) = globals
        .get("_start")
        .copied()
        .filter(|&(object, _)| object == root_object)
        .ok_or_else(|| String::from("no defined `_start` symbol"))?;
    let entry = symbol_address(
        &objects,
        &alloc_secs,
        &globals,
        &stub_addresses,
        root_object,
        entry_symbol,
    )
        .ok_or_else(|| String::from("`_start` is not in a loaded section"))?;

    let mut relocation_count = 0usize;
    for (object_index, object) in objects.iter().enumerate() {
        for relocation in &object.relocations {
            let Some(output_index) = object.sections[relocation.target].out_index else {
                continue;
            };
            let target = &alloc_secs[output_index];
            if target.is_nobits {
                continue;
            }
            let address = symbol_address(
                &objects,
                &alloc_secs,
                &globals,
                &stub_addresses,
                object_index,
                relocation.symbol,
            )
            .ok_or_else(|| {
                alloc::format!(
                    "{}: unresolved symbol `{}` in relocation",
                    object.name, object.symbols[relocation.symbol].name
                )
            })?;
            let patch = target.out_off + relocation.offset;
            let place = target.vaddr + relocation.offset as u64;
            match relocation.kind {
                R_X86_64_64 => {
                    let value = (address as i64 + relocation.addend) as u64;
                    out[patch..patch + 8].copy_from_slice(&value.to_le_bytes());
                }
                R_X86_64_PC32 | R_X86_64_PLT32 => {
                    let value = (address as i64 + relocation.addend - place as i64) as i32;
                    out[patch..patch + 4].copy_from_slice(&value.to_le_bytes());
                }
                R_X86_64_32 | R_X86_64_32S => {
                    let value = (address as i64 + relocation.addend) as u32;
                    out[patch..patch + 4].copy_from_slice(&value.to_le_bytes());
                }
                R_X86_64_GOTPCREL | R_X86_64_GOTPCRELX | R_X86_64_REX_GOTPCRELX => {
                    let slot = got_slots[&(object_index, relocation.symbol)];
                    let got_entry = got_vaddr + (slot * 8) as u64;
                    let value = (got_entry as i64 + relocation.addend - place as i64) as i32;
                    out[patch..patch + 4].copy_from_slice(&value.to_le_bytes());
                }
                other => {
                    return Err(alloc::format!(
                        "{}: unsupported relocation type {}",
                        object.name, other
                    ));
                }
            }
            relocation_count += 1;
        }
    }

    let mut section_table_off = 0usize;
    let mut section_count = 0u16;
    let mut section_name_index = 0u16;
    if let Some(config) = alloc_secs.iter().find(|section| section.name == ".bootloader-config") {
        section_table_off = (out.len() + 7) & !7;
        let names: &[u8] = b"\0.bootloader-config\0.shstrtab\0";
        let names_off = section_table_off + 3 * 64;
        out.resize(names_off + names.len(), 0);
        let config_header = section_table_off + 64;
        out[config_header..config_header + 4].copy_from_slice(&1u32.to_le_bytes());
        out[config_header + 4..config_header + 8].copy_from_slice(&1u32.to_le_bytes());
        out[config_header + 8..config_header + 16].copy_from_slice(&2u64.to_le_bytes());
        out[config_header + 16..config_header + 24].copy_from_slice(&config.vaddr.to_le_bytes());
        out[config_header + 24..config_header + 32].copy_from_slice(&(config.out_off as u64).to_le_bytes());
        out[config_header + 32..config_header + 40].copy_from_slice(&(config.size as u64).to_le_bytes());
        out[config_header + 48..config_header + 56].copy_from_slice(&1u64.to_le_bytes());
        let names_header = section_table_off + 128;
        out[names_header..names_header + 4].copy_from_slice(&20u32.to_le_bytes());
        out[names_header + 4..names_header + 8].copy_from_slice(&3u32.to_le_bytes());
        out[names_header + 24..names_header + 32].copy_from_slice(&(names_off as u64).to_le_bytes());
        out[names_header + 32..names_header + 40].copy_from_slice(&(names.len() as u64).to_le_bytes());
        out[names_header + 48..names_header + 56].copy_from_slice(&1u64.to_le_bytes());
        out[names_off..names_off + names.len()].copy_from_slice(names);
        section_count = 3;
        section_name_index = 2;
    }

    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    out[16..18].copy_from_slice(&2u16.to_le_bytes());
    out[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[24..32].copy_from_slice(&entry.to_le_bytes());
    out[32..40].copy_from_slice(&64u64.to_le_bytes());
    out[40..48].copy_from_slice(&(section_table_off as u64).to_le_bytes());
    out[52..54].copy_from_slice(&64u16.to_le_bytes());
    out[54..56].copy_from_slice(&56u16.to_le_bytes());
    out[56..58].copy_from_slice(&1u16.to_le_bytes());
    out[58..60].copy_from_slice(&64u16.to_le_bytes());
    out[60..62].copy_from_slice(&section_count.to_le_bytes());
    out[62..64].copy_from_slice(&section_name_index.to_le_bytes());
    let ph = 64;
    out[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
    out[ph + 4..ph + 8].copy_from_slice(&7u32.to_le_bytes());
    out[ph + 8..ph + 16].copy_from_slice(&0u64.to_le_bytes());
    out[ph + 16..ph + 24].copy_from_slice(&link_base.to_le_bytes());
    out[ph + 24..ph + 32].copy_from_slice(&link_base.to_le_bytes());
    out[ph + 32..ph + 40].copy_from_slice(&(file_backed_end as u64).to_le_bytes());
    out[ph + 40..ph + 48].copy_from_slice(&(memsz as u64).to_le_bytes());
    out[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());

    semos_std::println!(
        "[aot_semos] linked {} object(s), {} section(s), {} stub(s), {} GOT slot(s), {} reloc(s); entry=0x{:x} filesz={} memsz={}",
        selected.iter().filter(|&&selected| selected).count(), alloc_secs.len(), needed_stubs.len(), got_slots.len(), relocation_count,
        entry, out.len(), memsz
    );
    Ok(out)
}

#[allow(dead_code)]
pub(crate) fn link_object_to_executable(
    root: &[u8],
    extra_archives: Vec<(String, Vec<u8>)>,
) -> Result<Vec<u8>, String> {
    link_object_to_executable_at(root, extra_archives, 0x40_0000)
}
