//! Synthetic in-memory PE images used to exercise every loader feature.

use std::path::PathBuf;

use nexarch_common::{GuestArch, GuestMemory, NexError, align_up};
use nexarch_windows::{Win32, WindowsMemory};

use super::*;

const HEADER_SIZE: usize = 0x400;
const TEXT_RAW: usize = 0x400;
const TEXT_LEN: usize = 0x200;
const RDATA_RAW: usize = 0x600;
const RDATA_LEN: usize = 0x1000;
const TEXT_VA: u32 = 0x1000;
const RDATA_VA: u32 = 0x2000;
const EXPORT_BASE: u32 = 10;

#[derive(Clone, Debug)]
enum Sym {
    Name(String),
    Ordinal(u16),
}

impl Sym {
    fn name(name: &str) -> Self {
        Self::Name(name.to_owned())
    }
}

#[derive(Clone, Debug)]
struct Spec {
    is64: bool,
    base: u64,
    imports: Vec<(String, Vec<Sym>)>,
    delay_imports: Vec<(String, Vec<Sym>)>,
    exports: Vec<(String, Option<String>)>,
    relocs: Vec<(u32, u16)>,
    tls: bool,
    bound_imports: Vec<(String, u32, Vec<(String, u32)>)>,
    resources: bool,
    exceptions: bool,
    debug_dir: bool,
}

impl Spec {
    fn new(is64: bool, base: u64) -> Self {
        Self {
            is64,
            base,
            imports: Vec::new(),
            delay_imports: Vec::new(),
            exports: Vec::new(),
            relocs: Vec::new(),
            tls: false,
            bound_imports: Vec::new(),
            resources: false,
            exceptions: false,
            debug_dir: false,
        }
    }

    fn native(is64: bool) -> Self {
        let mut spec = Self::new(is64, 0x1000_0000);
        spec.imports.push((
            "kernel32.dll".to_owned(),
            vec![Sym::name("ExitProcess"), Sym::Ordinal(5)],
        ));
        spec.exports.push(("LocalFunc".to_owned(), None));
        spec.exports
            .push(("Forwarded".to_owned(), Some("test.LocalFunc".to_owned())));
        spec.relocs = vec![
            (0x10, relocations::IMAGE_REL_BASED_HIGHLOW),
            (0x18, relocations::IMAGE_REL_BASED_DIR64),
            (0x20, relocations::IMAGE_REL_BASED_ABSOLUTE),
        ];
        spec.tls = true;
        spec
    }

    fn full(is64: bool) -> Self {
        let mut spec = Self::native(is64);
        spec.imports
            .push(("mydll.dll".to_owned(), vec![Sym::name("MyFunction")]));
        spec.delay_imports
            .push(("delay.dll".to_owned(), vec![Sym::name("DelayFunc")]));
        spec
    }
}

fn put_u16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

struct RData {
    buf: Vec<u8>,
    pos: usize,
}

impl RData {
    fn new() -> Self {
        Self {
            buf: vec![0u8; RDATA_LEN],
            pos: 0,
        }
    }

    fn alloc(&mut self, len: usize, align: usize) -> u32 {
        let start = align_up(self.pos as u64, align as u64) as usize;
        assert!(start + len <= RDATA_LEN, "rdata overflow");
        self.pos = start + len;
        RDATA_VA + start as u32
    }

