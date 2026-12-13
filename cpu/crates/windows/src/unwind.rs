//! Exception-metadata registry and execution of unwind steps.
//!
//! A loader registers the `.pdata` table and/or `.gcc_except_table` bytes of a
//! mapped module with the session.  Dispatch then asks the registry which
//! format covers the faulting address, resolves the catch target or landing
//! pad, and executes the resulting [`UnwindStep`]s against guest memory.
//! The compact NexArch `CxxUnwindTable` remains a fallback for synthetic
//! fixtures that register no metadata.

use nexarch_common::{GuestMemory, NexError, Result};

use crate::gcc_lsda::{ActionRecord, CallSiteEntry, GccLsda};
use crate::msvc_eh::{
    UNW_FLAG_CHAININFO, UNW_FLAG_EHANDLER, UnwindStep, find_try_block, parse_func_info,
    parse_ip_map, parse_runtime_function, parse_runtime_functions, parse_try_map_real,
    parse_unwind_info_real, state_for_rva,
};

/// Number of chained `UNWIND_INFO` records followed before giving up.
pub const MAX_CHAIN_DEPTH: usize = 8;
/// Bound on bytes read for one authoritative `UNWIND_INFO` record.
pub const MAX_UNWIND_INFO_BYTES: usize = 1024;
/// Bound on bytes read for one `FuncInfo` header, try map and IP map.
pub const MAX_FUNC_INFO_BYTES: usize = 64;
pub const MAX_TRY_MAP_BYTES: usize = 4096;
pub const MAX_IP_MAP_BYTES: usize = 4096;

/// Bound on `.gcc_except_table` bytes read for one per-frame LSDA.
pub const MAX_LSDA_BYTES: usize = 8192;
/// Maximum call-chain depth followed when searching for a catch/landing pad.
pub const MAX_UNWIND_FRAMES: usize = 256;

const RSP_INDEX: usize = 4;

/// Exception metadata format registered for a guest module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExceptionFormat {
    /// Compact NexArch `CxxUnwindTable` (handled by the session itself).
    Simple,
    /// MSVC `.pdata` / `.xdata` with `UNWIND_INFO` and `FuncInfo`.
    Msvc,
    /// GCC/Clang `.gcc_except_table` LSDA with call sites and actions.
    Gcc,
}

impl ExceptionFormat {
    /// Short diagnostic name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Msvc => "msvc",
            Self::Gcc => "gcc",
        }
    }
}

/// Resolved MSVC unwind plan: steps to execute and the catch RVA to resume at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindPlan {
    /// Undo sequence in execution order.
    pub steps: Vec<UnwindStep>,
    /// Catch handler RVA, when the function has a matching try block.
    pub resume_rva: Option<u32>,
    /// Exception handler RVA from `UNWIND_INFO` (`UNW_FLAG_EHANDLER`).
    pub handler_rva: Option<u32>,
    /// Language-specific handler data RVA.
    pub handler_data_rva: Option<u32>,
}

/// Plain register snapshot used by the unwind executor.
///
/// The core copies its x86 register file into this snapshot, runs the steps,
/// and copies the result back. Keeping the executor in `nexarch-windows`
/// avoids a dependency on the CPU crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindRegisters {
    /// General-purpose registers indexed by x86 encoding (`Rsp == 4`).
    pub gpr: [u64; 16],
    /// XMM registers as little-endian 16-byte blobs.
    pub xmm: [[u8; 16]; 16],
    /// Instruction pointer; only machine-frame unwinding changes it.
    pub rip: u64,
}

impl Default for UnwindRegisters {
    fn default() -> Self {
        Self {
            gpr: [0; 16],
            xmm: [[0; 16]; 16],
            rip: 0,
        }
    }
}

fn checked_reg(reg: u8) -> Result<usize> {
    if reg <= 15 {
        Ok(usize::from(reg))
    } else {
        Err(NexError::InvalidImage("unwind register index"))
    }
}

/// Execute a deterministic unwind sequence against guest memory.
///
/// `pointer_width` is the guest pointer width in bytes (4 or 8). All memory
/// reads go through `GuestMemory`, so an unmapped save slot fails with a
/// precise `NexError` instead of a panic.
pub fn execute_unwind_steps<M: GuestMemory>(
    regs: &mut UnwindRegisters,
    memory: &M,
    steps: &[UnwindStep],
    pointer_width: u8,
) -> Result<()> {
    if pointer_width != 4 && pointer_width != 8 {
        return Err(NexError::InvalidConfig("invalid unwind pointer width"));
    }
    // CFI scratch captured by `UnwindStep::CaptureCfa`, available to the
    // `RestoreCfa*` / `Set*Cfa` steps regardless of RSP mutation.
    let mut cfa: u64 = 0;
    for step in steps {
        match *step {
            UnwindStep::StackAdjust { bytes } => {
                regs.gpr[RSP_INDEX] = regs.gpr[RSP_INDEX].wrapping_add(u64::from(bytes));
            }
            UnwindStep::PopNonVolatile { reg } => {
                let index = checked_reg(reg)?;
                let sp = regs.gpr[RSP_INDEX];
                let value = if pointer_width == 4 {
                    u64::from(memory.read_u32(sp)?)
                } else {
                    memory.read_u64(sp)?
                };
                regs.gpr[index] = value;
                regs.gpr[RSP_INDEX] = sp.wrapping_add(u64::from(pointer_width));
            }
            UnwindStep::SetFramePointer { reg, offset } => {
                let index = checked_reg(reg)?;
                let frame = regs.gpr[index];
                regs.gpr[RSP_INDEX] = frame.wrapping_sub(u64::from(offset) * 16);
            }
            UnwindStep::RestoreGpr { reg, offset } => {
                let index = checked_reg(reg)?;
                let address = regs.gpr[RSP_INDEX].wrapping_add(u64::from(offset));
                let value = if pointer_width == 4 {
                    u64::from(memory.read_u32(address)?)
                } else {
                    memory.read_u64(address)?
                };
                regs.gpr[index] = value;
            }
            UnwindStep::RestoreXmm { reg, offset } => {
                if reg > 15 {
                    return Err(NexError::InvalidImage("unwind XMM register index"));
                }
                let address = regs.gpr[RSP_INDEX].wrapping_add(u64::from(offset));
                let mut bytes = [0u8; 16];
                memory.read(address, &mut bytes)?;
                regs.xmm[usize::from(reg)] = bytes;
            }
            UnwindStep::RestoreMachineFrame { with_error_code } => {
                let sp = regs.gpr[RSP_INDEX];
                let shift = if with_error_code { 8 } else { 0 };
                regs.rip = memory.read_u64(sp.wrapping_add(shift))?;
                regs.gpr[RSP_INDEX] = memory.read_u64(sp.wrapping_add(shift + 24))?;
            }
            UnwindStep::Epilog { .. } | UnwindStep::SpareCode { .. } => {}
            UnwindStep::CaptureCfa { reg, offset } => {
                let index = checked_reg(reg)?;
                cfa = (regs.gpr[index] as i64).wrapping_add(offset) as u64;
            }
            UnwindStep::RestoreCfa { reg, offset } => {
                let index = checked_reg(reg)?;
                let address = cfa.wrapping_add(offset as u64);
                let value = if pointer_width == 4 {
                    u64::from(memory.read_u32(address)?)
                } else {
                    memory.read_u64(address)?
                };
                regs.gpr[index] = value;
            }
            UnwindStep::RestoreCfaXmm { reg, offset } => {
                if reg > 15 {
                    return Err(NexError::InvalidImage("unwind XMM register index"));
                }
                let address = cfa.wrapping_add(offset as u64);
                let mut bytes = [0u8; 16];
                memory.read(address, &mut bytes)?;
                regs.xmm[usize::from(reg)] = bytes;
            }
            UnwindStep::RestoreCfaRip { offset } => {
                let address = cfa.wrapping_add(offset as u64);
                let value = if pointer_width == 4 {
                    u64::from(memory.read_u32(address)?)
                } else {
                    memory.read_u64(address)?
                };
                regs.rip = value;
            }
            UnwindStep::SetRspToCfa => regs.gpr[RSP_INDEX] = cfa,
            UnwindStep::SetRegCfa { reg, offset } => {
                let index = checked_reg(reg)?;
                regs.gpr[index] = cfa.wrapping_add(offset as u64);
            }
            UnwindStep::SetRipCfa { offset } => regs.rip = cfa.wrapping_add(offset as u64),
            UnwindStep::CopyRegister { dst, src } => {
                let dst = checked_reg(dst)?;
                let src = checked_reg(src)?;
                regs.gpr[dst] = regs.gpr[src];
            }
        }
    }
    Ok(())
}

