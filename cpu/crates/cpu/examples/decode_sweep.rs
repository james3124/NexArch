//! Batch decoder sweep: reads `MODE HEXBYTES` lines on stdin and prints the
//! decoded `Opcode` (Debug) or `ERR`, one line per input.
use std::io::{self, BufRead, Write};
use nexarch_common::GuestArch;
use nexarch_cpu::Decoder;

fn main() {
    let stdin = io::stdin();
    let mut out = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let mut parts = line.split_whitespace();
        let (Some(mode), Some(hex)) = (parts.next(), parts.next()) else { continue };
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let mut ok = hex.len() % 2 == 0;
        for i in (0..hex.len()).step_by(2) {
            match u8::from_str_radix(&hex[i..i + 2], 16) {
                Ok(b) => bytes.push(b),
                Err(_) => { ok = false; break; }
            }
        }
        if !ok { let _ = writeln!(out, "ERR"); continue; }
        let arch = if mode == "32" { GuestArch::X86 } else { GuestArch::X64 };
        match Decoder::new(arch).decode(&bytes, 0) {
            Ok(insn) => { let _ = writeln!(out, "{:?}", insn.op); }
            Err(_) => { let _ = writeln!(out, "ERR"); }
        }
    }
}