    fn put(&mut self, rva: u32, bytes: &[u8]) {
        let off = (rva - RDATA_VA) as usize;
        self.buf[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn put_u16(&mut self, rva: u32, value: u16) {
        let off = (rva - RDATA_VA) as usize;
        put_u16(&mut self.buf, off, value);
    }

    fn put_u32(&mut self, rva: u32, value: u32) {
        let off = (rva - RDATA_VA) as usize;
        put_u32(&mut self.buf, off, value);
    }

    fn put_u64(&mut self, rva: u32, value: u64) {
        let off = (rva - RDATA_VA) as usize;
        put_u64(&mut self.buf, off, value);
    }

    fn put_ptr(&mut self, rva: u32, value: u64, is64: bool) {
        if is64 {
            self.put_u64(rva, value);
        } else {
            self.put_u32(rva, value as u32);
        }
    }
}

/// Build a complete PE image in memory.
fn build(spec: &Spec) -> Vec<u8> {
    let ptr = if spec.is64 { 8usize } else { 4usize };
    let ordinal_flag = 1u64 << (if spec.is64 { 64 } else { 32 } - 1);
    let mut header = vec![0u8; HEADER_SIZE];
    let mut r = RData::new();

    // ---- DOS / COFF / optional header ------------------------------------
    put_u16(&mut header, 0, pe::DOS_MAGIC);
    put_u32(&mut header, 0x3C, 0x80);
    put_u32(&mut header, 0x80, pe::PE_SIGNATURE);
    let coff = 0x84;
    put_u16(&mut header, coff, if spec.is64 { 0x8664 } else { 0x014C });
    put_u16(&mut header, coff + 2, 2);
    put_u16(&mut header, coff + 16, if spec.is64 { 240 } else { 224 });
    put_u16(&mut header, coff + 18, 0x0102);
    let opt = coff + 20;
    put_u16(
        &mut header,
        opt,
        if spec.is64 {
            pe::PE32PLUS_MAGIC
        } else {
            pe::PE32_MAGIC
        },
    );
    put_u32(&mut header, opt + 16, TEXT_VA);
    if spec.is64 {
        put_u64(&mut header, opt + 24, spec.base);
    } else {
        put_u32(&mut header, opt + 28, spec.base as u32);
    }
    put_u32(&mut header, opt + 32, 0x1000);
    put_u32(&mut header, opt + 36, 0x200);
    put_u32(&mut header, opt + 56, 0x5000);
    put_u32(&mut header, opt + 60, HEADER_SIZE as u32);
    let (dir_count_off, dirs_off) = if spec.is64 {
        (opt + 108, opt + 112)
    } else {
        (opt + 92, opt + 96)
    };
    put_u16(&mut header, opt + if spec.is64 { 68 } else { 72 }, 3);
    put_u32(&mut header, dir_count_off, 16);

    // ---- sections --------------------------------------------------------
    let sec_table = opt + if spec.is64 { 240 } else { 224 };
    write_section(
        &mut header,
        sec_table,
        b".text\0\0\0",
        TEXT_VA,
        TEXT_LEN as u32,
        TEXT_RAW as u32,
        TEXT_LEN as u32,
        0x6000_0020,
    );
    write_section(
        &mut header,
        sec_table + 40,
        b".rdata\0\0",
        RDATA_VA,
        RDATA_LEN as u32,
        RDATA_RAW as u32,
        RDATA_LEN as u32,
        0x4000_0040,
    );

    // ---- standard and delay imports -------------------------------------
    let desc_rva = (!spec.imports.is_empty()).then(|| r.alloc((spec.imports.len() + 1) * 20, 4));
    let mut import_slots = Vec::new();
    for (module, symbols) in &spec.imports {
        let name_rva = r.alloc(module.len() + 1, 1);
        let mut name = module.as_bytes().to_vec();
        name.push(0);
        r.put(name_rva, &name);
        let lookup_rva = r.alloc((symbols.len() + 1) * ptr, 8);
        let iat_rva = r.alloc((symbols.len() + 1) * ptr, 8);
        let mut symbol_rvas = Vec::new();
        for symbol in symbols {
            let key = match symbol {
                Sym::Name(name) => name.clone(),
                Sym::Ordinal(ordinal) => format!("#{ordinal}"),
            };
            let name_rva = r.alloc(2 + key.len() + 1, 2);
            let mut blob = vec![0u8; 2];
            blob.extend_from_slice(key.as_bytes());
            blob.push(0);
            r.put(name_rva, &blob);
            symbol_rvas.push(name_rva);
        }
        import_slots.push((lookup_rva, name_rva, iat_rva, symbols, symbol_rvas));
    }
    for (i, (lookup_rva, name_rva, iat_rva, symbols, symbol_rvas)) in
        import_slots.iter().enumerate()
    {
        for (j, symbol) in symbols.iter().enumerate() {
            let value = match symbol {
                Sym::Name(_) => u64::from(symbol_rvas[j]),
                Sym::Ordinal(ordinal) => ordinal_flag | u64::from(*ordinal),
            };
            r.put_ptr(lookup_rva + (j * ptr) as u32, value, spec.is64);
        }
        let off = (desc_rva.expect("descriptor allocated") + (i * 20) as u32 - RDATA_VA) as usize;
        put_u32(&mut r.buf, off, *lookup_rva);
        put_u32(&mut r.buf, off + 12, *name_rva);
        put_u32(&mut r.buf, off + 16, *iat_rva);
    }
    if let Some(rva) = desc_rva {
        set_dir(
            &mut header,
            dirs_off,
            pe::DIR_IMPORT,
            rva,
            ((spec.imports.len() + 1) * 20) as u32,
        );
    }

    let delay_rva =
        (!spec.delay_imports.is_empty()).then(|| r.alloc((spec.delay_imports.len() + 1) * 32, 4));
    let mut delay_slots = Vec::new();
    for (module, symbols) in &spec.delay_imports {
        let name_rva = r.alloc(module.len() + 1, 1);
        let mut name = module.as_bytes().to_vec();
        name.push(0);
        r.put(name_rva, &name);
        let lookup_rva = r.alloc((symbols.len() + 1) * ptr, 8);
        let iat_rva = r.alloc((symbols.len() + 1) * ptr, 8);
        let mut symbol_rvas = Vec::new();
        for symbol in symbols {
            let key = match symbol {
                Sym::Name(name) => name.clone(),
                Sym::Ordinal(ordinal) => format!("#{ordinal}"),
            };
            let name_rva = r.alloc(2 + key.len() + 1, 2);
            let mut blob = vec![0u8; 2];
            blob.extend_from_slice(key.as_bytes());
            blob.push(0);
            r.put(name_rva, &blob);
            symbol_rvas.push(name_rva);
        }
        delay_slots.push((lookup_rva, name_rva, iat_rva, symbols, symbol_rvas));
    }
    for (i, (lookup_rva, name_rva, iat_rva, symbols, symbol_rvas)) in delay_slots.iter().enumerate()
    {
        for (j, symbol) in symbols.iter().enumerate() {
            let value = match symbol {
                Sym::Name(_) => u64::from(symbol_rvas[j]),
                Sym::Ordinal(ordinal) => ordinal_flag | u64::from(*ordinal),
            };
            r.put_ptr(lookup_rva + (j * ptr) as u32, value, spec.is64);
        }
        let off = (delay_rva.expect("descriptor allocated") + (i * 32) as u32 - RDATA_VA) as usize;
        put_u32(&mut r.buf, off + 4, *name_rva);
        put_u32(&mut r.buf, off + 12, *iat_rva);
        put_u32(&mut r.buf, off + 16, *lookup_rva);
    }
    if let Some(rva) = delay_rva {
        set_dir(
            &mut header,
            dirs_off,
            pe::DIR_DELAY_IMPORT,
            rva,
            ((spec.delay_imports.len() + 1) * 32) as u32,
        );
    }

    // ---- bound imports ----------------------------------------------------
    if !spec.bound_imports.is_empty() {
        let entry_count: usize = spec
            .bound_imports
            .iter()
            .map(|(_, _, forwarders)| 1 + forwarders.len())
            .sum();
        let bound_dir_rva = r.alloc(entry_count * 8, 4);
        // Module-name strings follow the descriptor/forwarder array, in
        // descriptor order: the first name offset therefore marks the end
        // of the array, exactly as the parser expects.
        let mut layout: Vec<(u32, u32, Vec<(u32, u32)>)> = Vec::new();
        for (module, timestamp, forwarders) in &spec.bound_imports {
            let name_rva = r.alloc(module.len() + 1, 1);
            let mut blob = module.as_bytes().to_vec();
            blob.push(0);
            r.put(name_rva, &blob);
            let mut refs = Vec::new();
            for (fmodule, ftimestamp) in forwarders {
                let frva = r.alloc(fmodule.len() + 1, 1);
                let mut fblob = fmodule.as_bytes().to_vec();
                fblob.push(0);
                r.put(frva, &fblob);
                refs.push((frva, *ftimestamp));
            }
            layout.push((name_rva, *timestamp, refs));
        }
        let bound_size = (RDATA_VA + r.pos as u32) - bound_dir_rva;
        let mut cursor = bound_dir_rva;
        for (name_rva, timestamp, refs) in &layout {
            let off = (cursor - RDATA_VA) as usize;
            put_u32(&mut r.buf, off, *timestamp);
            put_u16(&mut r.buf, off + 4, (name_rva - bound_dir_rva) as u16);
            put_u16(&mut r.buf, off + 6, refs.len() as u16);
            cursor += 8;
            for (frva, ftimestamp) in refs {
                let roff = (cursor - RDATA_VA) as usize;
                put_u32(&mut r.buf, roff, *ftimestamp);
                put_u16(&mut r.buf, roff + 4, (frva - bound_dir_rva) as u16);
                put_u16(&mut r.buf, roff + 6, 0);
                cursor += 8;
            }
        }
        set_dir(
            &mut header,
            dirs_off,
            pe::DIR_BOUND_IMPORT,
            bound_dir_rva,
            bound_size,
        );
    }

    // ---- exports ---------------------------------------------------------
    if !spec.exports.is_empty() {
        let n = spec.exports.len();
        let dir_rva = r.alloc(40, 4);
        let eat_rva = r.alloc(n * 4, 4);
        let names_rva = r.alloc(n * 4, 4);
        let ordinals_rva = r.alloc(n * 2, 2);
        let mut name_rvas = Vec::new();
        let mut forwarder_rvas = Vec::new();
        for (name, forwarder) in &spec.exports {
            let name_rva = r.alloc(name.len() + 1, 1);
            let mut blob = name.as_bytes().to_vec();
            blob.push(0);
            r.put(name_rva, &blob);
            name_rvas.push(name_rva);
            if let Some(forwarder) = forwarder {
                let forwarder_rva = r.alloc(forwarder.len() + 1, 1);
                let mut blob = forwarder.as_bytes().to_vec();
                blob.push(0);
                r.put(forwarder_rva, &blob);
                forwarder_rvas.push(Some(forwarder_rva));
            } else {
                forwarder_rvas.push(None);
            }
        }
        let export_size = RDATA_VA + r.pos as u32 - dir_rva;
        let off = (dir_rva - RDATA_VA) as usize;
        put_u32(&mut r.buf, off + 16, EXPORT_BASE);
        put_u32(&mut r.buf, off + 20, n as u32);
        put_u32(&mut r.buf, off + 24, n as u32);
        put_u32(&mut r.buf, off + 28, eat_rva);
        put_u32(&mut r.buf, off + 32, names_rva);
        put_u32(&mut r.buf, off + 36, ordinals_rva);
        for i in 0..n {
            let rva = forwarder_rvas[i].unwrap_or(TEXT_VA + (i * 4) as u32);
            r.put_u32(eat_rva + (i * 4) as u32, rva);
            r.put_u32(names_rva + (i * 4) as u32, name_rvas[i]);
            r.put_u16(ordinals_rva + (i * 2) as u32, i as u16);
        }
        set_dir(&mut header, dirs_off, pe::DIR_EXPORT, dir_rva, export_size);
    }

    // ---- base relocations ------------------------------------------------
    if !spec.relocs.is_empty() {
        let size = 8 + spec.relocs.len() * 2;
        let rva = r.alloc(size, 4);
        r.put_u32(rva, TEXT_VA);
        r.put_u32(rva + 4, size as u32);
        for (i, (offset, kind)) in spec.relocs.iter().enumerate() {
            r.put_u16(
                rva + 8 + (i * 2) as u32,
                (kind << 12) | (*offset as u16 & 0x0FFF),
            );
        }
        set_dir(&mut header, dirs_off, pe::DIR_BASE_RELOC, rva, size as u32);
    }

    // ---- TLS -------------------------------------------------------------
    if spec.tls {
        let header_len = if spec.is64 { 40usize } else { 24usize };
        let dir_rva = r.alloc(header_len, 8);
        let template_rva = r.alloc(0x20, 8);
        for i in 0..0x20u32 {
            r.buf[(template_rva - RDATA_VA + i) as usize] = 0xA0 + i as u8;
        }
        let index_rva = r.alloc(ptr, 8);
        let callbacks_rva = r.alloc(ptr * 2, 8);
        r.put_ptr(callbacks_rva, spec.base + u64::from(TEXT_VA), spec.is64);
        r.put_ptr(callbacks_rva + ptr as u32, 0, spec.is64);
        let off = (dir_rva - RDATA_VA) as usize;
        r.put_ptr(dir_rva, spec.base + u64::from(template_rva), spec.is64);
        r.put_ptr(
            dir_rva + ptr as u32,
            spec.base + u64::from(template_rva) + 0x20,
            spec.is64,
        );
        r.put_ptr(
            dir_rva + (ptr * 2) as u32,
            spec.base + u64::from(index_rva),
            spec.is64,
        );
        r.put_ptr(
            dir_rva + (ptr * 3) as u32,
            spec.base + u64::from(callbacks_rva),
            spec.is64,
        );
        r.put_u32(dir_rva + (ptr * 4) as u32, 0);
        r.put_u32(dir_rva + (ptr * 4 + 4) as u32, 0);
        set_dir(
            &mut header,
            dirs_off,
            pe::DIR_TLS,
            dir_rva,
            header_len as u32,
        );
        let _ = off;
    }

    // ---- resources ---------------------------------------------------------
    if spec.resources {
        let dir_rva = r.alloc(24, 4);
        let sub_rva = r.alloc(24, 4);
        let leaf_rva = r.alloc(16, 4);
        let data_rva = r.alloc(5, 1);
        r.put(data_rva, b"hello");
        let dir_size = (RDATA_VA + r.pos as u32) - dir_rva;
        // Root: one ID entry -> subdirectory.
        r.put_u16(dir_rva + 14, 1);
        r.put_u32(dir_rva + 16, 10);
        r.put_u32(dir_rva + 20, 0x8000_0000 | (sub_rva - dir_rva));
        // Subdirectory: one ID entry -> leaf data entry.
        r.put_u16(sub_rva + 14, 1);
        r.put_u32(sub_rva + 16, 1);
        r.put_u32(sub_rva + 20, leaf_rva - dir_rva);
        // Leaf data entry.
        r.put_u32(leaf_rva, data_rva);
        r.put_u32(leaf_rva + 4, 5);
        set_dir(&mut header, dirs_off, pe::DIR_RESOURCE, dir_rva, dir_size);
    }

    // ---- exceptions --------------------------------------------------------
    if spec.exceptions {
        let dir_rva = r.alloc(24, 4);
        let unwind_rva = r.alloc(4, 4);
        r.put(unwind_rva, &[1, 0, 0, 0]); // UNWIND_INFO version 1
        for i in 0..2u32 {
            let entry = dir_rva + i * 12;
            r.put_u32(entry, TEXT_VA + i * 0x10);
            r.put_u32(entry + 4, TEXT_VA + (i + 1) * 0x10);
            r.put_u32(entry + 8, unwind_rva);
        }
        set_dir(&mut header, dirs_off, pe::DIR_EXCEPTION, dir_rva, 24);
    }

    // ---- debug -------------------------------------------------------------
    if spec.debug_dir {
        let dir_rva = r.alloc(28, 4);
        let blob_rva = r.alloc(8, 4);
        r.put(blob_rva, b"RSDS1234");
        let file_off = (RDATA_RAW as u32) + (blob_rva - RDATA_VA);
        r.put_u32(dir_rva + 4, 0x1234_5678);
        r.put_u16(dir_rva + 8, 1);
        r.put_u16(dir_rva + 10, 2);
        r.put_u32(dir_rva + 12, 2); // IMAGE_DEBUG_TYPE_CODEVIEW
        r.put_u32(dir_rva + 16, 8);
        r.put_u32(dir_rva + 20, blob_rva);
        r.put_u32(dir_rva + 24, file_off);
        set_dir(&mut header, dirs_off, pe::DIR_DEBUG, dir_rva, 28);
    }

    // ---- assemble --------------------------------------------------------
    let mut text = vec![0x90u8; TEXT_LEN];
    if !spec.relocs.is_empty() {
        put_u32(&mut text, 0x10, spec.base as u32);
        put_u64(&mut text, 0x18, spec.base + 0x1234);
    }
    let mut out = header;
    out.extend_from_slice(&text);
    out.extend_from_slice(&r.buf);
    out
}

fn write_section(
    header: &mut [u8],
    off: usize,
    name: &[u8; 8],
    va: u32,
    vsize: u32,
    raw_off: u32,
    raw_size: u32,
    chars: u32,
) {
    header[off..off + 8].copy_from_slice(name);
    put_u32(header, off + 8, vsize);
    put_u32(header, off + 12, va);
    put_u32(header, off + 16, raw_size);
    put_u32(header, off + 20, raw_off);
    put_u32(header, off + 36, chars);
}

fn set_dir(bytes: &mut [u8], dirs_off: usize, index: usize, rva: u32, size: u32) {
    put_u32(bytes, dirs_off + index * 8, rva);
    put_u32(bytes, dirs_off + index * 8 + 4, size);
}

fn set_directory(bytes: &mut [u8], is64: bool, index: usize, rva: u32, size: u32) {
    let opt = 0x98;
    let dirs = opt + if is64 { 112 } else { 96 };
    put_u32(bytes, dirs + index * 8, rva);
    put_u32(bytes, dirs + index * 8 + 4, size);
}

fn directory_entry(bytes: &[u8], is64: bool, index: usize) -> (u32, u32) {
    let opt = 0x98;
    let dirs = opt + if is64 { 112 } else { 96 };
    let base = dirs + index * 8;
    (
        u32::from_le_bytes(bytes[base..base + 4].try_into().unwrap()),
        u32::from_le_bytes(bytes[base + 4..base + 8].try_into().unwrap()),
    )
}

fn file_offset(image: &PeImage, rva: u32) -> usize {
    image
        .offset_for_rva(rva)
        .expect("directory backed by file bytes")
}

// -------------------------------------------------------------------------
// Parsing tests
// -------------------------------------------------------------------------

#[test]
fn parse_both_pe_flavours() {
    for is64 in [false, true] {
        let bytes = build(&Spec::full(is64));
        let image = PeImage::parse(&bytes).unwrap();
        assert_eq!(
            image.arch,
            if is64 { GuestArch::X64 } else { GuestArch::X86 }
        );
        assert_eq!(image.machine.arch(), Some(image.arch));
        assert_eq!(image.image_base, 0x1000_0000);
        assert_eq!(image.entry_rva, TEXT_VA);
        assert_eq!(image.sections.len(), 2);
        assert_eq!(image.sections[0].name, ".text");
        assert_eq!(image.sections[1].name, ".rdata");
        assert_eq!(image.imports.len(), 2);
        assert_eq!(image.imports[0].module, "kernel32.dll");
        assert_eq!(image.delay_imports().len(), 1);
        assert_eq!(image.delay_imports()[0].module, "delay.dll");
        assert_eq!(image.exports.len(), 2);
        assert_eq!(image.relocations.len(), 3);
        assert!(image.tls.is_some());
        assert_eq!(image.tls_callbacks().len(), 1);
    }
}

#[test]
fn rva_mapping_and_zero_fill() {
    let bytes = build(&Spec::native(false));
    let image = PeImage::parse(&bytes).unwrap();
    assert_eq!(image.offset_for_rva(0x80), Some(0x80));
    assert_eq!(image.offset_for_rva(TEXT_VA), Some(TEXT_RAW));
    assert_eq!(image.offset_for_rva(RDATA_VA), Some(RDATA_RAW));
    assert_eq!(image.read_rva(TEXT_VA + 0x10, 4).unwrap()[0], 0x00);
    assert!(image.section_for_rva(0x80).is_none());
    assert_eq!(
        image.section_for_rva(RDATA_VA).map(|s| s.name.as_str()),
        Some(".rdata")
    );
    assert!(image.read_rva(TEXT_VA + 0x1FE, 4).is_none());

    // Widen .rdata virtually: the tail is zero filled but has no file offset.
    let mut bytes = bytes;
    let sec_table = 0x98 + 224 + 40;
    put_u32(&mut bytes, sec_table + 8, 0x2000);
    let image = PeImage::parse(&bytes).unwrap();
    assert!(image.offset_for_rva(0x3000).is_none());
    assert!(image.read_rva(0x3000, 16).is_none());
    assert_eq!(image.read_rva_owned(0x3000, 16), Some(vec![0u8; 16]));
    assert!(image.section_for_rva(0x3000).is_some());
}

#[test]
fn import_thunks_are_decoded() {
    for is64 in [false, true] {
        let bytes = build(&Spec::full(is64));
        let image = PeImage::parse(&bytes).unwrap();
        let thunks = imports::parse_thunks(&image, &image.imports[0]).unwrap();
        assert_eq!(thunks.len(), 2);
        assert_eq!(
            thunks[0].symbol,
            ImportSymbol::Name("ExitProcess".to_owned())
        );
        assert_eq!(thunks[1].symbol, ImportSymbol::Ordinal(5));
        assert_ne!(thunks[0].iat_rva, thunks[1].iat_rva);
        let delay = imports::parse_thunks(&image, &image.delay_imports()[0]).unwrap();
        assert_eq!(delay[0].symbol, ImportSymbol::Name("DelayFunc".to_owned()));
    }
}

#[test]
fn export_lookup_and_forwarders() {
    let bytes = build(&Spec::native(false));
    let image = PeImage::parse(&bytes).unwrap();
    let local = exports::find_by_name(&image.exports, "LocalFunc").unwrap();
    assert_eq!(local.ordinal, EXPORT_BASE as u16);
    assert_eq!(local.rva, TEXT_VA);
    assert!(local.forwarder.is_none());
    let forwarded = exports::find_by_ordinal(&image.exports, (EXPORT_BASE + 1) as u16).unwrap();
    assert_eq!(forwarded.forwarder.as_deref(), Some("test.LocalFunc"));
    assert_eq!(exports::find_by_name(&image.exports, "missing"), None);
    assert_eq!(
        exports::find_by_name_ci(&image.exports, "localfunc").map(|e| e.name.as_str()),
        Some("LocalFunc")
    );
    assert_eq!(
        image
            .resolve_forwarder("test.LocalFunc")
            .map(|e| e.name.as_str()),
        Some("LocalFunc")
    );
    assert_eq!(
        exports::parse_forwarder("kernel32.Sleep"),
        Some(("kernel32", ForwarderSymbol::Name("Sleep")))
    );
    assert_eq!(
        exports::parse_forwarder("ntdll.#42"),
        Some(("ntdll", ForwarderSymbol::Ordinal(42)))
    );
    assert_eq!(image.export_base(), EXPORT_BASE);
}

#[test]
fn relocation_and_tls_directories_decode() {
    let bytes = build(&Spec::native(true));
    let image = PeImage::parse(&bytes).unwrap();
    assert_eq!(
        image.relocations[0],
        RelocEntry {
            rva: 0x1010,
            kind: relocations::IMAGE_REL_BASED_HIGHLOW
        }
    );
    assert_eq!(
        image.relocations[1],
        RelocEntry {
            rva: 0x1018,
            kind: relocations::IMAGE_REL_BASED_DIR64
        }
    );
    assert_eq!(
        image.relocations[2],
        RelocEntry {
            rva: 0x1020,
            kind: relocations::IMAGE_REL_BASED_ABSOLUTE
        }
    );
    let tls = image.tls.unwrap();
    assert_eq!(tls.end_rva - tls.start_rva, 0x20);
    assert_eq!(
        image.tls_callbacks()[0],
        image.image_base + u64::from(TEXT_VA)
    );
}

#[test]
fn malformed_images_are_rejected_without_panicking() {
    let good = build(&Spec::native(false));
    let cases: Vec<Vec<u8>> = {
        let mut bad = good.clone();
        bad[0] = b'X';
        let mut sig = good.clone();
        put_u32(&mut sig, 0x80, 0x1234_5678);
        let mut magic = good.clone();
        put_u16(&mut magic, 0x98, 0x9999);
        let mut small_opt = good.clone();
        put_u16(&mut small_opt, 0x84 + 16, 4);
        let mut sec = good.clone();
        let sec_table = 0x98 + 224 + 40;
        put_u32(&mut sec, sec_table + 20, 0xFFFF_F000);
        let mut import_rva = good.clone();
        set_directory(&mut import_rva, false, pe::DIR_IMPORT, 0xFFFF_F000, 40);
        let mut reloc = good.clone();
        set_directory(&mut reloc, false, pe::DIR_BASE_RELOC, 0x2100, 8);
        let mut tls = good.clone();
        set_directory(&mut tls, false, pe::DIR_TLS, 0xFFFF_FF00, 24);
        vec![
            Vec::new(),
            vec![b'M', b'Z'],
            bad,
            sig,
            magic,
            small_opt,
            sec,
            import_rva,
            reloc,
            tls,
        ]
    };
    for bytes in &cases {
        let result = std::panic::catch_unwind(|| PeImage::parse(bytes));
        let err = match result {
            Ok(Err(err)) => err,
            Ok(Ok(_)) => panic!("malformed image was accepted"),
            Err(_) => panic!("parse panicked on malformed input"),
        };
        assert!(
            matches!(err, NexError::InvalidImage(_)),
            "unexpected error: {err:?}"
        );
    }
}

// -------------------------------------------------------------------------
// Loader tests
// -------------------------------------------------------------------------

fn iat_value(mem: &WindowsMemory, addr: u64, is64: bool) -> u64 {
    if is64 {
        mem.read_u64(addr).unwrap()
    } else {
        u64::from(mem.read_u32(addr).unwrap())
    }
}

#[test]
fn loader_maps_image_and_patches_native_iat() {
    for is64 in [false, true] {
        let bytes = build(&Spec::native(is64));
        let mut loader = Loader::new();
        let mut mem = WindowsMemory::new();
        let mut win32 = Win32::new();
        let base = loader
            .load_bytes("TEST.EXE", &bytes, &mut mem, &mut win32)
            .unwrap();
        assert_eq!(loader.entry_point(base), Some(base + u64::from(TEXT_VA)));
        assert!(loader.find("test.exe").is_some());
        assert_eq!(loader.modules.len(), 1);

        let module = loader.find("test.exe").unwrap();
        let iat = module.image.imports[0].address_rva;
        let first = iat_value(&mem, base + u64::from(iat), is64);
        let second = iat_value(&mem, base + u64::from(iat) + if is64 { 8 } else { 4 }, is64);
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_eq!(
            loader
                .callback_for_address(first)
                .map(|c| c.symbol.as_str()),
            Some("ExitProcess")
        );
        assert_eq!(
            loader
                .callback_for_address(second)
                .map(|c| c.symbol.as_str()),
            Some("#5")
        );
        assert!(loader.is_callback_address(first));
        assert_eq!(
            loader.resolve_import_address("KERNEL32.DLL", "ExitProcess"),
            first
        );
        // Dispatching is a no-op for unmapped callback ids but must not crash.
        let _ = loader.dispatch_callback(first, &[], &mut win32);

        // Headers and .text were mapped with usable protections.
        assert_eq!(mem.read_u8(base).unwrap(), b'M');
        assert_eq!(mem.read_u8(base + u64::from(TEXT_VA)).unwrap(), 0x90);
    }
}

#[test]
fn loader_applies_relocations_at_relocated_base() {
    let spec = Spec::native(true);
    let preferred = spec.base;
    let bytes = build(&spec);
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    // Force a rebase by occupying the preferred address first.
    mem.reserve(preferred, 0x1000).unwrap();
    let base = loader
        .load_bytes("reloc.exe", &bytes, &mut mem, &mut win32)
        .unwrap();
    assert_ne!(base, preferred);
    let delta = base.wrapping_sub(preferred);
    assert_eq!(
        mem.read_u64(base + u64::from(TEXT_VA) + 0x18).unwrap(),
        preferred + 0x1234 + delta
    );
    assert_eq!(
        mem.read_u32(base + u64::from(TEXT_VA) + 0x10).unwrap(),
        (preferred as u32).wrapping_add(delta as u32)
    );
    // HIGHLOW is a 32-bit fixup only: the dword after the site is
    // unrelated .text bytes and must not gain the delta's high bits.
    assert_eq!(
        mem.read_u32(base + u64::from(TEXT_VA) + 0x14).unwrap(),
        0x9090_9090
    );
    // A second application at the same base is a no-op.
    assert_eq!(loader.apply_relocations(base, &mut mem).unwrap(), 0);
}

#[test]
fn loader_initializes_tls() {
    let bytes = build(&Spec::native(false));
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("tls.exe", &bytes, &mut mem, &mut win32)
        .unwrap();
    assert!(loader.initialize_tls(base, &mut mem).unwrap());
    let module = loader.find("tls.exe").unwrap();
    let tls = module.image.tls.unwrap();
    assert_eq!(module.tls_callbacks(), [base + u64::from(TEXT_VA)]);
    assert_eq!(mem.read_u8(base + u64::from(tls.start_rva)).unwrap(), 0xA0);
    assert_eq!(
        mem.read_u8(base + u64::from(tls.start_rva) + 0x1F).unwrap(),
        0xA0 + 0x1F
    );
    let index = mem.read_u32(base + u64::from(tls.index_rva)).unwrap();
    assert_eq!(index, 0);
}

fn temp_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("nexarch-loader-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn loader_resolves_recursive_imports_forwarders_and_overrides() {
    let dir = temp_dir("deps");
    let mut mydll = Spec::new(false, 0x1100_0000);
    mydll
        .exports
        .push(("MyFunction".to_owned(), Some("delay.DelayFunc".to_owned())));
    let mydll_path = dir.join("mydll.dll");
    std::fs::write(&mydll_path, build(&mydll)).unwrap();

    let mut delay = Spec::new(false, 0x1200_0000);
    delay.exports.push(("DelayFunc".to_owned(), None));
    let delay_path = dir.join("delay.dll");
    std::fs::write(&delay_path, build(&delay)).unwrap();

    // An override wins over the search path.
    let mut ghost = Spec::new(false, 0x1300_0000);
    ghost.exports.push(("GhostFunc".to_owned(), None));
    let ghost_path = dir.join("ghost-override.dll");
    std::fs::write(&ghost_path, build(&ghost)).unwrap();

    let mut main_spec = Spec::native(false);
    main_spec
        .imports
        .push(("MYDLL.DLL".to_owned(), vec![Sym::name("MyFunction")]));
    main_spec
        .imports
        .push(("ghost.dll".to_owned(), vec![Sym::name("GhostFunc")]));
    main_spec
        .delay_imports
        .push(("delay.dll".to_owned(), vec![Sym::name("DelayFunc")]));

    let mut loader = Loader::new();
    loader.add_search_path(dir.clone());
    loader.set_override("GHOST.DLL", ghost_path.clone());
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("main.exe", &build(&main_spec), &mut mem, &mut win32)
        .unwrap();

    assert!(loader.find("MYDLL").is_some());
    let _mydll_base = loader.find("mydll.dll").unwrap().base;
    let delay_base = loader.find("delay.dll").unwrap().base;
    let ghost_base = loader.find("ghost").unwrap().base;
    assert_eq!(
        loader.find("ghost").unwrap().path,
        ghost_path.to_string_lossy()
    );

    let image = &loader.find("main.exe").unwrap().image;
    let iat_mydll = image.imports[1].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat_mydll), false),
        delay_base + 0x1000
    );
    let iat_ghost = image.imports[2].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat_ghost), false),
        ghost_base + 0x1000
    );
    let iat_delay = image.delay_imports()[0].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat_delay), false),
        delay_base + 0x1000
    );
}

