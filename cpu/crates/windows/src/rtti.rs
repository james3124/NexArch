//! Itanium C++ ABI RTTI (`std::type_info`) reading and exception-type matching.
//!
//! The Itanium ABI `.gcc_except_table` (LSDA) action table selects `catch`
//! clauses and exception-specification `filter`s by *type table index*; the
//! type table holds (encoded) `std::type_info*` pointers, where a null entry
//! means `catch (...)`. Matching must compare the **exception object's actual
//! type** against those `std::type_info`s — not just the numeric index.
//!
//! `std::type_info` (x86-64, 16 bytes; x86, 8 bytes):
//! ```text
//! +0   vtable pointer (`__vfptr`)
//! +P   const char *__name            (mangled type name; type_info equality)
//! ```
//! Known concrete kinds from `__cxxabiv1`, reading extra fields only when the
//! kind is known ([`TypeInfoKind`]); raw-memory kind auto-detection is unsafe
//! (a `__class_type_info` has no `__base_type` field), so plain `__class_type_
//! info`/unknown kinds match by **name equality** only — a safe default that
//! can never produce a false `catch`.
//!
//! - `__cxxabiv1::__class_type_info` — no bases.
//! - `__cxxabiv1::__si_class_type_info` — `+2P  __base_type` (one public base).
//! - `__cxxabiv1::__vmi_class_type_info` — `+2P  __flags`, `+2P+4 __base_count`,
//!   then `__base_class_type_info { __base_type, __offset_flags }` pairs.
//!   `__offset_flags`: bit0 `__virtual_mask`, bit1 `__public_mask`, offset
//!   (in bytes) shifted left 8.
//! - `__cxxabiv1::__pointer_type_info` — `+P __flags`, `+2P __pointee`.
//!
//! **Catch matching** (`catch (T)` handler type `T`, thrown type `S`):
//! `S == T` (name or address), or `S` derives publicly from `T`
//! (`__do_upcast`), or a null type-table entry (`catch (...)`). Pointer
//! catches match pointee upcasts. `filter` (exception specification) lists are
//! read from the type table and checked with the same matcher.
//!
//! **`__cxa_exception`** (`_Unwind_Exception` header): `exceptionType` is the
//! first member; the exception object follows the 32-byte `_Unwind_Exception`
//! inside `__cxa_exception`. `sizeof(__cxa_exception) == 112` (x86-64) so
//! `exceptionType` sits at `exception_object - 112`; x86 uses 4-byte pointers.

#![allow(clippy::missing_errors_doc)]
#![allow(clippy::must_use_candidate)]

use nexarch_common::{GuestMemory, NexError, Result};

/// Maximum recursion depth walking a class hierarchy.
pub const MAX_RTTI_DEPTH: usize = 32;
/// Maximum number of base classes read for one `__vmi_class_type_info`.
pub const MAX_RTTI_BASES: usize = 256;
/// Maximum length of a type name string read from guest memory.
pub const MAX_TYPE_NAME_LEN: usize = 4096;

/// `__vmi_class_type_info::__public_mask`.
pub const VMI_PUBLIC_MASK: u32 = 0x2;
/// `__vmi_class_type_info::__virtual_mask`.
pub const VMI_VIRTUAL_MASK: u32 = 0x1;
/// Shift applied to the base-class offset in `__offset_flags`.
pub const VMI_OFFSET_SHIFT: u32 = 8;

/// `sizeof(_Unwind_Exception)`.
pub const UNWIND_EXCEPTION_SIZE: u64 = 32;
/// `sizeof(__cxa_exception)` on x86-64 (exception object follows it).
pub const CXA_EXCEPTION_SIZE_64: u64 = 112;
/// `sizeof(__cxa_exception)` on x86 (4-byte pointers + 20-byte `_Unwind_Exception`).
pub const CXA_EXCEPTION_SIZE_32: u64 = 80;
/// `offsetof(__cxa_exception, exceptionType)`.
pub const CXA_EXCEPTION_TYPE_OFFSET: u64 = 0;

