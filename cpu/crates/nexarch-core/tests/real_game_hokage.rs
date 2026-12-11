//! Manual smoke test for the real bundled Windows game
//! "Hokage's Adopted Son" 1.3 (a Ren'Py title).
//!
//! Adapted from `real_game_smoke.rs` (same harness shape, same env vars),
//! with these game-specific differences:
//!
//! * The default exe is the 64-bit Ren'Py launcher
//!   `HokagesAdoptedSon.exe` (PE32+, x86-64). Its static imports are only
//!   KERNEL32/USER32/`api-ms-win-crt-*`; at runtime it dynamically loads
//!   `librenpython.dll` from `lib\windows-x86_64\` (strings:
//!   `%s\lib\windows-x86_64`, `launcher_main`). This is *not* a Cocos2d-x
//!   game, so the `libcocos2d.dll` plan assertion from the original
//!   harness is dropped (the plan is printed, `cocos_dll=None` expected)
//!   and the arch-specific bundled-DLL directory is added to the
//!   loader search path in addition to the game dir that
//!   `prepare_cocos_game`/`load_cocos_game` already registers (that call
//!   also installs the `C:\` -> game-dir sandbox root).
//! * `config.arch` follows the target PE (`image.arch`) instead of the
//!   harness's hard-coded `GuestArch::X86`.
//! * The dependency graph is queried for the exe's own file name
//!   (not a hard-coded `Game.exe`).
//! * Load/run failures print RIP/steps/api_calls (and the failure
//!   dependency graph on load error) and then panic, so the blocker is
//!   visible in both the captured output and the test result. Success
//!   is never claimed beyond what is printed.
//!
//! Ignored by default because it requires the game files. Run with:
//!
//! ```text
//! cargo test -p nexarch-core --test real_game_hokage -- --ignored --nocapture
//! ```
//!
//! Env overrides (same names as `real_game_smoke.rs`):
//! `NEXARCH_GAME_EXE`, `NEXARCH_GAME_STEPS` (default 100000),
//! `NEXARCH_GAME_PPM`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gfx_core::SurfaceFormat;
use gfx_tools::{HeapSurface, write_surface_ppm};
use nexarch_core::{NexArch, SessionConfig};
use nexarch_graphics::GraphicsApi;
use nexarch_loader::{PeImage, classify_image_imports};

const DEFAULT_EXE: &str = "/home/Project/games/HokagesAdoptedSon-1.3-win/HokagesAdoptedSon.exe";

fn game_exe() -> PathBuf {
    std::env::var_os("NEXARCH_GAME_EXE").map_or_else(|| PathBuf::from(DEFAULT_EXE), PathBuf::from)
}

fn fnv1a_u32(pixels: &[u32]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for pixel in pixels {
        hash ^= u64::from(*pixel);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

fn print_state(label: &str, nexarch: &NexArch<HeapSurface>) {
    println!(
        "{label} rip={:#x} rsp={:#x} rax={:#x} rcx={:#x} rdx={:#x} steps={} api_calls={} halted={} process_exit_code={:?}",
        nexarch.cpu.regs.rip,
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 8),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rdx, 8),
        nexarch.steps,
        nexarch.api_calls,
        nexarch.halted,
        nexarch.process_exit_code,
    );
}