#[test]
fn unresolved_import_is_an_error() {
    let mut spec = Spec::new(false, 0x1400_0000);
    spec.imports
        .push(("missing.dll".to_owned(), vec![Sym::name("Nope")]));
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let err = loader
        .load_bytes("missing.exe", &build(&spec), &mut mem, &mut win32)
        .unwrap_err();
    assert!(
        matches!(err, NexError::UnresolvedImport(_)),
        "unexpected error: {err:?}"
    );
    assert!(err.to_string().contains("missing"));
    // Failure cleanup: nothing mapped, nothing registered, no callbacks,
    // and the failure is still available as a dependency report.
    assert!(loader.modules.is_empty());
    assert!(loader.callbacks().is_empty());
    assert!(mem.query(0x1400_0000).is_none());
    let graph = loader.last_failure_graph().expect("failure graph retained");
    assert_eq!(graph.unresolved.len(), 1);
    assert_eq!(graph.unresolved[0].symbol, "Nope");
    assert_eq!(graph.unresolved[0].reason, UnresolvedReason::MissingModule);
    assert_eq!(graph.unresolved[0].target_module, "missing");
}

#[test]
fn loader_writes_are_visible_through_shared_views() {
    // WP2.1: the memory handed to the loader is the authoritative shared
    // address space — here the very memory inside `Win32`, exactly as
    // `NexArch::load` wires it.  A view taken before the load (as the CPU
    // holds) must observe the mapped image and the patched IAT at once.
    let bytes = build(&Spec::native(false));
    let mut loader = Loader::new();
    let mut win32 = Win32::new();
    let mut cpu_view = win32.memory.shared_view();
    let mut load_view = win32.memory.shared_view();
    let base = loader
        .load_bytes("shared.exe", &bytes, &mut load_view, &mut win32)
        .unwrap();

    let module = loader.find("shared.exe").unwrap();
    let iat = module.image.imports[0].address_rva;
    let iat_addr = base + u64::from(iat);
    let via_cpu = iat_value(&cpu_view, iat_addr, false);
    let via_api = iat_value(&win32.memory, iat_addr, false);
    assert_ne!(via_cpu, 0);
    assert_eq!(via_cpu, via_api);
    assert_eq!(cpu_view.read_u8(base).unwrap(), b'M');
    assert_eq!(
        cpu_view.read_u8(base + u64::from(TEXT_VA)).unwrap(),
        win32.memory.read_u8(base + u64::from(TEXT_VA)).unwrap()
    );

    // A write through the pre-load CPU view is visible through Win32,
    // and a protection change through Win32 constrains the CPU view.
    let page = cpu_view
        .allocate(0x1000, nexarch_common::Protect::ReadWrite)
        .unwrap();
    cpu_view.write_u32(page, 0xfeed).unwrap();
    assert_eq!(win32.memory.read_u32(page).unwrap(), 0xfeed);
    win32
        .memory
        .protect(page, 0x1000, nexarch_common::Protect::Read)
        .unwrap();
    assert!(cpu_view.write_u8(page, 1).is_err());
    assert!(cpu_view.read_u8(page).is_ok());
}