fn read_window<M: GuestMemory>(memory: &M, address: u64, size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| NexError::OutOfMemory)?;
    bytes.resize(size, 0);
    memory.read(address, &mut bytes)?;
    Ok(bytes)
}

fn read_u32_at<M: GuestMemory>(memory: &M, address: u64) -> Result<u32> {
    let mut bytes = [0u8; 4];
    memory.read(address, &mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

/// Read an IP-to-state map one 8-byte entry at a time so a small guest image
/// is not rejected just because a fixed window would run past its end.
fn read_ip_map<M: GuestMemory>(memory: &M, address: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut cursor = address;
    for _ in 0..4096 {
        let mut entry = [0u8; 8];
        memory.read(cursor, &mut entry)?;
        cursor = cursor.wrapping_add(8);
        let rva = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
        bytes.extend_from_slice(&entry);
        if rva == 0 {
            return Ok(bytes);
        }
    }
    Err(NexError::InvalidImage("IP map too large"))
}

/// One registered module with its validated exception metadata.
#[derive(Clone, Debug)]
pub struct RegisteredModule {
    /// Guest load address of the module.
    pub base: u64,
    /// Mapped size in bytes.
    pub size: u64,
    /// Metadata format selected for this module.
    pub format: ExceptionFormat,
    functions: Vec<crate::msvc_eh::RuntimeFunction>,
    lsda: Option<GccLsda>,
    lp_base: u64,
    eh_frame: Option<crate::eh_frame::EhFrame>,
    /// Guest address of the `RUNTIME_FUNCTION` array for tables registered at
    /// runtime with `RtlAddFunctionTable`; `None` for image `.pdata` metadata
    /// and GCC `.eh_frame`/LSDA registrations.
    guest_table: Option<u64>,
    /// Callback identifier that produced this entry lazily
    /// (`RtlInstallFunctionTableCallback`), so deleting the callback removes
    /// its cached entries too.
    callback_owner: Option<u64>,
}

impl RegisteredModule {
    /// True when `address` lies inside this module's mapped image.
    #[must_use]
    pub fn contains(&self, address: u64) -> bool {
        address >= self.base && address < self.base.saturating_add(self.size)
    }

    /// Registered `.pdata` entries (empty for GCC/simple modules).
    #[must_use]
    pub fn functions(&self) -> &[crate::msvc_eh::RuntimeFunction] {
        &self.functions
    }

    /// Parsed LSDA (absent for MSVC/simple modules).
    #[must_use]
    pub const fn lsda(&self) -> Option<&GccLsda> {
        self.lsda.as_ref()
    }

    /// Parsed `.eh_frame` CFI, when registered for this module.
    #[must_use]
    pub const fn eh_frame(&self) -> Option<&crate::eh_frame::EhFrame> {
        self.eh_frame.as_ref()
    }

    /// CFI row in effect at `pc`, when `.eh_frame` covers it.
    pub fn cfi_row(&self, pc: u64) -> Option<crate::eh_frame::CfiRow> {
        let eh = self.eh_frame.as_ref()?;
        let fde = eh.fde_for_pc(pc)?;
        eh.unwind_row(fde, pc).ok()
    }

    /// Per-function LSDA referenced by an FDE covering `pc`, resolved against
    /// guest memory; falls back to the module-level LSDA. Returns the parsed
    /// LSDA plus its effective landing-pad base.
    pub fn lsda_for_pc<M: GuestMemory>(
        &self,
        memory: &M,
        pc: u64,
        pointer_size: u8,
    ) -> Result<Option<(GccLsda, u64)>> {
        if let Some(eh) = &self.eh_frame {
            if let Some(fde) = eh.fde_for_pc(pc) {
                if let Some(lsda_ref) = fde.lsda {
                    if let Ok(address) = lsda_ref.resolve(memory, pointer_size) {
                        if address != 0 {
                            // LSDA bytes live in guest memory; read a generous window.
                            let mut bytes = vec![0u8; MAX_LSDA_BYTES];
                            if memory.read(address, &mut bytes).is_ok() {
                                // LP base defaults to the function start (FDE
                                // initial_location) when LPStart is omitted.
                                let func_base = fde.initial_location;
                                if let Ok(parsed) = GccLsda::parse_itanium_lsda_base(
                                    &bytes,
                                    func_base, // LP base default / pcrel base
                                    address,   // LSDA guest address
                                    pointer_size,
                                ) {
                                    let lp_base = if !parsed.lp_base_omitted {
                                        parsed.landing_pad_base
                                    } else {
                                        func_base
                                    };
                                    return Ok(Some((parsed, lp_base)));
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(self.lsda.clone().map(|l| {
            let base = if !l.lp_base_omitted {
                l.landing_pad_base
            } else {
                self.landing_pad_base()
            };
            (l, base)
        }))
    }

    /// Effective landing-pad base: the LSDA value, or the registered base when
    /// the LP base encoding is `DW_EH_PE_omit`.
    #[must_use]
    pub fn landing_pad_base(&self) -> u64 {
        match &self.lsda {
            Some(lsda) if !lsda.lp_base_omitted => lsda.landing_pad_base,
            _ => self.lp_base,
        }
    }

    /// `RUNTIME_FUNCTION` covering an RVA, if any.
    #[must_use]
    pub fn function_for_rva(&self, rva: u32) -> Option<&crate::msvc_eh::RuntimeFunction> {
        self.functions
            .iter()
            .find(|f| rva >= f.begin_address && rva < f.end_address)
    }

    /// Resolve the unwind plan for a faulting guest address.
    ///
    /// `UNWIND_INFO`, `FuncInfo`, try map and IP-to-state map are read from the
    /// guest memory view at their registered RVAs. Chained records are followed
    /// up to [`MAX_CHAIN_DEPTH`] times.
    pub fn msvc_plan<M: GuestMemory>(
        &self,
        memory: &M,
        address: u64,
    ) -> Result<Option<UnwindPlan>> {
        let rva = match u32::try_from(address.wrapping_sub(self.base)) {
            Ok(rva) if self.contains(address) => rva,
            _ => return Ok(None),
        };
        let Some(mut function) = self.function_for_rva(rva).copied() else {
            return Ok(None);
        };
        let mut steps = Vec::new();
        let mut resume_rva = None;
        let mut handler_rva = None;
        let mut handler_data_rva = None;
        for _ in 0..MAX_CHAIN_DEPTH {
            let info_address = self.base.wrapping_add(u64::from(function.unwind_data));
            let bytes = read_window(memory, info_address, MAX_UNWIND_INFO_BYTES)?;
            let (info, consumed) = parse_unwind_info_real(&bytes, 0)?;
            steps.extend(info.unwind_steps()?);
            if info.flags & UNW_FLAG_EHANDLER != 0 {
                handler_rva = info.exception_handler;
                handler_data_rva = info.handler_data;
                if let Some(data_rva) = info.handler_data {
                    resume_rva = self.catch_rva(memory, data_rva, rva)?.or(resume_rva);
                }
            }
            if info.flags & UNW_FLAG_CHAININFO != 0 {
                let chained = parse_runtime_function(&bytes, consumed)?;
                if chained.unwind_data == 0 || chained.unwind_data == function.unwind_data {
                    return Err(NexError::InvalidImage("cyclic chained unwind info"));
                }
                function = chained;
                continue;
            }
            return Ok(Some(UnwindPlan {
                steps,
                resume_rva,
                handler_rva,
                handler_data_rva,
            }));
        }
        Err(NexError::InvalidImage("chained unwind info too deep"))
    }

    fn catch_rva<M: GuestMemory>(
        &self,
        memory: &M,
        data_rva: u32,
        fault_rva: u32,
    ) -> Result<Option<u32>> {
        if data_rva == 0 {
            return Ok(None);
        }
        let bytes = read_window(
            memory,
            self.base.wrapping_add(u64::from(data_rva)),
            MAX_FUNC_INFO_BYTES.min(20),
        )?;
        let info = parse_func_info(&bytes, 0)?;
        if info.try_map_rva == 0 {
            return Ok(None);
        }
        let try_address = self.base.wrapping_add(u64::from(info.try_map_rva));
        let count = usize::try_from(read_u32_at(memory, try_address)?)
            .map_err(|_| NexError::InvalidImage("try map count"))?;
        if count > MAX_TRY_MAP_BYTES / 24 {
            return Err(NexError::InvalidImage("try map count too large"));
        }
        let try_bytes = read_window(memory, try_address, 4 + count * 24)?;
        let entries = parse_try_map_real(&try_bytes, 0)?;
        let state = if info.ip_map_rva == 0 {
            fault_rva
        } else {
            let ip_bytes = read_ip_map(memory, self.base.wrapping_add(u64::from(info.ip_map_rva)))?;
            state_for_rva(&parse_ip_map(&ip_bytes, 0)?, fault_rva)
        };
        Ok(find_try_block(&entries, state)
            .or_else(|| find_try_block(&entries, fault_rva))
            .map(|entry| entry.catch_rva))
    }

    /// Resolve a GCC landing pad and its selected action for a fault address.
    pub fn gcc_landing_pad(
        &self,
        fault_address: u64,
        type_index: u32,
    ) -> Result<Option<(u64, CallSiteEntry, ActionRecord)>> {
        let Some(lsda) = &self.lsda else {
            return Ok(None);
        };
        let base = self.landing_pad_base();
        let Ok(offset) = u32::try_from(fault_address.wrapping_sub(base)) else {
            return Ok(None);
        };
        if fault_address < base {
            return Ok(None);
        }
        let Some((site, action)) = lsda.select_landing_pad(offset, type_index)? else {
            return Ok(None);
        };
        Ok(Some((
            base.wrapping_add(u64::from(site.landing_pad)),
            site,
            action,
        )))
    }
}

/// One `RtlInstallFunctionTableCallback` registration: a guest callback that
/// produces `RUNTIME_FUNCTION` entries lazily for a code range instead of a
/// materialised `.pdata` array.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionTableCallback {
    /// Guest-supplied table identifier (low two bits are `0b11`).
    pub identifier: u64,
    /// Image base the callback's `RUNTIME_FUNCTION` RVAs are relative to.
    pub base: u64,
    /// Length in bytes of the code range the callback covers.
    pub length: u64,
    /// Guest address of `GET_RUNTIME_FUNCTION_CALLBACK`.
    pub callback: u64,
    /// Opaque context passed to the callback.
    pub context: u64,
}

impl FunctionTableCallback {
    /// True when `address` lies in this callback's code range.
    #[must_use]
    pub fn contains(&self, address: u64) -> bool {
        address >= self.base && address < self.base.saturating_add(self.length)
    }
}

/// Per-module registry of exception metadata.
#[derive(Clone, Debug, Default)]
pub struct UnwindRegistry {
    modules: Vec<RegisteredModule>,
    callbacks: Vec<FunctionTableCallback>,
}

impl UnwindRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a `.pdata` `RUNTIME_FUNCTION` table for a mapped image.
    /// Returns the number of registered functions.
    pub fn register_msvc(&mut self, base: u64, size: u64, pdata: &[u8]) -> Result<usize> {
        if size == 0 {
            return Err(NexError::InvalidConfig("exception module size"));
        }
        let functions = parse_runtime_functions(pdata)?;
        let count = functions.len();
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Msvc,
            functions,
            lsda: None,
            lp_base: base,
            eh_frame: None,
            guest_table: None,
            callback_owner: None,
        });
        Ok(count)
    }

    /// Register `.gcc_except_table` bytes for a mapped image.
    ///
    /// `lp_base` is the guest address used for PC-relative decode and the LP
    /// base when the LSDA omits it.
    pub fn register_gcc(
        &mut self,
        base: u64,
        size: u64,
        lsda_bytes: &[u8],
        lp_base: u64,
    ) -> Result<()> {
        if size == 0 {
            return Err(NexError::InvalidConfig("exception module size"));
        }
        // Synthetic no-ttype first; fall back to real Itanium `0x9b` LSDA.
        let lsda = GccLsda::parse(lsda_bytes, lp_base)
            .or_else(|_| GccLsda::parse_itanium(lsda_bytes, lp_base, 8))?;
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Gcc,
            functions: Vec::new(),
            lsda: Some(lsda),
            lp_base,
            eh_frame: None,
            guest_table: None,
            callback_owner: None,
        });
        Ok(())
    }

    /// Register a **real Itanium** `.gcc_except_table` LSDA (with `ttype`
    /// tables for RTTI matching) for a mapped image.
    pub fn register_gcc_itanium(
        &mut self,
        base: u64,
        size: u64,
        lsda_bytes: &[u8],
        lp_base: u64,
        lsda_address: u64,
        pointer_size: u8,
    ) -> Result<()> {
        if size == 0 {
            return Err(NexError::InvalidConfig("exception module size"));
        }
        let lsda =
            GccLsda::parse_itanium_lsda_base(lsda_bytes, lp_base, lsda_address, pointer_size)?;
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Gcc,
            functions: Vec::new(),
            lsda: Some(lsda),
            lp_base,
            eh_frame: None,
            guest_table: None,
            callback_owner: None,
        });
        Ok(())
    }

    /// Register `.eh_frame` CFI bytes for a mapped image. Returns FDE count.
    pub fn register_eh_frame(
        &mut self,
        base: u64,
        size: u64,
        eh_frame_bytes: &[u8],
        eh_frame_address: u64,
        pointer_size: u8,
    ) -> Result<usize> {
        if size == 0 {
            return Err(NexError::InvalidConfig("exception module size"));
        }
        let eh_frame =
            crate::eh_frame::EhFrame::parse(eh_frame_bytes, eh_frame_address, pointer_size)?;
        let count = eh_frame.fdes.len();
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Gcc,
            functions: Vec::new(),
            lsda: None,
            lp_base: base,
            eh_frame: Some(eh_frame),
            guest_table: None,
            callback_owner: None,
        });
        Ok(count)
    }

    /// Attach parsed `.eh_frame` CFI to an already-registered module matching `base`.
    pub fn attach_eh_frame(
        &mut self,
        base: u64,
        eh_frame_bytes: &[u8],
        eh_frame_address: u64,
        pointer_size: u8,
    ) -> Result<usize> {
        let eh_frame =
            crate::eh_frame::EhFrame::parse(eh_frame_bytes, eh_frame_address, pointer_size)?;
        let count = eh_frame.fdes.len();
        if let Some(module) = self.modules.iter_mut().find(|m| m.base == base) {
            module.eh_frame = Some(eh_frame);
        } else {
            return Err(NexError::NotFound(format!("module at {base:#x}")));
        }
        Ok(count)
    }

    /// Explicitly mark a module as using the compact NexArch table.
    pub fn register_simple(&mut self, base: u64, size: u64) -> Result<()> {
        if size == 0 {
            return Err(NexError::InvalidConfig("exception module size"));
        }
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Simple,
            functions: Vec::new(),
            lsda: None,
            lp_base: base,
            eh_frame: None,
            guest_table: None,
            callback_owner: None,
        });
        Ok(())
    }

    /// Register a guest `RUNTIME_FUNCTION` array added at runtime with
    /// `RtlAddFunctionTable` (JIT'd or unpacked code).
    ///
    /// `base` is the image base the entries' RVAs are relative to and
    /// `table_address` is the guest address of the array itself, remembered so
    /// `RtlDeleteFunctionTable` can remove the registration. Re-adding the
    /// same table replaces the previous copy instead of shadowing it.
    /// Returns the number of registered entries.
    pub fn register_function_table(
        &mut self,
        base: u64,
        table_address: u64,
        entries: &[u8],
    ) -> Result<usize> {
        if base == 0 || table_address == 0 {
            return Err(NexError::InvalidConfig("dynamic function table address"));
        }
        let functions = parse_runtime_functions(entries)?;
        if functions.is_empty() {
            return Err(NexError::InvalidImage("empty function table"));
        }
        let size = functions
            .iter()
            .map(|f| u64::from(f.end_address))
            .max()
            .unwrap_or(0);
        if size == 0 {
            return Err(NexError::InvalidImage("empty function table range"));
        }
        self.modules
            .retain(|module| module.guest_table != Some(table_address));
        let count = functions.len();
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Msvc,
            functions,
            lsda: None,
            lp_base: base,
            eh_frame: None,
            guest_table: Some(table_address),
            callback_owner: None,
        });
        Ok(count)
    }

    /// Cache one `RUNTIME_FUNCTION` produced by an
    /// `RtlInstallFunctionTableCallback` provider so lookups and unwinding
    /// resolve it like a materialised table. `owner` is the callback
    /// identifier; deleting it removes these cached entries.
    pub fn register_callback_entry(
        &mut self,
        base: u64,
        entry_address: u64,
        entries: &[u8],
        owner: u64,
    ) -> Result<usize> {
        let functions = parse_runtime_functions(entries)?;
        if functions.is_empty() || base == 0 {
            return Err(NexError::InvalidImage("empty callback entry"));
        }
        let size = functions
            .iter()
            .map(|f| u64::from(f.end_address))
            .max()
            .unwrap_or(0);
        self.modules
            .retain(|module| module.guest_table != Some(entry_address));
        let count = functions.len();
        self.modules.push(RegisteredModule {
            base,
            size,
            format: ExceptionFormat::Msvc,
            functions,
            lsda: None,
            lp_base: base,
            eh_frame: None,
            guest_table: Some(entry_address),
            callback_owner: Some(owner),
        });
        Ok(count)
    }

    /// Remove a table registered with [`Self::register_function_table`] (or a
    /// callback identifier registered by
    /// [`Self::register_function_table_callback`]). Returns whether anything
    /// was removed.
    pub fn unregister_function_table(&mut self, table_address: u64) -> bool {
        let before = self.modules.len();
        self.modules.retain(|module| {
            module.guest_table != Some(table_address)
                && module.callback_owner != Some(table_address)
        });
        let removed_table = self.modules.len() != before;
        let before = self.callbacks.len();
        self.callbacks
            .retain(|callback| callback.identifier != table_address);
        removed_table || self.callbacks.len() != before
    }

    /// `RUNTIME_FUNCTION` entry registered for the dynamic table covering
    /// `address`, as `(image_base, guest_entry_address)`.
    #[must_use]
    pub fn function_entry_for(&self, address: u64) -> Option<(u64, u64)> {
        for module in &self.modules {
            let Some(table) = module.guest_table else {
                continue;
            };
            if !module.contains(address) {
                continue;
            }
            let Ok(rva) = u32::try_from(address - module.base) else {
                continue;
            };
            if let Some(index) = module
                .functions
                .iter()
                .position(|f| rva >= f.begin_address && rva < f.end_address)
            {
                return Some((module.base, table + index as u64 * 12));
            }
        }
        None
    }

    /// Module owning the guest `RUNTIME_FUNCTION` entry at `entry_address`
    /// (dynamic tables only: image `.pdata` entry addresses are not recorded).
    #[must_use]
    pub fn module_for_entry(&self, entry_address: u64) -> Option<&RegisteredModule> {
        self.modules.iter().find(|module| {
            module.guest_table.is_some_and(|table| {
                entry_address >= table
                    && entry_address
                        < table.saturating_add(module.functions.len() as u64 * 12)
            })
        })
    }

    /// Register a `RtlInstallFunctionTableCallback` code range.
    pub fn register_function_table_callback(
        &mut self,
        identifier: u64,
        base: u64,
        length: u64,
        callback: u64,
        context: u64,
    ) -> Result<()> {
        if identifier & 3 != 3 || base == 0 || length == 0 || callback == 0 {
            return Err(NexError::InvalidConfig("function table callback"));
        }
        self.callbacks.retain(|c| c.identifier != identifier);
        self.callbacks.push(FunctionTableCallback {
            identifier,
            base,
            length,
            callback,
            context,
        });
        Ok(())
    }

    /// Callback covering `address`, if one is registered.
    #[must_use]
    pub fn callback_for(&self, address: u64) -> Option<&FunctionTableCallback> {
        self.callbacks.iter().find(|c| c.contains(address))
    }

    /// First module whose mapped range contains `address`.
    #[must_use]
    pub fn module_for(&self, address: u64) -> Option<&RegisteredModule> {
        self.modules.iter().find(|module| module.contains(address))
    }

    /// Metadata format in effect at `address`.
    #[must_use]
    pub fn format_for(&self, address: u64) -> Option<ExceptionFormat> {
        self.module_for(address).map(|module| module.format)
    }

    /// All registered modules, in registration order.
    #[must_use]
    pub fn modules(&self) -> &[RegisteredModule] {
        &self.modules
    }

    /// Number of registered modules.
    #[must_use]
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Whether nothing is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msvc_eh::CXX_MAGIC_VC70;
    use nexarch_common::FlatMemory;

    fn word(value: u32) -> [u8; 4] {
        value.to_le_bytes()
    }

    #[test]
    fn executes_unwind_steps_against_guest_memory() {
        let mut memory = FlatMemory::new(0x7000_0000, 0x1000);
        // Frame at RSP=0x7000_0800: [rsp]=saved rbx, [rsp+8]=saved rbp,
        // [rsp+0x10]=16 bytes of saved XMM6.
        memory
            .write_u64(0x7000_0800, 0x1111_2222_3333_4444)
            .unwrap();
        memory
            .write_u64(0x7000_0808, 0x5555_6666_7777_8888)
            .unwrap();
        let mut xmm = [0u8; 16];
        xmm[..8].copy_from_slice(&0xdead_beef_cafe_1234u64.to_le_bytes());
        memory.write(0x7000_0810, &xmm).unwrap();

        let mut regs = UnwindRegisters::default();
        regs.gpr[4] = 0x7000_0800;
        regs.gpr[5] = 0x7000_0820; // frame pointer
        regs.gpr[6] = 0;
        regs.gpr[3] = 0;
        let steps = [
            UnwindStep::RestoreXmm {
                reg: 6,
                offset: 0x10,
            },
            UnwindStep::RestoreGpr { reg: 6, offset: 8 },
            UnwindStep::SetFramePointer { reg: 5, offset: 4 },
            UnwindStep::StackAdjust { bytes: 16 },
            UnwindStep::PopNonVolatile { reg: 3 },
            UnwindStep::Epilog { offset: 0x20 },
            UnwindStep::SpareCode { info: 0 },
        ];
        execute_unwind_steps(&mut regs, &memory, &steps, 8).unwrap();
        // SET_FPREG: rsp = 0x7000_0820 - 64 = 0x7000_07e0; +16 = 0x7000_07f0;
        // pop rbx from 0x7000_07f0 (zeros in this fixture).
        assert_eq!(regs.gpr[4], 0x7000_07f8);
        assert_eq!(regs.gpr[6], 0x5555_6666_7777_8888);
        assert_eq!(regs.gpr[3], 0);
        assert_eq!(regs.xmm[6][..8], xmm[..8]);
        assert_eq!(regs.rip, 0);

        // Pop and 32-bit restore use the guest pointer width.
        let mut narrow = UnwindRegisters::default();
        narrow.gpr[4] = 0x7000_0800;
        execute_unwind_steps(
            &mut narrow,
            &memory,
            &[UnwindStep::PopNonVolatile { reg: 3 }],
            4,
        )
        .unwrap();
        assert_eq!(narrow.gpr[3], 0x3333_4444);
        assert_eq!(narrow.gpr[4], 0x7000_0804);
    }

    #[test]
    fn machine_frame_and_invalid_inputs() {
        let mut memory = FlatMemory::new(0x1000, 0x200);
        // With error code: [rsp]=error, [rsp+8]=rip, [rsp+32]=old rsp.
        memory.write_u64(0x1000 + 8, 0x9000).unwrap();
        memory.write_u64(0x1000 + 32, 0x7000_1000).unwrap();
        let mut regs = UnwindRegisters::default();
        regs.gpr[4] = 0x1000;
        execute_unwind_steps(
            &mut regs,
            &memory,
            &[UnwindStep::RestoreMachineFrame {
                with_error_code: true,
            }],
            8,
        )
        .unwrap();
        assert_eq!(regs.rip, 0x9000);
        assert_eq!(regs.gpr[4], 0x7000_1000);

        assert_eq!(
            execute_unwind_steps(&mut regs, &memory, &[], 16),
            Err(NexError::InvalidConfig("invalid unwind pointer width"))
        );
        let bad = UnwindStep::RestoreGpr { reg: 16, offset: 0 };
        assert!(execute_unwind_steps(&mut regs, &memory, &[bad], 8).is_err());
        let unmapped = UnwindStep::RestoreGpr {
            reg: 3,
            offset: 0x1000,
        };
        assert!(execute_unwind_steps(&mut regs, &memory, &[unmapped], 8).is_err());
    }

    #[test]
    fn registry_selects_formats_and_rejects_bad_tables() {
        let mut registry = UnwindRegistry::new();
        assert!(registry.is_empty());
        let mut pdata = Vec::new();
        for value in [0x1000u32, 0x1100, 0x2000] {
            pdata.extend_from_slice(&word(value));
        }
        assert_eq!(
            registry
                .register_msvc(0x4000_0000, 0x10000, &pdata)
                .unwrap(),
            1
        );
        assert_eq!(
            registry.format_for(0x4000_1000),
            Some(ExceptionFormat::Msvc)
        );

        let mut lsda = vec![0x03];
        lsda.extend_from_slice(&word(0x5000)); // LP base
        lsda.push(0x03); // call-site encoding (udata4)
        lsda.push(16);
        for value in [0u32, 0x40, 0x80, 0] {
            lsda.extend_from_slice(&word(value));
        }
        lsda.push(0); // empty action table
        registry
            .register_gcc(0x5000_0000, 0x10000, &lsda, 0x5000_0000)
            .unwrap();
        assert_eq!(registry.format_for(0x5000_1000), Some(ExceptionFormat::Gcc));
        registry.register_simple(0x6000_0000, 0x1000).unwrap();
        assert_eq!(
            registry.format_for(0x6000_0000),
            Some(ExceptionFormat::Simple)
        );
        assert!(registry.format_for(0x7000_0000).is_none());
        assert_eq!(registry.len(), 3);
        assert_eq!(
            registry.module_for(0x5000_1000).unwrap().landing_pad_base(),
            0x5000
        );

        assert!(registry.register_msvc(0, 0, &pdata).is_err());
        assert!(registry.register_msvc(0, 0x1000, &[1, 2, 3]).is_err());
        assert!(registry.register_gcc(0, 0x1000, &[], 0).is_err());
    }

    #[test]
    fn msvc_plan_reads_metadata_from_guest_memory() {
        // Guest image at 0x4000_0000 with an UNWIND_INFO at RVA 0x2000,
        // FuncInfo at 0x3000, try map at 0x3100 and IP map at 0x3200.
        let mut image = vec![0u8; 0x4000];
        let put = |image: &mut [u8], rva: usize, bytes: &[u8]| {
            image[rva..rva + bytes.len()].copy_from_slice(bytes);
        };
        put(&mut image, 0x2000, &[0x09, 12, 2, 0x00]); // version 1 + EHANDLER
        put(&mut image, 0x2004, &[0x04, 0x32]); // ALLOC_SMALL info=3
        put(&mut image, 0x2006, &[0x08, 0x30]); // PUSH_NONVOL rbx
        put(&mut image, 0x2008, &word(0x5000)); // handler RVA
        put(&mut image, 0x200c, &word(0x3000)); // handler data RVA

        put(&mut image, 0x3000, &word(CXX_MAGIC_VC70));
        put(&mut image, 0x3004, &word(3));
        put(&mut image, 0x3008, &word(0)); // unwind map
        put(&mut image, 0x300c, &word(0x3100)); // try map
        put(&mut image, 0x3010, &word(0x3200)); // IP map

        put(&mut image, 0x3100, &word(1));
        for (i, value) in [1u32, 2, 0, 0, 0x1200, 0].iter().enumerate() {
            put(&mut image, 0x3104 + i * 4, &word(*value));
        }
        for (i, (rva, state)) in [(0x1000u32, 1u32), (0x1080, 2), (0, 0)].iter().enumerate() {
            put(&mut image, 0x3200 + i * 8, &word(*rva));
            put(&mut image, 0x3204 + i * 8, &word(*state));
        }

        let memory = FlatMemory::from_bytes(0x4000_0000, image);
        let mut registry = UnwindRegistry::new();
        let mut pdata = Vec::new();
        for value in [0x1000u32, 0x1100, 0x2000] {
            pdata.extend_from_slice(&word(value));
        }
        registry.register_msvc(0x4000_0000, 0x4000, &pdata).unwrap();
        let module = registry.module_for(0x4000_1050).unwrap();

        let plan = module.msvc_plan(&memory, 0x4000_1050).unwrap().unwrap();
        assert_eq!(
            plan.steps,
            vec![
                UnwindStep::StackAdjust { bytes: 32 },
                UnwindStep::PopNonVolatile { reg: 3 },
            ]
        );
        assert_eq!(plan.resume_rva, Some(0x1200));
        assert!(module.msvc_plan(&memory, 0x4000_2000).unwrap().is_none());

        // Truncated guest metadata fails with a precise address error.
        let corrupt = FlatMemory::from_bytes(0x4000_0000, vec![0u8; 0x100]);
        assert_eq!(
            module.msvc_plan(&corrupt, 0x4000_1050),
            Err(NexError::InvalidAddress(0x4000_2000))
        );
    }

    #[test]
    fn msvc_plan_follows_chained_unwind_info() {
        let mut image = vec![0u8; 0x3000];
        let put = |image: &mut [u8], rva: usize, bytes: &[u8]| {
            image[rva..rva + bytes.len()].copy_from_slice(bytes);
        };
        // Secondary record: one PUSH_NONVOL followed by a chained RF at +8.
        put(&mut image, 0x2000, &[0x21, 0, 1, 0, 0x00, 0x30]);
        for (i, value) in [0u32, 0x100, 0x2100].iter().enumerate() {
            put(&mut image, 0x2008 + i * 4, &value.to_le_bytes());
        }
        // Primary record: one ALLOC_SMALL of 16 bytes.
        put(&mut image, 0x2100, &[0x01, 0, 1, 0, 0x02, 0x12]);

        let memory = FlatMemory::from_bytes(0x4000_0000, image);
        let mut registry = UnwindRegistry::new();
        let mut pdata = Vec::new();
        for value in [0u32, 0x100, 0x2000] {
            pdata.extend_from_slice(&value.to_le_bytes());
        }
        registry.register_msvc(0x4000_0000, 0x3000, &pdata).unwrap();
        let module = registry.module_for(0x4000_0050).unwrap();
        let plan = module.msvc_plan(&memory, 0x4000_0050).unwrap().unwrap();
        assert_eq!(
            plan.steps,
            vec![
                UnwindStep::PopNonVolatile { reg: 3 },
                UnwindStep::StackAdjust { bytes: 16 },
            ]
        );
        assert_eq!(plan.resume_rva, None);
    }

    #[test]
    fn gcc_landing_pad_selection() {
        let mut lsda = vec![0x03];
        lsda.extend_from_slice(&word(0x5000_0000)); // absolute LP base
        lsda.push(0x03);
        lsda.push(16);
        for value in [0u32, 0x40, 0x80, 1] {
            lsda.extend_from_slice(&word(value));
        }
        lsda.push(2);
        lsda.extend_from_slice(&[0x02, 0x00]); // catch type index 1

        let mut registry = UnwindRegistry::new();
        registry
            .register_gcc(0x5000_0000, 0x1_0000, &lsda, 0)
            .unwrap();
        let module = registry.module_for(0x5000_0020).unwrap();
        let (address, site, action) = module.gcc_landing_pad(0x5000_0020, 1).unwrap().unwrap();
        assert_eq!(address, 0x5000_0080);
        assert_eq!(site.action, 1);
        assert_eq!(
            action.kind,
            crate::gcc_lsda::ActionKind::Catch { type_index: 1 }
        );
        assert!(module.gcc_landing_pad(0x5000_0020, 9).unwrap().is_none());
        assert!(module.gcc_landing_pad(0x4000_0020, 1).unwrap().is_none());
    }

    #[test]
    fn dynamic_function_tables_register_lookup_and_delete() {
        let mut registry = UnwindRegistry::new();
        let mut table = Vec::new();
        for value in [0x1000u32, 0x1100, 0x2000] {
            table.extend_from_slice(&word(value));
        }
        assert_eq!(
            registry
                .register_function_table(0x4000_0000, 0x5000_0000, &table)
                .unwrap(),
            1
        );
        assert_eq!(
            registry.function_entry_for(0x4000_1050),
            Some((0x4000_0000, 0x5000_0000))
        );
        assert_eq!(registry.function_entry_for(0x4000_2000), None);

        // Duplicate registration replaces rather than shadows.
        registry
            .register_function_table(0x4000_0000, 0x5000_0000, &table)
            .unwrap();
        assert_eq!(
            registry
                .modules()
                .iter()
                .filter(|m| m.guest_table == Some(0x5000_0000))
                .count(),
            1
        );
        assert!(registry.unregister_function_table(0x5000_0000));
        assert!(!registry.unregister_function_table(0x5000_0000));
        assert_eq!(registry.function_entry_for(0x4000_1050), None);

        // Multiple independent tables.
        registry
            .register_function_table(0x6000_0000, 0x7000_0000, &table)
            .unwrap();
        registry
            .register_function_table(0x8000_0000, 0x9000_0000, &table)
            .unwrap();
        assert_eq!(
            registry.function_entry_for(0x6000_1050),
            Some((0x6000_0000, 0x7000_0000))
        );
        assert_eq!(
            registry.function_entry_for(0x8000_1050),
            Some((0x8000_0000, 0x9000_0000))
        );
        assert!(registry.module_for_entry(0x7000_0000).is_some());

        // Callback tables.
        registry
            .register_function_table_callback(0x1003, 0xa000_0000, 0x1000, 0xdead, 0xbeef)
            .unwrap();
        assert_eq!(registry.callback_for(0xa000_0500).unwrap().context, 0xbeef);
        assert!(registry.callback_for(0xb000_0000).is_none());
        assert!(registry.unregister_function_table(0x1003));
        assert!(registry.callback_for(0xa000_0500).is_none());
        assert!(registry
            .register_function_table_callback(0x1000, 0xa000_0000, 0x1000, 0xdead, 0)
            .is_err());

        // Malformed inputs are rejected.
        assert!(registry
            .register_function_table(0, 0x5000_0000, &table)
            .is_err());
        assert!(registry
            .register_function_table(0x4000_0000, 0, &table)
            .is_err());
        assert!(registry
            .register_function_table(0x4000_0000, 0x5000_0000, &[1, 2, 3])
            .is_err());
    }
}

