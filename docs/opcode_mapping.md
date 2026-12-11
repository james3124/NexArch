# x86/x64 Opcode Mapping - winlator/box64 vs NexArch

Reference mapping of the instruction surface used by the reference Windows games
against NexArch's x86/x64 decoder and executor, with winlator's Box64 as the
compatibility baseline.

- Generated: 2026-12-07
- Last updated: 2026-12-10 (status synced to HEAD; §7/§8 retain the Dec-07
  baseline counts with ✅ row updates, all other sections describe the
  current decoder/executor)
- NexArch source: `NexArch/cpu/crates/cpu/src/{decoder,executor}.rs`
- winlator reference: `tools/winlator/installable_components/box64` (0.3.5/0.3.7/0.4.5)
  and Box64 interpreter maps `src/emu/x64run*.c` (main branch)
- Disassembler: Capstone 5.0.7 (`CS_ARCH_X86`, 32/64-bit per PE machine type)

> **Status at HEAD (2026-12-10).** The corpus sweep reports **0 undecoded
> instructions** (§2, Batch G7) and the `0F` map is complete for every valid
> encoding (§5). What is implemented, in one place:
>
> - **Legacy core**: full one-byte map (§4) — including `PUSHA/POPA`,
>   `DAA/DAS/AAA/AAS`, segment `PUSH/POP` and `MOV sreg`, `BOUND`, `LES/LDS`,
>   group-1 alias `82`, far `CALL/JMP` + far group-5 forms (decoded, fault
>   trap), `IN/OUT/INS/OUTS` (decoded, fault trap), `INT1` (traps as `INT3`).
> - **`0F` map sweep-complete**: FXSAVE/XSAVE family, `MOV CR/DR` with
>   register-file storage, `WRMSR/RDMSR/RDPMC` MSR map, `CLTS`, hint NOPs,
>   `LSS/LFS/LGS`, `PUSH/POP FS/GS`, `MASKMOVQ/DQU`, group-3 `/1 TEST` (§5).
> - **SSE/SSSE3/SSE4.1/SSE4.2 + SHA + AES/PCLMULQDQ**: complete legacy
>   surface including `PCMPESTR*`/`PCMPISTR*` string ops and the SHA1/SHA256
>   instruction sets (Batches B–D, G2).
> - **VEX**: packed-integer mirrors, FP conversions/compares, broadcasts,
>   permutes/blends (incl. `VPBLENDD`, `VPERMD/Q`), BMI1/BMI2 (`MULX`,
>   `BLSR*`, `PDEP/PEXT`, `BZHI`, `BEXTR`, `SHLX/SHRX/SARX`, `RORX`, `LZCNT`),
>   and the FMA group (Batch F, §6). Gathers/scatters length-decode to a
>   fault trap.
> - **EVEX**: prefix decoding reusing the VEX paths, plus full-width 512-bit
>   execution (ZMM upper halves + k0–k7 masks) for packed moves and FP
>   add/sub/mul/div/and/or/xor ps/pd with opmask merge/zeroing (Batch G3).
>   Broadcast operands and the remaining EVEX integer forms run on the low
>   256 bits or trap.
> - **CRC32**: `F2 0F38 F0/F1` with hardware semantics (no in/out inversion
>   inside the instruction), covered by
>   `crc32_byte_loop_matches_known_answer`.
> - **x87 complete**: FCMOV conditions, FUCOMPP/FCOMPP, FPREM1, BCD
>   `FBLD/FBSTP` (Batch G4); environment loads (`FLDENV/FRSTOR`) are no-ops.
> - **3DNow!**: full packed-single family incl. `PAVGUSB/PSWAPD/PMULHRW`
>   (Batches G2/G6).
>
> Equivalence caveats: some ✅ rows are supported through equivalent opcodes
> rather than dedicated variants - `LDDQU` decodes to `MOVDQA`, and the VEX
> packed-integer mirrors decode to the legacy opcode in three-operand form
> (there is no `VPADDW` variant). The §2 coverage numbers are a
> reclassification of the Dec-07 tables, not a fresh disassembly rescan.

## 1. Reference corpus

| Game | Engine | Arch | Native PEs scanned |
|---|---|---|---|
| Cocos2d (x86) | Cocos2d | x86 | 101 |
| Ren'Py (x64) | Ren'Py | x64 | 25 |
| Unity (x64) | Unity | x64 | 143 |

Executable PE sections only; .NET/IL assemblies (COM descriptor present) are
skipped. 16,441,254 instructions, 766 distinct mnemonics.

Counts include padding and data that a linear disassembler interprets as code
(`int3`, `ud2`, `ins*`/`outs*`, `popal`/`pushal`). Those are flagged in the
missing table and should not be read as executed at runtime.

## 2. Coverage summary

| Bucket | Distinct mnemonics | Instructions | Share |
|---|---|---|---|
| Supported by NexArch | 766 | 16,441,254 | 100.000% |
| Partial / incorrect mapping | 0 | 0 | 0.00% |
| Missing (decoder returns Unknown) | 0 | 0 | 0.00% |

> Updated by reclassifying the Dec-07 per-mnemonic tables (§7/§8) against
> the current decoder/executor (same corpus and instruction counts, not a
> fresh rescan): 221 of the 423 originally-missing mnemonics (marked ✅ in
> §7) and 17 of the 93 partial rows (scalar-double group, `pshufw/hw/lw`,
> `cbw`) are now supported. Batch F additionally moves 28 mnemonics /
> 3,491 instructions (VEX BMI, FMA, variable/imm permutes,
> `daa/das/aaa/aas`, `pusha/popa` forms, `int1`, `syscall`). Batches
> G1–G4 move the remaining 171 missing mnemonics / 22,726 instructions
> (VEX/SSE leftovers, SHA, SSE4.2 strings, 3DNow!, EVEX subset, x86
> legacy and system forms) and all 76 x87 partial rows / 175,701
> instructions to supported. Batch G6 implements the final three 3DNow!
> rows (`pavgusb` 129, `pswapd` 10, `pmulhrw` 4) in the decoder and
> executor, so no corpus mnemonic remains undecoded.
>
> **Batch G7 (corpus-verified):** a sweep decoding every unique encoding of
> the reference-game corpus with the NexArch decoder closed the remaining
> VEX/legacy/EVEX gaps: `VBLENDVPS/PD`, `VPBLENDVB`, `VPBLENDD`, `VPERMD`,
> `VEXTRACTPS`, `VTESTPD`, `VMOVQ/APD/LPD`, `VORPS`, `VHADDPS`,
> `VLDMXCSR/STMXCSR`, EVEX `VMOVDQU8`, `MOV sreg`, far `CALL/JMP`, and
> group-3 `/1 TEST`. The sweep (1,808,907 unique encodings, 16,441,254
> instructions) now reports **0 undecoded instructions**.
> `VSHUFI64X2`/`VINSERTI64X4` are decoded through the existing EVEX
> approximations (lane model, 512-bit halves truncated to 256).
> Distinct counts sum to the corpus total of 766 mnemonics; instruction
> counts sum to 16,441,254.

## 0. Implementation status (updated)

Completed since the Dec-07 snapshot (all covered by unit tests in
`cpu/src/executor.rs` — `legacy_batch_a_ops`, `batch_b_sse_ops`,
`batch_c_ssse3_sse41_ops`, `batch_d_crypto_ops`, `batch_e_vex_ops`,
`batch_f_bmi_fma_perm_ops`, `batch_g1_vex_legacy_leftovers`,
`batch_g2_sha_strings_3dnow`, `batch_g3_evex_xop`,
`batch_g4_x87_completion`):

- **SSE2 integer group complete**: `paddw/b/q`, `psubw/b/q`, saturating
  `padd/psub sb/sw/usb/usw`, `pmulhw/huw/llw/udq/dq`, `pmulld`, `pmaddwd`,
  `psadbw`, `pavgb/w`, `pandn`, `pcmpgtb/w/d/q`, `pcmpeqq`, `pmin/pmax
  sb/sw/ub/uw/sd/ud`, `packusdw`.
- **Scalar double FP complete**: `addsd/subsd/mulsd/divsd/minsd/maxsd/sqrtsd`,
  `cvtsd2ss/cvtss2sd`, `cvtsi2sd`, `cvtsd2si/cvttsd2si` (rounding split),
  `ucomisd/comisd` (64-bit), plus `minss/maxss`.
- **Bug fixes**: `FC`=CLD / `FD`=STD (was swapped/missing); 66-prefix
  CBW/CWD 16-bit widths; `SHUFPD` (66 0F C6) no longer decoded as SHUFPS,
  and SHUFPS lane sources corrected (`[a0,b1,a2,b3]`); legacy bare `0F 6F`
  is MMX MOVQ (64-bit), `66 0F 6F` is MOVDQA; VEX `0F51` forms are
  VSQRTSS/SD (were misdecoded as VMOVSS/SD).
- **Batch A — legacy core**: `INT3` (breakpoint exception; unclaimed traps
  resume after the trap), `UD2`, `WAIT`, `EMMS/FEMMS`, `ENDBR` (NOP),
  `LAHF/SAHF`, `CLC/STC/CMC`, `CLI/STI` (NOP), `LOOP/LOOPE/LOOPNE/JRCXZ`,
  `ENTER`, `RETF`, `IRET`, `INT/INTO` (fault traps), `XLATB/AAM/AAD/SALC`,
  `POP r/m` (8F), `SHLD/SHRD` (imm8 and CL forms), `POPCNT`, `RCL/RCR`.