#[test]
fn load_bytes_is_idempotent() {
    let bytes = build(&Spec::native(true));
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let first = loader
        .load_bytes("same.exe", &bytes, &mut mem, &mut win32)
        .unwrap();
    let second = loader
        .load_bytes("SAME.EXE", &bytes, &mut mem, &mut win32)
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(loader.modules.len(), 1);
}

// -------------------------------------------------------------------------
// WP2.2: bound imports and validated directories
// -------------------------------------------------------------------------

#[test]
fn bound_imports_parse_without_trusting_ref_counts() {
    let mut spec = Spec::new(false, 0x1A00_0000);
    spec.bound_imports = vec![
        (
            "kernel32.dll".to_owned(),
            0x1111_1111,
            vec![
                ("ntdll.dll".to_owned(), 0x2222_2222),
                ("kernelbase.dll".to_owned(), 0x3333_3333),
            ],
        ),
        ("mydll.dll".to_owned(), 0x4444_4444, Vec::new()),
    ];
    let bytes = build(&spec);
    let image = PeImage::parse(&bytes).unwrap();
    assert_eq!(image.bound_imports.len(), 2);
    assert_eq!(image.bound_imports[0].module, "kernel32.dll");
    assert_eq!(image.bound_imports[0].timestamp, 0x1111_1111);
    assert_eq!(image.bound_imports[0].forwarders.len(), 2);
    assert_eq!(
        image.bound_imports[0].forwarders[1].module,
        "kernelbase.dll"
    );
    assert_eq!(image.bound_imports[0].forwarders[1].timestamp, 0x3333_3333);
    assert_eq!(image.bound_imports[1].module, "mydll.dll");
    assert!(image.bound_imports[1].forwarders.is_empty());
    assert_eq!(
        dll::dependency_names(&image),
        vec!["kernel32.dll".to_owned(), "mydll.dll".to_owned()]
    );

    let (bound_rva, _) = directory_entry(&bytes, false, pe::DIR_BOUND_IMPORT);
    let off = file_offset(&image, bound_rva);

    // A forwarder count far beyond the directory must be rejected, not chased.
    let mut bad = bytes.clone();
    put_u16(&mut bad, off + 6, 99);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // A name offset outside the directory must be rejected.
    let mut bad = bytes.clone();
    put_u16(&mut bad, off + 4, 0xFFF0);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // A declared size that cuts the array short must be rejected.
    let mut bad = bytes.clone();
    set_directory(&mut bad, false, pe::DIR_BOUND_IMPORT, bound_rva, 8);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));
}

#[test]
fn resource_exception_and_debug_directories_parse() {
    let mut spec = Spec::new(true, 0x1B00_0000);
    spec.resources = true;
    spec.exceptions = true;
    spec.debug_dir = true;
    let bytes = build(&spec);
    let image = PeImage::parse(&bytes).unwrap();

    let resources = image.resource_info.expect("resources validated");
    assert_eq!(
        resources.root_rva,
        directory_entry(&bytes, true, pe::DIR_RESOURCE).0
    );
    assert_eq!(resources.root_entries, 1);
    assert_eq!(resources.total_entries, 2);
    assert_eq!(resources.leaf_count, 1);
    assert_eq!(resources.max_depth, 2);

    assert_eq!(image.exceptions.len(), 2);
    assert_eq!(image.exceptions[0].begin_rva, TEXT_VA);
    assert_eq!(image.exceptions[0].end_rva, TEXT_VA + 0x10);
    assert_eq!(image.exceptions[1].begin_rva, TEXT_VA + 0x10);
    assert_eq!(image.exceptions[1].end_rva, TEXT_VA + 0x20);
    assert_ne!(image.exceptions[0].unwind_rva, 0);

    assert_eq!(image.debug_entries.len(), 1);
    assert_eq!(image.debug_entries[0].entry_type, 2);
    assert_eq!(image.debug_entries[0].timestamp, 0x1234_5678);
    assert_eq!(image.debug_entries[0].size_of_data, 8);
    assert_ne!(image.debug_entries[0].pointer_to_raw_data, 0);
}

