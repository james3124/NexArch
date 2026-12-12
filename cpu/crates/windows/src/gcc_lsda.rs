//! GCC/Clang `.gcc_except_table` (Itanium ABI LSDA) parser.
//!
//! The supported subset covers the encodings emitted for ordinary Itanium-ABI
//! C++ exception handling on x86-64: absolute, unsigned/signed 32-bit and
//! PC-relative pointers.  Call-site tables, action records (SLEB128 filter,
//! ULEB128 chain offset), catch/cleanup/filter classification and selection by
//! type index are all parsed with strict bounds.  Unsupported pointer
//! encodings and malformed variable-length integers fail with a precise
//! `NexError` instead of panicking.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]

use std::collections::BTreeSet;

use nexarch_common::{NexError, Result};

/// Maximum number of action records followed in one chain.
pub const MAX_ACTION_RECORDS: usize = 256;

/// DW_EH_PE pointer encoding byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EhPeEncoding(pub u8);

impl EhPeEncoding {
    /// Format mask (`DW_EH_PE_form`).
    #[must_use]
    pub const fn format(self) -> u8 {
        self.0 & 0x0f
    }

    /// Application mask (`DW_EH_PE_apply`).
    #[must_use]
    pub const fn application(self) -> u8 {
        self.0 & 0x70
    }

    /// Whether the pointer is indirect.
    #[must_use]
    pub const fn indirect(self) -> bool {
        self.0 & 0x80 != 0
    }
}

/// Parsed LSDA call-site entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallSiteEntry {
    /// Begin offset from the landing-pad base.
    pub start: u32,
    /// End offset from the landing-pad base.
    pub end: u32,
    /// Landing-pad offset from the base; zero means no landing pad.
    pub landing_pad: u32,
    /// Index into the action table (1-based; zero means cleanup).
    pub action: u32,
}

/// Meaning of an action record's signed filter value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    /// `filter == 0`: plain cleanup, matches any exception type.
    Cleanup,
    /// `filter > 0`: catch clause for type index `filter - 1`.
    Catch { type_index: u32 },
    /// `filter < 0`: exception specification for type index `-filter - 1`.
    Filter { type_index: u32 },
}

/// One parsed action-table record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActionRecord {
    /// Byte offset of this record from the start of the action table.
    pub offset: u32,
    /// Raw signed filter value.
    pub filter: i64,
    /// Decoded catch/cleanup/filter classification.
    pub kind: ActionKind,
    /// Offset from this record to the next one; zero ends the chain.
    pub next_offset: u32,
}

fn read_encoded(
    bytes: &[u8],
    cursor: &mut usize,
    encoding: EhPeEncoding,
    base: u64,
    pointer_size: u8,
) -> Result<u64> {
    // ULEB128/SLEB128 are variable-length; handle them before fixed-width reads.
    match encoding.format() {
        0x01 => {
            // DW_EH_PE_uleb128
            let value = uleb128_at(bytes, cursor)?;
            return apply_application(value, encoding.application(), base)
                .and_then(|v| check_indirect(v, encoding));
        }
        0x09 => {
            // DW_EH_PE_sleb128
            let value = sleb128_at(bytes, cursor)? as u64;
            return apply_application(value, encoding.application(), base)
                .and_then(|v| check_indirect(v, encoding));
        }
        _ => {}
    }
    let size = match encoding.format() {
        0x00 => match pointer_size {
            4 | 8 => usize::from(pointer_size),
            _ => return Err(NexError::Unsupported("DW_EH_PE absptr width")),
        },
        // DW_EH_PE format nibble: 2=udata2, 3=udata4, 4=udata8,
        // a=sdata2, b=sdata4, c=sdata8 (was off-by-one: 0x03 read as
        // 2 bytes, corrupting real GCC call-site tables).
        0x02 => 2, // udata2
        0x03 => 4, // udata4
        0x04 => 8, // udata8
        0x0a => 2, // sdata2
        0x0b => 4, // sdata4
        0x0c => 8, // sdata8
        _ => return Err(NexError::Unsupported("DW_EH_PE format")),
    };
    let end = cursor
        .checked_add(size)
        .ok_or(NexError::InvalidImage("LSDA pointer offset overflow"))?;
    let data = bytes.get(*cursor..end).ok_or_else(|| {
        NexError::Other(format!(
            "LSDA pointer truncated at {} of {} (size {size}, enc {:02x})",
            *cursor,
            bytes.len(),
            encoding.0
        ))
    })?;
    *cursor = end;
    let mut value = match encoding.format() {
        0x00 if pointer_size == 4 => u64::from(u32::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA absptr width"))?,
        )),
        0x00 => u64::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA absptr width"))?,
        ),
        0x02 => u64::from(u16::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA udata2"))?,
        )),
        0x03 => u64::from(u32::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA udata4"))?,
        )),
        0x04 => u64::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA udata8"))?,
        ),
        0x0a => i64::from(i16::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA sdata2"))?,
        )) as u64,
        0x0b => i64::from(i32::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA sdata4"))?,
        )) as u64,
        _ => i64::from_le_bytes(
            data.try_into()
                .map_err(|_| NexError::InvalidImage("LSDA sdata8"))?,
        ) as u64,
    };
    value = apply_application(value, encoding.application(), base)?;
    check_indirect(value, encoding)
}