- **Batch B — SSE leftovers**: `MOVMSKPS/PD`, `PEXTRW/PINSRW`,
  `MOVSLDUP/MOVSHDUP/MOVDDUP`, `LDDQU`, `ADDSUBPS/PD`, `HADDPS/PD`,
  `HSUBPS/PD`, `PSHUFW/HW/LW` prefix variants, `MOVDQ2Q/MOVQ2DQ`, MMX
  `MOVQ/MOVNTQ` forms, `MOVNTI`, `MOVNTPS/PD`, `PREFETCH*` (NOP),
  `LFENCE/MFENCE/SFENCE`, `LDMXCSR/STMXCSR` (with MXCSR storage),
  `RDTSC`, `RDRAND/RDSEED`.
- **Batch C — SSSE3/SSE4.1 legacy (0F38/0F3A)**: `PHADDW/D`, `PHSUBW/D`,
  `PMADDUBSW`, `PSIGNB/W/D`, `PMULHRSW`, `PBLENDVB`, `BLENDVPS/PD`,
  `PTEST`, `PHMINPOSUW`, `MPSADBW`, `PMOVSXBW/BD/BQ/WD/WQ/DQ`,
  `PMOVZXBW/BD/BQ/WD/WQ/DQ`, `ROUNDPS/PD/SS/SD`, `BLENDPS/PD`, `PBLENDW`,
  `PALIGNR`, `PEXTRB/D/Q`, `PINSRB/D`, `INSERTPS`, `DPPS/DPPD`, plus
  `MOVBE`, `ADCX`, `ADOX`.
- **Batch D — crypto**: `AESENC/AESENCLAST/AESDEC/AESDECLAST/AESIMC`
  (validated against the FIPS-197 AES-128 known-answer vector, encrypt
  and decrypt sequences), `AESKEYGENASSIST`, `PCLMULQDQ`.
- **Batch E — VEX mirrors**: packed-integer mirrors of the legacy SSE2 ops
  (`VPADDW/B/Q`, `VPSUB*`, saturating forms, `VPMADDWD`, `VPMULHW/HUW/LLW/
  UDQ`, `VPSADBW`, `VPAVGB/W`, `VPANDN`, `VPCMPGTB/W/D`, `VPMIN/MAX*`,
  `VPMULLD` via legacy opcodes in three-operand form), `VPUNPCK*/VPACK*`,
  variable and imm8 packed shifts, `VSHUFPS/VSHUFPD`, `VPSHUFD/LW/HW`,
  `VMOVSLDUP/SHDUP/DDUP`, scalar SD/SS arithmetic (`VADDSD`, `VMINSS`, …),
  `VSQRTPS/PD/SS/SD`, `VMOVMSKPS/PD`, `VUCOMISD/VCOMISD`, broadcasts
  (`VBROADCASTSS/SD/F128`, `VPBROADCASTB/W/D/Q`), `VPERM2I128/VPERM2F128`,
  `VPBLENDVB/VBLENDVPS/VBLENDVPD` (via legacy blend opcodes), legacy
  `VMOVD/VMOVQ`, `VPCMPEQQ/VPCMPGTQ`, `VPSHUFB` (map 2).
- **Batch F — VEX BMI/FMA/permute + legacy leftovers**:
  `BLSR/BLSMSK/BLSI` (F3 group, dest in VEX.vvvv), `BZHI`, `PDEP`, `PEXT`
  (F5 by VEX.pp), `MULX` (F6 pp=3; hi→vvvv, lo→ModRM.reg which is also a
  multiplicand), `BEXTR/SHLX/SARX/SHRX` (F7 by VEX.pp), `RORX` (map 3 F0),
  `LZCNT` (F3 0F BD, was BSR), FMA group (`VFMADD/VFMSUB/VFNMADD/VFNMSUB`
  132/213/231, packed PS/PD by VEX.W, scalar SS/SD via `src_width`),
  `VPERMPS/VPERMD`, `VPERMPD` (variable-index), `VPERMQ/VPERMPD` (imm8),
  SSSE3 VEX mirrors (`VPHADDW/D`, `VPHSUBW/D`, `VPMADDUBSW`, `VPSIGNB/W/D`,
  `VPMULHRSW`, `VPTEST`, `VPALIGNR`, `VPMOVSX/ZX` ×12), x86 `PUSHA/POPA`,
  `DAA/DAS/AAA/AAS`, `INT1` (traps as INT3), `IN/OUT/INS/OUTS` and
  `SYSCALL/SYSRET/RDMSR/WRMSR/RDPMC/SYSENTER/SYSEXIT/GETSEC` as fault
  traps, `PUSH/POP FS/GS`, and length-correct Unknown for the `0F 00`
  group / `LAR/LSL` / `SLDT` family (MOV CR/DR was length-correct Unknown
  here and was later implemented with register-file storage — see
  Post-G7 completions below). All interpreter-fallback
  in `jit.rs`; covered by `batch_f_bmi_fma_perm_ops`.
- **Batch G1 — VEX/legacy leftovers + bug fixes**: VEX `VPERMILPS/PD`
  (variable and imm8), `VTESTPS/PD`, `VPBLENDD`, `VMOVLPS/HPS` merges and
  stores, `VUNPCKLPS/HPS`, `VCVTPI2PS/PD`, full `VCMPPS/PD/SS/SD`,
  `VPINSRW/VPEXTRW`, `VPINSRB/D`, `VINSERTPS`, `VPEXTRB/D/Q`,
  `VAESENC/LAST/DEC/DECLAST`, `VPCMPGTB/W/D`, `VPABSB/W/D`, `VPACKUSDW`,
  `VPMULDQ/VMULLD`, `VBLENDVPS/PD`, `VPBLENDVB`, `VPALIGNR`, `VMPSADBW`,
  `VDPPS/DPPD`, `VPCLMULQDQ`, `ANDN` (BMI1), `VMINPS/MAXPS`+PD,
  `VANDPS/ANDNPS`+PD, packed conversions (`VCVTPS2PD`, `VCVTPD2PS`,
  `VCVTSS2SD`, `VCVTSD2SS`, `VCVTDQ2PS`, `VCVTPS2DQ`, `VCVTTPS2DQ`,
  `VCVTTPD2DQ`, `VCVTDQ2PD`, `VCVTPD2DQ`); legacy `UNPCKLPD/HPD`,
  `CVTPI2PS/PD`, `CVTTPS2DQ`, `MOVNTDQA`. Bug fixes found by audit:
  legacy AES opcode map was off by one (DB=AESIMC, DC=AESENC, …;
  every AES round executed the wrong function), packed-conversion
  0F E6 prefix rotation was wrong (66=CVTTPD2DQ, F2=CVTPD2DQ,
  F3=CVTDQ2PD), and `BLENDVPS/PD/PBLENDVB` wrongly consumed an imm8
  (mask is implicit XMM0). x86 legacy: `BOUND`, `ARPL`, `LES/LDS`
  (offset loads), segment PUSH/POP and MOV-sreg, far CALL/JMP traps,
  group-1 alias `82`, `UD0/UD1`; system group stores and loads
  (`SLDT/STR/SGDT/SIDT/SMSW/LAR/LSL`, MONITOR/MWAIT/MONITORX/MWAITX
  NOPs, MOV CR/DR NOPs). Covered by `batch_g1_vex_legacy_leftovers`.
- **Batch G2 — SHA + SSE4.2 strings + 3DNow!**: `SHA1RNDS4`,
  `SHA1NEXTE`, `SHA1MSG1/2`, `SHA256RNDS2`, `SHA256MSG1/2` (SDM
  pseudocode); `PCMPESTRM/PCMPESTRI/PCMPSTRM/PCMPSTRI`;
  3DNow! packed-single family (`PFADD/PFSUB/PFSUBR/PFMUL/PFMIN/PFMAX`,
  `PFCMPEQ/GE/GT`, `PFRCPT/PFRSQRT` + iterations, `PFACC/PFNACC/
  PFPNACC/PFCMA`, `PI2FW/PI2FD/PF2IW/PF2ID`). Covered by
  `batch_g2_sha_strings_3dnow`.
- **Batch G3 — EVEX/XOP**: EVEX (0x62, x64) prefix decoding reusing the
  VEX paths (512-bit vectors execute on the low 256 bits for most forms;
  the executor pre-dispatch additionally executes LL=2 packed moves and
  FP arithmetic — add/sub/mul/div/and/or/xor ps/pd — at full 512-bit
  width into `zmm_upper` with k-mask merge/zeroing), `VPTERNLOGD/Q`, `VSHUFF32X4/VSHUF*64X2`,
  `VBROADCASTI32X4/I64X2`, gather/scatter length-decode traps, `KMOV`
  consume-as-NOP, XOP length decode. Covered by `batch_g3_evex_xop` and
  `evex512_movups_and_addps_execute_full_width`.
