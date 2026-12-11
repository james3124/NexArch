//! `bench` — reproducible host benchmark for the CPU renderer.
//!
//! ```text
//! cargo run -p gfx-tools --bin bench -- --scene 3d_corridor --seconds 10
//! cargo run --release -p gfx-tools --bin bench -- --scene all --report json
//! ```
//!
//! The run uses `Config::headless` (no vsync, unlimited budget) so the numbers
//! are not distorted by the governor unless `--budget balanced` is passed.

use std::process::ExitCode;
use std::time::Instant;

use gfx_core::{Budget, Config, SurfaceFormat, ThreadPolicy, Tier};
use gfx_engine::Device;
use gfx_mem::{RssSampler, SwapGuard};
use gfx_tools::{BenchReport, Demo, HeapSurface, SceneId, tier_name};

struct Args {
    scenes: Vec<SceneId>,
    seconds: f32,
    warmup: u32,
    width: u32,
    height: u32,
    tier: Tier,
    threads: ThreadPolicy,
    format: SurfaceFormat,
    json: bool,
    balanced: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            scenes: vec![SceneId::Corridor3d],
            seconds: 10.0,
            warmup: 30,
            width: 1280,
            height: 720,
            tier: Tier::Q2,
            threads: ThreadPolicy::Auto,
            format: SurfaceFormat::Rgba8888,
            json: false,
            balanced: false,
        }
    }
}

fn parse_tier(s: &str) -> Option<Tier> {
    match s.to_ascii_uppercase().as_str() {
        "Q0" => Some(Tier::Q0),
        "Q1" => Some(Tier::Q1),
        "Q2" => Some(Tier::Q2),
        "Q3" => Some(Tier::Q3),
        "Q4" => Some(Tier::Q4),
        _ => None,
    }
}

fn usage() -> &'static str {
    "gfx-tools bench — CPU renderer benchmark\n\
     \n\
     usage: bench [options]\n\
     \n\
     options:\n\
       --scene <id|all>     menu_static | 2d_platformer | 3d_corridor |\n\
                            3d_outdoor | particles_stress | all  (default 3d_corridor)\n\
       --seconds <n>        measurement window in seconds (default 10)\n\
       --warmup <n>         warmup frames (default 30)\n\
       --width <n>          surface width  (default 1280)\n\
       --height <n>         surface height (default 720)\n\
       --tier <Q0..Q4>      starting quality tier (default Q2)\n\
       --threads <auto|n>   worker count (default auto)\n\
       --format <rgba8888|rgb565>  surface format (default rgba8888)\n\
       --budget <unlimited|balanced>  governor budget (default unlimited)\n\
       --report <text|json> report format (default text)\n\
       --list               list scenes and exit\n\
       -h, --help           this help\n"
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
            "--list" => {
                for id in SceneId::ALL {
                    println!("{:<18} {}", id.as_str(), id.description());
                }
                return Ok(None);
            }
            "--scene" => {
                let v = value()?;
                if v == "all" {
                    args.scenes = SceneId::ALL.to_vec();
                } else {
                    args.scenes = vec![
                        SceneId::parse(&v)
                            .ok_or_else(|| format!("unknown scene {v:?} (try --list)"))?,
                    ];
                }
            }
            "--seconds" => {
                args.seconds = value()?
                    .parse()
                    .map_err(|_| "--seconds expects a number".to_owned())?;
                if !(args.seconds.is_finite() && args.seconds > 0.0) {
                    return Err("--seconds must be positive".into());
                }
            }
            "--warmup" => {
                args.warmup = value()?
                    .parse()
                    .map_err(|_| "--warmup expects an integer".to_owned())?;
            }
            "--width" => {
                args.width = value()?
                    .parse()
                    .map_err(|_| "--width expects an integer".to_owned())?;
            }
            "--height" => {
                args.height = value()?
                    .parse()
                    .map_err(|_| "--height expects an integer".to_owned())?;
            }
            "--tier" => {
                let v = value()?;
                args.tier = parse_tier(&v).ok_or_else(|| format!("unknown tier {v:?} (Q0..Q4)"))?;
            }
            "--threads" => {
                let v = value()?;
                args.threads = if v == "auto" {
                    ThreadPolicy::Auto
                } else {
                    ThreadPolicy::Fixed(
                        v.parse::<u8>()
                            .map_err(|_| "--threads expects auto or 1..255".to_owned())?,
                    )
                };
            }
            "--format" => {
                let v = value()?.to_ascii_lowercase();
                args.format = match v.as_str() {
                    "rgba8888" | "rgba" => SurfaceFormat::Rgba8888,
                    "rgb565" | "565" => SurfaceFormat::Rgb565,
                    _ => return Err(format!("unknown format {v:?}")),
                };
            }
            "--budget" => {
                let v = value()?.to_ascii_lowercase();
                args.balanced = match v.as_str() {
                    "unlimited" => false,
                    "balanced" => true,
                    _ => return Err(format!("unknown budget {v:?}")),
                };
            }
            "--report" => {
                let v = value()?.to_ascii_lowercase();
                args.json = match v.as_str() {
                    "text" => false,
                    "json" => true,
                    _ => return Err(format!("unknown report format {v:?}")),
                };
            }
            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
    }
    if args.width == 0 || args.height == 0 {
        return Err("width and height must be non-zero".into());
    }
    Ok(Some(args))
}

