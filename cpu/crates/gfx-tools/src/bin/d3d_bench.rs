//! `d3d-bench` — D3D minimal-scene benchmark and golden-image harness (WP3.5).
//!
//! ```text
//! cargo run -p gfx-tools --bin d3d-bench -- --api all --frames 60
//! cargo run -p gfx-tools --bin d3d-bench -- --api d3d11 --golden tests/golden --update
//! cargo run -p gfx-tools --bin d3d-bench -- --api all --golden tests/golden
//! ```
//!
//! Bench mode submits + presents the per-API minimal conformance scene
//! (see `nexarch_graphics::conformance`) `frames` times and prints the
//! separated stage costs (translation / upload / transform / bin / raster /
//! present) aggregated by the graphics device. Golden mode renders one
//! frame per API to a PPM under `--out` (default `tests/golden`), writing
//! it with `--update` or comparing it against the stored reference.

use std::path::PathBuf;
use std::process::ExitCode;

use gfx_core::{Config, Surface, SurfaceFormat, ThreadPolicy, Tier};
use gfx_tools::{HeapSurface, compare_rgb, read_ppm, write_ppm};
use nexarch_graphics::conformance;
use nexarch_graphics::golden as golden_hooks;
use nexarch_graphics::{GraphicsApi, GraphicsDevice};

struct Args {
    apis: Vec<GraphicsApi>,
    frames: u32,
    golden: bool,
    update: bool,
    out: PathBuf,
    json: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            apis: vec![GraphicsApi::D3D11],
            frames: 60,
            golden: false,
            update: false,
            out: PathBuf::from("tests/golden"),
            json: false,
        }
    }
}

fn usage() -> &'static str {
    "gfx-tools d3d-bench — D3D minimal-scene bench/golden harness\n\
     \n\
     usage: d3d-bench [options]\n\
     \n\
     options:\n\
       --api <d3d9|d3d10|d3d11|d3d12|all>  API generation (default d3d11)\n\
       --frames <n>       bench frames per API (default 60)\n\
       --golden           golden-image mode (one frame per API)\n\
       --update           golden mode: write/overwrite references\n\
       --out <dir>        golden directory (default tests/golden)\n\
       --report <text|json>  bench report format (default text)\n\
       -h, --help         this help\n"
}

fn parse_args() -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("missing value for {arg}"));
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return Ok(None);
            }
            "--api" => {
                let v = value()?;
                args.apis = if v.eq_ignore_ascii_case("all") {
                    vec![
                        GraphicsApi::D3D9,
                        GraphicsApi::D3D10,
                        GraphicsApi::D3D11,
                        GraphicsApi::D3D12,
                    ]
                } else {
                    vec![
                        GraphicsApi::from_name(&v)
                            .ok_or_else(|| format!("unknown api {v:?} (d3d9..d3d12|all)"))?,
                    ]
                };
            }
            "--frames" => {
                args.frames = value().and_then(|v| {
                    v.parse()
                        .map_err(|_| "--frames expects an integer".to_owned())
                })?;
            }
            "--golden" => args.golden = true,
            "--update" => args.update = true,
            "--out" => args.out = PathBuf::from(value()?),
            "--report" => {
                let v = value()?;
                args.json = match v.as_str() {
                    "text" => false,
                    "json" => true,
                    _ => return Err(format!("unknown report format {v:?}")),
                };
            }
            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
    }
    Ok(Some(args))
}

fn device(api: GraphicsApi) -> Result<GraphicsDevice<HeapSurface>, String> {
    // 64x64 matches the D3D11 minimal scene's viewport token.
    let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
    let mut config = Config::headless(64, 64);
    config.tier = Tier::Q3;
    config.threads = ThreadPolicy::Single;
    GraphicsDevice::new(surface, config, api).map_err(|e| e.to_string())
}

