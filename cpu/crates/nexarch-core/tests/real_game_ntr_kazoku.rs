//! Manual smoke test for the real bundled Windows game "NTR Kazoku v1.2".
//!
//! Unlike the Cocos harness in `real_game_smoke.rs`, this is a Unity
//! player: the entry PE is a small x86-64 stub importing
//! `UnityPlayer.dll!UnityMain2`, and the real work lives in
//! `UnityPlayer.dll` (also x86-64, loaded as a guest dependency).
//! So this harness uses the generic `NexArch::load` path with the game
//! directory on the DLL search path and as the `C:\` sandbox root,
//! rather than the Cocos-specific plan/assertions.
//!
//! Ignored by default because it requires the game files. Run with:
//!
//! ```text
//! NEXARCH_GAME_EXE='/home/Project/games/NTR Kazoku v1.2/NTR Kazoku.exe' \
//! NEXARCH_GAME_STEPS=100000 \
//! NEXARCH_GAME_PPM=/data/data/com.rk.xededitor/tmp/opencode/ntr_kazoku.ppm \
//!   cargo test -p nexarch-core --test real_game_ntr_kazoku -- --ignored --nocapture
//! ```
//!
//! Env overrides (all optional):
//! - `NEXARCH_NTR_KAZOKU_EXE` or `NEXARCH_GAME_EXE`: entry PE path.
//! - `NEXARCH_GAME_STEPS`: step budget for `run_steps` (default 100_000).
//! - `NEXARCH_GAME_PPM`: path to write the presented surface as PPM.

use std::path::{Path, PathBuf};

use gfx_core::SurfaceFormat;
use gfx_tools::{HeapSurface, write_surface_ppm};
use nexarch_common::{GuestArch, GuestMemory};
use nexarch_core::{NexArch, RunResult, SessionConfig};
use nexarch_cpu::{Gpr, StepOutcome};
use nexarch_graphics::GraphicsApi;
use nexarch_loader::{PeImage, classify_image_imports};

const DEFAULT_EXE: &str = "/home/Project/games/NTR Kazoku v1.2/NTR Kazoku.exe";
const ALT_EXE: &str =
    "/data/user/0/com.rk.xededitor/local/home/Project/games/NTR Kazoku v1.2/NTR Kazoku.exe";

fn game_exe() -> PathBuf {
    if let Some(value) = std::env::var_os("NEXARCH_NTR_KAZOKU_EXE") {
        return PathBuf::from(value);
    }
    if let Some(value) = std::env::var_os("NEXARCH_GAME_EXE") {
        return PathBuf::from(value);
    }
    let default = PathBuf::from(DEFAULT_EXE);
    if default.exists() {
        return default;
    }
    PathBuf::from(ALT_EXE)
}

