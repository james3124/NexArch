//! Manual smoke test for a real bundled Windows game.
//!
//! Ignored by default because it requires the game files. Run with:
//!
//! ```text
//! NEXARCH_GAME_EXE='/home/Project/games/6th_Month_for_You_and_Me_Final/6th Month for You and Me [Final]/Game.exe' \
//!   cargo test -p nexarch-core --test real_game_smoke -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};

use gfx_core::SurfaceFormat;
use gfx_tools::{HeapSurface, write_surface_ppm};
use nexarch_common::{GuestArch, GuestMemory};
use nexarch_core::{NexArch, SessionConfig};
use nexarch_graphics::GraphicsApi;
use nexarch_loader::{PeImage, classify_image_imports};

const DEFAULT_EXE: &str =
    "/home/Project/games/6th_Month_for_You_and_Me_Final/6th Month for You and Me [Final]/Game.exe";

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

#[test]
#[ignore = "requires the bundled Windows game files"]
fn real_game_loads_and_runs_bounded_steps() {
    let exe = game_exe();
    let game_dir = exe.parent().expect("game exe has a parent directory");
    let bytes = std::fs::read(&exe).expect("read Game.exe");
    let image = PeImage::parse(&bytes).expect("parse Game.exe");
    let classified = classify_image_imports(&image);

    println!("GAME_EXE={}", exe.display());
    println!(
        "PE arch={} entry_rva={:#x} image_base={:#x} size_of_image={:#x} sections={}",
        image.arch,
        image.entry_rva,
        image.image_base,
        image.size_of_image,
        image.sections.len()
    );
    println!("direct imports={}", classified.len());
    for item in classified.iter().take(80) {
        println!("  {}!{} -> {:?}", item.module, item.symbol, item.resolution);
    }

    let surface = HeapSurface::new(320, 240, SurfaceFormat::Rgba8888);
    let mut config = SessionConfig::default();
    config.width = 320;
    config.height = 240;
    config.arch = GuestArch::X86;
    config.api = GraphicsApi::D3D11;
    let mut nexarch = NexArch::new(surface, &config).expect("create NexArch session");

    let plan = nexarch.prepare_cocos_game(game_dir);
    println!("cocos_dll={plan_cocos:?}", plan_cocos = plan.cocos_dll);
    println!("native_thunk_modules={:?}", plan.native_thunk_modules);
    println!("separate_modules={:?}", plan.separate_modules);
    for diagnostic in &plan.diagnostics {
        println!("plan diagnostic: {diagnostic:?}");
    }
    assert!(
        plan.cocos_dll.is_some(),
        "libcocos2d.dll not found in {game_dir:?}"
    );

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
                for unresolved in graph.unresolved.iter().take(40) {
                    println!(
                        "  unresolved {}!{} requested={} reason={:?}",
                        unresolved.module,
                        unresolved.symbol,
                        unresolved.requested_module,
                        unresolved.reason
                    );
                }
            }
        }
    }
    let base = loaded.expect("NexArch should load the real Game.exe");

    println!("modules_loaded={}", nexarch.loader.modules.len());
    for module in &nexarch.loader.modules {
        println!(
            "  module {} path={} base={:#x} size={:#x} entry={:#x}",
            module.name, module.path, module.base, module.size, module.entry_point
        );
    }
    let graph = nexarch.loader.dependency_graph_for("Game.exe");
    println!(
        "dependency graph modules={} load_order={:?} unresolved={}",
        graph.modules.len(),
        graph.load_order,
        graph.unresolved.len()
    );
    for unresolved in graph.unresolved.iter().take(40) {
        println!(
            "  unresolved {}!{} requested={} reason={:?}",
            unresolved.module, unresolved.symbol, unresolved.requested_module, unresolved.reason
        );
    }

    let budget: u64 = std::env::var("NEXARCH_GAME_STEPS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(100_000);
    let run_started = std::time::Instant::now();
    let mut trace: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut full_trace: Vec<String> = Vec::new();
    // One-by-one stepping with per-step trace collection is only for
    // fault diagnosis (NEXARCH_GAME_TRACE=1); clean runs use chunked
    // run_steps so multi-million-step budgets finish in reasonable time.
    let trace_enabled = std::env::var_os("NEXARCH_GAME_TRACE").is_some();
    let run_result = if !trace_enabled {
        // Chunked with progress so long runs show where time goes (and a
        // guest busy-wait loop is visible from the reported RIP).
        let mut result = Ok(nexarch.steps);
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
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
            // Interleave guest worker threads (Cocos spawns audio/file
            // workers the main thread waits on; main-only stepping spins).
            if spent < budget && !nexarch.halted {
                match nexarch.run_guest_threads(chunk) {
                    Ok(n) => spent += n,
                    Err(error) => {
                        result = Err(error);
                        break;
                    }
                }
            }
            let mut tinfo = String::new();
            for tid in 0..32u32 {
                if let Some(t) = nexarch.threads.thread(tid) {
                    tinfo.push_str(&format!(" t{tid}:{:?}@{:#x}", t.state, t.regs.rip));
                }
            }
            println!(
                "PROGRESS spent={spent} steps={} rip={:#x} api_calls={} threads:[{} ]",
                nexarch.steps, nexarch.cpu.regs.rip, nexarch.api_calls, tinfo
            );
        }
        result
    } else {
        loop {
            if nexarch.steps >= budget || nexarch.halted {
                break Ok(budget);
            }
            let before = nexarch.cpu.regs.rip;
            trace.push_back(format!(
                "{before:#x} esi={:#x} ebp={:#x} ecx={:#x} eax={:#x} rsp={:#x}",
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsi, 4),
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rbp, 4),
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 4),
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 4),
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 4),
            ));
            if trace.len() > 32 {
                trace.pop_front();
            }
            {
                let esi_v = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsi, 4);
                let ecx_v = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 4);
                let rsp_v = nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 4);
                let mut b = [0u8; 4];
                let esi_mem = if nexarch.cpu.mem.read(esi_v, &mut b).is_ok() {
                    format!("{:#x}", u32::from_le_bytes(b))
                } else {
                    "ERR".to_owned()
                };
                let ecx_mem = if nexarch.cpu.mem.read(ecx_v, &mut b).is_ok() {
                    format!("{:#x}", u32::from_le_bytes(b))
                } else {
                    "ERR".to_owned()
                };
                let esp_c = if nexarch.cpu.mem.read(rsp_v + 0xc, &mut b).is_ok() {
                    format!("{:#x}", u32::from_le_bytes(b))
                } else {
                    "ERR".to_owned()
                };
                let esp_10 = if nexarch.cpu.mem.read(rsp_v + 0x10, &mut b).is_ok() {
                    format!("{:#x}", u32::from_le_bytes(b))
                } else {
                    "ERR".to_owned()
                };
                let cb = nexarch
                    .loader
                    .callback_for_address(before)
                    .map_or_else(String::new, |c| format!(" cb={}!{}", c.module, c.symbol));
                full_trace.push(format!(
                "step={} {before:#x} esi={esi_v:#x} [esi]={esi_mem} ecx={ecx_v:#x} [ecx]={ecx_mem} eax={:#x} ebp={:#x} rsp={rsp_v:#x} [rsp+c]={esp_c} [rsp+10]={esp_10}{cb}",
                nexarch.steps,
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 4),
                nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rbp, 4),
            ));
            }
            match nexarch.step() {
                Ok(nexarch_cpu::StepOutcome::Halted) => break Ok(nexarch.steps),
                Ok(_) => {}
                Err(error) => break Err(error),
            }
        }
    };
    println!(
        "run_steps budget={budget} elapsed={:?} result={run_result:?}",
        run_started.elapsed()
    );
    println!("recent rips: {trace:?}");
    for line in &full_trace {
        println!("FULL {line}");
    }
    println!(
        "FINAL esi={:#x} ecx={:#x} eax={:#x} ebp={:#x} rsp={:#x}",
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsi, 4),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rcx, 4),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rax, 4),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rbp, 4),
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 4),
    );
    {
        let mut bytes = [0u8; 32];
        if nexarch
            .cpu
            .mem
            .read(nexarch.cpu.regs.rip, &mut bytes)
            .is_ok()
        {
            println!(
                "bytes at rip {:#x}: {}",
                nexarch.cpu.regs.rip,
                bytes
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }
    println!(
        "state rip={:#x} rsp={:#x} steps={} api_calls={} halted={}",
        nexarch.cpu.regs.rip,
        nexarch.cpu.regs.read(nexarch_cpu::Gpr::Rsp, 4),
        nexarch.steps,
        nexarch.api_calls,
        nexarch.halted
    );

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
}