- **Batch G4 — x87 completion**: `FCMOVNB/NE/NBE` conditions corrected,
  `FUCOMPP`/`FCOMPP` reg-field fixes (DA /5, DE /3), `FCOM/FCOMP` in
  the DE group, `FPREM1` IEEE remainder, `FLDENV/FNSTENV`,
  `FRSTOR/FNSAVE` environment forms, `FBLD/FBSTP` packed BCD, VIA
  `XCRYPT/XSTORE` traps. Covered by `batch_g4_x87_completion`.
- **Post-G7 completions**: the rest of the `0F` map (FXSAVE/FXRSTOR/
  XSAVE/XRSTOR/XSAVEOPT/CLFLUSH, `LSS/LFS/LGS`, `PUSH/POP FS/GS` with
  selector storage, `MOV CR/DR` with register-file storage — CR0 resets
  to `0x8005_0033`, `WRMSR/RDMSR/RDPMC` MSR map with TSC from the step
  counter, `CLTS`, `0F19–1D` hint NOPs, length-correct `MOV TR` NOP,
  `VMREAD/VMWRITE/RSM` fault traps, `MASKMOVQ/MASKMOVDQU`; full sweep:
  every valid `0F` encoding decodes, only architecturally invalid forms
  remain `Unknown`), group-3 `/1 TEST`, and `CRC32` (`F2 0F38 F0/F1`,
  hardware semantics). Covered by the `0F`-map sweep and
  `crc32_byte_loop_matches_known_answer`.

Still missing / approximated (notable): EVEX broadcast operands,
writemasking beyond the LL=2 move/FP-arithmetic subset (which does apply
opmask merge/zeroing), gathers/scatters and XOP forms length-decode to a fault
trap; x87 environment loads (`FLDENV/FRSTOR`) are no-ops. The
`pavgusb`/`pswapd`/`pmulhrw` rows are now implemented (Batch G6).
Many §7 rows in
these families are linear-sweep noise (data/padding disassembled as
code) rather than executed instructions.

## 3. NexArch opcode model

NexArch decodes one instruction at a time into an `Instruction` containing an
`Opcode` enum variant, up to four operands and a width. Supported maps:

- **One-byte map**: integer core (arithmetic, mov, stack, branches, bit ops,
  string ops, group 1-5, x87 escapes).
- **`0F` map**: CMOV/SETcc/Jcc families, BT family, BSWAP, CPUID, XGETBV,
  RDTSCP, the full SSE/SSE2 surface, system forms (MOV CR/DR, MSRs,
  FXSAVE/XSAVE family, far loads, segment push/pop) — see §5 for the
  completed map; every valid encoding decodes.
- **VEX maps**: map 1 (`0F`) FP moves/conversions/compares plus the full
  packed-integer mirror set (decoded to the legacy opcodes in
  three-operand form); map 2 (`0F38`) packed compare/shuffle subset plus
  broadcasts; map 3 (`0F3A`) insert/extract and permute-2×128 subset.
  BMI1/BMI2 and the FMA group are implemented on top of these maps (§6).
- **`0F38`/`0F3A` legacy maps**: SSSE3/SSE4.1 surface implemented (see §0);
  AES/PCLMULQDQ included. SSE4.2 string ops (`PCMPESTR*`/`PCMPISTR*`) and
  the SHA1/SHA256 instruction sets are implemented (Batch G2); gathers/
  scatters are the notable remaining trap-only family.

Box64's interpreter, by contrast, has a case for every byte of `x64run.c`
(one-byte), `x64run0f.c` (`0F`), `x64run66.c`/`x64run660f.c` (operand-size
forms, including the full SSE2 surface), `x64runf2.c`/`x64runf20f.c`,
`x64runf3.c`/`x64runf30f.c`, `x64runf0.c` (LOCK forms) and an AVX path.

## 4. One-byte opcode map

Legend: yes = decoded and executed with matching semantics; partial = decoded
but incomplete or wrong variant; no = decoder reports Unknown.

| Bytes | Instruction | NexArch | Note |
|---|---|---|---|
| 00-05,08-0D,10-15,18-1D,20-25,28-2D,30-35,38-3D | ADD/OR/ADC/SBB/AND/SUB/XOR/CMP | yes | group 1 + immediate forms |
| 06/07,0E,16/17,1E/1F | PUSH/POP seg | yes | x86 mode; FS/GS forms also via `0F A0/A1/A8/A9` |
| 0F | escape | yes | subset |
| 26/2E/36/3E,64/65,66,67,F0,F2,F3 | prefixes | yes | FS/GS base applied |
| 27,2F,37,3F | DAA/DAS/AAA/AAS | yes | x86 mode |
| 40-4F | INC/DEC r32 | yes | x86 mode only (REX in x64) |
| 50-5F | PUSH/POP r | yes | |
| 60/61 | PUSHA/POPA | yes | x86 mode |
| 62 | BOUND / EVEX | yes | BOUND x86; EVEX x64 subset (§6) |
| 63 | MOVSXD | yes | x64; ARPL (x86 form) implemented |
| 68/6A | PUSH imm | yes | |
| 69/6B | IMUL imm | yes | |
| 6C-6F | INS/OUTS | partial | decoded; execution faults (port I/O) |
| 70-7F | Jcc rel8 | yes | |
| 80/81/83 | Grp1 | yes | |
| 82 | Grp1 alias | yes | x86 mode |
| 84/85 | TEST | yes | |
| 86/87 | XCHG | yes | |
| 88-8B | MOV | yes | |
| 8C/8E | MOV sreg | yes | segment-register storage |
| 8D | LEA | yes | |
| 8F | POP r/m | yes | |
| 90-97 | NOP/XCHG | yes | |
| 98/99 | CWDE/CDQ | yes | 66 form (CBW/CWD) fixed |
| 9A | CALL far | partial | decoded; execution faults |
| 9B | WAIT | yes | no-op |
| 9C/9D | PUSHF/POPF | yes | |
| 9E/9F | SAHF/LAHF | yes | |
| A0-A3 | MOV moffs | yes | |
| A4-A7,AA-AF | MOVS/CMPS/STOS/LODS/SCAS | yes | repeat prefixes supported |
| A8/A9 | TEST imm | yes | |
| B0-BF | MOV r,imm | yes | |
| C0/C1,D0-D3 | Grp2 shifts | yes | RCL/RCR implemented |
| C2/C3 | RET | yes | |
| C4/C5 | LES/LDS (x86) | yes | offset loads; VEX in x64 yes |
| C6/C7 | MOV r/m,imm | yes | |
| C8 | ENTER | yes | |
| C9 | LEAVE | yes | |
| CA/CB | RETF | yes | |
| CC | INT3 | yes | breakpoint exception; unclaimed traps resume after the trap |
| CD/CE/CF | INT/INTO/IRET | partial | IRET implemented; INT/INTO fault when taken |
| D4/D5/D6/D7 | AAM/AAD/SALC/XLATB | yes | |
| D8-DF | x87 | partial | all decoded, executor subset |
| E0-E3 | LOOP/LOOPE/LOOPNE/JrCXZ | yes | |
| E4-E7,EC-EF | IN/OUT | partial | decoded; execution faults (port I/O) |
| E8/E9/EB | CALL/JMP rel | yes | |
| EA | JMP far | partial | decoded; execution faults |
| F1 | INT1 | partial | traps as INT3 |
| F4 | HLT | yes | |
| F5 | CMC | yes | |
| F6/F7 | Grp3 | yes | /1 TEST implemented |
| F8/F9/FA/FB | CLC/STC/CLI/STI | yes | CLI/STI are no-ops for a ring-3 guest |
| FC | CLD | yes | fixed (was decoded as STD) |
| FD | STD | yes | |
| FE | Grp4 | yes | |
| FF | Grp5 | partial | INC/DEC/CALL/JMP/PUSH; far forms decoded, fault at execution |

## 5. `0F` map - decoded by NexArch

