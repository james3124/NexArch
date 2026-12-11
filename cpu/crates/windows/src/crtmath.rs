//! Floating-point CRT math surface.
//!
//! The API thunk bridge returns one integer in RAX, so functions that return
//! `double`/`float` record their value in [`Win32::set_float_return`] and the
//! session moves it into XMM0 (x64) or ST0 (x86) after dispatch. Arguments
//! are read from the XMM registers on x64 (the API call bridge captures
//! XMM0-XMM3) and from the stack slot stream on x86.

#![allow(clippy::cast_possible_wrap)]

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::{FloatReturn, Win32};

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Floating-point argument `index` (0-based among floating arguments).
fn fp(win32: &Win32, args: &[u64], index: usize) -> f64 {
    match win32.arch() {
        GuestArch::X64 => f64::from_bits(win32.crt_xmm()[index.min(3)] as u64),
        GuestArch::X86 => {
            let low = arg(args, index * 2);
            let high = arg(args, index * 2 + 1);
            f64::from_bits((low & 0xffff_ffff) | (high << 32))
        }
    }
}

/// Integer argument that follows `floats` floating arguments in the x86
/// stack stream (on x64 integer and floating arguments occupy independent
/// register sequences, so the integer slot index is used directly).
fn int_after_floats(win32: &Win32, args: &[u64], floats: usize) -> u64 {
    match win32.arch() {
        GuestArch::X64 => arg(args, 0),
        GuestArch::X86 => arg(args, floats * 2),
    }
}

fn ret_double(win32: &mut Win32, value: f64) -> u64 {
    win32.set_float_return(FloatReturn::F64(value));
    0
}

fn ret_float(win32: &mut Win32, value: f32) -> u64 {
    win32.set_float_return(FloatReturn::F32(value));
    0
}

/// `frexp`: split into a fraction in `[0.5, 1)` and a power of two.
fn frexp_impl(value: f64) -> (f64, i32) {
    if value == 0.0 || !value.is_finite() {
        return (value, 0);
    }
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    if exponent == 0 {
        // Subnormal: normalise by scaling with 2^64 first.
        let (fraction, power) = frexp_impl(value * f64::from_bits((1023 + 64) << 52));
        return (fraction, power - 64);
    }
    let power = exponent - 1022;
    let fraction = f64::from_bits((bits & !(0x7ff << 52)) | (1022 << 52));
    (fraction, power)
}

/// `ldexp`: `value * 2^exponent`, exact while the result is representable.
fn ldexp_impl(value: f64, exponent: i32) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    let mut result = value;
    let mut exponent = exponent;
    while exponent > 1023 {
        result *= f64::from_bits((1023 + 1023) << 52);
        exponent -= 1023;
    }
    while exponent < -1022 {
        result *= f64::from_bits(1 << 52); // 2^-1022
        exponent += 1022;
    }
    result * f64::from_bits(((1023 + exponent) as u64) << 52)
}

fn fpclass(value: f64) -> u64 {
    // Values from <float.h>: _FPCLASS_*.
    if value.is_nan() {
        if value.to_bits() & (1u64 << 51) != 0 {
            return 0x2; // QNAN
        }
        return 0x1; // SNAN
    }
    if value.is_infinite() {
        return if value.is_sign_negative() { 0x4 } else { 0x200 };
    }
    if value == 0.0 {
        return if value.is_sign_negative() { 0x20 } else { 0x40 };
    }
    let bits = value.to_bits();
    let subnormal = bits & 0x7ff0_0000_0000_0000 == 0;
    match (value.is_sign_negative(), subnormal) {
        (true, true) => 0x10,
        (true, false) => 0x8,
        (false, true) => 0x80,
        (false, false) => 0x100,
    }
}