fn run_scene(args: &Args, scene: SceneId) -> Result<BenchReport, String> {
    let mut config = Config::headless(args.width, args.height);
    config.format = args.format;
    config.tier = args.tier;
    config.threads = args.threads;
    config.refresh_hz = 60.0;
    config.budget = if args.balanced {
        Budget::balanced()
    } else {
        Budget::unlimited()
    };

    let surface = HeapSurface::new(args.width, args.height, args.format);
    let mut device = Device::new(surface, config).map_err(|e| e.to_string())?;
    // Pin the tier unless the caller explicitly wants to watch the governor:
    // the scene is laid out once, and a mid-run scale change would invalidate
    // it and blur the A/B numbers.
    device.set_adaptive(args.balanced);
    let (iw, ih) = device.internal_size();
    // The engine renders at the tier's internal scale; lay the scene out in
    // those pixels so UI text is not clipped when the frame is upscaled.
    let mut demo = Demo::new(scene, iw, ih);

    let mut rendered_any = false;
    let warm = args.warmup.max(1);
    for _ in 0..warm {
        if demo.is_static() && rendered_any {
            let stats = device
                .begin_frame()
                .map_err(|e| e.to_string())?
                .present()
                .map_err(|e| e.to_string())?;
            debug_assert!(!stats.presented);
        } else {
            demo.step(1.0 / 60.0);
            let mut frame = device.begin_frame().map_err(|e| e.to_string())?;
            frame.clear(demo.background());
            demo.draw(&mut frame);
            frame.present().map_err(|e| e.to_string())?;
            rendered_any = true;
        }
    }

    let presents_before = device.surface().presents();
    let tier_start = device.tier();
    let mut rss = RssSampler::new();
    let mut swap = SwapGuard::new();
    rss.sample();
    swap.sample();

    let cap = ((args.seconds * 400.0) as usize).max(64);
    let mut times = Vec::with_capacity(cap);
    let mut sum = Accum::default();
    let mut tier_changes = 0u32;
    let mut last_tier = tier_start;
    let mut last = Instant::now();
    let start = Instant::now();

    while start.elapsed().as_secs_f32() < args.seconds {
        let dt = last.elapsed().as_secs_f32().clamp(0.0, 0.05);
        last = Instant::now();

        let stats = if demo.is_static() && rendered_any {
            device
                .begin_frame()
                .map_err(|e| e.to_string())?
                .present()
                .map_err(|e| e.to_string())?
        } else {
            demo.step(dt);
            let mut frame = device.begin_frame().map_err(|e| e.to_string())?;
            frame.clear(demo.background());
            demo.draw(&mut frame);
            let stats = frame.present().map_err(|e| e.to_string())?;
            rendered_any = true;
            stats
        };

        if stats.tier != last_tier {
            tier_changes += 1;
            last_tier = stats.tier;
        }
        times.push(stats.frame_ms);
        sum.add(&stats);
    }

    let frames = times.len() as u64;
    let presents = device.surface().presents() - presents_before;
    let rss_now = rss.sample();
    let swap_now = swap.sample();

    let mut report = BenchReport {
        scene: scene.as_str().to_owned(),
        width: args.width,
        height: args.height,
        tier_start: tier_name(tier_start).to_owned(),
        tier_end: tier_name(device.tier()).to_owned(),
        threads: device.config().workers(),
        seconds: start.elapsed().as_secs_f32(),
        warmup_frames: u64::from(warm),
        frames,
        presents,
        static_scene: demo.is_static(),
        mean_tris: sum.mean(sum.tris, frames),
        mean_tiles: sum.mean(sum.tiles, frames),
        mean_px_tested: sum.mean(sum.px_tested, frames),
        mean_px_shaded: sum.mean(sum.px_shaded, frames),
        mean_tex_fetches: sum.mean(sum.tex_fetches, frames),
        mean_bytes_written: sum.mean(sum.bytes, frames),
        mean_update_ms: sum.mean(sum.update, frames),
        mean_bin_ms: sum.mean(sum.bin, frames),
        mean_raster_ms: sum.mean(sum.raster, frames),
        mean_present_ms: sum.mean(sum.present, frames),
        overdraw: if frames == 0 {
            0.0
        } else {
            sum.px_shaded as f32 / (frames as f32 * (iw * ih).max(1) as f32)
        },
        rss_bytes: rss_now,
        swap_in: swap_now.in_pages,
        swap_out: swap_now.out_pages,
        tier_changes,
        ..BenchReport::default()
    };
    report.set_frame_times(times);
    let _ = scene;
    Ok(report)
}

