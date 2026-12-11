//! `cook` — write and verify the demo `.pak` asset pack.
//!
//! ```text
//! cargo run -p gfx-tools --bin cook
//! cargo run -p gfx-tools --bin cook -- --out assets/demo.pak --verify assets/demo.pak
//! ```

use std::path::PathBuf;
use std::process::ExitCode;

use gfx_tools::cook::{cook_demo, verify_pak};

fn usage() -> &'static str {
    "gfx-tools cook — build and verify .pak asset packs\n\
     \n\
     usage: cook [options]\n\
     \n\
     options:\n\
       --out <path>      write the demo pack here (default assets/demo.pak)\n\
       --verify <path>   verify an existing pack instead of cooking\n\
       --list            print the entry table\n\
       -h, --help        this help\n"
}

fn main() -> ExitCode {
    let mut out = PathBuf::from("assets/demo.pak");
    let mut verify: Option<PathBuf> = None;
    let mut list = false;
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", usage());
                return ExitCode::SUCCESS;
            }
            "--out" => match it.next() {
                Some(v) => out = PathBuf::from(v),
                None => {
                    eprintln!("cook: missing value for --out");
                    return ExitCode::FAILURE;
                }
            },
            "--verify" => match it.next() {
                Some(v) => verify = Some(PathBuf::from(v)),
                None => {
                    eprintln!("cook: missing value for --verify");
                    return ExitCode::FAILURE;
                }
            },
            "--list" => list = true,
            other => {
                eprintln!("cook: unknown option {other:?} (try --help)");
                return ExitCode::FAILURE;
            }
        }
    }

    let target = verify.clone().unwrap_or_else(|| out.clone());
    if verify.is_none() {
        match cook_demo(&out) {
            Ok(report) => print_report("cooked", &report, list),
            Err(e) => {
                eprintln!("cook: {}: {e}", out.display());
                return ExitCode::FAILURE;
            }
        }
    }

    match verify_pak(&target) {
        Ok(report) => {
            print_report("verified", &report, list);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("cook: {}: {e}", target.display());
            ExitCode::FAILURE
        }
    }
}

fn print_report(label: &str, report: &gfx_tools::CookReport, list: bool) {
    println!(
        "{label} {}: {} bytes, {} pages, {} entries, {} payload bytes CRC-checked",
        report.path,
        report.bytes,
        report.pages,
        report.entries.len(),
        report.verified_bytes
    );
    if list {
        for e in &report.entries {
            let kind = match e.kind {
                gfx_tools::cook::kind::TEXTURE_RGBA8 => "texture",
                gfx_tools::cook::kind::MESH => "mesh",
                gfx_tools::cook::kind::TEXT => "text",
                _ => "blob",
            };
            println!(
                "  {:<20} {:>7} {:>8} bytes  offset {:>7}  crc {:08x}",
                e.name, kind, e.len, e.offset, e.crc
            );
        }
    }
}