/// Dispatch one floating-point CRT export, or `None` when not handled here.
#[allow(clippy::too_many_lines)]
pub fn dispatch(win32: &mut Win32, key: &str, args: &[u64]) -> Option<u64> {
    // The `_CI*` entry points are the internal double forms used by the C++
    // complex headers; they compute the same value as the plain function.
    let key = key.strip_prefix("ci").unwrap_or(key);
    // `_libm_sse2_<fn>_precise` are the precise SSE2 intrinsic spellings of
    // the same functions.
    let key = key
        .strip_prefix("libm_sse2_")
        .and_then(|rest| rest.strip_suffix("_precise"))
        .unwrap_or(key);
    let value = match key {
        "sqrt" | "sqrtf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).sqrt()));
            }
            x.sqrt()
        }
        "pow" | "powf" => {
            let x = fp(win32, args, 0);
            let y = fp(win32, args, 1);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).powf(y as f32)));
            }
            x.powf(y)
        }
        "exp" | "expf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).exp()));
            }
            x.exp()
        }
        "log" | "logf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).ln()));
            }
            x.ln()
        }
        "log10" | "log10f" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).log10()));
            }
            x.log10()
        }
        "exp2" => fp(win32, args, 0).exp2(),
        "log2" => fp(win32, args, 0).log2(),
        "log2f" => {
            return Some(ret_float(win32, (fp(win32, args, 0) as f32).log2()));
        }
        "copysign" | "copysignf" => {
            let x = fp(win32, args, 0);
            let y = fp(win32, args, 1);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).copysign(y as f32)));
            }
            x.copysign(y)
        }
        // x87 intrinsic probes: `_dtest`/`_fdtest` classify their argument
        // (double/float) with the fpclass code above.
        "dtest" => return Some(fpclass(fp(win32, args, 0))),
        "fdtest" => return Some(fpclass(f64::from(fp(win32, args, 0) as f32))),
        "except1" => return Some(0),
        "sin" | "sinf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).sin()));
            }
            x.sin()
        }
        "cos" | "cosf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).cos()));
            }
            x.cos()
        }
        "tan" | "tanf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).tan()));
            }
            x.tan()
        }
        "asin" => fp(win32, args, 0).asin(),
        "acos" => fp(win32, args, 0).acos(),
        "atan" => fp(win32, args, 0).atan(),
        "atan2" => fp(win32, args, 0).atan2(fp(win32, args, 1)),
        "sinh" => fp(win32, args, 0).sinh(),
        "cosh" => fp(win32, args, 0).cosh(),
        "tanh" => fp(win32, args, 0).tanh(),
        "fmod" | "fmodf" => {
            let x = fp(win32, args, 0);
            let y = fp(win32, args, 1);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32) % (y as f32)));
            }
            x % y
        }
        "hypot" | "hypotf" => {
            let x = fp(win32, args, 0);
            let y = fp(win32, args, 1);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).hypot(y as f32)));
            }
            x.hypot(y)
        }
        "ceil" | "ceilf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).ceil()));
            }
            x.ceil()
        }
        "floor" | "floorf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).floor()));
            }
            x.floor()
        }
        "fabs" | "fabsf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).abs()));
            }
            x.abs()
        }
        "round" | "roundf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).round()));
            }
            x.round()
        }
        "trunc" | "truncf" => {
            let x = fp(win32, args, 0);
            if key.ends_with('f') {
                return Some(ret_float(win32, (x as f32).trunc()));
            }
            x.trunc()
        }
        "ldexp" | "scalb" => {
            let x = fp(win32, args, 0);
            let exponent = int_after_floats(win32, args, 1) as u32 as i32;
            ldexp_impl(x, exponent)
        }
        "frexp" => {
            let x = fp(win32, args, 0);
            let pointer = int_after_floats(win32, args, 1);
            let (fraction, exponent) = frexp_impl(x);
            if pointer != 0 {
                let _ = win32.memory.write_u32(pointer, exponent as u32);
            }
            return Some(ret_double(win32, fraction));
        }
        "modf" => {
            let x = fp(win32, args, 0);
            let pointer = int_after_floats(win32, args, 1);
            let (fraction, integral) = if x.is_nan() {
                (x, x)
            } else if x.is_infinite() {
                (x.copysign(0.0), x)
            } else {
                (x - x.trunc(), x.trunc())
            };
            if pointer != 0 {
                let _ = win32.memory.write_u64(pointer, integral.to_bits());
            }
            return Some(ret_double(win32, fraction));
        }
        "finite" | "isnan" => {
            let x = fp(win32, args, 0);
            return Some(u64::from(if key == "finite" {
                x.is_finite()
            } else {
                x.is_nan()
            }));
        }
        "fpclass" => return Some(fpclass(fp(win32, args, 0))),
        "chgsign" => -fp(win32, args, 0),
        "logb" => {
            let x = fp(win32, args, 0);
            if x == 0.0 {
                f64::NEG_INFINITY
            } else if x.is_infinite() {
                f64::INFINITY
            } else {
                f64::from(frexp_impl(x.abs()).1 - 1)
            }
        }
        // x87 control/status words: stored values are not modelled, report
        // the default control word and a clear status.
        "clearfp" | "statusfp" => return Some(0),
        "controlfp" => return Some(0x9001f),
        _ => return None,
    };
    Some(ret_double(win32, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::FloatReturn;
    use nexarch_common::Protect;

    const SCRATCH: u64 = 0x0030_0000;

    fn setup(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32.memory.reserve(SCRATCH, 0x1_0000).unwrap();
        win32
            .memory
            .commit(SCRATCH, 0x1_0000, Protect::ReadWrite)
            .unwrap();
        win32
    }

    fn call_x64(win32: &mut Win32, name: &str, xmm: &[f64], args: &[u64]) -> u64 {
        let mut slots = [0u128; 4];
        for (index, value) in xmm.iter().enumerate() {
            slots[index] = u128::from(value.to_bits());
        }
        win32.set_crt_xmm(slots);
        win32
            .dispatch("api-ms-win-crt-math-l1-1-0.dll", name, args)
            .unwrap()
    }

    fn double_result(win32: &mut Win32) -> f64 {
        match win32.take_float_return() {
            Some(FloatReturn::F64(value)) => value,
            other => panic!("expected a double return, got {other:?}"),
        }
    }

    #[test]
    fn unary_math_returns_through_xmm0() {
        let mut win32 = setup(GuestArch::X64);
        call_x64(&mut win32, "sqrt", &[2.0], &[]);
        assert_eq!(double_result(&mut win32), 2.0f64.sqrt());
        call_x64(&mut win32, "acos", &[0.5], &[]);
        assert_eq!(double_result(&mut win32), 0.5f64.acos());
        call_x64(&mut win32, "sinh", &[1.0], &[]);
        assert_eq!(double_result(&mut win32), 1.0f64.sinh());
        call_x64(&mut win32, "tanh", &[0.5], &[]);
        assert_eq!(double_result(&mut win32), 0.5f64.tanh());
        call_x64(&mut win32, "log10", &[1000.0], &[]);
        assert_eq!(double_result(&mut win32), 3.0);
        call_x64(&mut win32, "floor", &[-1.5], &[]);
        assert_eq!(double_result(&mut win32), -2.0);
        call_x64(&mut win32, "ceil", &[-1.5], &[]);
        assert_eq!(double_result(&mut win32), -1.0);
    }

    #[test]
    fn binary_math_reads_two_xmm_arguments() {
        let mut win32 = setup(GuestArch::X64);
        call_x64(&mut win32, "pow", &[2.0, 10.0], &[]);
        assert_eq!(double_result(&mut win32), 1024.0);
        call_x64(&mut win32, "atan2", &[1.0, 1.0], &[]);
        assert_eq!(double_result(&mut win32), std::f64::consts::FRAC_PI_4);
        call_x64(&mut win32, "fmod", &[7.5, 2.0], &[]);
        assert_eq!(double_result(&mut win32), 1.5);
        call_x64(&mut win32, "_hypot", &[3.0, 4.0], &[]);
        assert_eq!(double_result(&mut win32), 5.0);
    }

    #[test]
    fn ldexp_frexp_and_modf_bridge_integer_and_pointer_arguments() {
        let mut win32 = setup(GuestArch::X64);
        call_x64(&mut win32, "ldexp", &[3.0], &[4]);
        assert_eq!(double_result(&mut win32), 48.0);

        let out = SCRATCH;
        call_x64(&mut win32, "frexp", &[12.0], &[out]);
        assert_eq!(double_result(&mut win32), 0.75);
        assert_eq!(win32.memory.read_u32(out).unwrap(), 4);

        call_x64(&mut win32, "modf", &[3.75], &[out]);
        assert_eq!(double_result(&mut win32), 0.75);
        assert_eq!(f64::from_bits(win32.memory.read_u64(out).unwrap()), 3.0);
    }

    #[test]
    fn predicates_and_classification_return_integer_results() {
        let mut win32 = setup(GuestArch::X64);
        assert_eq!(call_x64(&mut win32, "_finite", &[1.0], &[]), 1);
        assert_eq!(call_x64(&mut win32, "_finite", &[f64::INFINITY], &[]), 0);
        assert_eq!(call_x64(&mut win32, "_isnan", &[f64::NAN], &[]), 1);
        assert_eq!(call_x64(&mut win32, "_isnan", &[1.0], &[]), 0);
        assert_eq!(call_x64(&mut win32, "_fpclass", &[1.0], &[]), 0x100);
        assert_eq!(call_x64(&mut win32, "_fpclass", &[f64::NEG_INFINITY], &[]), 0x4);
        assert!(win32.take_float_return().is_none());
    }

    #[test]
    fn x86_arguments_come_from_stack_slots() {
        let mut win32 = setup(GuestArch::X86);
        let bits = 2.0f64.to_bits();
        let args = [bits & 0xffff_ffff, bits >> 32];
        win32
            .dispatch("api-ms-win-crt-math-l1-1-0.dll", "sqrt", &args)
            .unwrap();
        assert_eq!(double_result(&mut win32), 2.0f64.sqrt());
    }
}