#[test]
fn malformed_directories_and_guest_counts_are_rejected() {
    let assert_invalid = |bytes: &[u8]| {
        assert!(
            matches!(PeImage::parse(bytes), Err(NexError::InvalidImage(_))),
            "malformed image unexpectedly accepted"
        );
    };

    // -- resources / exceptions / debug (PE32+ fixture) --
    let mut spec = Spec::new(true, 0x1B10_0000);
    spec.resources = true;
    spec.exceptions = true;
    spec.debug_dir = true;
    let good = build(&spec);
    let image = PeImage::parse(&good).unwrap();

    // Resource entry count claims far more entries than the directory holds.
    let (res_rva, _) = directory_entry(&good, true, pe::DIR_RESOURCE);
    let mut bad = good.clone();
    put_u16(&mut bad, file_offset(&image, res_rva) + 14, 0xFFFF);
    assert_invalid(&bad);

    // Resource subdirectory pointing back at the root (cycle).
    let mut bad = good.clone();
    put_u32(&mut bad, file_offset(&image, res_rva) + 20, 0x8000_0000);
    assert_invalid(&bad);

    // Exception directory size not a multiple of a RUNTIME_FUNCTION.
    let (exc_rva, _) = directory_entry(&good, true, pe::DIR_EXCEPTION);
    let mut bad = good.clone();
    set_directory(&mut bad, true, pe::DIR_EXCEPTION, exc_rva, 13);
    assert_invalid(&bad);

    // Second exception entry starts before the first one ends.
    let mut bad = good.clone();
    put_u32(&mut bad, file_offset(&image, exc_rva) + 12, TEXT_VA);
    assert_invalid(&bad);

    // Debug directory size not a multiple of IMAGE_DEBUG_DIRECTORY, and a
    // debug data pointer outside the file.
    let (dbg_rva, _) = directory_entry(&good, true, pe::DIR_DEBUG);
    let mut bad = good.clone();
    set_directory(&mut bad, true, pe::DIR_DEBUG, dbg_rva, 27);
    assert_invalid(&bad);
    let mut bad = good.clone();
    put_u32(&mut bad, file_offset(&image, dbg_rva) + 24, 0x7FFF_F000);
    assert_invalid(&bad);

    // -- exports / imports (PE32 fixture with real tables) --
    let good32 = build(&Spec::native(false));
    let image32 = PeImage::parse(&good32).unwrap();

    // Export count claiming 4 billion functions.
    let (exp_rva, _) = directory_entry(&good32, false, pe::DIR_EXPORT);
    let mut bad = good32.clone();
    put_u32(&mut bad, file_offset(&image32, exp_rva) + 20, u32::MAX);
    assert_invalid(&bad);

    // Export name ordinal index beyond the function table.
    let exp_off = file_offset(&image32, exp_rva);
    let ordinals_rva = u32::from_le_bytes(good32[exp_off + 36..exp_off + 40].try_into().unwrap());
    let mut bad = good32.clone();
    put_u16(&mut bad, file_offset(&image32, ordinals_rva), 99);
    assert_invalid(&bad);

    // Import directory declared too small for its descriptor array.
    let (imp_rva, _) = directory_entry(&good32, false, pe::DIR_IMPORT);
    let mut bad = good32.clone();
    set_directory(&mut bad, false, pe::DIR_IMPORT, imp_rva, 10);
    assert_invalid(&bad);
}

#[test]
fn section_alignment_edge_cases() {
    let good = build(&Spec::native(false));
    let opt = 0x98usize; // PE32 optional header in this fixture

    // Non-power-of-two section alignment.
    let mut bad = good.clone();
    put_u32(&mut bad, opt + 32, 0x3000);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // SizeOfImage not aligned to SectionAlignment.
    let mut bad = good.clone();
    put_u32(&mut bad, opt + 56, 0x5001);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // A section VA that is not SectionAlignment-aligned.
    let sec_table = opt + 224;
    let mut bad = good.clone();
    put_u32(&mut bad, sec_table + 40 + 12, RDATA_VA + 1);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // Overlapping sections.
    let mut bad = good.clone();
    put_u32(&mut bad, sec_table + 40 + 12, TEXT_VA);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // VirtualSize == 0: the span falls back to SizeOfRawData.
    let mut zero_vs = good.clone();
    put_u32(&mut zero_vs, sec_table + 40 + 8, 0);
    let image = PeImage::parse(&zero_vs).unwrap();
    assert_eq!(image.sections[1].virtual_size, 0);
    assert_eq!(image.sections[1].virtual_span(), image.sections[1].raw_size);

    // Small SectionAlignment equal to FileAlignment (old toolchains):
    // parses and loads at the preferred base.
    let mut small = good.clone();
    put_u32(&mut small, opt + 32, 0x200);
    let image = PeImage::parse(&small).unwrap();
    assert_eq!(image.section_alignment, 0x200);
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("small.exe", &small, &mut mem, &mut win32)
        .unwrap();
    assert_eq!(base, 0x1000_0000);
    assert_eq!(mem.read_u8(base).unwrap(), b'M');
}

#[test]
fn tiny_section_below_page_alignment_maps() {
    // One section at RVA 0x200 with SectionAlignment == FileAlignment ==
    // 0x200: the section is not page-aligned and shares the header page.
    let mut image = vec![0u8; 0x400];
    image[0..2].copy_from_slice(b"MZ");
    put_u32(&mut image, 0x3C, 0x80);
    put_u32(&mut image, 0x80, pe::PE_SIGNATURE);
    let coff = 0x84;
    put_u16(&mut image, coff, 0x014C);
    put_u16(&mut image, coff + 2, 1);
    put_u16(&mut image, coff + 16, 224);
    let opt = coff + 20;
    put_u16(&mut image, opt, pe::PE32_MAGIC);
    put_u32(&mut image, opt + 16, 0x200);
    put_u32(&mut image, opt + 28, 0x1000_0000);
    put_u32(&mut image, opt + 32, 0x200);
    put_u32(&mut image, opt + 36, 0x200);
    put_u32(&mut image, opt + 56, 0x400);
    put_u32(&mut image, opt + 60, 0x200);
    put_u32(&mut image, opt + 92, 16);
    let sec = opt + 224;
    image[sec..sec + 6].copy_from_slice(b".text\0");
    put_u32(&mut image, sec + 8, 0x10);
    put_u32(&mut image, sec + 12, 0x200);
    put_u32(&mut image, sec + 16, 0x200);
    put_u32(&mut image, sec + 20, 0x200);
    put_u32(&mut image, sec + 36, 0x6000_0020);
    image[0x200] = 0xC3;

    let parsed = PeImage::parse(&image).unwrap();
    assert_eq!(parsed.sections[0].virtual_address, 0x200);

    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("tiny.exe", &image, &mut mem, &mut win32)
        .unwrap();
    assert_eq!(base, 0x1000_0000);
    assert_eq!(mem.read_u8(base).unwrap(), b'M');
    assert_eq!(mem.read_u8(base + 0x200).unwrap(), 0xC3);
}

// -------------------------------------------------------------------------
// WP2.2: loader graph, cycles, forwarders, cleanup, identity
// -------------------------------------------------------------------------

fn write_dll(dir: &std::path::Path, file_name: &str, spec: &Spec) -> PathBuf {
    let path = dir.join(file_name);
    std::fs::write(&path, build(spec)).unwrap();
    path
}

#[test]
fn nested_dependencies_have_deterministic_load_order_and_graph() {
    let dir = temp_dir("wp22-nested");
    let mut c = Spec::new(false, 0x1C00_0000);
    c.exports.push(("CFunc".to_owned(), None));
    write_dll(&dir, "c.dll", &c);
    let mut b = Spec::new(false, 0x1B00_0000);
    b.imports
        .push(("c.dll".to_owned(), vec![Sym::name("CFunc")]));
    b.exports.push(("BFunc".to_owned(), None));
    write_dll(&dir, "b.dll", &b);
    let mut a = Spec::new(false, 0x1A80_0000);
    a.imports
        .push(("c.dll".to_owned(), vec![Sym::name("CFunc")]));
    a.exports.push(("AFunc".to_owned(), None));
    write_dll(&dir, "a.dll", &a);

    let mut main_spec = Spec::new(false, 0x1D00_0000);
    main_spec
        .imports
        .push(("b.dll".to_owned(), vec![Sym::name("BFunc")]));
    main_spec
        .imports
        .push(("a.dll".to_owned(), vec![Sym::name("AFunc")]));
    main_spec
        .delay_imports
        .push(("c.dll".to_owned(), vec![Sym::name("CFunc")]));
    let main_bytes = build(&main_spec);

    let load_once = |dir: &std::path::Path| {
        let mut loader = Loader::new();
        loader.add_search_path(dir.to_path_buf());
        let mut mem = WindowsMemory::new();
        let mut win32 = Win32::new();
        loader
            .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
            .unwrap();
        loader
    };

    let loader = load_once(&dir);
    // Registration (mapping) order is depth-first in descriptor order.
    let registered: Vec<String> = loader.modules.iter().map(|m| m.name.clone()).collect();
    assert_eq!(registered, vec!["main.exe", "b", "c", "a"]);

    let graph = loader.dependency_graph();
    assert!(graph.is_complete(), "unresolved: {:?}", graph.unresolved);
    // Load order: dependencies before dependents, registration tie-breaks.
    assert_eq!(graph.load_order, vec!["c", "b", "a", "main.exe"]);
    assert_eq!(loader.load_order(), graph.load_order);

    let main_node = graph.module("MAIN.EXE").unwrap();
    let kinds: Vec<(String, ImportKind)> = main_node
        .dependencies
        .iter()
        .map(|e| (e.to_module.clone(), e.kind))
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("b".to_owned(), ImportKind::Standard),
            ("a".to_owned(), ImportKind::Standard),
            ("c".to_owned(), ImportKind::DelayLoad),
        ]
    );
    assert!(
        main_node
            .dependencies
            .iter()
            .all(|e| e.resolved && e.target_loaded)
    );

    // The restricted graph contains only the root and its dependencies.
    let sub = loader.dependency_graph_for("b.dll");
    assert_eq!(sub.load_order, vec!["c", "b"]);

    // A second, independent load produces the identical graph shape.
    let loader2 = load_once(&dir);
    let graph2 = loader2.dependency_graph();
    assert_eq!(graph.load_order, graph2.load_order);
    for module in &loader.modules {
        assert_eq!(
            module.base,
            loader2.find(&module.name).unwrap().base,
            "base for {} differs between runs",
            module.name
        );
    }
}

#[test]
fn circular_imports_resolve_through_registered_exports() {
    let dir = temp_dir("wp22-circular");
    let mut a = Spec::new(false, 0x1E00_0000);
    a.imports
        .push(("b.dll".to_owned(), vec![Sym::name("BFunc")]));
    a.exports.push(("AFunc".to_owned(), None));
    write_dll(&dir, "a.dll", &a);
    let mut b = Spec::new(false, 0x1F00_0000);
    b.imports
        .push(("a.dll".to_owned(), vec![Sym::name("AFunc")]));
    b.exports.push(("BFunc".to_owned(), None));
    write_dll(&dir, "b.dll", &b);

    let mut main_spec = Spec::new(false, 0x1E80_0000);
    main_spec
        .imports
        .push(("a.dll".to_owned(), vec![Sym::name("AFunc")]));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap();

    let a_base = loader.find("A.DLL").unwrap().base;
    let b_base = loader.find("b").unwrap().base;
    let main_iat = loader.find("main.exe").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(main_iat), false),
        a_base + 0x1000
    );
    let b_iat = loader.find("b.dll").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem, b_base + u64::from(b_iat), false),
        a_base + 0x1000
    );
    assert!(loader.dependency_graph().is_complete());
}