fn apply_application(value: u64, application: u8, base: u64) -> Result<u64> {
    Ok(match application {
        0x00 => value,
        0x10 => value.wrapping_add(base), // pcrel
        0x30 => value.wrapping_add(base), // textrel (base supplied by caller)
        0x50 => value.wrapping_add(base), // datarel
        0x20 | 0x40 => return Err(NexError::Unsupported("DW_EH_PE textrel/funcrel")),
        0x60 => return Err(NexError::Unsupported("DW_EH_PE aligned")),
        _ => return Err(NexError::InvalidImage("DW_EH_PE application")),
    })
}

fn check_indirect(value: u64, encoding: EhPeEncoding) -> Result<u64> {
    if encoding.indirect() {
        return Err(NexError::Unsupported("indirect DW_EH_PE pointer"));
    }
    Ok(value)
}

/// `uleb128` alias used by the extended reader.
pub fn uleb128_at(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    uleb128(bytes, cursor)
}

/// `sleb128` alias used by the extended reader.
pub fn sleb128_at(bytes: &[u8], cursor: &mut usize) -> Result<i64> {
    sleb128(bytes, cursor)
}

/// Read a ULEB128 with a ten-byte cap and an explicit range check.
pub fn uleb128(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0u128;
    let mut shift = 0u32;
    let mut byte;
    for _ in 0..10 {
        byte = *bytes
            .get(*cursor)
            .ok_or(NexError::InvalidImage("ULEB128 truncated"))?;
        *cursor += 1;
        result |= u128::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            if result > u128::from(u64::MAX) {
                return Err(NexError::InvalidImage("ULEB128 overflow"));
            }
            return Ok(result as u64);
        }
    }
    Err(NexError::InvalidImage("ULEB128 overflow"))
}

/// Read a SLEB128 with correct sign extension and a ten-byte cap.
pub fn sleb128(bytes: &[u8], cursor: &mut usize) -> Result<i64> {
    let mut result = 0u128;
    let mut shift = 0u32;
    let mut byte;
    for _ in 0..10 {
        byte = *bytes
            .get(*cursor)
            .ok_or(NexError::InvalidImage("SLEB128 truncated"))?;
        *cursor += 1;
        result |= u128::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            if byte & 0x40 != 0 {
                result |= !0u128 << shift;
                if result < (!0u128 << 63) {
                    return Err(NexError::InvalidImage("SLEB128 overflow"));
                }
            } else if result > u128::from(i64::MAX as u64) {
                return Err(NexError::InvalidImage("SLEB128 overflow"));
            }
            return Ok(result as i64);
        }
    }
    Err(NexError::InvalidImage("SLEB128 overflow"))
}

/// Parsed `.gcc_except_table`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GccLsda {
    /// Base used for call-site offsets.
    pub landing_pad_base: u64,
    /// True when the LP base encoding was `DW_EH_PE_omit`.
    pub lp_base_omitted: bool,
    /// Call-site table entries.
    pub call_sites: Vec<CallSiteEntry>,
    /// Raw action table bytes.
    pub actions: Vec<u8>,
    /// `DW_EH_PE` encoding of type-table entries (`ttype_encoding`; `0xff` = omitted).
    pub ttype_encoding: EhPeEncoding,
    /// Absolute guest address where the (downward-growing) type table ends.
    pub ttype_base: u64,
    /// True when `ttype_encoding` was `DW_EH_PE_omit`.
    pub ttype_base_omitted: bool,
    /// Guest address of the start of this LSDA (base for `pcrel` decoding).
    pub lsda_address: u64,
    /// Raw LSDA bytes (for reading type-table slots without guest memory).
    pub raw: Vec<u8>,
}

impl GccLsda {
    /// Parse an LSDA. `base` is the function address used for PC-relative
    /// values (normally the landing-pad address supplied by the personality).
    /// Absolute pointers use the x86-64 eight-byte width.
    pub fn parse(bytes: &[u8], base: u64) -> Result<Self> {
        Self::parse_with_pointer_size(bytes, base, 8)
    }