fn dump_fault_context(nexarch: &NexArch<HeapSurface>) {
    use nexarch_common::GuestMemory as _;
    let regs = [
        ("rax", nexarch_cpu::Gpr::Rax),
        ("rcx", nexarch_cpu::Gpr::Rcx),
        ("rdx", nexarch_cpu::Gpr::Rdx),
        ("rbx", nexarch_cpu::Gpr::Rbx),
        ("rsp", nexarch_cpu::Gpr::Rsp),
        ("rbp", nexarch_cpu::Gpr::Rbp),
        ("rsi", nexarch_cpu::Gpr::Rsi),
        ("rdi", nexarch_cpu::Gpr::Rdi),
        ("r8", nexarch_cpu::Gpr::R8),
        ("r9", nexarch_cpu::Gpr::R9),
        ("r10", nexarch_cpu::Gpr::R10),
        ("r11", nexarch_cpu::Gpr::R11),
        ("r12", nexarch_cpu::Gpr::R12),
        ("r13", nexarch_cpu::Gpr::R13),
        ("r14", nexarch_cpu::Gpr::R14),
        ("r15", nexarch_cpu::Gpr::R15),
    ];
    for (name, reg) in regs {
        println!("FAULTREG {name}={:#x}", nexarch.cpu.regs.read(reg, 8));
    }
    let rip = nexarch.cpu.regs.rip;
    let mut code = [0u8; 32];
    match nexarch.cpu.mem.read(rip, &mut code) {
        Ok(()) => println!("FAULTCODE rip={rip:#x} bytes={code:02x?}"),
        Err(e) => println!("FAULTCODE rip={rip:#x} read_error={e:?}"),
    }
    // Qwords around the argument/pointer registers most likely to be the
    // faulting object/name/value, plus their +8 (ob_type) targets.
    for (name, reg) in [
        ("rcx", nexarch_cpu::Gpr::Rcx),
        ("rdx", nexarch_cpu::Gpr::Rdx),
        ("rbx", nexarch_cpu::Gpr::Rbx),
        ("rsi", nexarch_cpu::Gpr::Rsi),
        ("r8", nexarch_cpu::Gpr::R8),
        ("r12", nexarch_cpu::Gpr::R12),
    ] {
        let base = nexarch.cpu.regs.read(reg, 8);
        let mut words = Vec::new();
        for off in [-8i64, 0, 8, 16, 24, 32, 40, 48, 0xa8] {
            let at = base.wrapping_add(off as u64);
            match nexarch.cpu.mem.read_u64(at) {
                Ok(v) => words.push(format!("{off:+#x}={v:#x}")),
                Err(e) => words.push(format!("{off:+#x}=ERR({e:?})")),
            }
        }
        println!("FAULTOBJ {name}={base:#x} qwords {}", words.join(" "));
        if let Ok(ob_type) = nexarch.cpu.mem.read_u64(base.wrapping_add(8)) {
            let mut twords = Vec::new();
            for off in [0u64, 8, 0x18, 0x40, 0x48, 0x90, 0x98, 0xa8] {
                let at = ob_type.wrapping_add(off);
                match nexarch.cpu.mem.read_u64(at) {
                    Ok(v) => twords.push(format!("{off:+#x}={v:#x}")),
                    Err(e) => twords.push(format!("{off:+#x}=ERR({e:?})")),
                }
            }
            println!(
                "FAULTTYPE {name}.ob_type={ob_type:#x} qwords {}",
                twords.join(" ")
            );
        }
    }
    let rsp = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8);
    let mut stack = Vec::new();
    for i in 0..16u64 {
        match nexarch.cpu.mem.read_u64(rsp + i * 8) {
            Ok(v) => stack.push(format!("{i}={v:#x}")),
            Err(e) => stack.push(format!("{i}=ERR({e:?})")),
        }
    }
    println!("FAULTSTACK rsp={rsp:#x} {}", stack.join(" "));
}