#[test]
fn missing_symbol_rolls_back_and_retry_succeeds() {
    let dir = temp_dir("wp22-missing-symbol");
    let mut dep = Spec::new(false, 0x2000_0000);
    dep.exports.push(("Present".to_owned(), None));
    write_dll(&dir, "dep.dll", &dep);

    let mut main_spec = Spec::new(false, 0x2100_0000);
    main_spec
        .imports
        .push(("kernel32.dll".to_owned(), vec![Sym::name("ExitProcess")]));
    main_spec
        .imports
        .push(("dep.dll".to_owned(), vec![Sym::name("Missing")]));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.add_search_path(dir.clone());
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let err = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap_err();
    assert!(matches!(err, NexError::UnresolvedImport(_)), "{err:?}");
    assert!(err.to_string().contains("dep!Missing"), "{err}");

    // Full rollback: images unmapped, callbacks discarded, loader empty.
    assert!(loader.modules.is_empty());
    assert!(loader.callbacks().is_empty());
    assert!(mem.query(0x2100_0000).is_none());
    assert!(mem.query(0x2000_0000).is_none());

    // The retained failure graph still pinpoints the missing symbol.
    let graph = loader.last_failure_graph().expect("failure graph");
    assert!(graph.unresolved.iter().any(|u| {
        u.symbol == "Missing"
            && u.target_module == "dep"
            && u.reason == UnresolvedReason::MissingSymbol
    }));

    // Fix the DLL on disk and retry with the same loader/memory.
    let mut dep2 = Spec::new(false, 0x2000_0000);
    dep2.exports.push(("Missing".to_owned(), None));
    write_dll(&dir, "dep.dll", &dep2);
    let base = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap();
    assert_eq!(
        base, 0x2100_0000,
        "preferred base must be reusable after rollback"
    );
    assert_eq!(loader.modules.len(), 2);
    assert!(
        !loader.callbacks().is_empty(),
        "native callback re-created on retry"
    );
    let dep_base = loader.find("dep").unwrap().base;
    let dep_iat = loader.find("main.exe").unwrap().image.imports[1].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(dep_iat), false),
        dep_base + 0x1000
    );
}

#[test]
fn forwarder_chains_resolve_and_are_reported() {
    let dir = temp_dir("wp22-forwarder");
    let mut c = Spec::new(false, 0x2300_0000);
    c.exports.push(("Target".to_owned(), None));
    c.exports.push(("Target2".to_owned(), None));
    write_dll(&dir, "c.dll", &c);
    let mut b = Spec::new(false, 0x2400_0000);
    b.exports
        .push(("Middle".to_owned(), Some("c.Target".to_owned())));
    write_dll(&dir, "b.dll", &b);
    let mut a = Spec::new(false, 0x2500_0000);
    a.exports
        .push(("Start".to_owned(), Some("b.Middle".to_owned())));
    a.exports.push((
        "NativeFwd".to_owned(),
        Some("kernel32.ExitProcess".to_owned()),
    ));
    a.exports
        .push(("OrdFwd".to_owned(), Some("c.#11".to_owned())));
    write_dll(&dir, "a.dll", &a);

    let mut main_spec = Spec::new(false, 0x2600_0000);
    main_spec.imports.push((
        "a.dll".to_owned(),
        vec![
            Sym::name("Start"),
            Sym::name("NativeFwd"),
            Sym::name("OrdFwd"),
        ],
    ));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap();

    let c_base = loader.find("c.dll").unwrap().base;
    let iat = loader.find("main.exe").unwrap().image.imports[0].address_rva;
    let slot = |off: u64| iat_value(&mem, base + u64::from(iat) + off, false);
    assert_eq!(slot(0), c_base + 0x1000, "Start -> b.Middle -> c.Target");
    assert_eq!(slot(8), c_base + 0x1004, "OrdFwd -> c.#11 (Target2)");

    let native = slot(4);
    assert!(loader.is_callback_address(native));
    let callback = loader.callback_for_address(native).unwrap();
    assert_eq!(callback.symbol, "ExitProcess");
    assert_eq!(dll::normalize_name(&callback.module), "kernel32");

    let graph = loader.dependency_graph();
    let start_paths: Vec<&ForwarderPath> = graph
        .forwarder_paths
        .iter()
        .filter(|p| p.module == "a" && p.symbol == "Start")
        .collect();
    assert_eq!(start_paths.len(), 1, "import and export paths deduplicated");
    let path = start_paths[0];
    assert_eq!(path.status, ForwarderStatus::Resolved);
    assert_eq!(path.steps.len(), 2);
    assert_eq!(path.steps[0].forwarder, "b.Middle");
    assert_eq!(path.steps[1].forwarder, "c.Target");
    assert_eq!(path.terminal_module.as_deref(), Some("c"));
    assert_eq!(path.terminal_symbol.as_deref(), Some("Target"));

    let native_path = graph
        .forwarder_paths
        .iter()
        .find(|p| p.module == "a" && p.symbol == "NativeFwd")
        .expect("native forwarder path reported");
    assert_eq!(native_path.status, ForwarderStatus::Native);
    assert_eq!(native_path.terminal_module.as_deref(), Some("kernel32"));

    let a_node = graph.module("a.dll").unwrap();
    assert_eq!(a_node.forwarder_count, 3);
    assert!(graph.is_complete());
}

#[test]
fn forwarder_cycle_is_detected_and_rolled_back() {
    let dir = temp_dir("wp22-fwd-cycle");
    let mut a = Spec::new(false, 0x2700_0000);
    a.exports.push(("F".to_owned(), Some("b.G".to_owned())));
    write_dll(&dir, "a.dll", &a);
    let mut b = Spec::new(false, 0x2800_0000);
    b.exports.push(("G".to_owned(), Some("a.F".to_owned())));
    write_dll(&dir, "b.dll", &b);

    let mut main_spec = Spec::new(false, 0x2900_0000);
    main_spec
        .imports
        .push(("kernel32.dll".to_owned(), vec![Sym::name("ExitProcess")]));
    main_spec
        .imports
        .push(("a.dll".to_owned(), vec![Sym::name("F")]));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let err = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap_err();
    assert!(matches!(err, NexError::InvalidImage(_)), "{err:?}");
    assert!(err.to_string().contains("forwarder cycle"), "{err}");

    assert!(loader.modules.is_empty());
    assert!(
        loader.callbacks().is_empty(),
        "native callback from the attempt discarded"
    );
    for preferred in [0x2700_0000u64, 0x2800_0000, 0x2900_0000] {
        assert!(
            mem.query(preferred).is_none(),
            "image at {preferred:#x} still mapped"
        );
    }
    let graph = loader.last_failure_graph().expect("failure graph");
    assert!(
        graph
            .unresolved
            .iter()
            .any(|u| { u.symbol == "F" && u.reason == UnresolvedReason::ForwarderCycle })
    );
}

#[test]
fn forwarder_hop_limit_is_strict() {
    let dir = temp_dir("wp22-fwd-deep");
    // m0 -> m1 -> ... -> m17 (real): 17 hops from m0, 16 hops from m1.
    for i in 0..=17u32 {
        let mut spec = Spec::new(false, 0x3000_0000 + u64::from(i) * 0x10_0000);
        if i < 17 {
            spec.exports
                .push(("Func".to_owned(), Some(format!("m{}.Func", i + 1))));
        } else {
            spec.exports.push(("Func".to_owned(), None));
        }
        write_dll(&dir, &format!("m{i}.dll"), &spec);
    }
    let last_base = 0x3000_0000u64 + 17 * 0x10_0000;

    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();

    let mut too_deep = Spec::new(false, 0x3200_0000);
    too_deep
        .imports
        .push(("m0.dll".to_owned(), vec![Sym::name("Func")]));
    let err = loader
        .load_bytes("main.exe", &build(&too_deep), &mut mem, &mut win32)
        .unwrap_err();
    assert!(
        err.to_string().contains("forwarder chain too deep"),
        "{err}"
    );
    assert!(loader.modules.is_empty());
    assert!(mem.query(0x3000_0000).is_none());

    // Exactly MAX_FORWARDER_HOPS (16) transitions from m1 succeeds.
    let mut within = Spec::new(false, 0x3200_0000);
    within
        .imports
        .push(("m1.dll".to_owned(), vec![Sym::name("Func")]));
    let base = loader
        .load_bytes("main.exe", &build(&within), &mut mem, &mut win32)
        .unwrap();
    let iat = loader.find("main.exe").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat), false),
        last_base + 0x1000
    );
}

#[test]
fn guest_ordinal_imports_and_reserved_bits() {
    let dir = temp_dir("wp22-ordinal");
    let mut target = Spec::new(false, 0x3300_0000);
    target.exports.push(("First".to_owned(), None));
    target.exports.push(("Second".to_owned(), None));
    write_dll(&dir, "target.dll", &target);

    let mut main_spec = Spec::new(false, 0x3400_0000);
    main_spec.imports.push((
        "target.dll".to_owned(),
        vec![Sym::Ordinal(11), Sym::Ordinal(10)],
    ));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap();
    let target_base = loader.find("target").unwrap().base;
    let iat = loader.find("main.exe").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat), false),
        target_base + 0x1004
    );
    assert_eq!(
        iat_value(&mem, base + u64::from(iat) + 4, false),
        target_base + 0x1000
    );

    // Reserved bits set between ordinal and flag: malformed at parse time.
    let image = PeImage::parse(&main_bytes).unwrap();
    let lookup_off = file_offset(&image, image.imports[0].lookup_rva);
    let mut bad = main_bytes.clone();
    put_u32(&mut bad, lookup_off, 0x8000_0000 | 0x0010_0000 | 11);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));
}

#[test]
fn overrides_register_under_requested_name_not_host_filename() {
    let dir = temp_dir("wp22-override");
    let mut host = Spec::new(false, 0x3500_0000);
    host.exports.push(("WantedFunc".to_owned(), None));
    let host_path = write_dll(&dir, "renamed-host.dll", &host);

    let mut main_spec = Spec::new(false, 0x3600_0000);
    main_spec.imports.push((
        "requestedname.dll".to_owned(),
        vec![Sym::name("WantedFunc")],
    ));
    let main_bytes = build(&main_spec);

    let mut loader = Loader::new();
    loader.set_override("ReQuEsTeDNAME.DLL", host_path.clone());
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_bytes("main.exe", &main_bytes, &mut mem, &mut win32)
        .unwrap();

    // Registered under the requested (normalised) name...
    let module = loader.find("REQUESTEDNAME.DLL").unwrap();
    assert_eq!(module.name, "requestedname");
    assert_eq!(module.path, host_path.to_string_lossy());
    // ...as exactly one module, also reachable by its host filename.
    assert_eq!(loader.modules.len(), 2);
    let by_host = loader.find("renamed-host.dll").unwrap();
    assert_eq!(by_host.base, module.base);
    assert_eq!(by_host.name, "requestedname");
    let iat = loader.find("main.exe").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem, base + u64::from(iat), false),
        module.base + 0x1000
    );

    // Loading the host file directly when an override names it also
    // registers it under the requested name, and later imports reuse it.
    let mut loader2 = Loader::new();
    loader2.set_override("aliasname.dll", host_path.clone());
    let mut mem2 = WindowsMemory::new();
    let mut win32_2 = Win32::new();
    let direct = loader2
        .load_file(&host_path, &mut mem2, &mut win32_2)
        .unwrap();
    assert_eq!(loader2.find("aliasname").unwrap().base, direct);
    assert_eq!(loader2.find("aliasname").unwrap().name, "aliasname");

    let mut main2 = Spec::new(false, 0x3700_0000);
    main2
        .imports
        .push(("ALIASNAME.DLL".to_owned(), vec![Sym::name("WantedFunc")]));
    let base2 = loader2
        .load_bytes("main2.exe", &build(&main2), &mut mem2, &mut win32_2)
        .unwrap();
    assert_eq!(
        loader2.modules.len(),
        2,
        "no duplicate copy under the host name"
    );
    let iat2 = loader2.find("main2.exe").unwrap().image.imports[0].address_rva;
    assert_eq!(
        iat_value(&mem2, base2 + u64::from(iat2), false),
        direct + 0x1000
    );
}

