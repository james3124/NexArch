use nexarch_common::GuestArch;
use nexarch_cpu::{Cond, Decoder, Opcode};

struct Case {
    mode: GuestArch,
    bytes: &'static [u8],
    opcode: Opcode,
}

#[allow(clippy::too_many_lines)]
fn cases() -> Vec<Case> {
    vec![
        Case {
            mode: GuestArch::X86,
            bytes: &[0x90],
            opcode: Opcode::Nop,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf4],
            opcode: Opcode::Hlt,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xb8, 1, 0, 0, 0],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x66, 0xb8, 1, 0],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xb0, 1],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x88, 0xc8],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x8b, 0xc8],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x0f, 0xb6, 0xc0],
            opcode: Opcode::Movzx,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x0f, 0xbe, 0xc0],
            opcode: Opcode::Movsx,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x8d, 0x00],
            opcode: Opcode::Lea,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x01, 0xc8],
            opcode: Opcode::Add,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x11, 0xc8],
            opcode: Opcode::Adc,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x29, 0xc8],
            opcode: Opcode::Sub,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x19, 0xc8],
            opcode: Opcode::Sbb,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x21, 0xc8],
            opcode: Opcode::And,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x09, 0xc8],
            opcode: Opcode::Or,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x31, 0xc8],
            opcode: Opcode::Xor,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x39, 0xc8],
            opcode: Opcode::Cmp,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x85, 0xc0],
            opcode: Opcode::Test,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x40],
            opcode: Opcode::Inc,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x48],
            opcode: Opcode::Dec,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf7, 0xd8],
            opcode: Opcode::Neg,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf7, 0xd0],
            opcode: Opcode::Not,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf6, 0xe1],
            opcode: Opcode::Mul,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x0f, 0xaf, 0xc1],
            opcode: Opcode::Imul,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf7, 0xf1],
            opcode: Opcode::Div,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xf7, 0xf9],
            opcode: Opcode::Idiv,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc1, 0xe0, 1],
            opcode: Opcode::Shl,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc1, 0xe8, 1],
            opcode: Opcode::Shr,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc1, 0xf8, 1],
            opcode: Opcode::Sar,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc0, 0xc0, 1],
            opcode: Opcode::Rol,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc0, 0xc8, 1],
            opcode: Opcode::Ror,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x50],
            opcode: Opcode::Push,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x58],
            opcode: Opcode::Pop,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xeb, 0],
            opcode: Opcode::Jmp,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x74, 0],
            opcode: Opcode::Jcc(Cond::E),
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xe8, 0, 0, 0, 0],
            opcode: Opcode::Call,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc3],
            opcode: Opcode::Ret,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xc9],
            opcode: Opcode::Leave,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x0f, 0x94, 0xc0],
            opcode: Opcode::Setcc(Cond::E),
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x0f, 0x44, 0xc8],
            opcode: Opcode::Cmovcc(Cond::E),
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x91],
            opcode: Opcode::Xchg,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x91],
            opcode: Opcode::Xchg,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x49, 0x90],
            opcode: Opcode::Xchg,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x99],
            opcode: Opcode::Cdq,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0x98],
            opcode: Opcode::Cwde,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xa4],
            opcode: Opcode::RepMovsb,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xfc],
            opcode: Opcode::Cld,
        },
        Case {
            mode: GuestArch::X86,
            bytes: &[0xfd],
            opcode: Opcode::Std,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0xb8, 1, 2, 3, 4, 5, 6, 7, 8],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0x89, 0xc8],
            opcode: Opcode::Mov,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0x83, 0xc0, 1],
            opcode: Opcode::Add,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0xff, 0xc0],
            opcode: Opcode::Inc,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0x0f, 0xaf, 0xc1],
            opcode: Opcode::Imul,
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0x0f, 0x44, 0xc8],
            opcode: Opcode::Cmovcc(Cond::E),
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0x0f, 0x94, 0xc0],
            opcode: Opcode::Setcc(Cond::E),
        },
        Case {
            mode: GuestArch::X64,
            bytes: &[0x48, 0xe8, 0, 0, 0, 0],
            opcode: Opcode::Call,
        },
    ]
}

#[test]
fn supported_opcode_families_decode_with_valid_lengths() {
    for case in cases() {
        let decoded = Decoder::new(case.mode)
            .decode(case.bytes, 0x1000)
            .unwrap_or_else(|error| panic!("decode failed for {:?}: {error:?}", case.bytes));
        assert_eq!(
            decoded.op, case.opcode,
            "opcode mismatch for {:?}",
            case.bytes
        );
        assert_ne!(decoded.length, 0, "zero-length instruction");
        assert!(decoded.length as usize <= case.bytes.len());
        assert_eq!(decoded.next(), 0x1000 + u64::from(decoded.length));
    }
}

#[test]
fn malformed_encodings_return_errors() {
    let x64 = Decoder::new(GuestArch::X64);
    let x86 = Decoder::new(GuestArch::X86);
    assert!(x64.decode(&[], 0).is_err());
    assert!(x64.decode(&[0x48, 0xb8, 1, 2, 3], 0).is_err());
    assert!(x64.decode(&[0x66; 15], 0).is_err());
    assert!(x86.decode(&[0x8b], 0).is_err());
    assert!(x86.decode(&[0xe8, 0, 0], 0).is_err());
}