fn step_budget() -> u64 {
    std::env::var("NEXARCH_GAME_STEPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000)
}

fn fnv1a_u32(pixels: &[u32]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for pixel in pixels {
        hash ^= u64::from(*pixel);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn print_pe_summary(label: &str, path: &Path, image: &PeImage) {
    println!(
        "{label} path={} arch={:?} machine={:?} entry_rva={:#x} image_base={:#x} size_of_image={:#x} subsystem={} sections={} imports={} delay_imports={} exports={} relocations={} exceptions={}",
        path.display(),
        image.arch,
        image.machine,
        image.entry_rva,
        image.image_base,
        image.size_of_image,
        image.subsystem,
        image.sections.len(),
        image.imports.len(),
        image.delay_imports.len(),
        image.exports.len(),
        image.relocations.len(),
        image.exceptions.len(),
    );
    for section in &image.sections {
        println!(
            "  section {} va_rva={:#x} virtual_size={:#x} raw_size={:#x} raw_offset={:#x} characteristics={:#x}",
            section.name,
            section.virtual_address,
            section.virtual_size,
            section.raw_size,
            section.raw_offset,
            section.characteristics,
        );
    }
    let mut import_modules: Vec<&str> = image
        .imports
        .iter()
        .chain(image.delay_imports.iter())
        .map(|desc| desc.module.as_str())
        .collect();
    import_modules.sort_unstable();
    import_modules.dedup();
    println!("  import_modules={import_modules:?}");
    if !image.imports.is_empty() {
        let modules: Vec<&str> = image.imports.iter().map(|d| d.module.as_str()).collect();
        println!("  import_descriptors={modules:?}");
    }
    if !image.delay_imports.is_empty() {
        let modules: Vec<&str> = image
            .delay_imports
            .iter()
            .map(|d| d.module.as_str())
            .collect();
        println!("  delay_import_descriptors={modules:?}");
    }
    for export in image.exports.iter().take(20) {
        println!("  export {:?}", export.name);
    }
    println!("  tls_callbacks_parsed={}", image.tls_callbacks.len());
}

fn module_for_rip<S: gfx_core::Surface>(nexarch: &NexArch<S>, rip: u64) -> String {
    for module in &nexarch.loader.modules {
        let end = module.base.saturating_add(module.size);
        if rip >= module.base && rip < end {
            return format!(
                "{} path={} base={:#x} size={:#x} rva={:#x}",
                module.name,
                module.path,
                module.base,
                module.size,
                rip - module.base
            );
        }
    }
    "no loaded module contains RIP".to_owned()
}

fn le_u16_at(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn le_u32_at(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn le_u64_at(bytes: &[u8], off: usize) -> Option<u64> {
    let slice = bytes.get(off..off.checked_add(8)?)?;
    let mut buf = [0u8; 8];
    buf.copy_from_slice(slice);
    Some(u64::from_le_bytes(buf))
}

struct RawSection {
    name: String,
    virtual_size: u32,
    virtual_address: u32,
    raw_size: u32,
    raw_offset: u32,
}

fn rva_to_file_offset(sections: &[RawSection], rva: u32) -> Option<usize> {
    for section in sections {
        let span = section.virtual_size.max(section.raw_size);
        let start = section.virtual_address;
        let end = start.checked_add(span)?;
        if rva >= start && rva < end {
            return Some((section.raw_offset + (rva - start)) as usize);
        }
    }
    None
}

/// Raw header/`.pdata` scan used only when `PeImage::parse` rejects the
/// image, so a failure still reports arch/entry/imports-directory and the
/// exact first `.pdata` entry the loader's unwind-version check rejects.
fn diagnose_pe_pdata(label: &str, path: &Path, bytes: &[u8]) {
    println!(
        "RAW_PE_DIAG {label} path={} bytes={}",
        path.display(),
        bytes.len()
    );
    let Some(pe_off_u32) = le_u32_at(bytes, 0x3c) else {
        println!("  RAW_PE_DIAG cannot read e_lfanew");
        return;
    };
    let pe_off = pe_off_u32 as usize;
    let coff = pe_off + 4;
    let Some(machine) = le_u16_at(bytes, coff) else {
        println!("  RAW_PE_DIAG cannot read COFF header");
        return;
    };
    let num_sections = le_u16_at(bytes, coff + 2).unwrap_or(0) as usize;
    let opt_size = le_u16_at(bytes, coff + 16).unwrap_or(0) as usize;
    let opt = coff + 20;
    let magic = le_u16_at(bytes, opt).unwrap_or(0);
    let is_pe32_plus = magic == 0x20b;
    let entry_rva = le_u32_at(bytes, opt + 16).unwrap_or(0);
    let image_base = if is_pe32_plus {
        le_u64_at(bytes, opt + 24).unwrap_or(0)
    } else {
        u64::from(le_u32_at(bytes, opt + 28).unwrap_or(0))
    };
    let size_of_image = le_u32_at(bytes, opt + 56).unwrap_or(0);
    let subsystem = le_u16_at(bytes, opt + 68).unwrap_or(0);
    println!(
        "  machine={machine:#06x} magic={magic:#06x} entry_rva={entry_rva:#x} image_base={image_base:#x} size_of_image={size_of_image:#x} subsystem={subsystem} sections={num_sections}"
    );
    let sections_at = opt + opt_size;
    let mut sections: Vec<RawSection> = Vec::new();
    for i in 0..num_sections {
        let at = sections_at + i * 40;
        let Some(name_bytes) = bytes.get(at..at + 8) else {
            break;
        };
        let name = String::from_utf8_lossy(name_bytes)
            .trim_end_matches('\0')
            .to_owned();
        sections.push(RawSection {
            name,
            virtual_size: le_u32_at(bytes, at + 8).unwrap_or(0),
            virtual_address: le_u32_at(bytes, at + 12).unwrap_or(0),
            raw_size: le_u32_at(bytes, at + 16).unwrap_or(0),
            raw_offset: le_u32_at(bytes, at + 20).unwrap_or(0),
        });
    }
    for section in &sections {
        println!(
            "  section {} va_rva={:#x} virtual_size={:#x} raw_size={:#x} raw_offset={:#x}",
            section.name,
            section.virtual_address,
            section.virtual_size,
            section.raw_size,
            section.raw_offset
        );
    }
    let data_dir_base = opt + if is_pe32_plus { 112 } else { 96 };
    for (index, name) in [(0, "export"), (1, "import"), (3, "exception"), (12, "iat")] {
        let at = data_dir_base + index * 8;
        println!(
            "  data_dir[{index}] {name} rva={:#x} size={:#x}",
            le_u32_at(bytes, at).unwrap_or(0),
            le_u32_at(bytes, at + 4).unwrap_or(0)
        );
    }
    let exc_at = data_dir_base + 3 * 8;
    let exc_rva = le_u32_at(bytes, exc_at).unwrap_or(0);
    let exc_size = le_u32_at(bytes, exc_at + 4).unwrap_or(0);
    if exc_rva == 0 || exc_size == 0 || exc_size % 12 != 0 {
        println!("  RAW_PE_DIAG no usable exception directory");
        return;
    }
    let count = (exc_size / 12) as usize;
    println!(
        "  pdata entries={count} exc_dir_va={:#x}",
        image_base + u64::from(exc_rva)
    );
    let mut bad_count = 0usize;
    let mut first_bad: Option<usize> = None;
    for i in 0..count {
        let Some(entry_off) = rva_to_file_offset(&sections, exc_rva + (i as u32) * 12) else {
            println!("  pdata[{i}] entry RVA not mappable");
            break;
        };
        let (Some(begin), Some(end), Some(unwind)) = (
            le_u32_at(bytes, entry_off),
            le_u32_at(bytes, entry_off + 4),
            le_u32_at(bytes, entry_off + 8),
        ) else {
            println!("  pdata[{i}] truncated entry");
            break;
        };
        let Some(unwind_off) = rva_to_file_offset(&sections, unwind) else {
            println!(
                "  pdata[{i}] begin={begin:#x} end={end:#x} unwind_rva={unwind:#x} NOT_MAPPABLE"
            );
            continue;
        };
        let Some(&first_byte) = bytes.get(unwind_off) else {
            continue;
        };
        let version = first_byte & 0b111;
        if version != 1 {
            bad_count += 1;
            if first_bad.is_none() {
                first_bad = Some(i);
            }
            if bad_count <= 10 {
                let header: Vec<String> = bytes
                    .get(unwind_off..unwind_off + 4)
                    .map(|s| s.iter().map(|b| format!("{b:02x}")).collect())
                    .unwrap_or_default();
                let unwind_va = image_base + u64::from(unwind);
                let flags = first_byte >> 3;
                println!(
                    "  BAD_UNWIND pdata_index={i} begin_rva={begin:#x} end_rva={end:#x} unwind_rva={unwind:#x} unwind_va={unwind_va:#x} first_byte={first_byte:#04x} version={version} flags={flags:#x} header_bytes={header:?}"
                );
            }
        }
    }
    println!(
        "  pdata unwind_version_ne_1 total_bad={bad_count}/{count} first_bad_index={first_bad:?}"
    );
}

#[test]
#[ignore = "requires the bundled NTR Kazoku v1.2 game files"]
fn ntr_kazoku_loads_and_runs_bounded_steps() {
    let exe = game_exe();
    let game_dir = exe
        .parent()
        .expect("game exe has a parent directory")
        .to_path_buf();
    let exe_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("NTR Kazoku.exe")
        .to_owned();

    let bytes = std::fs::read(&exe).unwrap_or_else(|e| {
        panic!("read game exe {} failed: {e:?}", exe.display());
    });
    println!("GAME_EXE={} bytes={}", exe.display(), bytes.len());
    println!("GAME_DIR={}", game_dir.display());
    let image = match PeImage::parse(&bytes) {
        Ok(image) => image,
        Err(error) => {
            println!("PE_PARSE_ERROR={error:?}");
            diagnose_pe_pdata("EXE", &exe, &bytes);
            let unity_player = game_dir.join("UnityPlayer.dll");
            if let Ok(up_bytes) = std::fs::read(&unity_player) {
                diagnose_pe_pdata("UNITYPLAYER", &unity_player, &up_bytes);
                if let Err(up_error) = PeImage::parse(&up_bytes) {
                    println!("UNITYPLAYER_PE_PARSE_ERROR={up_error:?}");
                }
            }
            // Still record the actual load attempt: `NexArch::load` parses
            // the same PE internally, so this shows whether load differs
            // from the summary parse (it should fail identically, with no
            // modules mapped and no failure graph captured).
            println!("LOAD_ATTEMPT_AFTER_PARSE_ERROR");
            let surface = HeapSurface::new(320, 240, SurfaceFormat::Rgba8888);
            let mut config = SessionConfig::default();
            config.width = 320;
            config.height = 240;
            config.arch = GuestArch::X64;
            config.api = GraphicsApi::D3D11;
            match NexArch::new(surface, &config) {
                Ok(mut nexarch) => {
                    nexarch.loader.add_search_path(game_dir.clone());
                    nexarch
                        .win32
                        .add_sandbox_root(nexarch_windows::SandboxRoot::new(
                            "C:\\",
                            game_dir.clone(),
                        ));
                    let load_started = std::time::Instant::now();
                    let loaded = nexarch.load(&exe_name, &bytes);
                    println!(
                        "load elapsed={:?} result={loaded:?}",
                        load_started.elapsed()
                    );
                    println!("modules_after_failed_load={}", nexarch.loader.modules.len());
                    let graph = nexarch.loader.dependency_graph_for(&exe_name);
                    println!(
                        "dependency graph modules={} load_order={:?} unresolved={} complete={}",
                        graph.modules.len(),
                        graph.load_order,
                        graph.unresolved.len(),
                        graph.is_complete()
                    );
                    for unresolved in graph.unresolved.iter().take(80) {
                        println!(
                            "  unresolved {}!{} requested={} target={} reason={:?}",
                            unresolved.module,
                            unresolved.symbol,
                            unresolved.requested_module,
                            unresolved.target_module,
                            unresolved.reason
                        );
                    }
                    match nexarch.loader.last_failure_graph() {
                        Some(failure) => println!(
                            "last_failure_graph modules={} unresolved={} load_order={:?}",
                            failure.modules.len(),
                            failure.unresolved.len(),
                            failure.load_order
                        ),
                        None => println!("last_failure_graph: none recorded"),
                    }
                }
                Err(session_error) => {
                    println!("LOAD_ATTEMPT session create error: {session_error:?}");
                }
            }
            panic!("parse NTR Kazoku.exe failed: {error:?}");
        }
    };
    print_pe_summary("PE", &exe, &image);

    // UnityPlayer.dll is where the entry stub lands (UnityMain2); summarise
    // the bundled copy when present, without loading it directly here
    // (the loader resolves it as a guest dependency of the exe).
    let unity_player = game_dir.join("UnityPlayer.dll");
    if unity_player.exists() {
        match std::fs::read(&unity_player) {
            Ok(up_bytes) => {
                println!(
                    "UNITYPLAYER bytes={} path={}",
                    up_bytes.len(),
                    unity_player.display()
                );
                match PeImage::parse(&up_bytes) {
                    Ok(up_image) => print_pe_summary("UNITYPLAYER_PE", &unity_player, &up_image),
                    Err(e) => {
                        println!("UNITYPLAYER_PE parse error: {e:?}");
                        diagnose_pe_pdata("UNITYPLAYER", &unity_player, &up_bytes);
                    }
                }
            }
            Err(e) => println!("UNITYPLAYER read error: {e:?}"),
        }
    } else {
        println!("UNITYPLAYER missing at {}", unity_player.display());
    }

    let classified = classify_image_imports(&image);
    println!("direct imports={}", classified.len());
    for item in classified.iter().take(120) {
        println!("  {}!{} -> {:?}", item.module, item.symbol, item.resolution);
    }

    let surface = HeapSurface::new(320, 240, SurfaceFormat::Rgba8888);
    let mut config = SessionConfig::default();
    config.width = 320;
    config.height = 240;
    // The discovered entry is PE32+ x86-64 (see PE summary above), so the
    // session must run x64, not the x86 default used by 32-bit harnesses.
    config.arch = GuestArch::X64;
    config.api = GraphicsApi::D3D11;
    let mut nexarch = NexArch::new(surface, &config).expect("create NexArch session");

    // Generic Unity load preparation: game dir first on the DLL search
    // path (so UnityPlayer.dll resolves to the bundled guest DLL), and
    // `C:\` mapped to the game dir in the sandbox for data files.
    nexarch.loader.add_search_path(game_dir.clone());
    nexarch
        .win32
        .add_sandbox_root(nexarch_windows::SandboxRoot::new("C:\\", game_dir.clone()));
    println!("loader_search_paths={:?}", nexarch.loader.search_paths);

    let load_started = std::time::Instant::now();
    let loaded = nexarch.load(&exe_name, &bytes);
    let load_elapsed = load_started.elapsed();
    println!("load elapsed={load_elapsed:?} result={loaded:?}");
    match &loaded {
        Ok(base) => println!("LOADED base={base:#x} entry={:#x}", nexarch.cpu.regs.rip),
        Err(error) => {
            println!("LOAD_ERROR={error:?}");
            println!("modules_after_failed_load={}", nexarch.loader.modules.len());
            for module in &nexarch.loader.modules {
                println!(
                    "  module {} path={} base={:#x} size={:#x} entry={:#x}",
                    module.name, module.path, module.base, module.size, module.entry_point
                );
            }
            if let Some(graph) = nexarch.loader.last_failure_graph() {
                println!(
                    "failure graph modules={} unresolved={} load_order={:?}",
                    graph.modules.len(),
                    graph.unresolved.len(),
                    graph.load_order
                );
                for node in &graph.modules {
                    println!("  failure-graph module {:?}", node.name);
                }
                for unresolved in graph.unresolved.iter().take(80) {
                    println!(
                        "  unresolved {}!{} requested={} target={} reason={:?}",
                        unresolved.module,
                        unresolved.symbol,
                        unresolved.requested_module,
                        unresolved.target_module,
                        unresolved.reason
                    );
                }
            } else {
                println!("failure graph: none recorded");
            }
            panic!("NTR Kazoku load failed: {error:?} (see printed failure graph above)");
        }
    }
    let base = loaded.expect("load result already handled above");

    println!("modules_loaded={}", nexarch.loader.modules.len());
    for module in &nexarch.loader.modules {
        println!(
            "  module {} path={} base={:#x} size={:#x} entry={:#x}",
            module.name, module.path, module.base, module.size, module.entry_point
        );
    }
    let graph = nexarch.loader.dependency_graph_for(&exe_name);
    println!(
        "dependency graph modules={} load_order={:?} unresolved={} complete={}",
        graph.modules.len(),
        graph.load_order,
        graph.unresolved.len(),
        graph.is_complete()
    );
    for unresolved in graph.unresolved.iter().take(80) {
        println!(
            "  unresolved {}!{} requested={} target={} reason={:?}",
            unresolved.module,
            unresolved.symbol,
            unresolved.requested_module,
            unresolved.target_module,
            unresolved.reason
        );
    }
    if let Some(failure) = nexarch.loader.last_failure_graph() {
        println!(
            "last_failure_graph modules={} unresolved={} load_order={:?}",
            failure.modules.len(),
            failure.unresolved.len(),
            failure.load_order
        );
    }

    let budget = step_budget();
    let run_started = std::time::Instant::now();
    let tracing = std::env::var_os("NEXARCH_GAME_TRACE").is_some();
    let mut trace: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let run = if tracing {
        let mut outcome = Ok(RunResult::default());
        for _ in 0..budget {
            if nexarch.halted {
                break;
            }
            let r = &nexarch.cpu.regs;
            if r.rip & 0xffff_0000_0000_0000 == 0xfeeb_0000_0000_0000 {
                let cb = nexarch
                    .loader
                    .callback_for_address(r.rip)
                    .map(|c| format!("{}!{}", c.module, c.symbol))
                    .unwrap_or_else(|| "?".to_owned());
                println!(
                    "API {cb} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rip={:#x}",
                    r.read(Gpr::Rcx, 8),
                    r.read(Gpr::Rdx, 8),
                    r.read(Gpr::R8, 8),
                    r.read(Gpr::R9, 8),
                    r.rip
                );
                if cb.contains("CreateFile")
                    || cb.contains("LoadLibrary")
                    || cb.contains("MessageBox")
                    || cb.contains("GetFileAttributes")
                {
                    let ptr = r.read(Gpr::Rcx, 8);
                    let wide = cb.ends_with('W');
                    let mut text = String::new();
                    if wide {
                        let mut at = ptr;
                        for _ in 0..512 {
                            match nexarch.cpu.mem.read_u16(at) {
                                Ok(0) | Err(_) => break,
                                Ok(u) => {
                                    if let Some(ch) = char::from_u32(u32::from(u)) {
                                        text.push(ch);
                                    }
                                }
                            }
                            at += 2;
                        }
                    } else {
                        let mut at = ptr;
                        for _ in 0..1024 {
                            match nexarch.cpu.mem.read_u8(at) {
                                Ok(0) | Err(_) => break,
                                Ok(b) => text.push(b as char),
                            }
                            at += 1;
                        }
                    }
                    println!("APIARG {cb} arg0_str={text:?}");
                }
            }
            if matches!(
                r.rip,
                0x14000640c
                    | 0x140005d48
                    | 0x140005d7c
                    | 0x1400011d0
                    | 0x140005ae0
                    | 0x1400014b8
                    | 0x140006494
                    | 0x140009d24
                    | 0x1400063c4
                    | 0x140001c78
                    | 0x1400012b4
                    | 0x140001000
                    | 0x140005a1c
                    | 0x140005a60
                    | 0x140001c81
                    | 0x140001c89
                    | 0x140001c92
                    | 0x140002054
                    | 0x140001fe8
                    | 0x14000209c
                    | 0x140002030
                    | 0x1400012d5
                    | 0x140002078
                    | 0x14000208d
                    | 0x14000238b
                    | 0x1400023a1
                    | 0x140009cfc
                    | 0x140009d00
                    | 0x14000a4d4
                    | 0x14000bfe0
                    | 0x140007474
                    | 0x140009d53
                    | 0x140006e14
                    | 0x140008e8c
                    | 0x140008690
                    | 0x140009bec
                    | 0x140008860
            ) {
                println!(
                    "WATCH rip={:#x} rax={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rsp={:#x}",
                    r.rip,
                    r.read(Gpr::Rax, 8),
                    r.read(Gpr::Rcx, 8),
                    r.read(Gpr::Rdx, 8),
                    r.read(Gpr::R8, 8),
                    r.read(Gpr::R9, 8),
                    r.read(Gpr::Rsp, 8)
                );
            }
            let read = |at: u64| nexarch.cpu.mem.read_u64(at).unwrap_or(0);
            trace.push_back(format!(
                "rip={:#x} rax={:#x} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} rbx={:#x} rsi={:#x} r13={:#x} rsp={:#x} [1940]={:#x} [19ef8]={:#x} [1ad68]={:#x} [f260]={:#x} [f268]={:#x}",
                r.rip,
                r.read(Gpr::Rax, 8),
                r.read(Gpr::Rcx, 8),
                r.read(Gpr::Rdx, 8),
                r.read(Gpr::R8, 8),
                r.read(Gpr::R9, 8),
                r.read(Gpr::Rbx, 8),
                r.read(Gpr::Rsi, 8),
                r.read(Gpr::R13, 8),
                r.read(Gpr::Rsp, 8),
                read(0x140019040),
                read(0x140019ef8),
                read(0x14001ad68),
                read(0x14000f260),
                read(0x14000f268),
            ));
            if trace.len() > 160 {
                trace.pop_front();
            }
            match nexarch.step() {
                Ok(StepOutcome::Halted) => break,
                Ok(_) => {}
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            }
        }
        outcome
    } else {
        // Interleave main-thread steps with guest worker threads: Unity's
        // job system spins on worker completion, which never progresses
        // when only the main thread is stepped.
        let mut outcome = Ok(nexarch_core::RunResult::default());
        let mut spent: u64 = 0;
        while spent < budget && !nexarch.halted {
            let chunk = (budget - spent).min(200_000);
            match nexarch.run_steps(chunk) {
                Ok(r) => {
                    spent += r.steps;
                    if r.halted {
                        break;
                    }
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
            if spent >= budget || nexarch.halted {
                break;
            }
            match nexarch.run_guest_threads(chunk) {
                Ok(n) => spent += n,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        if outcome.is_ok() {
            outcome = Ok(nexarch_core::RunResult {
                steps: spent,
                api_calls: nexarch.api_calls,
                halted: nexarch.halted,
            });
        }
        outcome
    };
    if tracing {
        println!("--- trace tail (pre-step snapshots) ---");
        for line in &trace {
            println!("{line}");
        }
        println!("--- end trace tail ---");
    }
    let run_elapsed = run_started.elapsed();
    println!("run_steps budget={budget} elapsed={run_elapsed:?} result={run:?}");
    let rip = nexarch.cpu.regs.rip;
    let rsp = nexarch.cpu.regs.read(Gpr::Rsp, config.arch.bytes());
    println!(
        "state rip={rip:#x} rsp={rsp:#x} steps={} api_calls={} halted={} process_exit_code={:?}",
        nexarch.steps, nexarch.api_calls, nexarch.halted, nexarch.process_exit_code
    );
    println!("rip_module={}", module_for_rip(&nexarch, rip));
    println!(
        "guest debug_log entries={}",
        nexarch.win32.debug_log().len()
    );
    for (index, line) in nexarch.win32.debug_log().iter().enumerate() {
        println!("GUEST_LOG[{index}]={line:?}");
    }
    if let Err(error) = &run {
        println!("RUN_ERROR={error:?}");
        println!("RUN_ERROR_RIP={rip:#x}");
    }

    match nexarch.present() {
        Ok(stats) => {
            let pixels = nexarch.surface().pixels_u32();
            let nonzero = pixels.iter().filter(|pixel| **pixel != 0).count();
            println!(
                "PRESENT ok presented={} frame_ms={:.3} tris={} draws={} surface_presents={} nonzero_pixels={nonzero}/{} fnv1a={:#018x}",
                stats.presented,
                stats.frame_ms,
                stats.tris,
                stats.draws,
                nexarch.surface().presents(),
                pixels.len(),
                fnv1a_u32(pixels)
            );
            let ppm_path = std::env::var_os("NEXARCH_NTR_KAZOKU_PPM")
                .or_else(|| std::env::var_os("NEXARCH_GAME_PPM"));
            if let Some(path) = ppm_path {
                let path = PathBuf::from(path);
                match write_surface_ppm(Path::new(&path), nexarch.surface()) {
                    Ok(()) => println!("saved PPM {}", path.display()),
                    Err(error) => println!("save PPM failed: {error:?}"),
                }
            } else {
                println!("PPM not requested (set NEXARCH_GAME_PPM to save)");
            }
        }
        Err(error) => println!("PRESENT_ERROR={error:?}"),
    }

    println!("opengl diagnostics={}", nexarch.opengl_diagnostics().len());
    for diagnostic in nexarch.opengl_diagnostics().iter().take(20) {
        println!("  gl diagnostic: {diagnostic:?}");
    }

    assert!(base != 0, "loaded base must be non-zero");
    if let Err(error) = &run {
        panic!(
            "run_steps failed: {error:?} at rip={rip:#x} module=[{}] steps={} api_calls={}",
            module_for_rip(&nexarch, rip),
            nexarch.steps,
            nexarch.api_calls
        );
    }
}