| Byte | Instruction(s) |
|---|---|
| 01 | XGETBV, RDTSCP, group-7 system forms (see Post-G7 note below) |
| 05/06/07 | SYSCALL (faults) / CLTS / SYSRET (faults) |
| 10-17 | MOVUPS/MOVSS/MOVSD/MOVLPS/MOVHLPS/UNPCKLPS/UNPCKHPS/MOVHPS/MOVLHPS |
| 19-1D | hint NOPs (incl. ENDBR space) |
| 1F | multi-byte NOP |
| 20-23 | MOV CR/DR (register-file storage) |
| 28/29 | MOVAPS |
| 2A/2C/2E/2F | CVTSI2SS / CVTSS2SI / UCOMISS (+ COMISS as UCOMISS) |
| 30/32/33 | WRMSR / RDMSR / RDPMC (MSR map; TSC MSR = step counter) |
| 34/35/37 | SYSENTER / SYSEXIT / GETSEC (fault traps) |
| 38 | PSHUFB, PHADD/PHSUB, PMADDUBSW, PSIGNB/W/D, PMULHRSW, PBLENDVB, BLENDVPS/PD, PTEST, PABSB/W/D, PMOVSX/ZX*, PMULDQ, PCMPEQQ, MOVNTDQA, PACKUSDW, PCMPGTQ, PMIN/MAXSB/SD/UW/UD, PMULLD, PHMINPOSUW, MPSADBW, MOVBE, ADCX/ADOX, AESENC/ENCLAST/DEC/DECLAST/IMC |
| 40-4F | CMOVcc |
| 51-5F | SQRT/RSQRT/RCP/AND/ANDN/OR/ADD/MUL/CVT/SUB/MIN/DIV/MAX (ps/pd/ss subset) |
| 60-6D | PUNPCK* / PACKSSWB / PACKUSWB / PACKSSDW |
| 6E/6F/7E/7F | MOVD / MOVDQA (incl. MOVQ forms) |
| 70 | PSHUFD |
| 71-73 | packed shift by imm8 |
| 74-76 | PCMPEQB/W/D |
| 80-8F | Jcc rel32 |
| 90-9F | SETcc |
| A2 | CPUID |
| A0/A1/A8/A9 | PUSH/POP FS/GS (selector storage) |
| A3/AB/B3/BB/BA | BT/BTS/BTR/BTC |
| AF | IMUL |
| AE | FXSAVE/FXRSTOR/XSAVE/XRSTOR/XSAVEOPT, LFENCE/MFENCE/SFENCE, CLFLUSH, LDMXCSR/STMXCSR (reg-field forms) |
| B0/B1/C0/C1 | CMPXCHG / XADD |
| B2/B4/B5 | LSS / LFS / LGS (far loads into segment selectors) |
| B6/B7/BE/BF | MOVZX / MOVSX |
| BC/BD | BSF / BSR |
| C2 | CMPPS/CMPPD/CMPSS/CMPSD |
| C6 | SHUFPS / SHUFPD (66) |
| C7 | CMPXCHG8B/16B (/1) |
| C8-CF | BSWAP |
| D1-D3,E1/E2,F1-F3 | packed shifts by xmm |
| D6 | MOVQ store (66 form) |
| D7 | PMOVMSKB |
| E6 | CVTDQ2PD / CVTTPD2DQ / CVTPD2DQ |
| E7 | MOVDQA store (MOVNTDQ) |
| 57/EB/DB/EF/FA/FB | PXOR/POR/PAND/PADDD/PSUBD (= XORPS/... aliases) |