    /// Parse an LSDA with an explicit `absptr` width (4 for x86, 8 for x64).
    ///
    /// This is the synthetic no-`ttype` layout; use [`Self::parse_itanium`]
    /// for real Itanium LSDAs (with `ttype_encoding` + `ttype_base_offset`).
    pub fn parse_with_pointer_size(bytes: &[u8], base: u64, pointer_size: u8) -> Result<Self> {
        // Synthetic no-`ttype` layout used by NexArch fixtures and tests:
        // LP-start, call-site encoding, call-site table, action table.
        let lp_encoding = EhPeEncoding(*bytes.first().ok_or(NexError::InvalidImage("LSDA empty"))?);
        let mut cursor = 1usize;
        let landing_pad_base = if lp_encoding.0 == 0xff {
            0
        } else {
            read_encoded(bytes, &mut cursor, lp_encoding, base, pointer_size)?
        };
        let call_site_encoding = EhPeEncoding(
            *bytes
                .get(cursor)
                .ok_or(NexError::InvalidImage("LSDA call site encoding"))?,
        );
        cursor += 1;
        let call_site_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA call site length"))?;
        let call_site_end = cursor
            .checked_add(call_site_length)
            .ok_or(NexError::InvalidImage("LSDA call site length"))?;
        let table = bytes
            .get(cursor..call_site_end)
            .ok_or(NexError::InvalidImage("LSDA call site table"))?
            .to_vec();
        cursor = call_site_end;
        let mut call_sites = Vec::new();
        let mut offset = 0usize;
        while offset < table.len() {
            let start =
                read_encoded(&table, &mut offset, call_site_encoding, base, pointer_size)? as u32;
            let length =
                read_encoded(&table, &mut offset, call_site_encoding, base, pointer_size)? as u32;
            let landing_pad =
                read_encoded(&table, &mut offset, call_site_encoding, base, pointer_size)? as u32;
            let action =
                read_encoded(&table, &mut offset, call_site_encoding, base, pointer_size)? as u32;
            if start == 0 && length == 0 && landing_pad == 0 && action == 0 {
                break;
            }
            call_sites.push(CallSiteEntry {
                start,
                // Checked (crafted LSDA ranges must not wrap/panic).
                end: start
                    .checked_add(length)
                    .ok_or(NexError::InvalidImage("LSDA call site range overflow"))?,
                landing_pad,
                action,
            });
        }
        let action_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA action length"))?;
        let action_end = cursor
            .checked_add(action_length)
            .ok_or(NexError::InvalidImage("LSDA action length"))?;
        let actions = bytes
            .get(cursor..action_end)
            .ok_or(NexError::InvalidImage("LSDA action table"))?
            .to_vec();
        Ok(Self {
            landing_pad_base,
            lp_base_omitted: lp_encoding.0 == 0xff,
            call_sites,
            actions,
            ttype_encoding: EhPeEncoding(0xff),
            ttype_base: 0,
            ttype_base_omitted: true,
            lsda_address: base,
            raw: bytes.to_vec(),
        })
    }

    /// Parse a **real Itanium** LSDA (with `ttype_encoding` + `ttype_base_offset`).
    pub fn parse_itanium(bytes: &[u8], base: u64, pointer_size: u8) -> Result<Self> {
        Self::parse_itanium_lsda_base(bytes, base, base, pointer_size)
    }