#[test]
fn module_identity_is_case_insensitive_everywhere() {
    let dir = temp_dir("wp22-case");
    let mut mixed = Spec::new(false, 0x3800_0000);
    mixed.exports.push(("MixedFunc".to_owned(), None));
    write_dll(&dir, "mixed.dll", &mixed);

    let mut main_spec = Spec::new(false, 0x3900_0000);
    main_spec
        .imports
        .push(("MiXeD.DLL".to_owned(), vec![Sym::name("MixedFunc")]));
    let mut loader = Loader::new();
    loader.add_search_path(dir);
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    loader
        .load_bytes("main.exe", &build(&main_spec), &mut mem, &mut win32)
        .unwrap();

    let base = loader.find("mixed").unwrap().base;
    for spelling in [
        "MIXED.DLL",
        "MiXeD",
        "mixed.dll.",
        "C:\\fake\\MiXeD.dll",
        "./mixed.dll",
    ] {
        assert_eq!(
            loader.find(spelling).map(|m| m.base),
            Some(base),
            "{spelling}"
        );
    }
    // One module, however it is spelled afterwards.
    let again = loader
        .load_bytes("MIXED.DLL", &build(&mixed), &mut mem, &mut win32)
        .unwrap();
    assert_eq!(again, base);
    assert_eq!(
        loader.modules.iter().filter(|m| m.name == "mixed").count(),
        1
    );
    assert!(loader.dependency_graph().module("MIXED.dll").is_some());
}

#[test]
fn relocation_high_low_duplicate_and_out_of_range_sites() {
    // HIGH / LOW fixups at distinct sites.
    let mut spec = Spec::new(true, 0x1000_0000);
    spec.relocs = vec![
        (0x30, relocations::IMAGE_REL_BASED_HIGH),
        (0x34, relocations::IMAGE_REL_BASED_LOW),
    ];
    let mut bytes = build(&spec);
    put_u16(&mut bytes, TEXT_RAW + 0x30, 0x1111);
    put_u16(&mut bytes, TEXT_RAW + 0x34, 0x2222);

    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    // Occupy preferred..preferred+0x12000 so the fallback base is +0x12000.
    mem.reserve(0x1000_0000, 0x1_2000).unwrap();
    let base = loader
        .load_bytes("reloc2.exe", &bytes, &mut mem, &mut win32)
        .unwrap();
    assert_eq!(base, 0x1000_0000 + 0x1_2000);
    assert_eq!(
        mem.read_u16(base + 0x1030).unwrap(),
        0x1112,
        "HIGH adds delta>>16"
    );
    assert_eq!(
        mem.read_u16(base + 0x1034).unwrap(),
        0x4222,
        "LOW adds delta&0xFFFF"
    );

    // Duplicate fixup site: rejected at parse time.
    let mut dup = Spec::new(true, 0x1000_0000);
    dup.relocs = vec![
        (0x10, relocations::IMAGE_REL_BASED_HIGHLOW),
        (0x10, relocations::IMAGE_REL_BASED_HIGHLOW),
    ];
    assert!(matches!(
        PeImage::parse(&build(&dup)),
        Err(NexError::InvalidImage(_))
    ));

    // Relocation page outside the image: rejected at parse time.
    let good = build(&spec);
    let image = PeImage::parse(&good).unwrap();
    let (reloc_rva, reloc_size) = directory_entry(&good, true, pe::DIR_BASE_RELOC);
    let mut bad = good.clone();
    put_u32(&mut bad, file_offset(&image, reloc_rva), 0x9000);
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));

    // Trailing garbage byte in the relocation directory: rejected.
    let mut bad = good.clone();
    set_directory(
        &mut bad,
        true,
        pe::DIR_BASE_RELOC,
        reloc_rva,
        reloc_size + 1,
    );
    assert!(matches!(
        PeImage::parse(&bad),
        Err(NexError::InvalidImage(_))
    ));
}

#[test]
fn static_analysis_reports_unresolved_without_loading() {
    let mut spec = Spec::new(false, 0x3A00_0000);
    spec.imports
        .push(("kernel32.dll".to_owned(), vec![Sym::name("ExitProcess")]));
    spec.imports
        .push(("ghost.dll".to_owned(), vec![Sym::name("Nope")]));
    let image = PeImage::parse(&build(&spec)).unwrap();
    let graph = analyze_image(&image, "main.exe", "main.exe", &[]);
    assert!(graph.contains("MAIN.EXE"));
    assert_eq!(graph.load_order, vec!["main.exe"]);
    assert_eq!(graph.unresolved.len(), 1);
    assert_eq!(graph.unresolved[0].reason, UnresolvedReason::MissingModule);
    assert_eq!(graph.unresolved[0].symbol, "Nope");
    // The native import resolves without any guest module.
    let main_node = graph.module("main.exe").unwrap();
    assert!(main_node.dependencies[0].is_native);
    assert!(main_node.dependencies[0].resolved);
}

// ----- Phase 9: libcocos2d integration -------------------------------------

fn cocos_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nexarch-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cocos_spec() -> Spec {
    let mut spec = Spec::new(false, 0x2000_0000);
    spec.imports.push((
        "opengl32.dll".to_owned(),
        vec![
            Sym::name("glActiveTexture"),
            Sym::name("glBindTexture"),
            Sym::name("glEnableVertexAttribArray"),
            Sym::name("glVertexAttribPointer"),
            Sym::name("glDrawElements"),
            Sym::name("glBlendFunc"),
            Sym::name("glUseProgram"),
            Sym::name("glUniform1i"),
            Sym::name("wglGetProcAddress"),
        ],
    ));
    spec.imports
        .push(("glew32.dll".to_owned(), vec![Sym::name("glewInit")]));
    spec.imports
        .push(("kernel32.dll".to_owned(), vec![Sym::name("ExitProcess")]));
    spec.exports.push(("CocosRun".to_owned(), None));
    spec
}