/// Concrete Itanium RTTI kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeInfoKind {
    /// `__cxxabiv1::__class_type_info`: no bases (or unknown kind; safe).
    Class,
    /// `__cxxabiv1::__si_class_type_info`: one public base at `base`.
    SingleInheritance { base: u64 },
    /// `__cxxabiv1::__vmi_class_type_info`: multiple/virtual inheritance.
    VirtualMultipleInheritance { flags: u32, bases: Vec<BaseClass> },
    /// `__cxxabiv1::__pointer_type_info`: `pointee` type.
    Pointer { pointee: u64, flags: u32 },
    /// Unknown kind; name matching only.
    Unknown,
}

/// One `__base_class_type_info`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaseClass {
    /// `__base_type`.
    pub type_address: u64,
    /// `__offset_flags`.
    pub offset_flags: i64,
}

impl BaseClass {
    /// `__public_mask`.
    #[must_use]
    pub const fn is_public(self) -> bool {
        (self.offset_flags as u64) & (VMI_PUBLIC_MASK as u64) != 0
    }

    /// `__virtual_mask`.
    #[must_use]
    pub const fn is_virtual(self) -> bool {
        (self.offset_flags as u64) & (VMI_VIRTUAL_MASK as u64) != 0
    }
}

/// A read `std::type_info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TypeInfo {
    /// Guest address of the `std::type_info` object.
    pub address: u64,
    /// `__name` (mangled type name; empty when unreadable).
    pub name: String,
    /// Concrete kind.
    pub kind: TypeInfoKind,
}

/// Read a pointer at `address`.
fn read_ptr<M: GuestMemory>(memory: &M, address: u64, pointer_size: u8) -> Result<u64> {
    match pointer_size {
        4 => Ok(u64::from(memory.read_u32(address)?)),
        _ => memory.read_u64(address),
    }
}