/// Restore the **current** frame's callee-saved registers + RSP-to-frame-base
/// without popping the return address (used when resuming at a catch/landing
/// pad *inside* this frame). Returns `None` when no unwind info covers `pc`.
pub fn restore_current_frame<M: GuestMemory>(
    module: &RegisteredModule,
    memory: &M,
    pc: u64,
    regs: &UnwindRegisters,
    pointer_width: u8,
) -> Result<Option<UnwindRegisters>> {
    match module.format {
        ExceptionFormat::Simple => Ok(None),
        ExceptionFormat::Msvc => {
            let Some(plan) = module.msvc_plan(memory, pc)? else {
                return Ok(None);
            };
            let mut next = regs.clone();
            execute_unwind_steps(&mut next, memory, &plan.steps, pointer_width)?;
            Ok(Some(next))
        }
        ExceptionFormat::Gcc => {
            if let Some(row) = module.cfi_row(pc) {
                let next = crate::eh_frame::unwind_frame_cfi(regs, memory, &row, pointer_width)?;
                // Landing pad runs *inside* this frame: undo RIP restoration.
                let mut next = next;
                next.rip = regs.rip;
                // RSP for the pad: CFA of this frame; GCC pads expect frame-restored RSP.
                Ok(Some(next))
            } else {
                Ok(None)
            }
        }
    }
}