#[derive(Default)]
struct Accum {
    update: f64,
    bin: f64,
    raster: f64,
    present: f64,
    tris: f64,
    tiles: f64,
    px_tested: f64,
    px_shaded: f64,
    tex_fetches: f64,
    bytes: f64,
}

impl Accum {
    fn add(&mut self, s: &gfx_core::Stats) {
        self.update += f64::from(s.update_ms);
        self.bin += f64::from(s.bin_ms);
        self.raster += f64::from(s.raster_ms);
        self.present += f64::from(s.present_ms);
        self.tris += f64::from(s.tris);
        self.tiles += f64::from(s.tiles);
        self.px_tested += s.px_tested as f64;
        self.px_shaded += s.px_shaded as f64;
        self.tex_fetches += s.tex_fetches as f64;
        self.bytes += s.bytes_written as f64;
    }

    fn mean(&self, value: f64, frames: u64) -> f32 {
        if frames == 0 {
            0.0
        } else {
            (value / frames as f64) as f32
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("bench: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut failed = false;
    let mut reports = Vec::new();
    for &scene in &args.scenes {
        match run_scene(&args, scene) {
            Ok(report) => {
                if !args.json {
                    println!("\n== {} ==", scene.as_str());
                    print!("{}", report.to_text());
                } else {
                    reports.push(report);
                }
            }
            Err(e) => {
                eprintln!("bench: {}: {e}", scene.as_str());
                failed = true;
            }
        }
    }

    if args.json {
        if reports.len() == 1 {
            println!("{}", reports[0].to_json());
        } else {
            println!(
                "[{}]",
                reports
                    .iter()
                    .map(BenchReport::to_json)
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
