//! Embed `anvil.manifest` (`longPathAware`, UTF-8 `activeCodePage`, `asInvoker`)
//! into the `anvil.exe` binary as `RT_MANIFEST` (ID 1) without external tools
//! (`rc.exe`, `mt.exe`, `windres`) so builds work identically across MSVC,
//! `gnullvm` (`ld.lld`), and `gnu` (`ld`) linkers.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=anvil.manifest");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("x86_64")
    {
        return;
    }

    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let manifest_bytes = fs::read(manifest_dir.join("anvil.manifest")).expect("read anvil.manifest");
    assert!(
        !manifest_bytes.is_empty() && manifest_bytes.len() < u32::MAX as usize,
        "invalid anvil.manifest size"
    );

    let obj = build_manifest_coff_x64(&manifest_bytes);
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let obj_path = out_dir.join("anvil_manifest.obj");
    fs::write(&obj_path, obj).expect("write anvil_manifest.obj");

    // Link only into the `anvil` binary (not unit/integration test harnesses).
    println!("cargo:rustc-link-arg-bin=anvil={}", obj_path.display());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Prevent link.exe from generating a duplicate manifest or invoking mt.exe.
        println!("cargo:rustc-link-arg-bin=anvil=/MANIFEST:NO");
    }
}

/// Build an x86_64 COFF resource object (`.rsrc$01` + `.rsrc$02`, matching `cvtres` /
/// `llvm-windres -O coff`) carrying `manifest` as `RT_MANIFEST` (type 24), ID 1,
/// language `0x0409` (en-US).
fn build_manifest_coff_x64(manifest: &[u8]) -> Vec<u8> {
    const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
    const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
    const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
    const IMAGE_REL_AMD64_ADDR32NB: u16 = 0x0003;
    const IMAGE_SYM_CLASS_STATIC: u8 = 3;
    const RT_MANIFEST: u32 = 24;
    const CREATEPROCESS_MANIFEST_ID: u32 = 1;
    const LANG_EN_US: u32 = 0x0409;

    const RSRC01_SIZE: u32 = 88; // 3 directory tables (3*24) + 1 data entry (16)
    const RSRC01_RAW_PTR: u32 = 20 + 2 * 40; // COFF header + 2 section headers = 0x64
    const RSRC01_RELOC_PTR: u32 = RSRC01_RAW_PTR + RSRC01_SIZE; // 0xBC
    const RSRC02_RAW_PTR: u32 = (RSRC01_RELOC_PTR + 10 + 3) & !3; // 4-byte aligned = 0xC8

    let rsrc02_size: u32 = ((manifest.len() + 7) & !7) as u32;
    let symtab_ptr: u32 = RSRC02_RAW_PTR + rsrc02_size;

    let mut out = Vec::with_capacity((symtab_ptr as usize) + 6 * 18 + 4);
    let push_u16 = |b: &mut Vec<u8>, v: u16| b.extend_from_slice(&v.to_le_bytes());
    let push_i16 = |b: &mut Vec<u8>, v: i16| b.extend_from_slice(&v.to_le_bytes());
    let push_u32 = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());

    // --- COFF File Header (20 bytes) ---
    push_u16(&mut out, IMAGE_FILE_MACHINE_AMD64);
    push_u16(&mut out, 2); // NumberOfSections
    push_u32(&mut out, 0); // TimeDateStamp
    push_u32(&mut out, symtab_ptr);
    push_u32(&mut out, 6); // NumberOfSymbols
    push_u16(&mut out, 0); // SizeOfOptionalHeader
    push_u16(&mut out, 0); // Characteristics

    // --- Section 1 Header: .rsrc$01 (40 bytes) ---
    out.extend_from_slice(b".rsrc$01");
    push_u32(&mut out, 0); // VirtualSize
    push_u32(&mut out, 0); // VirtualAddress
    push_u32(&mut out, RSRC01_SIZE);
    push_u32(&mut out, RSRC01_RAW_PTR);
    push_u32(&mut out, RSRC01_RELOC_PTR);
    push_u32(&mut out, 0); // PointerToLinenumbers
    push_u16(&mut out, 1); // NumberOfRelocations
    push_u16(&mut out, 0); // NumberOfLinenumbers
    push_u32(&mut out, IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);

    // --- Section 2 Header: .rsrc$02 (40 bytes) ---
    out.extend_from_slice(b".rsrc$02");
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u32(&mut out, rsrc02_size);
    push_u32(&mut out, RSRC02_RAW_PTR);
    push_u32(&mut out, 0);
    push_u32(&mut out, 0);
    push_u16(&mut out, 0);
    push_u16(&mut out, 0);
    push_u32(&mut out, IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);

    debug_assert_eq!(out.len(), RSRC01_RAW_PTR as usize);

    // --- .rsrc$01: 3-level Resource Directory Tree + Data Entry (88 bytes) ---
    // Helper: directory table with 0 named entries and 1 ID entry (16 + 8 = 24 bytes).
    let push_dir = |b: &mut Vec<u8>, id: u32, offset_to_data: u32| {
        push_u32(b, 0); // Characteristics
        push_u32(b, 0); // TimeDateStamp
        push_u16(b, 0); // MajorVersion
        push_u16(b, 0); // MinorVersion
        push_u16(b, 0); // NumberOfNamedEntries
        push_u16(b, 1); // NumberOfIdEntries
        push_u32(b, id);
        push_u32(b, offset_to_data);
    };
    push_dir(&mut out, RT_MANIFEST, 0x8000_0018); // Level 1 (Type -> offset 0x18)
    push_dir(&mut out, CREATEPROCESS_MANIFEST_ID, 0x8000_0030); // Level 2 (Name/ID -> offset 0x30)
    push_dir(&mut out, LANG_EN_US, 0x0000_0048); // Level 3 (Language -> data entry 0x48)

    // IMAGE_RESOURCE_DATA_ENTRY at .rsrc$01 + 0x48 (16 bytes)
    push_u32(&mut out, 0); // OffsetToData (relocated to $R000000)
    push_u32(&mut out, manifest.len() as u32); // Size
    push_u32(&mut out, 0); // CodePage
    push_u32(&mut out, 0); // Reserved

    debug_assert_eq!(out.len(), RSRC01_RELOC_PTR as usize);

    // --- .rsrc$01 Relocation (10 bytes) + alignment pad ---
    push_u32(&mut out, 0x48); // VirtualAddress (OffsetToData field)
    push_u32(&mut out, 5); // SymbolTableIndex ($R000000)
    push_u16(&mut out, IMAGE_REL_AMD64_ADDR32NB);
    out.resize(RSRC02_RAW_PTR as usize, 0);

    // --- .rsrc$02: Manifest XML bytes (8-byte padded) ---
    out.extend_from_slice(manifest);
    out.resize((RSRC02_RAW_PTR + rsrc02_size) as usize, 0);

    debug_assert_eq!(out.len(), symtab_ptr as usize);

    // --- Symbol Table (6 entries * 18 bytes) ---
    let push_sym = |b: &mut Vec<u8>, name: &[u8; 8], value: u32, section: i16, aux: u8| {
        b.extend_from_slice(name);
        push_u32(b, value);
        push_i16(b, section);
        push_u16(b, 0); // Type
        b.push(IMAGE_SYM_CLASS_STATIC);
        b.push(aux);
    };
    let push_aux_sec = |b: &mut Vec<u8>, len: u32, relocs: u16| {
        push_u32(b, len);
        push_u16(b, relocs);
        push_u16(b, 0); // NumberOfLinenumbers
        push_u32(b, 0); // CheckSum
        push_u16(b, 0); // Number
        b.push(0); // Selection
        b.extend_from_slice(&[0, 0, 0]);
    };

    // 0: @feat.00 (IMAGE_SYM_ABSOLUTE = -1)
    push_sym(&mut out, b"@feat.00", 0x11, -1, 0);
    // 1..=2: .rsrc$01 + aux
    push_sym(&mut out, b".rsrc$01", 0, 1, 1);
    push_aux_sec(&mut out, RSRC01_SIZE, 1);
    // 3..=4: .rsrc$02 + aux
    push_sym(&mut out, b".rsrc$02", 0, 2, 1);
    push_aux_sec(&mut out, rsrc02_size, 0);
    // 5: $R000000 -> start of manifest bytes in .rsrc$02
    push_sym(&mut out, b"$R000000", 0, 2, 0);

    // --- String Table (empty: size = 4) ---
    push_u32(&mut out, 4);
    out
}