#[test]
fn cocos_game_dir_loads_libcocos2d_with_gl_thunks() {
    let dir = cocos_temp_dir("cocos9-load");
    std::fs::write(dir.join("libcocos2d.dll"), build(&cocos_spec())).unwrap();
    let mut game = Spec::new(false, 0x4000_0000);
    game.imports
        .push(("libcocos2d.dll".to_owned(), vec![Sym::name("CocosRun")]));
    game.imports.push((
        "opengl32.dll".to_owned(),
        vec![Sym::name("glGetError"), Sym::name("glClearColor")],
    ));
    let game_path = dir.join("Game.exe");
    std::fs::write(&game_path, build(&game)).unwrap();

    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let base = loader
        .load_cocos_game(&game_path, &mut mem, &mut win32)
        .unwrap();
    assert_ne!(base, 0);
    // The guest engine DLL was mapped from the game directory; no host
    // opengl32.dll/glew32.dll file was needed (none exists in `dir`).
    assert!(loader.find("libcocos2d.dll").is_some());
    assert!(loader.find("Game.exe").is_some());
    let plan = loader.cocos_plan().expect("cocos plan recorded");
    assert!(
        plan.cocos_dll
            .as_ref()
            .is_some_and(|p| p.ends_with("libcocos2d.dll"))
    );
    assert!(plan.diagnostics.is_empty(), "{:?}", plan.diagnostics);
    // Every Cocos render-path import became a thunk callback.
    for symbol in [
        "glActiveTexture",
        "glBindTexture",
        "glEnableVertexAttribArray",
        "glVertexAttribPointer",
        "glDrawElements",
        "glBlendFunc",
        "glUseProgram",
        "glUniform1i",
        "glewInit",
    ] {
        assert!(
            loader.callbacks().iter().any(|c| c.symbol == symbol),
            "no thunk callback allocated for {symbol}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cocos_unknown_gl_import_fails_with_nearest_alternative() {
    let mut spec = Spec::new(false, 0x4000_0000);
    spec.imports.push((
        "opengl32.dll".to_owned(),
        vec![Sym::name("glBindTextures")], // typo: no such export
    ));
    let mut loader = Loader::new();
    let mut mem = WindowsMemory::new();
    let mut win32 = Win32::new();
    let err = loader
        .load_bytes("Game.exe", &build(&spec), &mut mem, &mut win32)
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("glBindTexture"),
        "diagnostic lacks nearest alternative: {text}"
    );
    assert!(text.contains("opengl32"), "diagnostic lacks module: {text}");
}

#[test]
fn cocos_import_classification_tracks_separate_subsystems() {
    let mut spec = Spec::new(false, 0x4000_0000);
    spec.imports.push((
        "opengl32.dll".to_owned(),
        vec![Sym::name("glBindTexture"), Sym::name("glBindTextures")],
    ));
    spec.imports
        .push(("libcocos2d.dll".to_owned(), vec![Sym::name("CocosRun")]));
    spec.imports
        .push(("libvlc.dll".to_owned(), vec![Sym::name("libvlc_new")]));
    spec.imports
        .push(("mozjs-33.dll".to_owned(), vec![Sym::name("JS_NewContext")]));
    spec.imports
        .push(("OpenAL32.dll".to_owned(), vec![Sym::name("alGenSources")]));
    let image = PeImage::parse(&build(&spec)).unwrap();
    let classified = classify_image_imports(&image);
    let find = |module: &str, symbol: &str| {
        classified
            .iter()
            .find(|c| c.module == module && c.symbol == symbol)
            .unwrap_or_else(|| panic!("{module}!{symbol} not classified: {classified:?}"))
            .resolution
            .clone()
    };
    assert_eq!(
        find("opengl32.dll", "glBindTexture"),
        ImportResolution::NativeThunk
    );
    assert_eq!(
        find("libcocos2d.dll", "CocosRun"),
        ImportResolution::GuestDll
    );
    match find("opengl32.dll", "glBindTextures") {
        ImportResolution::Unresolved(diag) => {
            assert_eq!(diag.nearest_alternative.as_deref(), Some("glBindTexture"));
            assert_eq!(diag.enum_value, None);
        }
        other => panic!("expected unresolved, got {other:?}"),
    }
    for (module, symbol, needle) in [
        ("libvlc.dll", "libvlc_new", "libvlc"),
        ("mozjs-33.dll", "JS_NewContext", "mozjs"),
        ("OpenAL32.dll", "alGenSources", "OpenAL"),
    ] {
        match find(module, symbol) {
            ImportResolution::TrackedSeparately(sub) => {
                assert!(
                    sub.subsystem
                        .to_ascii_lowercase()
                        .contains(&needle.to_ascii_lowercase()),
                    "{sub:?}"
                );
            }
            other => panic!("{module}!{symbol}: expected tracked separately, got {other:?}"),
        }
    }
}

#[test]
fn cocos_plan_missing_dll_diagnoses() {
    let dir = cocos_temp_dir("cocos9-plan");
    let plan = plan_game_dir(&dir);
    assert!(plan.cocos_dll.is_none());
    assert!(
        plan.diagnostics
            .iter()
            .any(|d| d.symbol == "libcocos2d.dll" && d.nearest_alternative.is_some())
    );
    assert!(plan.separate_modules.iter().any(|m| m == "libvlc.dll"));
    assert!(
        plan.native_thunk_modules
            .iter()
            .any(|m| m == "opengl32.dll")
    );
    assert!(plan.native_thunk_modules.iter().any(|m| m == "glew32.dll"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ----- DLL search order (SetDllDirectory / AddDllDirectory / flags) ------

fn search_root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nexarch-dllsearch-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn dll_scratch(win32: &mut Win32) -> u64 {
    win32
        .memory
        .allocate(0x1_0000, nexarch_common::Protect::ReadWrite)
        .unwrap()
}

fn guest_ansi(win32: &mut Win32, at: u64, text: &str) {
    win32
        .memory
        .write(at, format!("{text}\0").as_bytes())
        .unwrap();
}

fn guest_wide(win32: &mut Win32, at: u64, text: &str) {
    for (i, unit) in text.encode_utf16().chain([0]).enumerate() {
        win32.memory.write_u16(at + i as u64 * 2, unit).unwrap();
    }
}

fn write_export_dll(dir: &std::path::Path, file: &str, base: u64, export: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let mut spec = Spec::new(true, base);
    spec.exports.push((export.to_owned(), None));
    std::fs::write(dir.join(file), build(&spec)).unwrap();
}

fn sandboxed_win32(root: &std::path::Path, exe: &str) -> Win32 {
    let mut win32 = Win32::new();
    win32.set_sandbox_policy(nexarch_windows::SandboxPolicy::with_root("C:\\", root));
    win32.set_executable_path(exe);
    win32
}

#[test]
fn set_dll_directory_then_load_library_resolves() {
    let root = search_root("setdir");
    let dlls = root.join("dlls");
    write_export_dll(&dlls, "only_here.dll", 0x2000_0000, "OnlyHere");

    let mut win32 = sandboxed_win32(&root, "C:\\Game.exe");
    let scratch = dll_scratch(&mut win32);
    guest_ansi(&mut win32, scratch, "C:\\dlls");

    let mut loader = Loader::new();
    loader.search_paths.clear();
    assert!(
        loader.find_library("only_here.dll", &win32, 0).is_none(),
        "not found before the DLL directory is configured"
    );
    assert_eq!(
        win32.call(nexarch_windows::ApiFn::SetDllDirectoryA, &[scratch]),
        1
    );
    assert_eq!(
        loader.find_library("only_here.dll", &win32, 0),
        Some(dlls.join("only_here.dll"))
    );
    // An absolute guest path is used directly even when the search flags
    // restrict the directory list to something else.
    assert_eq!(
        loader.find_library(
            "C:\\dlls\\only_here.dll",
            &win32,
            nexarch_windows::library::LOAD_LIBRARY_SEARCH_APPLICATION_DIR
        ),
        Some(dlls.join("only_here.dll"))
    );

    let mut mem = WindowsMemory::new();
    let base = loader
        .load_library("only_here.dll", 0, &mut mem, &mut win32)
        .unwrap();
    assert_ne!(base, 0);
    assert!(loader.find("only_here.dll").is_some());

    // Relative names with components resolve under the configured
    // directory as well (e.g. `lib/windows-x86_64/librenpython.dll`).
    let nested = root.join("nested");
    write_export_dll(&nested, "rel_only.dll", 0x2000_1000, "RelOnly");
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    win32.set_current_directory_str("C:\\empty");
    guest_ansi(&mut win32, scratch + 0x100, "C:\\");
    win32.call(nexarch_windows::ApiFn::SetDllDirectoryA, &[scratch + 0x100]);
    assert!(
        loader
            .find_library("nested/rel_only.dll", &win32, 0)
            .is_some(),
        "relative name resolved under the DLL directory"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn default_dll_directories_restrict_to_application_dir() {
    let root = search_root("appdir");
    write_export_dll(&root.join("app"), "app_only.dll", 0x2100_0000, "AppOnly");
    write_export_dll(&root.join("work"), "cwd_only.dll", 0x2200_0000, "CwdOnly");

    let mut win32 = sandboxed_win32(&root, "C:\\app\\main.exe");
    win32.set_current_directory_str("C:\\work");
    let mut loader = Loader::new();
    loader.search_paths.clear();

    // Standard order searches both the application and current directory.
    assert!(loader.find_library("app_only.dll", &win32, 0).is_some());
    assert!(loader.find_library("cwd_only.dll", &win32, 0).is_some());

    assert_eq!(
        win32.call(
            nexarch_windows::ApiFn::SetDefaultDllDirectories,
            &[u64::from(
                nexarch_windows::library::LOAD_LIBRARY_SEARCH_APPLICATION_DIR
            )]
        ),
        1
    );
    assert!(loader.find_library("app_only.dll", &win32, 0).is_some());
    assert!(
        loader.find_library("cwd_only.dll", &win32, 0).is_none(),
        "current directory is excluded once default directories are set"
    );
    // A per-call flag set replaces the default set for that call.
    assert!(
        loader
            .find_library(
                "cwd_only.dll",
                &win32,
                nexarch_windows::library::LOAD_LIBRARY_SEARCH_USER_DIRS
            )
            .is_none(),
        "USER_DIRS does not include the current directory"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn add_dll_directory_feeds_load_library_search_user_dirs() {
    let root = search_root("userdirs");
    write_export_dll(
        &root.join("userdlls"),
        "user_only.dll",
        0x2300_0000,
        "UserOnly",
    );
    let mut win32 = sandboxed_win32(&root, "C:\\Game.exe");
    let scratch = dll_scratch(&mut win32);
    guest_wide(&mut win32, scratch, "C:\\userdlls");
    let cookie = win32.call(nexarch_windows::ApiFn::AddDllDirectory, &[scratch]);
    assert_ne!(cookie, 0);

    let mut loader = Loader::new();
    loader.search_paths.clear();
    // AddDllDirectory entries are not part of the standard order.
    assert!(loader.find_library("user_only.dll", &win32, 0).is_none());
    assert!(
        loader
            .find_library(
                "user_only.dll",
                &win32,
                nexarch_windows::library::LOAD_LIBRARY_SEARCH_USER_DIRS
            )
            .is_some()
    );
    assert_eq!(
        win32.call(nexarch_windows::ApiFn::RemoveDllDirectory, &[cookie]),
        1
    );
    assert!(
        loader
            .find_library(
                "user_only.dll",
                &win32,
                nexarch_windows::library::LOAD_LIBRARY_SEARCH_USER_DIRS
            )
            .is_none()
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn load_library_search_dll_load_dir_finds_dependencies() {
    let root = search_root("dllloaddir");
    let app = root.join("app");
    std::fs::create_dir_all(&app).unwrap();
    let mut dep = Spec::new(true, 0x2400_0000);
    dep.exports.push(("DepFunc".to_owned(), None));
    std::fs::write(app.join("dep.dll"), build(&dep)).unwrap();
    let mut main = Spec::new(true, 0x2410_0000);
    main.imports
        .push(("dep.dll".to_owned(), vec![Sym::name("DepFunc")]));
    std::fs::write(app.join("main.dll"), build(&main)).unwrap();

    let mut win32 = sandboxed_win32(&root, "C:\\Game.exe");
    let mut loader = Loader::new();
    loader.search_paths.clear();
    let mut mem = WindowsMemory::new();
    // Standard order does not include the loaded module's own directory.
    assert!(
        loader
            .load_library("app/main.dll", 0, &mut mem, &mut win32)
            .is_err()
    );
    assert!(loader.find("dep.dll").is_none());
    // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR adds it for the dependencies.
    let base = loader
        .load_library(
            "app/main.dll",
            nexarch_windows::library::LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            &mut mem,
            &mut win32,
        )
        .unwrap();
    assert_ne!(base, 0);
    assert!(loader.find("dep.dll").is_some());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn library_search_never_escapes_the_sandbox_root() {
    let root = search_root("escape");
    let outside = root.parent().unwrap().join(format!(
        "nexarch-outside-{}.dll",
        std::process::id()
    ));
    std::fs::write(&outside, b"not a PE").unwrap();
    let win32 = sandboxed_win32(&root, "C:\\Game.exe");
    let mut loader = Loader::new();
    loader.search_paths = vec![root.clone()];
    let file = outside.file_name().unwrap().to_str().unwrap();
    for attempt in [
        format!("..\\{file}"),
        format!("../{file}"),
        format!(".\\..\\{file}"),
        format!("sub/../../{file}"),
        // Guest `..` clamps at the drive root instead of leaving it.
        format!("C:\\..\\..\\{file}"),
    ] {
        assert!(
            loader.find_library(&attempt, &win32, 0).is_none(),
            "escaped the sandbox root with {attempt:?}"
        );
    }
    // A drive outside every configured root is denied outright.
    assert!(loader.find_library("D:\\secret.dll", &win32, 0).is_none());
    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn loader_patches_crt_data_imports_with_variable_addresses() {
    for is64 in [false, true] {
        let mut spec = Spec::new(is64, 0x1000_0000);
        spec.imports.push((
            "msvcrt.dll".to_owned(),
            vec![Sym::name("_iob"), Sym::name("__argv")],
        ));
        let bytes = build(&spec);
        let mut loader = Loader::new();
        let mut mem = WindowsMemory::new();
        let mut win32 = Win32::new();
        win32.set_arch(if is64 { GuestArch::X64 } else { GuestArch::X86 });
        let base = loader
            .load_bytes("TEST.EXE", &bytes, &mut mem, &mut win32)
            .unwrap();
        let module = loader.find("test.exe").unwrap();
        let iat = module.image.imports[0].address_rva;
        let stride = if is64 { 8 } else { 4 };
        let first = iat_value(&mem, base + u64::from(iat), is64);
        let second = iat_value(&mem, base + u64::from(iat) + stride, is64);
        // Data imports resolve to the variable itself, not a callable thunk.
        assert!(!loader.is_callback_address(first));
        assert!(!loader.is_callback_address(second));
        assert_eq!(
            first,
            win32.data_symbol_address("msvcrt.dll", "_iob").unwrap()
        );
        assert_eq!(
            second,
            win32.data_symbol_address("msvcrt.dll", "__argv").unwrap()
        );
    }
}