/// Unwind one frame to its caller, restoring callee-saved registers and RSP
/// and setting RIP to the return address. Returns `None` at the top of stack
/// or when no unwind info covers `pc` (an un-unwindable frame).
pub fn unwind_to_caller<M: GuestMemory>(
    module: &RegisteredModule,
    memory: &M,
    pc: u64,
    regs: &UnwindRegisters,
    pointer_width: u8,
) -> Result<Option<UnwindRegisters>> {
    match module.format {
        ExceptionFormat::Simple => Ok(None),
        ExceptionFormat::Msvc => {
            let Some(plan) = module.msvc_plan(memory, pc)? else {
                return Ok(None);
            };
            let mut next = regs.clone();
            if execute_unwind_steps(&mut next, memory, &plan.steps, pointer_width).is_err() {
                return Ok(None);
            }
            if !plan
                .steps
                .iter()
                .any(|s| matches!(s, UnwindStep::RestoreMachineFrame { .. }))
            {
                // MSVC `RtlVirtualUnwind`: RIP = [RSP], then RSP += pointer size.
                let sp = next.gpr[RSP_INDEX];
                let ret = match pointer_width {
                    4 => match memory.read_u32(sp) {
                        Ok(v) => u64::from(v),
                        Err(_) => return Ok(None),
                    },
                    _ => match memory.read_u64(sp) {
                        Ok(v) => v,
                        Err(_) => return Ok(None),
                    },
                };
                next.rip = ret;
                next.gpr[RSP_INDEX] = sp.wrapping_add(u64::from(pointer_width));
            }
            Ok(Some(next))
        }
        ExceptionFormat::Gcc => {
            let Some(row) = module.cfi_row(pc) else {
                return Ok(None);
            };
            // CFI restores RA + sets RSP=CFA; reading saved state may fail at
            // the top of stack -> no further caller.
            match crate::eh_frame::unwind_frame_cfi(regs, memory, &row, pointer_width) {
                Ok(next) => Ok(Some(next)),
                Err(_) => Ok(None),
            }
        }
    }
}