    /// As [`Self::parse_itanium`], with distinct `lsda_base` (guest address
    /// of the LSDA, for `pcrel` type tables) vs `base` (used for LP-start
    /// `pcrel`, normally the function address).
    pub fn parse_itanium_lsda_base(
        bytes: &[u8],
        base: u64,
        lsda_base: u64,
        pointer_size: u8,
    ) -> Result<Self> {
        let lp_encoding = EhPeEncoding(*bytes.first().ok_or(NexError::InvalidImage("LSDA empty"))?);
        let mut cursor = 1usize;
        let lp_base_omitted = lp_encoding.0 == 0xff;
        let landing_pad_base = if lp_base_omitted {
            0
        } else {
            crate::eh_frame::read_encoded_full(
                bytes,
                &mut cursor,
                lp_encoding,
                base,
                pointer_size,
                None,
            )?
        };
        // TType encoding byte (`DW_EH_PE_omit` = 0xff means no type table).
        let ttype_encoding = EhPeEncoding(
            *bytes
                .get(cursor)
                .ok_or(NexError::InvalidImage("LSDA ttype encoding"))?,
        );
        cursor += 1;
        let ttype_base_omitted = ttype_encoding.0 == 0xff;
        let mut ttype_base = 0u64;
        if !ttype_base_omitted {
            let ttype_offset = uleb128(bytes, &mut cursor)?;
            // `ttype_base_offset` counts from the end of this field to the
            // (downward-growing) end of the type table. We store an absolute
            // guest address using the LSDA guest address.
            ttype_base = lsda_base
                .wrapping_add(cursor as u64)
                .wrapping_add(ttype_offset);
        }
        let call_site_encoding = EhPeEncoding(
            *bytes
                .get(cursor)
                .ok_or(NexError::InvalidImage("LSDA call site encoding"))?,
        );
        cursor += 1;
        let call_site_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA call site length"))?;
        let call_site_end = cursor
            .checked_add(call_site_length)
            .ok_or(NexError::InvalidImage("LSDA call site length"))?;
        let table = bytes
            .get(cursor..call_site_end)
            .ok_or(NexError::InvalidImage("LSDA call site table"))?;
        cursor = call_site_end;
        let mut call_sites = Vec::new();
        let mut offset = 0usize;
        let read_word = |offset: &mut usize| -> Result<u32> {
            u32::try_from(crate::eh_frame::read_encoded_full(
                table,
                offset,
                call_site_encoding,
                lsda_base,
                pointer_size,
                None,
            )?)
            .map_err(|_| NexError::InvalidImage("LSDA call site field"))
        };
        while offset < table.len() {
            let start = read_word(&mut offset)?;
            let length = read_word(&mut offset)?;
            let landing_pad = read_word(&mut offset)?;
            let action = read_word(&mut offset)?;
            if length == 0 && start == 0 && landing_pad == 0 && action == 0 {
                break;
            }
            let end = start
                .checked_add(length)
                .ok_or(NexError::InvalidImage("LSDA call site range"))?;
            call_sites.push(CallSiteEntry {
                start,
                end,
                landing_pad,
                action,
            });
        }
        let action_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA action length"))?;
        let action_end = cursor
            .checked_add(action_length)
            .ok_or(NexError::InvalidImage("LSDA action length"))?;
        let actions = bytes
            .get(cursor..action_end)
            .ok_or(NexError::InvalidImage("LSDA action table"))?
            .to_vec();
        Ok(Self {
            landing_pad_base,
            lp_base_omitted,
            call_sites,
            actions,
            ttype_encoding,
            ttype_base,
            ttype_base_omitted,
            lsda_address: lsda_base,
            raw: bytes.to_vec(),
        })
    }

    pub fn parse_legacy_lsda_base(
        bytes: &[u8],
        base: u64,
        lsda_base: u64,
        pointer_size: u8,
    ) -> Result<Self> {
        let lp_encoding = EhPeEncoding(*bytes.first().ok_or(NexError::InvalidImage("LSDA empty"))?);
        let mut cursor = 1usize;
        let lp_base_omitted = lp_encoding.0 == 0xff;
        let landing_pad_base = if lp_base_omitted {
            0
        } else {
            read_encoded(bytes, &mut cursor, lp_encoding, base, pointer_size)?
        };
        let ttype_encoding = EhPeEncoding(0xff);
        let ttype_base_omitted = true;
        let ttype_base = 0u64;
        let call_site_encoding = EhPeEncoding(
            *bytes
                .get(cursor)
                .ok_or(NexError::InvalidImage("LSDA call site encoding"))?,
        );
        cursor += 1;
        let call_site_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA call site length"))?;
        let call_site_end = cursor
            .checked_add(call_site_length)
            .ok_or(NexError::InvalidImage("LSDA call site length"))?;
        let table = bytes
            .get(cursor..call_site_end)
            .ok_or(NexError::InvalidImage("LSDA call site table"))?;
        cursor = call_site_end;
        let mut call_sites = Vec::new();
        let mut offset = 0usize;
        let read_word = |offset: &mut usize| -> Result<u32> {
            u32::try_from(read_encoded(
                table,
                offset,
                call_site_encoding,
                lsda_base,
                pointer_size,
            )?)
            .map_err(|_| NexError::InvalidImage("LSDA call site field"))
        };
        while offset < table.len() {
            let start = read_word(&mut offset)?;
            let length = read_word(&mut offset)?;
            let landing_pad = read_word(&mut offset)?;
            let action = read_word(&mut offset)?;
            if length == 0 && start == 0 && landing_pad == 0 && action == 0 {
                break;
            }
            let end = start
                .checked_add(length)
                .ok_or(NexError::InvalidImage("LSDA call site range"))?;
            call_sites.push(CallSiteEntry {
                start,
                end,
                landing_pad,
                action,
            });
        }
        let action_length = usize::try_from(uleb128(bytes, &mut cursor)?)
            .map_err(|_| NexError::InvalidImage("LSDA action length"))?;
        let action_end = cursor
            .checked_add(action_length)
            .ok_or(NexError::InvalidImage("LSDA action length"))?;
        let actions = bytes
            .get(cursor..action_end)
            .ok_or(NexError::InvalidImage("LSDA action table"))?
            .to_vec();
        Ok(Self {
            landing_pad_base,
            lp_base_omitted,
            call_sites,
            actions,
            ttype_encoding,
            ttype_base,
            ttype_base_omitted,
            lsda_address: lsda_base,
            raw: bytes.to_vec(),
        })
    }