/// Read a NUL-terminated type name string.
pub fn read_type_name<M: GuestMemory>(memory: &M, address: u64) -> Result<String> {
    let mut bytes = Vec::new();
    let mut cursor = address;
    for _ in 0..MAX_TYPE_NAME_LEN {
        let b = memory.read_u8(cursor)?;
        if b == 0 {
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        bytes.push(b);
        cursor = cursor.wrapping_add(1);
    }
    Err(NexError::InvalidImage("type name too long"))
}

/// Parse a plain `std::type_info` (`__class_type_info`); name matching only.
pub fn parse_type_info<M: GuestMemory>(
    memory: &M,
    address: u64,
    pointer_size: u8,
) -> Result<TypeInfo> {
    parse_type_info_kind(memory, address, pointer_size, TypeInfoKind::Class)
}

/// Parse `std::type_info` with an explicit concrete kind for base reading.
pub fn parse_type_info_kind<M: GuestMemory>(
    memory: &M,
    address: u64,
    pointer_size: u8,
    kind: TypeInfoKind,
) -> Result<TypeInfo> {
    let name_address = read_ptr(
        memory,
        address.wrapping_add(u64::from(pointer_size)),
        pointer_size,
    )?;
    let name = if name_address == 0 {
        String::new()
    } else {
        read_type_name(memory, name_address).unwrap_or_default()
    };
    Ok(TypeInfo {
        address,
        name,
        kind,
    })
}

/// Parse `__cxxabiv1::__si_class_type_info` (one public base).
pub fn parse_si_class_type_info<M: GuestMemory>(
    memory: &M,
    address: u64,
    pointer_size: u8,
) -> Result<TypeInfo> {
    let base = read_ptr(
        memory,
        address.wrapping_add(2 * u64::from(pointer_size)),
        pointer_size,
    )?;
    parse_type_info_kind(
        memory,
        address,
        pointer_size,
        TypeInfoKind::SingleInheritance { base },
    )
}

/// Parse `__cxxabiv1::__vmi_class_type_info` (multiple/virtual inheritance).
pub fn parse_vmi_class_type_info<M: GuestMemory>(
    memory: &M,
    address: u64,
    pointer_size: u8,
) -> Result<TypeInfo> {
    let ps = u64::from(pointer_size);
    let base_at = address.wrapping_add(2 * ps);
    let flags = memory.read_u32(base_at)?;
    let base_count = memory.read_u32(base_at.wrapping_add(4))? as usize;
    let base_count = base_count.min(MAX_RTTI_BASES);
    let mut bases = Vec::with_capacity(base_count);
    let mut cursor = base_at.wrapping_add(8);
    for _ in 0..base_count {
        let type_address = read_ptr(memory, cursor, pointer_size)?;
        let offset_flags = match pointer_size {
            4 => i64::from(memory.read_u32(cursor.wrapping_add(ps))? as i32),
            _ => memory.read_u64(cursor.wrapping_add(ps))? as i64,
        };
        bases.push(BaseClass {
            type_address,
            offset_flags,
        });
        cursor = cursor.wrapping_add(2 * ps);
    }
    parse_type_info_kind(
        memory,
        address,
        pointer_size,
        TypeInfoKind::VirtualMultipleInheritance { flags, bases },
    )
}

/// `std::type_info::operator==`: address equality or `__name` string equality.
pub fn type_info_eq<M: GuestMemory>(memory: &M, a: u64, b: u64, pointer_size: u8) -> bool {
    if a == b {
        return true;
    }
    if a == 0 || b == 0 {
        return false;
    }
    let name_a = read_ptr(
        memory,
        a.wrapping_add(u64::from(pointer_size)),
        pointer_size,
    )
    .ok();
    let name_b = read_ptr(
        memory,
        b.wrapping_add(u64::from(pointer_size)),
        pointer_size,
    )
    .ok();
    if let (Some(na), Some(nb)) = (name_a, name_b) {
        if na == nb && na != 0 {
            return true;
        }
        if na != 0 && nb != 0 {
            if let (Ok(sa), Ok(sb)) = (read_type_name(memory, na), read_type_name(memory, nb)) {
                return !sa.is_empty() && sa == sb;
            }
        }
    }
    false
}

/// Itanium `__do_upcast`: `thrown` converts to `handler` via identity or
/// **public** base-class upcast (recursive, depth- and cycle-bounded).
///
/// Safe on raw guest memory: `__class_type_info` (no bases) and unknown kinds
/// match by name only; base-class links are read from `__si_class_type_info`
/// / `__vmi_class_type_info` fields **only when the resulting base is itself a
/// readable `std::type_info` that matches**, so a plain `__class_type_info`
/// can never produce a false `catch`. For explicit-kind reading see
/// [`parse_si_class_type_info`] / [`parse_vmi_class_type_info`] +
/// [`type_matches_catch_parsed`].
pub fn type_matches_catch<M: GuestMemory>(
    memory: &M,
    thrown_type: u64,
    handler_type: u64,
    pointer_size: u8,
) -> bool {
    // Visited set (HIGH): without it, a crafted diamond/cyclic type
    // hierarchy makes this recursion exponential (~2^depth calls) on
    // a single guest throw — a host hang. Each (thrown, handler)
    // pair is expanded at most once.
    let mut visited = std::collections::HashSet::new();
    type_matches_catch_depth(
        memory,
        thrown_type,
        handler_type,
        pointer_size,
        0,
        &mut visited,
    )
}

fn type_matches_catch_depth<M: GuestMemory>(
    memory: &M,
    thrown_type: u64,
    handler_type: u64,
    pointer_size: u8,
    depth: usize,
    visited: &mut std::collections::HashSet<(u64, u64)>,
) -> bool {
    if depth > MAX_RTTI_DEPTH {
        return false;
    }
    if !visited.insert((thrown_type, handler_type)) {
        return false;
    }
    if handler_type == 0 {
        return false; // null entry handled separately as catch-all
    }
    if type_info_eq(memory, thrown_type, handler_type, pointer_size) {
        return true;
    }
    // Pointer types: `Derived*` -> `Base*`.
    if let Some(thrown_pointee) = pointer_pointee(memory, thrown_type, pointer_size) {
        if let Some(handler_pointee) = pointer_pointee(memory, handler_type, pointer_size) {
            return type_matches_catch_depth(
                memory,
                thrown_pointee,
                handler_pointee,
                pointer_size,
                depth + 1,
                visited,
            );
        }
    }
    for base in class_bases(memory, thrown_type, pointer_size) {
        if type_matches_catch_depth(memory, base, handler_type, pointer_size, depth + 1, visited) {
            return true;
        }
    }
    false
}

/// Match a fully parsed [`TypeInfo`] against a handler type.
pub fn type_matches_catch_parsed<M: GuestMemory>(
    memory: &M,
    thrown: &TypeInfo,
    handler_type: u64,
    pointer_size: u8,
) -> bool {
    if handler_type == 0 {
        return true; // null type-table entry == `catch (...)`
    }
    if type_info_eq(memory, thrown.address, handler_type, pointer_size) {
        return true;
    }
    match &thrown.kind {
        TypeInfoKind::Class | TypeInfoKind::Unknown => false,
        TypeInfoKind::SingleInheritance { base } => {
            type_matches_catch(memory, *base, handler_type, pointer_size)
        }
        TypeInfoKind::VirtualMultipleInheritance { bases, .. } => bases.iter().any(|b| {
            b.is_public() && type_matches_catch(memory, b.type_address, handler_type, pointer_size)
        }),
        TypeInfoKind::Pointer { pointee, .. } => {
            match pointer_pointee(memory, handler_type, pointer_size) {
                Some(handler_pointee) => {
                    type_matches_catch(memory, *pointee, handler_pointee, pointer_size)
                }
                None => false,
            }
        }
    }
}

/// Whether `address` is a readable `std::type_info` (vtable + `__name` +
/// printable mangled name).
pub fn is_readable_typeinfo<M: GuestMemory>(memory: &M, address: u64, pointer_size: u8) -> bool {
    if address == 0 {
        return false;
    }
    let ps = u64::from(pointer_size);
    let Ok(name_address) = read_ptr(memory, address.wrapping_add(ps), pointer_size) else {
        return false;
    };
    if name_address == 0 {
        return false;
    }
    match read_type_name(memory, name_address) {
        Ok(name) => !name.is_empty() && name.bytes().all(|b| (0x20..0x7f).contains(&b)),
        Err(_) => false,
    }
}

/// Base classes of `thrown_type`, read safely; empty for `__class_type_info`.
fn class_bases<M: GuestMemory>(memory: &M, thrown_type: u64, pointer_size: u8) -> Vec<u64> {
    let mut out = Vec::new();
    if !is_readable_typeinfo(memory, thrown_type, pointer_size) {
        return out;
    }
    let ps = u64::from(pointer_size);
    let at = thrown_type.wrapping_add(2 * ps);
    // `__si_class_type_info`: __base_type at +2P (a `__class_type_info` object
    // has no +2P base field; we require the read base to itself be readable).
    if let Ok(base) = read_ptr(memory, at, pointer_size) {
        if base != 0
            && base != thrown_type
            && is_readable_typeinfo(memory, base, pointer_size)
            && !class_has_multiple_bases(memory, thrown_type, pointer_size)
        {
            out.push(base);
        }
    }
    // `__vmi_class_type_info`: __flags at +2P, __base_count at +2P+4, bases at +2P+8.
    if class_has_multiple_bases(memory, thrown_type, pointer_size) {
        if let Ok(base_count) = memory.read_u32(at.wrapping_add(4)) {
            let count = (base_count as usize).min(MAX_RTTI_BASES);
            let mut cursor = at.wrapping_add(8);
            for _ in 0..count {
                let Ok(base_type) = read_ptr(memory, cursor, pointer_size) else {
                    break;
                };
                let offset_flags = match pointer_size {
                    4 => i64::from(memory.read_u32(cursor.wrapping_add(ps)).unwrap_or(0) as i32),
                    _ => memory.read_u64(cursor.wrapping_add(ps)).unwrap_or(0) as i64,
                };
                let is_public = (offset_flags as u64) & u64::from(VMI_PUBLIC_MASK) != 0;
                if base_type != 0
                    && base_type != thrown_type
                    && is_public
                    && is_readable_typeinfo(memory, base_type, pointer_size)
                {
                    out.push(base_type);
                }
                cursor = cursor.wrapping_add(2 * ps);
            }
        }
    }
    out
}

/// Heuristic: `__vmi_class_type_info` has a small `__flags` + nonzero
/// `__base_count` at `+2P/+2P+4`, whereas `__si_class_type_info` has a
/// pointer at `+2P`. We treat readable `+2P` pointer + readable base as SI;
/// otherwise, if `__base_count` (`+2P+4`) is a small nonzero number AND the
/// `+2P` slot is a small flag value (0..=3), treat as VMI.
fn class_has_multiple_bases<M: GuestMemory>(
    memory: &M,
    thrown_type: u64,
    pointer_size: u8,
) -> bool {
    let ps = u64::from(pointer_size);
    let at = thrown_type.wrapping_add(2 * ps);
    // SI `__base_type` at +2P is a readable typeinfo pointer; VMI `__flags`
    // is a small integer. If +2P reads as a readable typeinfo pointer, it's
    // SI, not VMI.
    if let Ok(first) = read_ptr(memory, at, pointer_size) {
        if first != 0 && is_readable_typeinfo(memory, first, pointer_size) {
            return false;
        }
    }
    match memory.read_u32(at.wrapping_add(4)) {
        Ok(base_count) => {
            let flags = memory.read_u32(at).unwrap_or(u32::MAX);
            flags <= 3 && base_count >= 1 && (base_count as usize) <= MAX_RTTI_BASES
        }
        Err(_) => false,
    }
}

fn pointer_pointee<M: GuestMemory>(memory: &M, type_address: u64, pointer_size: u8) -> Option<u64> {
    // `__pointer_type_info` names start with `_ZTIP`; require a readable
    // `__pointee` and matching mangled-name prefix to avoid false matches.
    let ps = u64::from(pointer_size);
    let name_address = read_ptr(memory, type_address.wrapping_add(ps), pointer_size).ok()?;
    if name_address == 0 {
        return None;
    }
    let name = read_type_name(memory, name_address).ok()?;
    if !name.starts_with("_ZTIP") {
        return None;
    }
    // __pbase_type_info: __flags (u32) at +2P, __pointee at +3P.
    let pointee = read_ptr(memory, type_address.wrapping_add(3 * ps), pointer_size).ok()?;
    if pointee == 0 { None } else { Some(pointee) }
}

/// Read the thrown exception's `std::type_info*` from an Itanium
/// `__cxa_exception` header immediately preceding `exception_object`.
pub fn read_exception_type<M: GuestMemory>(
    memory: &M,
    exception_object: u64,
    pointer_size: u8,
) -> Option<u64> {
    let cxa_size = if pointer_size == 4 {
        CXA_EXCEPTION_SIZE_32
    } else {
        CXA_EXCEPTION_SIZE_64
    };
    read_exception_type_with_size(memory, exception_object, pointer_size, cxa_size)
}

/// As [`read_exception_type`], with an explicit `__cxa_exception` size.
pub fn read_exception_type_with_size<M: GuestMemory>(
    memory: &M,
    exception_object: u64,
    pointer_size: u8,
    cxa_exception_size: u64,
) -> Option<u64> {
    let header = exception_object.checked_sub(cxa_exception_size)?;
    let type_address = read_ptr(
        memory,
        header.wrapping_add(CXA_EXCEPTION_TYPE_OFFSET),
        pointer_size,
    )
    .ok()?;
    if type_address == 0 {
        None
    } else {
        Some(type_address)
    }
}

// ---- Itanium type-table reading -------------------------------------------

use crate::gcc_lsda::EhPeEncoding;

/// Read type-table entry `ttype_index` (1-based; `type_table[-ttype_index]`).
///
/// `ttype_base` is the absolute guest address where the downward-growing type
/// table ends; `ttype_encoding` is the LSDA `DW_EH_PE` encoding; `lsda_address`
/// is the guest address of the LSDA start for `pcrel`. Returns `None` for a
/// null entry (`catch (...)`) or an omitted table.
pub fn read_type_info_pointer<M: GuestMemory>(
    memory: &M,
    ttype_base: u64,
    ttype_index: u32,
    ttype_encoding: EhPeEncoding,
    pointer_size: u8,
) -> Result<Option<u64>> {
    if ttype_encoding.0 == 0xff || ttype_index == 0 {
        return Ok(None);
    }
    let entry_size = ttype_entry_size(ttype_encoding, pointer_size)?;
    let entry_address = ttype_base.wrapping_sub(u64::from(ttype_index) * entry_size);
    read_type_table_entry(memory, entry_address, ttype_encoding, pointer_size)
}

/// Read one encoded type-table entry; `None` for a null `std::type_info*`.
pub fn read_type_table_entry<M: GuestMemory>(
    memory: &M,
    entry_address: u64,
    ttype_encoding: EhPeEncoding,
    pointer_size: u8,
) -> Result<Option<u64>> {
    let value = crate::eh_frame::read_encoded_full_memory(
        memory,
        &[],
        0,
        entry_address,
        ttype_encoding,
        entry_address, // pcrel base = address of this slot
        pointer_size,
    )?;
    Ok(if value == 0 { None } else { Some(value) })
}

/// Encoded size of one type-table entry.
pub fn ttype_entry_size(encoding: EhPeEncoding, pointer_size: u8) -> Result<u64> {
    Ok(match encoding.format() {
        0x00 => u64::from(pointer_size),
        0x01 | 0x09 => return Err(NexError::Unsupported("ULEB/SLEB type table")),
        // Correct DW_EH_PE sizes (2=udata2, 3=udata4, 4=udata8,
        // a/b/c sdata): the common GCC ttype encoding 0x9b (pcrel
        // sdata4) is 4-byte entries, not 2.
        0x02 | 0x0a => 2,
        0x03 | 0x0b => 4,
        0x04 | 0x0c => 8,
        _ => return Err(NexError::Unsupported("DW_EH_PE type table format")),
    })
}

/// Whether a `catch`-clause type table entry denotes `catch (...)`: null or
/// an omitted type table. `catch (...)` is the *only* truly correct fallback.
pub fn is_catch_all_entry(type_info: Option<u64>) -> bool {
    type_info.is_none()
}

/// Exception-specification (`filter`) list reading. A negative filter `k`
/// (`filter = -k-1`; `type_index == k` in [`crate::gcc_lsda::ActionKind::Filter`])
/// lists `std::type_info*`s starting at `ttype_base + type_index*size`,
/// terminated by a null entry. Returns the listed types.
pub fn read_exception_spec_list<M: GuestMemory>(
    memory: &M,
    ttype_base: u64,
    type_index: u32,
    ttype_encoding: EhPeEncoding,
    pointer_size: u8,
    max_entries: usize,
) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    if ttype_encoding.0 == 0xff {
        return Ok(out);
    }
    let entry_size = ttype_entry_size(ttype_encoding, pointer_size)?;
    // Negative filters read upward from `ttype_base`.
    let mut entry_address = ttype_base.wrapping_add(u64::from(type_index) * entry_size);
    for _ in 0..max_entries {
        let entry = read_type_table_entry(memory, entry_address, ttype_encoding, pointer_size)?;
        match entry {
            None => break,
            Some(t) => out.push(t),
        }
        entry_address = entry_address.wrapping_add(entry_size);
    }
    Ok(out)
}