fn run_bench(args: &Args) -> Result<(), String> {
    for &api in &args.apis {
        let mut dev = device(api)?;
        let summary = conformance::benchmark_minimal_scene(&mut dev, api, args.frames)
            .map_err(|e| e.to_string())?;
        if args.json {
            println!(
                "{{\"api\":\"{}\",\"frames\":{},\"mean_translation_ms\":{:.4},\"mean_upload_ms\":{:.4},\"mean_transform_ms\":{:.4},\"mean_bin_ms\":{:.4},\"mean_raster_ms\":{:.4},\"mean_present_ms\":{:.4},\"mean_total_ms\":{:.4},\"p95_total_ms\":{:.4}}}",
                api.name(),
                summary.frames,
                summary.mean_translation_ms,
                summary.mean_upload_ms,
                summary.mean_transform_ms,
                summary.mean_bin_ms,
                summary.mean_raster_ms,
                summary.mean_present_ms,
                summary.mean_total_ms,
                summary.p95_total_ms,
            );
        } else {
            println!(
                "{}: frames={} translation={:.3}ms upload={:.3}ms transform={:.3}ms bin={:.3}ms raster={:.3}ms present={:.3}ms total={:.3}ms p95={:.3}ms",
                api.name(),
                summary.frames,
                summary.mean_translation_ms,
                summary.mean_upload_ms,
                summary.mean_transform_ms,
                summary.mean_bin_ms,
                summary.mean_raster_ms,
                summary.mean_present_ms,
                summary.mean_total_ms,
                summary.p95_total_ms,
            );
            println!(
                "  batch={} mesh_cache={:?} residency={:?}",
                dev.last_batch_stats().describe(),
                dev.mesh_cache_stats(),
                dev.texture_residency_stats()
            );
        }
    }
    Ok(())
}

fn run_golden(args: &Args) -> Result<(), String> {
    std::fs::create_dir_all(&args.out).map_err(|e| e.to_string())?;
    let mut failed = false;
    for &api in &args.apis {
        let mut dev = device(api)?;
        conformance::run_minimal_scene(&mut dev, api).map_err(|e| e.to_string())?;
        let (width, height) = dev.engine().surface().size();
        let rgb = golden_hooks::pixels_to_rgb(dev.engine().surface().pixels_u32());
        let path = args.out.join(format!("{}_minimal.ppm", api.name()));
        if args.update {
            match write_ppm(&path, width, height, &rgb) {
                Ok(()) => println!(
                    "{}: wrote {} ({}x{}, {} bytes)",
                    api.name(),
                    path.display(),
                    width,
                    height,
                    rgb.len()
                ),
                Err(e) => {
                    eprintln!("d3d-bench: {}: {e}", path.display());
                    failed = true;
                }
            }
            continue;
        }
        if !path.exists() {
            eprintln!(
                "d3d-bench: {}: missing {} (run with --golden --update to create it)",
                api.name(),
                path.display()
            );
            failed = true;
            continue;
        }
        match read_ppm(&path) {
            Ok((gw, gh, expected)) => {
                if (gw, gh) != (width, height) {
                    eprintln!(
                        "d3d-bench: {}: size mismatch golden {gw}x{gh}, render {width}x{height}",
                        api.name()
                    );
                    failed = true;
                } else {
                    let diff = compare_rgb(&expected, &rgb);
                    if diff.is_identical() {
                        println!("{}: ok ({}x{})", api.name(), width, height);
                    } else {
                        eprintln!(
                            "d3d-bench: {}: FAIL differing={} max_delta={} first={:?}",
                            api.name(),
                            diff.differing,
                            diff.max_delta,
                            diff.first
                        );
                        failed = true;
                    }
                }
            }
            Err(e) => {
                eprintln!("d3d-bench: {}: {e}", path.display());
                failed = true;
            }
        }
    }
    if failed {
        return Err("golden comparison failed".to_owned());
    }
    Ok(())
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("d3d-bench: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = if args.golden {
        run_golden(&args)
    } else {
        run_bench(&args)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("d3d-bench: {e}");
            ExitCode::FAILURE
        }
    }
}