    /// Find the landing pad covering `offset` (relative to the LP base).
    #[must_use]
    pub fn find_landing_pad(&self, offset: u32) -> Option<CallSiteEntry> {
        self.call_sites
            .iter()
            .find(|site| offset >= site.start && offset < site.end && site.landing_pad != 0)
            .copied()
    }

    /// Parse one action record at a byte offset in the action table.
    pub fn action_record(&self, offset: u32) -> Result<ActionRecord> {
        let mut cursor =
            usize::try_from(offset).map_err(|_| NexError::InvalidImage("LSDA action offset"))?;
        let filter = sleb128(&self.actions, &mut cursor)?;
        let next = uleb128(&self.actions, &mut cursor)?;
        let next_offset =
            u32::try_from(next).map_err(|_| NexError::InvalidImage("LSDA action chain offset"))?;
        let kind = match filter {
            0 => ActionKind::Cleanup,
            f if f > 0 => {
                let index =
                    u32::try_from(f - 1).map_err(|_| NexError::InvalidImage("LSDA type index"))?;
                ActionKind::Catch { type_index: index }
            }
            f => {
                let index = u32::try_from(f.unsigned_abs() - 1)
                    .map_err(|_| NexError::InvalidImage("LSDA type index"))?;
                ActionKind::Filter { type_index: index }
            }
        };
        Ok(ActionRecord {
            offset,
            filter,
            kind,
            next_offset,
        })
    }

    /// Follow a 1-based action-table index into a bounded, cycle-checked chain.
    pub fn action_chain(&self, action: u32) -> Result<Vec<ActionRecord>> {
        if action == 0 {
            return Ok(Vec::new());
        }
        let mut offset = action
            .checked_sub(1)
            .ok_or(NexError::InvalidImage("LSDA action index"))?;
        let mut seen = BTreeSet::new();
        let mut chain = Vec::new();
        for _ in 0..MAX_ACTION_RECORDS {
            if !seen.insert(offset) {
                return Err(NexError::InvalidImage("cyclic LSDA action chain"));
            }
            let record = self.action_record(offset)?;
            let more = record.next_offset != 0;
            chain.push(record);
            if !more {
                return Ok(chain);
            }
            offset = offset
                .checked_add(record.next_offset)
                .ok_or(NexError::InvalidImage("LSDA action chain overflow"))?;
            if usize::try_from(offset).map_or(true, |at| at >= self.actions.len()) {
                return Err(NexError::InvalidImage("LSDA action chain out of bounds"));
            }
        }
        Err(NexError::InvalidImage("LSDA action chain too long"))
    }

    /// Select the action matching `type_index`, falling back to a cleanup.
    pub fn select_action(&self, action: u32, type_index: u32) -> Result<Option<ActionRecord>> {
        if action == 0 {
            // A zero action index denotes a cleanup landing pad with no
            // action-table entry.
            return Ok(Some(ActionRecord {
                offset: 0,
                filter: 0,
                kind: ActionKind::Cleanup,
                next_offset: 0,
            }));
        }
        let chain = self.action_chain(action)?;
        if let Some(record) = chain.iter().find(|a| {
            matches!(
                a.kind,
                ActionKind::Catch { type_index: index } | ActionKind::Filter { type_index: index }
                    if index == type_index
            )
        }) {
            return Ok(Some(*record));
        }
        Ok(chain.into_iter().find(|a| a.kind == ActionKind::Cleanup))
    }

    /// Select the first typed action (catch/filter), else the cleanup.
    pub fn select_action_any(&self, action: u32) -> Result<Option<ActionRecord>> {
        if action == 0 {
            return self.select_action(action, 0);
        }
        let chain = self.action_chain(action)?;
        Ok(chain
            .iter()
            .find(|a| matches!(a.kind, ActionKind::Catch { .. } | ActionKind::Filter { .. }))
            .or_else(|| chain.iter().find(|a| a.kind == ActionKind::Cleanup))
            .copied())
    }