/// Filter matching: a thrown type is *allowed* by an exception specification
/// iff it matches one of the listed types; a `filter` landing pad is selected
/// when the thrown type is **not** allowed.
pub fn exception_spec_allows<M: GuestMemory>(
    memory: &M,
    ttype_base: u64,
    type_index: u32,
    ttype_encoding: EhPeEncoding,
    thrown_type: u64,
    pointer_size: u8,
) -> bool {
    let listed = read_exception_spec_list(
        memory,
        ttype_base,
        type_index,
        ttype_encoding,
        pointer_size,
        MAX_RTTI_BASES,
    )
    .unwrap_or_default();
    listed
        .iter()
        .any(|&t| type_matches_catch(memory, thrown_type, t, pointer_size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::FlatMemory;

    const PS: u8 = 8;

    /// Build a synthetic `std::type_info` in memory. Returns its address.
    fn put_type_info(mem: &mut FlatMemory, addr: u64, name: &str, name_addr: u64) -> u64 {
        // vtable pointer (any readable nonzero address; kind matching needs no real vtable)
        mem.write_u64(addr, addr + 0x1000).unwrap();
        // store a readable byte at vtable for safety
        mem.write_u8(addr + 0x1000, 0xcc).unwrap();
        mem.write_u64(addr + 8, name_addr).unwrap();
        mem.write(name_addr, name.as_bytes()).unwrap();
        mem.write_u8(name_addr + name.len() as u64, 0).unwrap();
        addr
    }

    #[test]
    fn name_and_address_equality() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let a = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        let b = put_type_info(&mut mem, 0x1100, "4Base", 0x3100); // same name, diff addr
        let c = put_type_info(&mut mem, 0x1200, "7Derived", 0x3200);
        assert!(type_info_eq(&mem, a, a, PS));
        assert!(type_info_eq(&mem, a, b, PS)); // name equality
        assert!(!type_info_eq(&mem, a, c, PS));
        assert!(!type_info_eq(&mem, a, 0, PS));
    }

    #[test]
    fn si_class_public_upcast_matches_catch_base() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let base = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        let derived = put_type_info(&mut mem, 0x1100, "7Derived", 0x3100);
        // __si_class_type_info::__base_type at +16
        mem.write_u64(derived + 16, base).unwrap();
        assert!(type_matches_catch(&mem, derived, base, PS));
        // Not symmetric: base is not derived.
        assert!(!type_matches_catch(&mem, base, derived, PS));
        // Non-matching type is not selected.
        let other = put_type_info(&mut mem, 0x1200, "5Other", 0x3200);
        assert!(!type_matches_catch(&mem, derived, other, PS));
    }

    #[test]
    fn vmi_public_base_upcast_and_non_public_rejected() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let base = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        let derived = put_type_info(&mut mem, 0x1100, "7Derived", 0x3100);
        // __vmi_class_type_info at +16: __flags=0, __base_count=1, then base {type, offset_flags}
        mem.write_u32(derived + 16, 0).unwrap();
        mem.write_u32(derived + 20, 1).unwrap();
        mem.write_u64(derived + 24, base).unwrap();
        mem.write_u64(derived + 32, VMI_PUBLIC_MASK as u64).unwrap(); // public
        assert!(type_matches_catch(&mem, derived, base, PS));
        // Make it non-public.
        mem.write_u64(derived + 32, 0).unwrap();
        assert!(!type_matches_catch(&mem, derived, base, PS));
    }

    #[test]
    fn catch_all_null_and_cxa_exception_type() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let obj = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        assert!(is_catch_all_entry(None));
        assert!(!is_catch_all_entry(Some(obj)));
        // __cxa_exception header immediately before the exception object.
        let cxa = 0x2000u64;
        mem.write_u64(cxa, obj).unwrap(); // exceptionType at offset 0
        let exception_object = cxa + CXA_EXCEPTION_SIZE_64;
        assert_eq!(read_exception_type(&mem, exception_object, PS), Some(obj));
    }

    /// Build a real Itanium `.gcc_except_table` with a ttype table and a
    /// `catch (Base)` filter, verify RTTI matching selects it only for the
    /// right type (not numeric index alone).
    #[test]
    fn itanium_lsda_rtti_matching() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let base_ti = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        let derived_ti = put_type_info(&mut mem, 0x1100, "7Derived", 0x3100);
        mem.write_u64(derived_ti + 16, base_ti).unwrap(); // SI __base_type
        let other_ti = put_type_info(&mut mem, 0x1200, "5Other", 0x3200);

        // Real Itanium LSDA at 0x2000, ttype = DW_EH_PE_absptr (0x00), one
        // 8-byte type-table slot holding `base_ti`.
        let lsda_addr = 0x2000u64;
        let mut bytes = vec![0xff, 0x00]; // LP omit, ttype absptr
        // callsite: start=0x10,len=4,lp=0x40,action=1 (ULEB128)
        let cs = [0x10u8, 4, 0x40, 1];
        let actions = [1u8, 0]; // filter=1,next=0
        // ttype table at end; filter=1 -> ttype_base-8.
        // Compute layout: header(3) + cs(4) + action_len(1)+actions(2) + pad + slot(8).
        // header len = 3 (no uleb ttype off? ttype not omitted -> uleb present!)
        // ttype not omitted => uleb ttype_base_offset field present.
        // layout: [0xff][0x00][uleb off][0x01][len][cs][actlen][actions][slot]
        // slot_addr = lsda_addr + 3 + 1 + 1 + cs.len + 1 + actions.len
        let slot_addr = lsda_addr + 3 + 1 + 1 + cs.len() as u64 + 1 + actions.len() as u64;
        let ttype_base = slot_addr + 8;
        let ttype_off = ttype_base - (lsda_addr + 3); // after reading 1-byte uleb at pos lsda_addr+2
        let mut uleb = Vec::new();
        let mut v = ttype_off;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            uleb.push(b);
            if v == 0 {
                break;
            }
        }
        assert_eq!(uleb.len(), 1, "ttype_off fits one uleb byte");
        bytes.extend_from_slice(&uleb);
        bytes.push(0x01); // call-site enc uleb128
        bytes.push(cs.len() as u8);
        bytes.extend_from_slice(&cs);
        bytes.push(actions.len() as u8);
        bytes.extend_from_slice(&actions);
        let pad = slot_addr - (lsda_addr + bytes.len() as u64);
        bytes.extend(std::iter::repeat(0).take(pad as usize));
        bytes.extend_from_slice(&base_ti.to_le_bytes()); // type table entry
        mem.write(lsda_addr, &bytes).unwrap();

        let lsda =
            crate::gcc_lsda::GccLsda::parse_itanium_lsda_base(&bytes, lsda_addr, lsda_addr, PS)
                .unwrap();
        assert!(!lsda.ttype_base_omitted);
        assert_eq!(lsda.ttype_encoding, EhPeEncoding(0x00));
        assert_eq!(lsda.ttype_base, ttype_base);
        assert_eq!(lsda.type_info_pointer(&mem, 1, PS).unwrap(), Some(base_ti));

        let action = lsda.action_record(0).unwrap();
        assert!(matches!(
            action.kind,
            crate::gcc_lsda::ActionKind::Catch { type_index: 0 }
        ));
        // RTTI: derived thrown matches catch(Base); unrelated does not.
        let sel_derived = lsda
            .select_action_with_type(&mem, 1, Some(derived_ti), 0, PS)
            .unwrap();
        assert!(sel_derived.is_some(), "derived matches catch(Base)");
        let sel_other = lsda
            .select_action_with_type(&mem, 1, Some(other_ti), 0, PS)
            .unwrap();
        assert!(
            sel_other.is_none(),
            "unrelated type must NOT match typed catch"
        );
    }

    #[test]
    fn exception_specification_filter_rtti() {
        let mut mem = FlatMemory::new(0x1000, 0x4000);
        let base_ti = put_type_info(&mut mem, 0x1000, "4Base", 0x3000);
        let derived_ti = put_type_info(&mut mem, 0x1100, "7Derived", 0x3100);
        mem.write_u64(derived_ti + 16, base_ti).unwrap(); // SI __base_type
        let other_ti = put_type_info(&mut mem, 0x1200, "5Other", 0x3200);
        // exception-spec list at ttype_base; one listed type `base_ti`, null-terminated.
        let ttype_base = 0x2000u64;
        mem.write_u64(ttype_base, base_ti).unwrap();
        mem.write_u64(ttype_base + 8, 0).unwrap();
        let enc = EhPeEncoding(0x00);
        assert!(exception_spec_allows(&mem, ttype_base, 0, enc, base_ti, PS));
        assert!(exception_spec_allows(
            &mem, ttype_base, 0, enc, derived_ti, PS
        ));
        assert!(!exception_spec_allows(
            &mem, ttype_base, 0, enc, other_ti, PS
        ));
    }
}