#[test]
#[ignore = "requires the bundled Windows game files"]
fn real_game_loads_and_runs_bounded_steps() {
    let exe = game_exe();
    let game_dir = exe.parent().expect("game exe has a parent directory");
    let bytes = std::fs::read(&exe).expect("read game exe");
    let image = PeImage::parse(&bytes).expect("parse game exe");
    let classified = classify_image_imports(&image);

    println!("GAME_EXE={}", exe.display());
    println!("file_bytes={}", bytes.len());
    println!(
        "PE machine={:?}({:#x}) arch={} entry_rva={:#x} entry_va={:#x} image_base={:#x} size_of_image={:#x} size_of_headers={:#x} subsystem={} sections={} imports={} delay_imports={} exports={} tls={:?}",
        image.machine,
        image.machine.raw(),
        image.arch,
        image.entry_rva,
        image.image_base.wrapping_add(u64::from(image.entry_rva)),
        image.image_base,
        image.size_of_image,
        image.size_of_headers,
        image.subsystem,
        image.sections.len(),
        image.imports.len(),
        image.delay_imports.len(),
        image.exports.len(),
        image.tls.as_ref().map(|tls| tls.callbacks_rva),
    );
    for section in &image.sections {
        println!(
            "  section {} va={:#x} vsize={:#x} raw_off={:#x} raw_size={:#x} chars={:#x}",
            section.name,
            section.virtual_address,
            section.virtual_size,
            section.raw_offset,
            section.raw_size,
            section.characteristics
        );
    }
    // Imports summary: count per module.
    let mut per_module: BTreeMap<&str, usize> = BTreeMap::new();
    for item in &classified {
        *per_module.entry(item.module.as_str()).or_insert(0) += 1;
    }
    println!(
        "direct imports={} modules={}",
        classified.len(),
        per_module.len()
    );
    for (module, count) in &per_module {
        println!("  import module {module}: {count} symbols");
    }
    for item in classified.iter().take(120) {
        println!("  {}!{} -> {:?}", item.module, item.symbol, item.resolution);
    }

    let surface = HeapSurface::new(320, 240, SurfaceFormat::Rgba8888);
    let mut config = SessionConfig::default();
    config.width = 320;
    config.height = 240;
    // Follow the target PE (x86-64 for the default exe, x86 for the
    // optional `HokagesAdoptedSon-32.exe` via NEXARCH_GAME_EXE).
    config.arch = image.arch;
    config.api = GraphicsApi::D3D11;
    println!("config arch={} api={:?}", config.arch, config.api);
    let mut nexarch = NexArch::new(surface, &config).expect("create NexArch session");

    let plan = nexarch.prepare_cocos_game(game_dir);
    println!("cocos_dll={plan_cocos:?}", plan_cocos = plan.cocos_dll);
    println!("native_thunk_modules={:?}", plan.native_thunk_modules);
    println!("separate_modules={:?}", plan.separate_modules);
    for diagnostic in &plan.diagnostics {
        println!("plan diagnostic: {diagnostic:?}");
    }
    // NOTE: this Ren'Py game has no libcocos2d.dll; cocos_dll=None is
    // expected here (unlike real_game_smoke.rs, we do not assert it).

    // Bundled guest DLLs for this title live under lib/<arch-subdir>/.
    let bundled_subdir = match image.arch {
        nexarch_common::GuestArch::X64 => "windows-x86_64",
        nexarch_common::GuestArch::X86 => "windows-i686",
    };
    let bundled_dir = game_dir.join("lib").join(bundled_subdir);
    println!(
        "bundled_dll_dir={} exists={}",
        bundled_dir.display(),
        bundled_dir.is_dir()
    );
    nexarch.loader.add_search_path(bundled_dir);
    nexarch.loader.add_search_path(game_dir.to_path_buf());
    println!("loader search_paths={:?}", nexarch.loader.search_paths);

    let load_started = std::time::Instant::now();
    let loaded = nexarch.load_cocos_game(&exe);
    println!(
        "load elapsed={:?} result={loaded:?}",
        load_started.elapsed()
    );
    match &loaded {
        Ok(base) => println!("LOADED base={base:#x} entry={:#x}", nexarch.cpu.regs.rip),
        Err(error) => {
            println!("LOAD_ERROR={error:?}");
            if let Some(graph) = nexarch.loader.last_failure_graph() {
                println!(
                    "failure graph modules={} unresolved={} load_order={:?}",
                    graph.modules.len(),
                    graph.unresolved.len(),
                    graph.load_order
                );
                for module in &graph.modules {
                    println!("  failure-graph module {module:?}");
                }
                for unresolved in graph.unresolved.iter().take(80) {
                    println!(
                        "  unresolved {}!{} requested={} reason={:?}",
                        unresolved.module,
                        unresolved.symbol,
                        unresolved.requested_module,
                        unresolved.reason
                    );
                }
            } else {
                println!("failure graph: none retained");
            }
            println!(
                "modules_loaded_after_failed_load={}",
                nexarch.loader.modules.len()
            );
            print_state("state-after-load-error", &nexarch);
            panic!("NexArch failed to load {exe:?}: {error:?}");
        }
    }
    let base = loaded.expect("NexArch should load the game exe");

    println!("modules_loaded={}", nexarch.loader.modules.len());
    for module in &nexarch.loader.modules {
        println!(
            "  module {} path={} base={:#x} size={:#x} entry={:#x} native={}",
            module.name,
            module.path,
            module.base,
            module.size,
            module.entry_point,
            module.is_native
        );
    }
    let root_name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("HokagesAdoptedSon.exe");
    let graph = nexarch.loader.dependency_graph_for(root_name);
    println!(
        "dependency graph root={root_name} modules={} load_order={:?} unresolved={}",
        graph.modules.len(),
        graph.load_order,
        graph.unresolved.len()
    );
    for module in &graph.modules {
        println!("  graph module {module:?}");
    }
    for unresolved in graph.unresolved.iter().take(80) {
        println!(
            "  unresolved {}!{} requested={} reason={:?}",
            unresolved.module, unresolved.symbol, unresolved.requested_module, unresolved.reason
        );
    }
    print_state("state-after-load", &nexarch);
    {
        use nexarch_common::GuestMemory;
        for at in [0x405410u64, 0x405420u64, 0x405960] {
            match nexarch.cpu.mem.read_u64(at) {
                Ok(value) => println!("mem64[{at:#x}]={value:#x}"),
                Err(error) => println!("mem64[{at:#x}] error={error:?}"),
            }
        }
    }

    let budget: u64 = std::env::var("NEXARCH_GAME_STEPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let run_started = std::time::Instant::now();
    // Optional one-by-one trace (NEXARCH_GAME_TRACE=1): same public
    // `NexArch::step()` path as `run_steps`, printing RIP/RSP/RAX/RCX
    // and the loader callback (module!symbol) before each step so the
    // first failing API/instruction can be identified precisely.
    let trace = std::env::var_os("NEXARCH_GAME_TRACE").is_some();
    let run: nexarch_common::Result<nexarch_core::RunResult> = if trace {
        println!("TRACE enabled: stepping one-by-one via NexArch::step()");
        let mut iter: u64 = 0;
        let mut outcome_result: nexarch_common::Result<nexarch_core::RunResult> =
            Ok(nexarch_core::RunResult::default());
        while iter < budget && !nexarch.halted {
            let before_rip = nexarch.cpu.regs.rip;
            let callback = if before_rip & 0xffff_0000_0000_0000 == 0xfeeb_0000_0000_0000 {
                nexarch
                    .loader
                    .callback_for_address(before_rip)
                    .map(|c| (c.module.clone(), c.symbol.clone()))
            } else {
                None
            };
            if let Some((cmod, csym)) = &callback {
                println!(
                    "API {cmod}!{csym} rcx={:#x} rdx={:#x} r8={:#x} r9={:#x} steps={}",
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rdx, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::R8, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::R9, 8),
                    nexarch.steps,
                );
            }
            if before_rip == 0x6cf3_3800
                || callback
                    .as_ref()
                    .is_some_and(|(_, sym)| sym.contains("fopen"))
            {
                use nexarch_common::GuestMemory as _;
                let rsp = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8);
                let ret = nexarch.cpu.mem.read_u64(rsp).unwrap_or(0);
                let rcx = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8);
                let mut wide = String::new();
                let mut at = rcx;
                for _ in 0..260 {
                    match nexarch.cpu.mem.read_u16(at) {
                        Ok(0) | Err(_) => break,
                        Ok(u) => {
                            if let Some(ch) = char::from_u32(u32::from(u)) {
                                wide.push(ch);
                            }
                        }
                    }
                    at += 2;
                }
                println!(
                    "WATCH home steps={} api_calls={} rip={before_rip:#x} cb={callback:?} ret={ret:#x} rcx_wide={wide:?} rcx={rcx:#x}",
                    nexarch.steps, nexarch.api_calls
                );
            }
            if before_rip == 0x6cf1_b450 || before_rip == 0x6cf1_a720 {
                // PyErr_Format / PyErr_SetString watch: print only when
                // the format/message mentions "exactly 0".
                use nexarch_common::GuestMemory as _;
                let rsp = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8);
                let fmt_ptr = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rdx, 8);
                let mut fmt = Vec::new();
                let mut at = fmt_ptr;
                while fmt.len() < 160 {
                    match nexarch.cpu.mem.read_u8(at) {
                        Ok(0) | Err(_) => break,
                        Ok(b) => fmt.push(b),
                    }
                    at += 1;
                }
                let fmt_text = String::from_utf8_lossy(&fmt).into_owned();
                if fmt_text.contains("exactly 0") {
                    let ret = nexarch.cpu.mem.read_u64(rsp).unwrap_or(0);
                    println!(
                        "WATCH pyerr steps={} api_calls={} fn={before_rip:#x} ret={ret:#x} exc={:#x} fmt={fmt_text:?} r8={:#x}",
                        nexarch.steps,
                        nexarch.api_calls,
                        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
                        nexarch.cpu.regs.read(nexarch_cpu::Gpr::R8, 8),
                    );
                }
            }
            if before_rip == 0x6cf1_b450 || before_rip == 0x6cf1_a720 {
                println!(
                    "TRACE#{iter} before rip={before_rip:#x} callback={callback:?} rsp={:#x} rax={:#x} rcx={:#x} rdx={:#x} rbx={:#x} steps={} api_calls={}",
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rdx, 8),
                    nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rbx, 8),
                    nexarch.steps,
                    nexarch.api_calls,
                );
            }
            match nexarch.step() {
                Ok(outcome) => {
                    if before_rip == 0x6cf1_b450 || before_rip == 0x6cf1_a720 {
                        println!(
                            "TRACE#{iter} -> {outcome:?} rip={:#x} rsp={:#x} rax={:#x} rcx={:#x} steps={} api_calls={}",
                            nexarch.cpu.regs.rip,
                            nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8),
                            nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 8),
                            nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
                            nexarch.steps,
                            nexarch.api_calls,
                        );
                    }
                    iter += 1;
                }
                Err(error) => {
                    println!(
                        "TRACE#{iter} ERROR {error:?} rip={:#x} rsp={:#x} rax={:#x} rcx={:#x} steps={} api_calls={}",
                        nexarch.cpu.regs.rip,
                        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 8),
                        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 8),
                        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 8),
                        nexarch.steps,
                        nexarch.api_calls,
                    );
                    outcome_result = Err(error);
                    break;
                }
            }
        }
        if outcome_result.is_ok() {
            outcome_result = Ok(nexarch_core::RunResult {
                steps: nexarch.steps,
                api_calls: nexarch.api_calls,
                halted: nexarch.halted,
            });
        }
        outcome_result
    } else {
        // Chunked run with progress prints so multi-hour budgets stay
        // observable in the (line-buffered) shell log instead of going
        // silent until the final PRESENT summary.
        let mut total: u64 = 0;
        let mut last: nexarch_common::Result<nexarch_core::RunResult> =
            Ok(nexarch_core::RunResult::default());
        loop {
            let chunk = budget.saturating_sub(total).min(2_000_000);
            if chunk == 0 || nexarch.halted {
                break;
            }
            match nexarch.run_steps(chunk) {
                Ok(result) => {
                    total += result.steps;
                    let done = result.halted || result.steps < chunk;
                    last = Ok(result);
                    println!(
                        "PROGRESS steps={} api_calls={} halted={} elapsed={:?}",
                        nexarch.steps,
                        nexarch.api_calls,
                        nexarch.halted,
                        run_started.elapsed()
                    );
                    if done {
                        break;
                    }
                }
                Err(error) => {
                    last = Err(error);
                    break;
                }
            }
        }
        last
    };
    println!(
        "run_steps budget={budget} elapsed={:?} result={run:?}",
        run_started.elapsed()
    );
    print_state("state-after-run", &nexarch);
    println!(
        "guest debug_log entries={}",
        nexarch.win32.debug_log().len()
    );
    for (index, line) in nexarch.win32.debug_log().iter().enumerate() {
        println!("GUEST_LOG[{index}]={line:?}");
    }
    {
        // Diagnostic: dump the static zipimporter type object slots in
        // libpython2.7 (loaded at its preferred base 0x6ce40000; type
        // object VA 0x6d2719c0, tp_name +0x18, tp_base +0x100,
        // tp_init +0x128, tp_alloc +0x130, tp_new +0x138).
        const TYPE_OBJ: u64 = 0x6d27_19c0;
        use nexarch_common::GuestMemory as _;
        let mut slots = String::new();
        for off in [0x18u64, 0x100, 0x128, 0x130, 0x138] {
            match nexarch.cpu.mem.read_u64(TYPE_OBJ + off) {
                Ok(v) => slots.push_str(&format!(" +{off:#x}={v:#x}")),
                Err(e) => slots.push_str(&format!(" +{off:#x}=ERR({e:?})")),
            }
        }
        println!("ZIPIMPORTER_TYPE{slots}");
        if let Ok(name_ptr) = nexarch.cpu.mem.read_u64(TYPE_OBJ + 0x18) {
            let mut bytes = Vec::new();
            let mut at = name_ptr;
            while bytes.len() < 64 {
                match nexarch.cpu.mem.read_u8(at) {
                    Ok(0) | Err(_) => break,
                    Ok(b) => bytes.push(b),
                }
                at += 1;
            }
            println!(
                "ZIPIMPORTER_NAME ptr={name_ptr:#x} text={:?}",
                String::from_utf8_lossy(&bytes)
            );
        }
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
            let ppm_path = std::env::var_os("NEXARCH_GAME_PPM").map(PathBuf::from);
            if let Some(path) = ppm_path {
                match write_surface_ppm(Path::new(&path), nexarch.surface()) {
                    Ok(()) => println!("saved PPM {}", path.display()),
                    Err(error) => println!("save PPM failed: {error:?}"),
                }
            }
        }
        Err(error) => println!("PRESENT_ERROR={error:?}"),
    }

    println!("opengl diagnostics={}", nexarch.opengl_diagnostics().len());
    for diagnostic in nexarch.opengl_diagnostics().iter().take(20) {
        println!("  gl diagnostic: {diagnostic:?}");
    }
    assert!(base != 0);
    if let Err(error) = &run {
        print_state("state-at-run-failure-panic", &nexarch);
        dump_fault_context(&nexarch);
        panic!("bounded run_steps failed after {budget} step budget: {error:?}");
    }
}
