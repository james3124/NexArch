//! `golden` — render a scene deterministically and compare/write PPM goldens.
//!
//! ```text
//! cargo run -p gfx-tools --bin golden -- --scene all --update
//! cargo run -p gfx-tools --bin golden -- --scene 3d_corridor
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use gfx_core::{Config, ThreadPolicy, Tier};
use gfx_engine::Device;
use gfx_tools::{
    Demo, HeapSurface, SceneId, compare_rgb, cook::crc32, read_ppm, write_surface_ppm,
};

struct Args {
    scenes: Vec<SceneId>,
    width: u32,
    height: u32,
    tier: Tier,
    frames: u32,
    out: PathBuf,
    update: bool,
    single: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            scenes: SceneId::ALL.to_vec(),
            width: 480,
            height: 270,
            tier: Tier::Q2,
            frames: 90,
            out: PathBuf::from("tests/golden"),
            update: false,
            single: false,
        }
    }
}

fn usage() -> &'static str {
    "gfx-tools golden — deterministic scene renders as PPM\n\
     \n\
     usage: golden [options]\n\
     \n\
     options:\n\
       --scene <id|all>   scene to render (default all)\n\
       --width <n>        render width  (default 480)\n\
       --height <n>       render height (default 270)\n\
       --tier <Q0..Q4>    quality tier  (default Q2)\n\
       --frames <n>       animation steps before capture (default 90)\n\
       --out <dir>        golden directory (default tests/golden)\n\
       --update           write/overwrite the golden files\n\
       --single           force one worker (maximum determinism)\n\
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
            "--scene" => {
                let v = value()?;
                args.scenes = if v == "all" {
                    SceneId::ALL.to_vec()
                } else {
                    vec![SceneId::parse(&v).ok_or_else(|| format!("unknown scene {v:?}"))?]
                };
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
                let v = value()?.to_ascii_uppercase();
                args.tier = match v.as_str() {
                    "Q0" => Tier::Q0,
                    "Q1" => Tier::Q1,
                    "Q2" => Tier::Q2,
                    "Q3" => Tier::Q3,
                    "Q4" => Tier::Q4,
                    _ => return Err(format!("unknown tier {v:?}")),
                };
            }
            "--frames" => {
                args.frames = value()?
                    .parse()
                    .map_err(|_| "--frames expects an integer".to_owned())?;
            }
            "--out" => args.out = PathBuf::from(value()?),
            "--update" => args.update = true,
            "--single" => args.single = true,
            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
    }
    if args.width == 0 || args.height == 0 {
        return Err("width and height must be non-zero".into());
    }
    Ok(Some(args))
}

fn render(args: &Args, scene: SceneId) -> Result<HeapSurface, String> {
    let mut config = Config::headless(args.width, args.height);
    config.tier = args.tier;
    config.threads = if args.single {
        ThreadPolicy::Single
    } else {
        ThreadPolicy::Auto
    };
    let surface = HeapSurface::new(args.width, args.height, config.format);
    let mut device = Device::new(surface, config).map_err(|e| e.to_string())?;
    // Golden frames must not drift between tiers: pin the requested one.
    device.set_adaptive(false);
    let (iw, ih) = device.internal_size();
    let mut demo = Demo::new(scene, iw, ih);

    for _ in 0..args.frames.max(1) {
        demo.step(1.0 / 60.0);
        let mut frame = device.begin_frame().map_err(|e| e.to_string())?;
        frame.clear(demo.background());
        demo.draw(&mut frame);
        frame.present().map_err(|e| e.to_string())?;
    }
    Ok(device.into_surface())
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(Some(args)) => args,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("golden: {e}");
            return ExitCode::FAILURE;
        }
    };

    std::fs::create_dir_all(&args.out).ok();
    let mut failed = false;
    for &scene in &args.scenes {
        let surface = match render(&args, scene) {
            Ok(surface) => surface,
            Err(e) => {
                eprintln!("golden: {}: {e}", scene.as_str());
                failed = true;
                continue;
            }
        };
        let rgb = surface.to_rgb();
        let path = args.out.join(format!("{}.ppm", scene.as_str()));
        let digest = crc32(&rgb);
        if args.update {
            match write_surface_ppm(&path, &surface) {
                Ok(()) => println!(
                    "{}: wrote {} ({}x{}, {} bytes, crc32 {:08x})",
                    scene.as_str(),
                    path.display(),
                    args.width,
                    args.height,
                    rgb.len(),
                    digest
                ),
                Err(e) => {
                    eprintln!("golden: {}: {e}", path.display());
                    failed = true;
                }
            }
            continue;
        }

        if !path.exists() {
            eprintln!(
                "golden: {}: missing {} (run with --update to create it)",
                scene.as_str(),
                path.display()
            );
            failed = true;
            continue;
        }
        let (gw, gh, expected) = match read_ppm(&path) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("golden: {}: {e}", path.display());
                failed = true;
                continue;
            }
        };
        if (gw, gh) != (args.width, args.height) {
            eprintln!(
                "golden: {}: size mismatch: golden {gw}x{gh}, render {}x{}",
                scene.as_str(),
                args.width,
                args.height
            );
            failed = true;
            continue;
        }
        let diff = compare_rgb(&expected, &rgb);
        if diff.is_identical() {
            println!(
                "{}: ok ({}x{}, crc32 {:08x})",
                scene.as_str(),
                args.width,
                args.height,
                digest
            );
        } else {
            eprintln!(
                "{}: FAIL — {} pixels differ, max channel delta {}, first at {:?}",
                scene.as_str(),
                diff.differing,
                diff.max_delta,
                diff.first
            );
            failed = true;
        }
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