/// Whether unwinding made progress (RSP advanced, RIP changed, nonzero RIP).
#[must_use]
pub fn frame_made_progress(
    prev: &UnwindRegisters,
    next: &UnwindRegisters,
    pointer_width: u8,
) -> bool {
    let rsp = RSP_INDEX;
    if next.rip == 0 {
        return false;
    }
    let prev_sp = prev.gpr[rsp];
    let next_sp = next.gpr[rsp];
    // Stacks grow down; the caller's RSP must be strictly above ours. On
    // 32-bit guests compare full words.
    let _ = pointer_width;
    if next_sp == prev_sp && next.rip == prev.rip {
        return false;
    }
    next_sp >= prev_sp
}

#[cfg(test)]
mod unwind_to_caller_tests {
    use super::*;
    use nexarch_common::FlatMemory;

    /// Two-frame MSVC chain: `func2` pushes rbx; `func1` called it.
    /// `unwind_to_caller(func2)` restores rbx, pops return address, sets RIP.
    #[test]
    fn msvc_unwind_to_caller_restores_callee_saved_and_rip() {
        let base = 0x4000_0000u64;
        // func2 at RVA 0x1000, UNWIND_INFO at 0x2000: PUSH_NONVOL rbx.
        let mut image = vec![0u8; 0x3000];
        let put = |img: &mut [u8], rva: usize, bytes: &[u8]| {
            img[rva..rva + bytes.len()].copy_from_slice(bytes)
        };
        // UNWIND_INFO version1, no flags, 1 slot, PUSH_NONVOL rbx(3).
        put(&mut image, 0x2000, &[0x01, 4, 1, 0x00, 0x01, 0x30]); // PUSH_NONVOL rbx(op0,info3)
        // pdata func2.
        for (i, v) in [0x1000u32, 0x1100, 0x2000].iter().enumerate() {
            put(&mut image, i * 4, &v.to_le_bytes());
        }
        let mut mem = FlatMemory::from_bytes(base, image);
        let mut registry = UnwindRegistry::new();
        // pdata for func2 only; func1 (caller) need not have info for this unit.
        let mut pdata = Vec::new();
        for v in [0x1000u32, 0x1100, 0x2000] {
            pdata.extend_from_slice(&v.to_le_bytes());
        }
        registry.register_msvc(base, 0x3000, &pdata).unwrap();
        let module = registry.module_for(base + 0x1050).unwrap();

        // Guest stack inside the same memory. func1 calls func2; func2 pushed
        // rbx AFTER `call` pushed retaddr; saved rbx @rsp; retaddr @rsp+8.
        let s1 = base + 0x2500; // func1 rsp before `call`
        let rsp2 = s1 - 8 - 8; // retaddr + saved rbx
        mem.write_u64(rsp2, 0x1122_3344_5566_7788).unwrap(); // saved rbx @rsp
        mem.write_u64(rsp2 + 8, 0x4000_1105).unwrap(); // return address @rsp+8
        let regs = UnwindRegisters {
            gpr: {
                let mut g = [0u64; 16];
                g[4] = rsp2;
                g[3] = 0;
                g
            },
            xmm: [[0; 16]; 16],
            rip: base + 0x1050,
        };
        let next = unwind_to_caller(module, &mem, base + 0x1050, &regs, 8)
            .unwrap()
            .unwrap();
        assert_eq!(next.gpr[3], 0x1122_3344_5566_7788, "rbx restored");
        assert_eq!(next.rip, 0x4000_1105, "return address popped");
        // rsp after POP_NONVOL rbx + pop retaddr: rsp2 + 8 + 8 = s1.
        assert_eq!(next.gpr[4], s1);
    }
}