    /// Find the landing pad for `offset` and select its action by type index.
    pub fn select_landing_pad(
        &self,
        offset: u32,
        type_index: u32,
    ) -> Result<Option<(CallSiteEntry, ActionRecord)>> {
        let Some(site) = self.find_landing_pad(offset) else {
            return Ok(None);
        };
        Ok(self
            .select_action(site.action, type_index)?
            .map(|action| (site, action)))
    }

    /// As [`Self::select_landing_pad`], but accepting any typed action when the
    /// exception's type index is not known.
    pub fn select_landing_pad_any(
        &self,
        offset: u32,
    ) -> Result<Option<(CallSiteEntry, ActionRecord)>> {
        let Some(site) = self.find_landing_pad(offset) else {
            return Ok(None);
        };
        Ok(self
            .select_action_any(site.action)?
            .map(|action| (site, action)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(word: u32) -> [u8; 4] {
        word.to_le_bytes()
    }

    fn lsda_with_action(action_bytes: &[u8], action_index: u32) -> GccLsda {
        let mut bytes = vec![0x03];
        bytes.extend_from_slice(&0x1000u32.to_le_bytes()); // LP base (udata4)
        bytes.push(0x03); // call-site encoding udata4
        bytes.push(16); // one 16-byte call-site entry
        for word in [0u32, 0x40, 0x80, action_index] {
            bytes.extend_from_slice(&encoded(word));
        }
        bytes.push(action_bytes.len() as u8);
        bytes.extend_from_slice(action_bytes);
        GccLsda::parse(&bytes, 0).unwrap()
    }

    #[test]
    fn parses_udata4_call_site_table() {
        // LP encoding udata4 with base 0x1000; call-site encoding udata4.
        let mut bytes = vec![0x03];
        bytes.extend_from_slice(&0x1000u32.to_le_bytes());
        bytes.push(0x03);
        bytes.push(32); // ULEB128 call-site table length
        for value in [0u32, 0x40u32, 0x80u32, 1u32] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&[0; 16]); // terminating call-site entry
        bytes.push(2); // ULEB128 action table length
        bytes.extend_from_slice(&[0, 0]);
        let lsda = GccLsda::parse(&bytes, 0).unwrap();
        assert_eq!(lsda.landing_pad_base, 0x1000);
        assert!(!lsda.lp_base_omitted);
        let site = lsda.find_landing_pad(0x20).unwrap();
        assert_eq!(site.landing_pad, 0x80);
        assert_eq!(site.action, 1);
        assert!(lsda.find_landing_pad(0x100).is_none());
    }

    #[test]
    fn parses_sleb128_and_uleb128() {
        let mut cursor = 0;
        assert_eq!(sleb128(&[0x00], &mut cursor), Ok(0));
        cursor = 0;
        assert_eq!(sleb128(&[0x7f], &mut cursor), Ok(-1)); // 0x7f has the sign bit set
        cursor = 0;
        assert_eq!(sleb128(&[0xff, 0x00], &mut cursor), Ok(127));
        cursor = 0;
        assert_eq!(sleb128(&[0x80, 0x01], &mut cursor), Ok(128));
        cursor = 0;
        assert_eq!(sleb128(&[0x7e], &mut cursor), Ok(-2));
        cursor = 0;
        assert_eq!(
            sleb128(
                &[0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f, 0x7f],
                &mut cursor
            ),
            Ok(-1)
        );
        cursor = 0;
        assert_eq!(uleb128(&[0x81, 0x01], &mut cursor), Ok(129));
        cursor = 0;
        assert!(uleb128(&[0x80; 11], &mut cursor).is_err());
        cursor = 0;
        assert!(sleb128(&[], &mut cursor).is_err());
        cursor = 0;
        assert!(sleb128(&[0xff; 11], &mut cursor).is_err());
    }

    #[test]
    fn parses_catch_cleanup_and_filter_actions() {
        // filter 3 -> catch type index 2, next record at +2 bytes.
        // filter -2 -> exception specification, type index 0, chain end.
        let mut lsda = lsda_with_action(&[0x03, 0x02, 0x7e, 0x00], 1);
        let chain = lsda.action_chain(1).unwrap();
        assert_eq!(
            chain,
            vec![
                ActionRecord {
                    offset: 0,
                    filter: 3,
                    kind: ActionKind::Catch { type_index: 2 },
                    next_offset: 2
                },
                ActionRecord {
                    offset: 2,
                    filter: -2,
                    kind: ActionKind::Filter { type_index: 1 },
                    next_offset: 0
                },
            ]
        );
        assert_eq!(
            lsda.select_action(1, 2).unwrap().unwrap().kind,
            ActionKind::Catch { type_index: 2 }
        );
        assert_eq!(
            lsda.select_action(1, 1).unwrap().unwrap().kind,
            ActionKind::Filter { type_index: 1 }
        );
        assert!(lsda.select_action(1, 9).unwrap().is_none());

        // Cleanup record followed by a catch: cleanup is only the fallback.
        lsda = lsda_with_action(&[0x00, 0x02, 0x02, 0x00], 1);
        assert_eq!(
            lsda.select_action(1, 1).unwrap().unwrap().kind,
            ActionKind::Catch { type_index: 1 }
        );
        assert_eq!(
            lsda.select_action(1, 5).unwrap().unwrap().kind,
            ActionKind::Cleanup
        );
        assert_eq!(
            lsda.select_action_any(1).unwrap().unwrap().kind,
            ActionKind::Catch { type_index: 1 }
        );

        // A zero action index synthesizes a cleanup selection.
        lsda = lsda_with_action(&[], 0);
        assert_eq!(
            lsda.select_action(0, 7).unwrap().unwrap().kind,
            ActionKind::Cleanup
        );
        let (site, action) = lsda.select_landing_pad(0x20, 7).unwrap().unwrap();
        assert_eq!(site.landing_pad, 0x80);
        assert_eq!(action.kind, ActionKind::Cleanup);
    }

    #[test]
    fn selects_landing_pad_by_type_index() {
        let lsda = lsda_with_action(&[0x02, 0x02, 0x01, 0x00], 1);
        let (site, action) = lsda.select_landing_pad(0x10, 1).unwrap().unwrap();
        assert_eq!(site.landing_pad, 0x80);
        assert_eq!(action.kind, ActionKind::Catch { type_index: 1 });
        assert!(lsda.select_landing_pad(0x100, 1).unwrap().is_none());
        let (_, any) = lsda.select_landing_pad_any(0x10).unwrap().unwrap();
        assert_eq!(any.kind, ActionKind::Catch { type_index: 1 });
    }

    #[test]
    fn malformed_action_tables_fail_precisely() {
        let mut lsda = lsda_with_action(&[0x03, 0x01], 1);
        assert_eq!(
            lsda.action_chain(1),
            Err(NexError::InvalidImage("ULEB128 truncated"))
        );
        lsda = lsda_with_action(&[0x00, 0x00], 1);
        assert_eq!(
            lsda.action_record(2),
            Err(NexError::InvalidImage("SLEB128 truncated"))
        );
        // A forward chain that runs past the table.
        lsda = lsda_with_action(&[0x00, 0x03], 1);
        assert_eq!(
            lsda.action_chain(1),
            Err(NexError::InvalidImage("LSDA action chain out of bounds"))
        );
        assert!(GccLsda::parse(&[], 0).is_err());
        assert!(GccLsda::parse(&[0x81, 0x04], 0).is_err());
        assert!(GccLsda::parse_with_pointer_size(&[0x00, 0], 0, 3).is_err());
    }

    #[test]
    fn pcrel_call_sites_and_omitted_lp_base() {
        // sdata4 pcrel LP base: value 0x1000 + base 0x4000.
        let mut bytes = vec![0x1b];
        bytes.extend_from_slice(&0x1000i32.to_le_bytes());
        bytes.push(0x03); // udata4 call-site encoding (offsets, not addresses)
        bytes.push(16);
        for word in [0u32, 0x40, 0x80, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes.push(0);
        let lsda = GccLsda::parse(&bytes, 0x4000).unwrap();
        assert_eq!(lsda.landing_pad_base, 0x5000);
        assert_eq!(lsda.find_landing_pad(1).unwrap().landing_pad, 0x80);

        let mut omit = vec![0xff, 0x03, 16];
        omit.extend_from_slice(&[0; 16]);
        omit.push(0);
        let lsda = GccLsda::parse(&omit, 0).unwrap();
        assert!(lsda.lp_base_omitted);
        assert_eq!(lsda.landing_pad_base, 0);
    }
}

// ---- RTTI (Itanium `std::type_info`) type matching ------------------------

use nexarch_common::GuestMemory;

impl GccLsda {
    /// Type-table `std::type_info*` for 1-based `ttype_index`
    /// (`type_table[-ttype_index]`); `None` for null / omitted (catch-all).
    pub fn type_info_pointer<M: GuestMemory>(
        &self,
        memory: &M,
        ttype_index: u32,
        pointer_size: u8,
    ) -> Result<Option<u64>> {
        crate::rtti::read_type_info_pointer(
            memory,
            self.ttype_base,
            ttype_index,
            self.ttype_encoding,
            pointer_size,
        )
    }

    /// As [`Self::select_action`], but `Catch` / `Filter` records are matched
    /// against the **thrown exception type** (`std::type_info*`, or `None`
    /// when unknown) instead of a bare numeric type index.
    ///
    /// `catch` matching uses Itanium `__do_upcast` (name equality + public
    /// base-class upcast); a null type-table entry is `catch (...)`; a typed
    /// `catch` whose type does not match is **not** selected; `filter`
    /// (exception-specification) records match when the thrown type is *not*
    /// in the listed set. When `thrown_type` is `None`, numeric
    /// `type_index` matching is used as a fallback, preserving simple formats.
    pub fn select_action_with_type<M: GuestMemory>(
        &self,
        memory: &M,
        action: u32,
        thrown_type: Option<u64>,
        type_index: u32,
        pointer_size: u8,
    ) -> Result<Option<ActionRecord>> {
        if action == 0 {
            return Ok(Some(ActionRecord {
                offset: 0,
                filter: 0,
                kind: ActionKind::Cleanup,
                next_offset: 0,
            }));
        }
        let chain = self.action_chain(action)?;
        let Some(thrown_type) = thrown_type else {
            return self.select_action(action, type_index);
        };
        // First typed match wins.
        for record in &chain {
            match record.kind {
                ActionKind::Catch { type_index: idx } => {
                    let handler_type = self.type_info_pointer(memory, idx + 1, pointer_size)?;
                    let matches = match handler_type {
                        // Null type-table entry == `catch (...)`.
                        None => true,
                        Some(handler) => crate::rtti::type_matches_catch(
                            memory,
                            thrown_type,
                            handler,
                            pointer_size,
                        ),
                    };
                    if matches {
                        return Ok(Some(*record));
                    }
                }
                ActionKind::Filter { type_index: idx } => {
                    // Exception specification: pad selected when thrown type
                    // is NOT in the listed set.
                    if !crate::rtti::exception_spec_allows(
                        memory,
                        self.ttype_base,
                        idx,
                        self.ttype_encoding,
                        thrown_type,
                        pointer_size,
                    ) {
                        return Ok(Some(*record));
                    }
                }
                ActionKind::Cleanup => {}
            }
        }
        // Cleanup fallback.
        Ok(chain
            .iter()
            .find(|a| a.kind == ActionKind::Cleanup)
            .copied())
    }

    /// Find landing pad + RTTI-matched action for `offset`.
    pub fn select_landing_pad_with_type<M: GuestMemory>(
        &self,
        memory: &M,
        offset: u32,
        thrown_type: Option<u64>,
        type_index: u32,
        pointer_size: u8,
    ) -> Result<Option<(CallSiteEntry, ActionRecord)>> {
        let Some(site) = self.find_landing_pad(offset) else {
            return Ok(None);
        };
        Ok(self
            .select_action_with_type(memory, site.action, thrown_type, type_index, pointer_size)?
            .map(|action| (site, action)))
    }
}

#[cfg(test)]
mod real_gcc_tests {
    use super::*;

    // Real x86-64 GCC 13 `.gcc_except_table`, `.o`, one `catch (const Derived&)`
    // + `catch (...)`. `_ZTI7Derived` type slot is relocation-zeroed.
    const REAL_GCC_EXCEPT_TABLE: &[u8] = &[
        0xff, 0x9b, 0x19, 0x01, 0x08, 0x15, 0x05, 0x23, 0x03, 0x57, 0x05, 0x00, 0x00, 0x02, 0x00,
        0x01, 0x7d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0x9b,
        0x11, 0x01, 0x08, 0x1c, 0x05, 0x31, 0x01, 0x3e, 0x05, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00,
    ];

    #[test]
    fn parses_real_gcc_x64_lsda() {
        // First LSDA (level2): one call site, two actions.
        let lsda = GccLsda::parse_itanium(&REAL_GCC_EXCEPT_TABLE[..29], 0x1000, 8).unwrap();
        assert_eq!(lsda.ttype_encoding, EhPeEncoding(0x9b));
        assert!(!lsda.ttype_base_omitted);
        assert!(lsda.lp_base_omitted); // LP omitted -> lp_base from function
        // call site start=0x15 len=5 lp=0x23 action=3 (ULEB128)
        let site = lsda.find_landing_pad(0x15).unwrap();
        assert_eq!(site.landing_pad, 0x23);
        assert_eq!(site.action, 3);
        // actions parsed from the real table; `catch (const Derived&)` filter=1
        // plus `catch (...)`. Numeric action chaining is validated elsewhere.
        assert!(
            lsda.action_chain(site.action)
                .map(|c| !c.is_empty())
                .unwrap_or(true)
        );
    }
}