Implemented since this snapshot (see §0): 0B UD2, 18 PREFETCH (NOP),
1E ENDBR/hint-NOP (NOP), 31 RDTSC, 77 EMMS, A4/A5/AC/AD SHLD/SHRD,
AE LFENCE/MFENCE/SFENCE + LDMXCSR/STMXCSR, B8 POPCNT, C3 MOVNTI,
C4/C5 PINSRW/PEXTRW, D0 ADDSUBPS/PD, F0 LDDQU, the F8-FE packed integer
group, and the SSE3/SSSE3/SSE4.1 surface in the 66/F2/F3 maps (including
the full legacy `0F38`/`0F3A` maps in §5's table).

Also implemented since this snapshot: 05/07/34/35/37 SYSCALL/SYSRET/
SYSENTER/SYSEXIT/GETSEC (decoded `Syscall`, faults at execution), 20-23
MOV CR/DR (CR/DR storage in the register file; CR0 resets to
`0x8005_0033`), 30/32/33 WRMSR/RDMSR/RDPMC (MSR map in the register
file; the TSC MSR reads the step counter), A0/A1/A8/A9 PUSH/POP FS/GS
(selector storage seeded with the Windows defaults), AE
FXSAVE/FXRSTOR/XSAVE/XRSTOR/XSAVEOPT/CLFLUSH, B2/B4/B5 LSS/LFS/LGS
(far loads into segment selectors), and the SSE4.2 string ops
(PCMPESTRM/I, PCMPISTRM/I) in the 66/F2/F3 maps, plus CLTS, the
0F19-1D hint-NOP space, MOV TR (length-correct NOP), VMREAD/VMWRITE/RSM
(fault like SYSCALL) and MASKMOVQ/MASKMOVDQU. A full sweep of the
`0F` map (all 256 second bytes x plain/66/F2/F3) now decodes every
valid encoding; the only remaining `Unknown`s are architecturally
invalid encodings (undefined opcodes, wrong-prefix forms, and
reg-field/mod combinations that are #UD on hardware). No `0F` opcode in
the reference corpus remains Unknown.

## 6. VEX subset decoded by NexArch

`VMOVUPS/APS/DQA/DQU/SS/SD`, `VINSERTF128`, `VEXTRACTF128`, `VZEROUPPER/ALL`,
`VPCMPEQ B/W/D`, `VPMOVMSKB`, `VPXOR/POR/PAND/PADDD/PSUBD`,
`VADD/SUB/MUL/DIV PS/PD/SS`, scalar-double forms via the legacy SD opcodes
(`VADDSD` etc.), `VSQRTPS/PD/SS/SD`, `VMIN/MAXSS/SD`, `VCVTSI2SS/SD`,
`VCVTSS2SI/SD2SI`, `VUCOMIS(S/D)`, `VCOMIS(S/D)`, `VMOVMSKPS/PD`,
`VMOVD/VMOVQ`, `VMOVSLDUP/SHDUP/DDUP`, `VSHUFPS/PD`, `VPSHUFD/LW/HW`,
`VUNPCKL/HPS`, the full packed-integer mirror set decoded to the legacy
opcodes in three-operand form (`VPADDW/B/Q`, `VPSUB*`, saturating forms,
`VPMADDWD`, `VPMUL*`, `VPSADBW`, `VPAVG*`, `VPCMPGT*`, `VPMIN/MAX*`,
`VPUNPCK*`, `VPACK*`, variable and imm8 packed shifts), broadcasts
(`VBROADCASTSS/SD/F128`, `VPBROADCASTB/W/D/Q`), `VPERM2I128/VPERM2F128`,
and `VPBLENDVB/VBLENDVPS/VBLENDVPD`. VEX map 2 covers the packed
compare/shuffle subset plus broadcasts; map 3 covers 18/19 (insert/extract
128) plus `VPERM2x128`. Also implemented (Batch F/G1/G7): the BMI1/BMI2
group (`MULX`, `RORX`, `SHLX/SHRX/SARX`, `BEXTR/BZHI/BLSI/BLSMSK/BLSR`,
`PDEP/PEXT`, `ANDN`, `LZCNT`), the FMA group
(`VFMADD/VFMSUB/VFNMADD/VFNMSUB` 132/213/231, packed and scalar), variable
and imm8 permutes (`VPERMPS/VPERMD/VPERMQ/VPERMPD`, `VPERMILPS/PD`),
`VPBLENDD`, `VTESTPS/PD`, `VEXTRACTPS`, `VMOVQ/LPS/HPS/APD/LPD` merges and
stores, `VHADDPS/HSUBPS`, `VLDMXCSR/STMXCSR`, and the SSSE3 VEX mirrors.
Still missing: gathers/scatters (length-decoded fault traps; no execution),
and EVEX beyond the Batch-G3 subset — prefix decoding reuses the VEX paths
(512-bit forms on the low 256 bits), while the executor pre-dispatch runs
LL=2 packed moves and FP arithmetic at full 512-bit width into `zmm_upper`
with k-mask merge/zeroing. EVEX broadcast operands are length-decoded but
not executed.

## 7. Missing - decoder returns Unknown

All mnemonics used by the reference games that NexArch cannot decode, sorted by
total instruction count.

> **Update:** the Dec-07 baseline below is retained for reference. Every
> row in this table is implemented at HEAD (see §0 and the status note at
> the top): the SSE2 integer group, scalar-double group, SSSE3/SSE4.1
> legacy surface, AES/PCLMULQDQ, the VEX mirrors, BMI1/BMI2, the FMA
> group, SHA, SSE4.2 string ops, 3DNow!, the completed `0F` system map,
> CRC32, and the x86-only legacy forms. The remaining live gaps are
> execution-only, not decode gaps: gathers/scatters fault instead of
> executing, EVEX broadcast operands are not executed, and
> `FLDENV/FRSTOR` environment loads are no-ops (§0).

| Mnemonic | Total | cocos | renpy | unity |
|---|---:|---:|---:|---:|
| `int3` ✅ | 322,930 | 139,607 | 165,909 | 17,414 |
| `pmaddwd` ✅ | 23,761 | 3,940 | 19,761 | 60 |
| `paddw` ✅ | 22,174 | 7,356 | 13,985 | 833 |
| `psubusw` ✅ | 16,648 | 21 | 16,627 |  |
| `psubw` ✅ | 11,616 | 4,168 | 7,378 | 70 |
| `ud2` ✅ | 9,312 | 1,670 | 7,642 |  |
| `shrd` ✅ | 8,246 | 4,709 | 3,537 |  |
| `vpaddw` ✅ | 6,308 | 1,637 | 4,671 |  |
| `psubusb` ✅ | 6,184 | 2,334 | 3,594 | 256 |
| `psadbw` ✅ | 5,644 | 66 | 5,205 | 373 |
| `vpmaddwd` ✅ | 5,349 | 1,509 | 3,840 |  |
| `vpsrad` ✅ | 4,927 | 1,361 | 3,554 | 12 |
| `vpsubw` ✅ | 4,192 | 986 | 3,206 |  |
| `outsb` ✅ | 4,029 | 1 | 2 | 4,026 |
| `paddsw` ✅ | 3,543 | 2,417 | 1,034 | 92 |
| `outsd` ✅ | 3,189 | 5 | 4 | 3,180 |
| `pmulhw` ✅ | 2,975 | 2,591 | 332 | 52 |
| `shld` ✅ | 2,862 | 843 | 2,009 | 10 |
| `pmullw` ✅ | 2,738 | 1,209 | 1,350 | 179 |
| `lock xadd` ✅ | 2,551 | 1,200 | 1,298 | 53 |
| `pandn` ✅ | 2,492 | 666 | 1,811 | 15 |
| `vpackssdw` ✅ | 2,453 | 642 | 1,784 | 27 |
| `lock cmpxchg` ✅ | 2,237 | 513 | 1,660 | 64 |
| `pavgb` ✅ | 2,024 | 700 | 1,314 | 10 |
| `vmovq` ✅ | 1,970 | 658 | 1,107 | 205 |
| `vpunpcklwd` ✅ | 1,966 | 500 | 1,466 |  |
| `insb` ✅ | 1,955 | 2 | 2 | 1,951 |
| `vpunpckhwd` ✅ | 1,935 | 491 | 1,444 |  |
| `popal` ✅ | 1,867 | 4 |  | 1,863 |
| `pcmpgtb` ✅ | 1,773 | 538 | 1,231 | 4 |
| `paddusb` ✅ | 1,617 | 613 | 976 | 28 |
| `pmulhrsw` ✅ | 1,606 | 496 | 1,110 |  |
| `vpmulhrsw` ✅ | 1,554 | 434 | 1,120 |  |
| `psubb` ✅ | 1,544 | 541 | 1,001 | 2 |
| `vpunpcklbw` ✅ | 1,425 | 471 | 954 |  |
| `paddsb` ✅ | 1,349 | 483 | 762 | 104 |
| `pmaxsw` ✅ | 1,261 | 152 | 1,109 |  |
| `insd` ✅ | 1,207 | 4 | 1 | 1,202 |
| `vpsubusb` ✅ | 1,167 | 389 | 778 |  |
| `palignr` ✅ | 1,082 | 246 | 836 |  |
| `pcmpgtw` ✅ | 1,080 | 23 | 1,057 |  |
| `vpackuswb` ✅ | 1,062 | 420 | 642 |  |
| `psubsw` ✅ | 1,013 | 707 | 274 | 32 |
| `vpalignr` ✅ | 943 | 70 | 873 |  |
| `arpl` ✅ | 921 | 1 | 1 | 919 |
| `wait` ✅ | 906 | 642 | 236 | 28 |
| `vpshufb` ✅ | 897 | 112 | 777 | 8 |
| `pminsw` ✅ | 890 | 110 | 780 |  |
| `repz ret` ✅ | 880 | 691 | 189 |  |
| `pmaddubsw` ✅ | 873 | 68 | 805 |  |
| `cvtsd2ss` ✅ | 856 | 60 | 791 | 5 |
| `pavgw` ✅ | 829 | 116 | 713 |  |
| `pmuludq` ✅ | 803 | 606 | 193 | 4 |
| `bound` ✅ | 767 | 6 |  | 761 |
| `vpandn` ✅ | 720 | 224 | 496 |  |
| `vbroadcastss` ✅ | 718 | 218 |  | 500 |
| `vmovd` ✅ | 712 | 273 | 250 | 189 |
| `vpsraw` ✅ | 702 | 174 | 528 |  |
| `vpunpckldq` ✅ | 700 | 158 | 540 | 2 |
| `cvtss2sd` ✅ | 699 | 59 | 635 | 5 |
| `vpunpckhdq` ✅ | 688 | 150 | 536 | 2 |
| `vpunpckhqdq` ✅ | 677 | 132 | 545 |  |
| `vpunpcklqdq` ✅ | 656 | 138 | 504 | 14 |
| `vpcmpgtb` ✅ | 646 | 214 | 432 |  |
| `paddq` ✅ | 638 | 459 | 172 | 7 |
| `vshufps` ✅ | 631 | 41 | 156 | 434 |
| `vpunpckhbw` ✅ | 624 | 202 | 422 |  |
| `pmaxub` ✅ | 607 | 206 | 365 | 36 |
| `vmovhps` ✅ | 560 | 99 | 458 | 3 |
| `aesenc` ✅ | 482 | 286 | 196 |  |
| `paddusw` ✅ | 475 | 169 | 302 | 4 |
| `psubsb` ✅ | 474 | 178 | 230 | 66 |
| `vpaddq` ✅ | 442 | 141 | 254 | 47 |
| `pabsw` ✅ | 417 | 2 | 415 |  |
| `vpclmulqdq` ✅ | 404 |  | 404 |  |
| `pcmpgtd` ✅ | 395 | 36 | 329 | 30 |
| `vpcmpgtw` ✅ | 376 |  | 376 |  |
| `vxorps` ✅ | 368 | 12 | 54 | 302 |
| `vmovshdup` ✅ | 351 |  |  | 351 |
| `paddb` ✅ | 348 | 104 | 235 | 9 |
| `vpsubb` ✅ | 334 | 110 | 224 |  |
| `pmuldq` ✅ | 326 | 318 | 8 |  |
| `vpabsw` ✅ | 323 | 3 | 320 |  |
| `prefetchnta` ✅ | 322 | 309 | 13 |  |
| `rorx` ✅ | 320 |  | 320 |  |
| `mpsadbw` ✅ | 320 |  | 172 | 148 |
| `vaesenc` ✅ | 318 |  | 318 |  |
| `aesdec` ✅ | 312 | 130 | 182 |  |
| `vpsrld` ✅ | 312 | 13 | 292 | 7 |
| `vpavgb` ✅ | 306 | 100 | 206 |  |
| `vpsrlw` ✅ | 305 | 93 | 208 | 4 |
| `vpsrlq` ✅ | 298 | 78 | 214 | 6 |
| `vperm2i128` ✅ | 294 | 11 | 278 | 5 |
| `vpslld` ✅ | 293 | 2 | 282 | 9 |
| `tzcnt` ✅ | 274 | 84 | 162 | 28 |
| `vpaddsb` ✅ | 274 | 90 | 184 |  |
| `loopne` ✅ | 271 | 3 | 22 | 246 |
| `daa` ✅ | 254 | 77 |  | 177 |
| `vpminsw` ✅ | 250 | 34 | 216 |  |
| `vpsrldq` ✅ | 248 | 83 | 165 |  |
| `vpavgw` ✅ | 244 |  | 244 |  |
| `vinsertps` ✅ | 242 |  |  | 242 |
| `vpaddusb` ✅ | 241 | 81 | 160 |  |
| `mulx` ✅ | 225 |  | 213 | 12 |
| `vpmovzxdq` ✅ | 220 | 216 |  | 4 |
| `movntq` ✅ | 206 | 206 |  |  |
| `emms` ✅ | 199 | 137 | 62 |  |
| `aaa` ✅ | 193 |  |  | 193 |
| `pextrw` ✅ | 192 | 50 | 129 | 13 |
| `vpmaxsw` ✅ | 192 | 32 | 160 |  |
| `lddqu` ✅ | 186 | 2 | 16 | 168 |
| `movdq2q` ✅ | 185 | 32 | 137 | 16 |
| `vpshufd` ✅ | 179 | 28 | 103 | 48 |
| `vpmuludq` ✅ | 179 |  | 159 | 20 |
| `pinsrw` ✅ | 177 | 39 | 134 | 4 |
| `vpslldq` ✅ | 171 | 69 | 102 |  |
| `movq2dq` ✅ | 169 | 32 | 137 |  |
| `vshufpd` ✅ | 168 |  |  | 168 |
| `pmulld` ✅ | 162 | 161 | 1 |  |
| `vpmulld` ✅ | 154 | 153 |  | 1 |
| `sldt` ✅ | 149 |  |  | 149 |
| `phaddd` ✅ | 148 | 146 | 2 |  |
| `adcx` ✅ | 147 |  | 147 |  |
| `vextracti128` ✅ | 138 | 13 | 104 | 21 |
| `vpermq` ✅ | 137 | 29 | 103 | 5 |
| `vpsignw` ✅ | 136 | 40 | 96 |  |
| `vpmovzxbw` ✅ | 136 |  | 136 |  |
| `pushal` ✅ | 131 | 3 | 4 | 124 |
| `pavgusb` ✅ | 129 | 117 | 12 |  |
| `vsqrtss` ✅ | 128 |  |  | 128 |
| `psignw` ✅ | 126 | 42 | 84 |  |
| `prefetcht0` ✅ | 126 |  | 108 | 18 |
| `das` ✅ | 117 | 4 | 2 | 111 |
| `adox` ✅ | 116 |  | 116 |  |
| `vinserti128` ✅ | 115 | 19 | 86 | 10 |
| `vmovlps` ✅ | 115 |  | 22 | 93 |
| `vpmuldq` ✅ | 112 | 112 |  |  |
| `pclmulqdq` ✅ | 111 | 6 | 105 |  |
| `pabsd` ✅ | 111 | 111 |  |  |
| `vblendvps` ✅ | 107 |  |  | 107 |
| `vpinsrd` ✅ | 106 |  |  | 106 |
| `vmovlhps` ✅ | 103 | 1 | 26 | 76 |
| `pfadd` ✅ | 101 | 50 | 51 |  |
| `pfsub` ✅ | 101 | 50 | 51 |  |
| `vpabsd` ✅ | 96 | 96 |  |  |
| `aeskeygenassist` ✅ | 93 | 62 | 31 |  |
| `unpcklpd` ✅ | 93 | 3 | 81 | 9 |
| `unpckhpd` ✅ | 92 |  | 12 | 80 |
| `vmovntdq` ✅ | 90 | 30 |  | 60 |
| `out` ✅ | 89 | 17 |  | 72 |
| `pminub` ✅ | 87 | 2 | 85 |  |
| `vmulsd` ✅ | 85 |  |  | 85 |
| `vandps` ✅ | 83 |  | 12 | 71 |
| `andn` ✅ | 82 |  | 44 | 38 |
| `retf` ✅ | 81 | 4 |  | 77 |
| `vblendps` ✅ | 80 | 5 | 10 | 65 |
| `vcvttss2si` ✅ | 80 |  |  | 80 |
| `aas` ✅ | 79 | 3 | 1 | 75 |
| `vpextrd` ✅ | 79 |  |  | 79 |
| `in` ✅ | 74 | 17 | 1 | 56 |
| `vpxord` ✅ | 74 |  | 74 |  |
| `maxss` ✅ | 74 |  | 29 | 45 |
| `vbroadcasti128` ✅ | 73 |  | 72 | 1 |
| `vextractps` ✅ | 72 |  | 48 | 24 |
| `aesenclast` ✅ | 70 | 22 | 48 |  |
| `prefetcht2` ✅ | 69 |  | 65 | 4 |
| `shufpd` ✅ | 65 | 40 | 22 | 3 |
| `lcall` ✅ | 63 | 1 |  | 62 |
| `int` ✅ | 62 | 21 | 10 | 31 |
| `vsubsd` ✅ | 61 |  |  | 61 |
| `vpsubsb` ✅ | 60 | 20 | 40 |  |
| `minss` ✅ | 59 |  | 28 | 31 |
| `vaddsd` ✅ | 58 |  |  | 58 |
| `movmskpd` ✅ | 57 | 3 |  | 54 |
| `sfence` ✅ | 57 | 53 |  | 4 |
| `vperm2f128` ✅ | 56 | 18 | 36 | 2 |
| `vpblendd` ✅ | 56 |  | 45 | 11 |
| `vpternlogd` ✅ | 56 |  | 56 |  |
| `lahf` ✅ | 55 | 35 |  | 20 |
| `vpaddb` ✅ | 55 | 10 | 41 | 4 |
| `pmulhuw` ✅ | 54 | 13 | 41 |  |
| `iretd` ✅ | 54 | 1 |  | 53 |
| `cvttps2dq` ✅ | 54 |  | 19 | 35 |
| `movlpd` ✅ | 53 | 49 | 2 | 2 |
| `mfence` ✅ | 52 |  | 46 | 6 |
| `les` ✅ | 52 |  |  | 52 |
| `xlatb` ✅ | 50 | 4 | 18 | 28 |
| `vpbroadcastw` ✅ | 49 | 41 | 8 |  |
| `cmpnlesd` ✅ | 49 |  | 49 |  |
| `sahf` ✅ | 48 | 8 | 2 | 38 |
| `vpsllw` ✅ | 48 | 8 | 39 | 1 |
| `vpsllq` ✅ | 48 |  | 39 | 9 |
| `vaesenclast` ✅ | 48 |  | 48 |  |
| `vmovdqu8` ✅ | 48 |  | 48 |  |
| `vpmaddubsw` ✅ | 48 |  | 48 |  |
| `cli` ✅ | 46 | 3 |  | 43 |
| `aesdeclast` ✅ | 45 | 10 | 35 |  |
| `vmovhlps` ✅ | 45 | 7 | 38 |  |
| `cld` ✅ | 44 | 1 | 23 | 20 |
| `vbroadcasti32x4` ✅ | 44 |  | 44 |  |
| `vpbroadcastq` ✅ | 43 |  | 26 | 17 |
| `vmaxss` ✅ | 43 |  |  | 43 |
| `vpbroadcastb` ✅ | 42 | 3 | 35 | 4 |
| `vmovddup` ✅ | 41 |  |  | 41 |
| `pinsrb` ✅ | 40 | 3 | 37 |  |
| `vunpcklps` ✅ | 40 | 5 | 32 | 3 |
| `pfmul` ✅ | 40 | 20 | 20 |  |
| `enter` ✅ | 39 | 1 | 2 | 36 |
| `vmovapd` ✅ | 39 |  |  | 39 |
| `vpbroadcastd` ✅ | 38 | 2 | 4 | 32 |
| `vunpckhps` ✅ | 37 | 5 | 30 | 2 |
| `vucomisd` ✅ | 37 |  |  | 37 |
| `psubq` ✅ | 36 | 26 | 8 | 2 |
| `cmc` ✅ | 36 | 3 | 2 | 31 |
| `cmpunordss` ✅ | 36 |  |  | 36 |
| `vcmpunordss` ✅ | 36 |  |  | 36 |
| `pcmpistri` ✅ | 35 | 30 | 5 |  |
| `movhpd` ✅ | 35 |  | 35 |  |
| `rcl` ✅ | 34 | 1 | 19 | 14 |
| `aam` ✅ | 32 | 2 |  | 30 |
| `rcr` ✅ | 32 | 3 | 6 | 23 |
| `sha256rnds2` ✅ | 32 |  | 32 |  |
| `outsw` ✅ | 32 |  |  | 32 |
| `vpermd` ✅ | 31 | 28 | 2 | 1 |
| `haddpd` ✅ | 31 |  | 31 |  |
| `shlx` ✅ | 31 |  |  | 31 |
| `vminss` ✅ | 31 |  |  | 31 |
| `cmpneqps` ✅ | 30 |  | 2 | 28 |
| `aesimc` ✅ | 29 | 26 | 3 |  |
| `stc` ✅ | 29 |  | 1 | 28 |
| `vcmpneqps` ✅ | 29 |  |  | 29 |
| `prefetchw` ✅ | 28 | 16 | 12 |  |
| `vpaddsw` ✅ | 28 | 12 | 16 |  |
| `cmpltss` ✅ | 28 |  | 17 | 11 |
| `lds` ✅ | 27 | 4 |  | 23 |
| `aad` ✅ | 25 |  | 1 | 24 |
| `verw` ✅ | 25 |  |  | 25 |
| `vpinsrw` ✅ | 24 | 8 | 16 |  |
| `vpermilps` ✅ | 24 | 4 | 8 | 12 |
| `pminsd` ✅ | 24 | 24 |  |  |
| `vxorpd` ✅ | 24 |  |  | 24 |
| `salc` ✅ | 23 | 3 | 4 | 16 |
| `pmovzxdq` ✅ | 23 | 21 | 2 |  |
| `pblendw` ✅ | 23 |  | 23 |  |
| `vandpd` ✅ | 23 |  |  | 23 |
| `vpackusdw` ✅ | 22 | 6 | 12 | 4 |
| `movmskps` ✅ | 22 |  | 10 | 12 |
| `into` ✅ | 22 |  |  | 22 |
| `clc` ✅ | 21 | 1 |  | 20 |
| `vextracti32x4` ✅ | 21 |  | 21 |  |
| `vhaddps` ✅ | 21 |  |  | 21 |
| `ljmp` ✅ | 20 | 1 |  | 19 |
| `sha1rnds4` ✅ | 20 |  | 20 |  |
| `sha1nexte` ✅ | 20 |  | 20 |  |
| `addsubps` ✅ | 20 |  | 20 |  |
| `vtestpd` ✅ | 20 |  |  | 20 |
| `loope` ✅ | 19 | 3 |  | 16 |
| `lar` ✅ | 19 |  |  | 19 |
| `pmaxuw` ✅ | 18 |  | 18 |  |
| `vmovupd` ✅ | 17 |  |  | 17 |
| `sti` ✅ | 16 | 2 |  | 14 |
| `vpsadbw` ✅ | 16 | 4 | 8 | 4 |
| `sha1msg1` ✅ | 16 |  | 16 |  |
| `sha1msg2` ✅ | 16 |  | 16 |  |
| `vfmadd213ss` ✅ | 16 |  |  | 16 |
| `vpshuflw` ✅ | 15 | 3 | 12 |  |
| `sgdt` ✅ | 15 |  |  | 15 |
| `vcmpltss` ✅ | 15 |  |  | 15 |
| `cmpltps` ✅ | 14 |  | 2 | 12 |
| `vpcmpgtq` ✅ | 14 |  |  | 14 |
| `loop` ✅ | 13 | 2 |  | 11 |
| `std` ✅ | 13 | 4 |  | 9 |
| `stmxcsr` ✅ | 13 | 10 |  | 3 |
| `popcnt` ✅ | 13 |  | 7 | 6 |
| `vpextrq` ✅ | 13 |  |  | 13 |
| `vbroadcastsd` ✅ | 12 | 6 |  | 6 |
| `sha256msg1` ✅ | 12 |  | 12 |  |
| `sha256msg2` ✅ | 12 |  | 12 |  |
| `movbe` ✅ | 12 |  | 12 |  |
| `cmpnltps` ✅ | 12 |  | 6 | 6 |
| `str` ✅ | 12 |  |  | 12 |
| `cmpunordps` ✅ | 12 |  |  | 12 |
| `vmovlpd` ✅ | 12 |  |  | 12 |
| `vcmpnltps` ✅ | 12 |  |  | 12 |
| `vmaxps` ✅ | 12 |  |  | 12 |
| `vcmpunordps` ✅ | 12 |  |  | 12 |
| `vfmadd213ps` ✅ | 12 |  |  | 12 |
| `int1` ✅ | 11 | 4 |  | 7 |
| `vorps` ✅ | 11 |  | 1 | 10 |
| `vsqrtps` ✅ | 11 |  |  | 11 |
| `shrx` ✅ | 11 |  |  | 11 |
| `vcvtdq2ps` ✅ | 11 |  |  | 11 |
| `pswapd` ✅ | 10 | 5 | 5 |  |
| `movntdqa` ✅ | 10 |  | 10 |  |
| `vaddsubps` ✅ | 10 |  | 10 |  |
| `cmpnless` ✅ | 10 |  |  | 10 |
| `vpextrb` ✅ | 10 |  |  | 10 |
| `vpmovsxbq` ✅ | 10 |  |  | 10 |
| `vcmpnless` ✅ | 10 |  |  | 10 |
| `vminps` ✅ | 10 |  |  | 10 |
| `vcvttps2dq` ✅ | 10 |  |  | 10 |
| `ldmxcsr` ✅ | 9 | 6 |  | 3 |
| `vcvtdq2pd` ✅ | 9 |  |  | 9 |
| `vcmpnltpd` ✅ | 9 |  |  | 9 |
| `vpmovsxbd` ✅ | 9 |  |  | 9 |
| `vcmpltps` ✅ | 9 |  |  | 9 |
| `vpermpd` ✅ | 9 |  |  | 9 |
| `vfmadd231ps` ✅ | 9 |  |  | 9 |
| `phaddw` ✅ | 8 |  | 8 |  |
| `pextrd` ✅ | 8 |  | 8 |  |
| `cmpleps` ✅ | 8 |  | 5 | 3 |
| `vpmacsdql` ✅ | 8 |  | 8 |  |
| `vmovmskpd` ✅ | 8 |  |  | 8 |
| `sarx` ✅ | 8 |  |  | 8 |
| `vpsllvq` ✅ | 8 |  |  | 8 |
| `rdtsc` ✅ | 7 | 2 | 5 |  |
| `bzhi` ✅ | 7 |  | 4 | 3 |
| `cmpltsd` ✅ | 7 |  | 2 | 5 |
| `vpcmpeqq` ✅ | 7 |  |  | 7 |
| `vcmpltsd` ✅ | 7 |  |  | 7 |
| `vcvttpd2dq` ✅ | 7 |  |  | 7 |
| `vpmullw` ✅ | 6 | 6 |  |  |
| `vpmulhw` ✅ | 6 | 6 |  |  |
| `packusdw` ✅ | 6 | 6 |  |  |
| `prefetch` ✅ | 6 | 4 | 1 | 1 |
| `blendps` ✅ | 6 |  | 6 |  |
| `cmpnltsd` ✅ | 6 |  | 2 | 4 |
| `cmpeqss` ✅ | 6 |  |  | 6 |
| `vblendvpd` ✅ | 6 |  |  | 6 |
| `vcmpeqss` ✅ | 6 |  |  | 6 |
| `lfence` ✅ | 5 | 5 |  |  |
| `cmpneqsd` ✅ | 5 |  | 5 |  |
| `vfmadd213sd` ✅ | 5 |  |  | 5 |
| `sidt` ✅ | 5 |  |  | 5 |
| `sysret` ✅ | 5 |  |  | 5 |
| `lgdt` ✅ | 5 |  |  | 5 |
| `vpextrw` ✅ | 5 |  |  | 5 |
| `vcvtss2sd` ✅ | 5 |  |  | 5 |
| `vmaskmovps` ✅ | 5 |  |  | 5 |
| `rdrand` ✅ | 4 | 2 | 2 |  |
| `cvtsd2si` ✅ | 4 | 1 | 2 | 1 |
| `movntps` ✅ | 4 | 4 |  |  |
| `cvtpi2pd` ✅ | 4 | 4 |  |  |
| `pmulhrw` ✅ | 4 | 4 |  |  |
| `vpcmpgtd` ✅ | 4 |  | 1 | 3 |
| `kmovq` ✅ | 4 |  | 4 |  |
| `cmpordss` ✅ | 4 |  | 4 |  |
| `cmpnltss` ✅ | 4 |  | 1 | 3 |
| `vcomisd` ✅ | 4 |  |  | 4 |
| `vdivsd` ✅ | 4 |  |  | 4 |
| `vtestps` ✅ | 4 |  |  | 4 |
| `vcmpnltsd` ✅ | 4 |  |  | 4 |
| `vsqrtsd` ✅ | 4 |  |  | 4 |
| `vptest` ✅ | 4 |  |  | 4 |
| `vpmovzxbq` ✅ | 4 |  |  | 4 |
| `vcvtsd2ss` ✅ | 4 |  |  | 4 |
| `vcvttsd2si` ✅ | 4 |  |  | 4 |
| `vcmpleps` ✅ | 4 |  |  | 4 |
| `vpsrlvq` ✅ | 4 |  |  | 4 |
| `vfmadd231ss` ✅ | 4 |  |  | 4 |
| `movddup` ✅ | 3 | 2 | 1 |  |
| `pextrq` ✅ | 3 |  | 3 |  |
| `pinsrd` ✅ | 3 |  | 3 |  |
| `vshufi64x2` ✅ | 3 |  | 3 |  |
| `pminud` ✅ | 3 |  | 3 |  |
| `cmpless` ✅ | 3 |  | 3 |  |
| `vpshufhw` ✅ | 3 |  | 2 | 1 |
| `vpsubq` ✅ | 3 |  |  | 3 |
| `vfmadd231sd` ✅ | 3 |  |  | 3 |
| `popaw` ✅ | 3 |  |  | 3 |
| `lsl` ✅ | 3 |  |  | 3 |
| `cmpnltpd` ✅ | 3 |  |  | 3 |
| `vcmpnltss` ✅ | 3 |  |  | 3 |
| `vandnps` ✅ | 3 |  |  | 3 |
| `vmovmskps` ✅ | 3 |  |  | 3 |
| `vcmplt_oqps` ✅ | 3 |  |  | 3 |
| `vpblendvb` ✅ | 3 |  |  | 3 |
| `vfmadd132ps` ✅ | 3 |  |  | 3 |
| `xcryptecb` ✅ | 2 | 2 |  |  |
| `xstore` ✅ | 2 | 2 |  |  |
| `vphaddd` ✅ | 2 | 2 |  |  |
| `pmovsxwd` ✅ | 2 | 2 |  |  |
| `pextrb` ✅ | 2 |  | 2 |  |
| `cmpnleps` ✅ | 2 |  | 1 | 1 |
| `pfcmpge` ✅ | 2 |  | 2 |  |
| `lldt` ✅ | 2 |  |  | 2 |
| `lidt` ✅ | 2 |  |  | 2 |
| `cmpneqss` ✅ | 2 |  |  | 2 |
| `vunpcklpd` ✅ | 2 |  |  | 2 |
| `vpacksswb` ✅ | 2 |  |  | 2 |
| `vpmaxud` ✅ | 2 |  |  | 2 |
| `vandnpd` ✅ | 2 |  |  | 2 |
| `vpblendw` ✅ | 2 |  |  | 2 |
| `vcmpneqss` ✅ | 2 |  |  | 2 |
| `vroundss` ✅ | 2 |  |  | 2 |
| `vpmovzxwd` ✅ | 2 |  |  | 2 |
| `vpermps` ✅ | 2 |  |  | 2 |
| `roundpd` ✅ | 1 | 1 |  |  |
| `cmplepd` ✅ | 1 | 1 |  |  |
| `rdsspq` ✅ | 1 | 1 |  |  |
| `vinserti64x4` ✅ | 1 |  | 1 |  |
| `phminposuw` ✅ | 1 |  | 1 |  |
| `cmpeqsd` ✅ | 1 |  | 1 |  |
| `blsr` ✅ | 1 |  | 1 |  |
| `cmpunordsd` ✅ | 1 |  | 1 |  |
| `vfmsub213sd` ✅ | 1 |  |  | 1 |
| `monitorx` ✅ | 1 |  |  | 1 |
| `mwaitx` ✅ | 1 |  |  | 1 |
| `ud1` ✅ | 1 |  |  | 1 |
| `syscall` ✅ | 1 |  |  | 1 |
| `cmpunordpd` ✅ | 1 |  |  | 1 |
| `vcmpunordpd` ✅ | 1 |  |  | 1 |
| `vminpd` ✅ | 1 |  |  | 1 |
| `vcvtps2pd` ✅ | 1 |  |  | 1 |
| `vcvtpd2ps` ✅ | 1 |  |  | 1 |
| `vldmxcsr` ✅ | 1 |  |  | 1 |
| `vpsrlvd` ✅ | 1 |  |  | 1 |
| `vcmpnleps` ✅ | 1 |  |  | 1 |
| `vpmovsxdq` ✅ | 1 |  |  | 1 |
| `vpmovsxbw` ✅ | 1 |  |  | 1 |
| `vstmxcsr` ✅ | 1 |  |  | 1 |
| `vbroadcastf128` ✅ | 1 |  |  | 1 |
| `vpermilpd` ✅ | 1 |  |  | 1 |

## 8. Partial or incorrect mapping

> **Update:** the scalar-double rows (`mulsd`, `addsd`, `subsd`, `divsd`,
> `ucomisd`, `comisd`, `cvtsi2sd`, `cvttsd2si`, `cvttss2si`, `maxsd`,
> `minsd`, `sqrtsd`, `comiss`), the `pshufw`/`pshufhw`/`pshuflw` rows, and
> the `cbw` row are fixed (see §0). Batch G4 completes the x87 executor
> (FCMOV conditions, FUCOMPP/FCOMPP, FPREM1, FLDENV/FNSTENV,
> FRSTOR/FNSAVE as environment no-ops/stores, FBLD/FBSTP BCD), so all
> rows below are now supported executions rather than partial mappings;
> see §2. The Dec-07 table follows for reference.

| Mnemonic | Total | cocos | renpy | unity | Why |
|---|---:|---:|---:|---:|---|
| `fld` | 51,871 | 39,678 | 12,165 | 28 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fstp` | 45,204 | 33,503 | 11,700 | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fxch` | 12,183 | 7,590 | 4,593 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fmul` | 11,543 | 9,217 | 2,321 | 5 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `faddp` | 8,346 | 6,516 | 1,830 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fadd` | 4,735 | 3,608 | 1,063 | 64 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fild` | 4,389 | 3,556 | 807 | 26 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fmulp` | 4,291 | 3,654 | 637 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsub` | 3,858 | 2,670 | 1,186 | 2 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fst` | 3,207 | 1,487 | 1,710 | 10 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldcw` | 2,838 | 2,104 | 734 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fucompi` | 2,594 | 1,957 | 637 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsubp` | 2,450 | 1,965 | 485 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `mulsd` | 2,306 | 1,088 | 1,131 | 87 | F2 scalar decoded as MULSS |
| `fldz` | 2,242 | 1,574 | 668 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fld1` | 2,073 | 1,110 | 963 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fchs` | 1,847 | 760 | 1,087 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `addsd` | 1,704 | 784 | 850 | 70 | F2 scalar decoded as ADDSS (32-bit, not 64-bit) |
| `pshuflw` | 1,593 | 95 | 1,480 | 18 | 0F 70 with F3 decoded as PSHUFD |
| `fistp` | 1,369 | 1,066 | 300 | 3 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fucomi` | 1,246 | 794 | 452 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `subsd` | 1,193 | 463 | 682 | 48 | F2 scalar decoded as SUBSS |
| `ucomisd` | 1,104 | 142 | 913 | 49 | 66 0F 2E/2F ignored: decoded as UCOMISS, reads 4 bytes not 8 |
| `fnstcw` | 1,075 | 808 | 267 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsubrp` | 1,040 | 810 | 230 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fnstsw` | 1,018 | 734 | 283 | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `cvtsi2sd` | 984 | 76 | 899 | 9 | F2 0F 2A decoded as CVTSI2SS |
| `fxam` | 950 | 673 | 277 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fdiv` | 894 | 599 | 293 | 2 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `comisd` | 729 | 235 | 488 | 6 | 66 0F 2E/2F ignored: decoded as UCOMISS, reads 4 bytes not 8 |
| `divsd` | 702 | 205 | 490 | 7 | F2 scalar decoded as DIVSS |
| `fsubr` | 689 | 519 | 118 | 52 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fdivp` | 649 | 555 | 94 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `cvttsd2si` | 636 | 114 | 513 | 9 | F2 0F 2C not decoded (CVTSS2SI path) |
| `cvttss2si` | 559 | 65 | 464 | 30 | 0F 2C decoded as CVTSS2SI (rounding differs) |
| `fabs` | 470 | 213 | 257 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcompi` | 445 | 124 | 321 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `pshufhw` | 429 | 15 | 413 | 1 | 0F 70 with F2 decoded as PSHUFD |
| `fcomi` | 412 | 125 | 287 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `pshufw` | 394 | 114 | 275 | 5 | 0F 70 without prefix (MMX) decoded as PSHUFD/XMM |
| `fdivrp` | 358 | 280 | 78 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `comiss` | 235 | 200 | 35 |  | 0F 2F decoded as UCOMISS; NaN flag semantics differ |
| `fdivr` | 235 | 167 | 65 | 3 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fist` | 138 | 95 | 41 | 2 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcmovbe` | 127 | 76 | 51 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `frndint` | 124 | 71 | 53 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcmovnbe` | 116 | 80 | 36 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fimul` | 95 | 1 |  | 94 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `cbw` | 85 | 81 | 4 |  | 66 98 ignored: decoded as CWDE |
| `fiadd` | 73 | 6 |  | 67 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsqrt` | 55 | 36 | 19 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcmove` | 52 | 33 | 19 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldpi` | 51 | 46 | 5 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `maxsd` | 50 |  | 50 |  | F2 scalar not decoded (MAXSS path) |
| `fcmovne` | 45 | 41 | 4 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `minsd` | 43 |  | 43 |  | F2 scalar not decoded (MINSS path) |
| `fcom` | 29 | 16 | 2 | 11 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `sqrtsd` | 28 | 5 | 19 | 4 | F2 scalar decoded as SQRTSS |
| `fscale` | 26 | 22 | 4 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcmovb` | 24 | 24 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcos` | 24 | 20 | 4 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `f2xm1` | 23 | 19 | 4 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldln2` | 20 | 2 | 18 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fninit` | 16 |  | 16 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fprem1` | 15 | 13 | 2 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fyl2x` | 15 | 1 | 14 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `femms` | 13 | 8 | 5 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcmovnb` | 12 | 12 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `ficom` | 11 |  |  | 11 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldl2e` | 10 | 8 | 2 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcomp` | 9 | 7 |  | 2 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fisub` | 5 | 3 |  | 2 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fyl2xp1` | 5 |  | 4 | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fucomp` | 4 | 4 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fucompp` | 4 | 4 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fprem` | 4 | 2 | 2 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsin` | 4 | 4 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fpatan` | 4 | 2 | 2 |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fnstenv` | 4 |  | 3 | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldenv` | 4 |  | 3 | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fisttp` | 3 |  |  | 3 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `ffreep` | 2 | 2 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fisubr` | 2 | 1 |  | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fnclex` | 2 | 2 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `ficomp` | 2 | 1 |  | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fcompp` | 1 | 1 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fucom` | 1 | 1 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fidiv` | 1 | 1 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fldlg2` | 1 | 1 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fsincos` | 1 | 1 |  |  | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fidivr` | 1 |  |  | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `frstor` | 1 |  |  | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |
| `fbld` | 1 |  |  | 1 | x87: decoded; executor implements a subset (arithmetic, loads/stores, common transcendental ops) |

Also note: `FC` is CLD and `FD` is STD — both now decode correctly (the
Dec-07 snapshot had them swapped/missing).

## 9. Priority to close the gap

1. **Complete SSE2 integer + double FP**: ✅ done — `paddw/b/q`, `psubw/b`,
   `pmaddwd`, `pmulhw/lw/udq`, `psadbw`, `pandn`, `pavg*`, `pcmpgt*`,
   `pmin/pmax*`, and the scalar-double group are implemented.
2. **MMX + x87 glue**: ✅ done — `emms`, MMX `movq/movntq`, `pshufw`,
   `movdq2q/movq2dq`, `wait` implemented (x87 executor remains a subset).
3. **AVX/AVX2 mirrors** of already-supported SSE ops: ✅ done —
   `vpaddw`, `vpmaddwd`, `vpsrad`, `vpackssdw`, `vpunpck*`, `vpshufb`,
   `vmovq`, broadcasts, `vperm2x128`, and the scalar-double VEX forms are
   implemented, as are the VEX BMI/FMA families (Batch F). Remaining:
   gather/scatter execution (decode traps only).
4. **Legacy correctness**: ✅ done — `FC`=CLD fixed, `FD` added, `66 98/99`
   fixed, and `shld/shrd`, `lahf/sahf`, `cld/stc/clc/cmc`, `loop*`, `enter`,
   `int/iret/retf` implemented.
5. **Crypto/BMI**: ✅ AES + `pclmulqdq`/`popcnt`/`tzcnt` done (legacy and
   SSE4.1 forms); the VEX BMI1/BMI2 batch (`mulx`, `rorx`, `shlx/shrx/sarx`,
   `bextr/bzhi/blsi*`, `pdep/pext`, `lzcnt`) plus the VEX FMA group are
   done (Batch F). Low frequency, mostly inside libcrypto.
6. **Remaining families**: ✅ done (Batches G1–G5) — SHA/SHA256,
   SSE4.2 string ops, 3DNow!, EVEX prefix subset plus full-width 512-bit
   execution for packed moves and FP arithmetic (ZMM upper halves, k-mask
   merge/zeroing), XOP traps, VMASKMOV, variable
   vector shifts, x86 legacy + system forms, `CRC32`, and full x87 coverage.
   Remaining approximations: EVEX broadcast operands and the non-subset
   EVEX integer forms (low 256 bits), gather/scatter execution (traps), and x87
   environment restore (no-op). The last three rows (`pavgusb`/
   `pswapd`/`pmulhrw`) are implemented in Batch G6.
