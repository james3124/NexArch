//! `advapi32` security tail, event log, `secur32` (SSPI) and `ncrypt` models.
//!
//! Security descriptors, SIDs and ACLs are real guest structures written for
//! the guest pointer width (SECURITY_DESCRIPTOR is 20 bytes on x86 and 40 on
//! x64; ACLs are 8-byte headers followed by ACEs; SIDs are
//! `8 + 4 * SubAuthorityCount` bytes).  The runtime records security
//! information per handle (`SetSecurityInfo`) and hands it back
//! (`GetSecurityInfo`), but it does not *enforce* ACLs - the sandbox policy
//! remains the only access control.  Event logging, SSPI and NCrypt are
//! in-memory models: no host event log, TLS stack or key store is touched.

use std::collections::{BTreeMap, BTreeSet};

use nexarch_common::{GuestArch, GuestMemory};

use crate::api::Win32;
use crate::error_codes::*;

// ----- Win32 / NTSTATUS / SECURITY_STATUS codes --------------------------

/// `ERROR_SUCCESS`.
const ERROR_SUCCESS_CODE: u64 = 0;
/// `ERROR_INVALID_HANDLE`.
const ERROR_INVALID_HANDLE_CODE: u64 = ERROR_INVALID_HANDLE as u64;
/// `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER_CODE: u64 = ERROR_INVALID_PARAMETER as u64;
/// `ERROR_NOT_ENOUGH_MEMORY`.
const ERROR_NOT_ENOUGH_MEMORY_CODE: u64 = ERROR_NOT_ENOUGH_MEMORY as u64;
/// `ERROR_INVALID_SID` (1337).
const ERROR_INVALID_SID: u64 = 1337;

/// `SEC_E_UNSUPPORTED_FUNCTION`.
const SEC_E_UNSUPPORTED_FUNCTION: u64 = 0x8009_0302;
/// `SEC_E_SECPKG_NOT_FOUND`.
const SEC_E_SECPKG_NOT_FOUND: u64 = 0x8009_0305;
/// `SEC_E_INVALID_HANDLE`.
const SEC_E_INVALID_HANDLE: u64 = 0x8009_0301;
/// `SEC_E_INVALID_TOKEN`.
const SEC_E_INVALID_TOKEN: u64 = 0x8009_0308;

/// `NTE_BAD_KEYSET`.
const NTE_BAD_KEYSET: u64 = 0x8009_0016;
/// `NTE_INVALID_HANDLE`.
const NTE_INVALID_HANDLE: u64 = 0x8009_0026;
/// `NTE_NOT_SUPPORTED`.
const NTE_NOT_SUPPORTED: u64 = 0x8009_0029;

// ----- security descriptor / ACL / SID constants ------------------------

const SECURITY_DESCRIPTOR_REVISION: u8 = 1;
const ACL_REVISION: u8 = 2;
/// `SE_DACL_PRESENT`.
const SE_DACL_PRESENT: u16 = 0x0004;
/// `SE_DACL_DEFAULTED`.
const SE_DACL_DEFAULTED: u16 = 0x0008;
/// `SE_SACL_PRESENT`.
const SE_SACL_PRESENT: u16 = 0x0010;
/// `SE_SACL_DEFAULTED`.
const SE_SACL_DEFAULTED: u16 = 0x0020;
/// `SE_SELF_RELATIVE`.
const SE_SELF_RELATIVE: u16 = 0x8000;
/// `SE_OWNER_DEFAULTED`.
const SE_OWNER_DEFAULTED: u16 = 0x0001;
/// `SE_GROUP_DEFAULTED`.
const SE_GROUP_DEFAULTED: u16 = 0x0002;

const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
const GROUP_SECURITY_INFORMATION: u32 = 0x0000_0002;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;
const ACCESS_DENIED_ACE_TYPE: u8 = 0x01;
const SYSTEM_AUDIT_ACE_TYPE: u8 = 0x02;

const GRANT_ACCESS: u32 = 1;
const SET_ACCESS: u32 = 2;
const DENY_ACCESS: u32 = 3;
const REVOKE_ACCESS: u32 = 4;
const SET_AUDIT_SUCCESS: u32 = 8;
const SET_AUDIT_FAILURE: u32 = 9;

const TRUSTEE_IS_SID: u32 = 0;

/// Offsets inside `SECURITY_DESCRIPTOR` for the guest width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecurityDescriptorLayout {
    /// Offset of the Owner pointer.
    pub owner: u64,
    /// Offset of the Group pointer.
    pub group: u64,
    /// Offset of the Sacl pointer.
    pub sacl: u64,
    /// Offset of the Dacl pointer.
    pub dacl: u64,
    /// Total structure size (20 / 40).
    pub size: u64,
}

/// `SECURITY_DESCRIPTOR` layout for `arch`.
#[must_use]
pub const fn descriptor_layout(arch: GuestArch) -> SecurityDescriptorLayout {
    match arch {
        GuestArch::X86 => SecurityDescriptorLayout {
            owner: 4,
            group: 8,
            sacl: 12,
            dacl: 16,
            size: 20,
        },
        GuestArch::X64 => SecurityDescriptorLayout {
            owner: 8,
            group: 16,
            sacl: 24,
            dacl: 32,
            size: 40,
        },
    }
}

/// One recorded event-log entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventRecord {
    /// Registered source name.
    pub source: String,
    /// `EVENTLOG_*` type.
    pub event_type: u16,
    /// Category.
    pub category: u16,
    /// Event id.
    pub event_id: u32,
    /// Guest user SID pointer (opaque).
    pub user_sid: u64,
    /// Insertion strings.
    pub strings: Vec<String>,
    /// Raw binary payload.
    pub data: Vec<u8>,
}

/// Security information recorded by `SetSecurityInfo` for one object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredSecurity {
    /// Owner SID bytes.
    pub owner: Option<Vec<u8>>,
    /// Group SID bytes.
    pub group: Option<Vec<u8>>,
    /// DACL bytes (ACL header + ACEs).
    pub dacl: Option<Vec<u8>>,
}

/// Per-process security / SSPI / NCrypt / event-log state on [`Win32`].
#[derive(Debug)]
pub struct Security {
    /// Open event sources: handle -> source name.
    pub event_sources: BTreeMap<u64, String>,
    /// Next event-source handle.
    pub next_event_source: u64,
    /// Events reported through `ReportEventW`, oldest first.
    pub event_log: Vec<EventRecord>,
    /// Security info recorded per kernel/file/registry handle.
    pub stored: BTreeMap<u64, StoredSecurity>,
    /// Security info recorded per named object.
    pub named_stored: BTreeMap<String, StoredSecurity>,
    /// Live NCrypt object handles (storage providers).
    pub ncrypt_objects: BTreeSet<u64>,
    /// Next NCrypt handle.
    pub next_ncrypt: u64,
}

impl Default for Security {
    fn default() -> Self {
        Self::new()
    }
}

impl Security {
    /// Empty security state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            event_sources: BTreeMap::new(),
            next_event_source: 1,
            event_log: Vec::new(),
            stored: BTreeMap::new(),
            named_stored: BTreeMap::new(),
            ncrypt_objects: BTreeSet::new(),
            next_ncrypt: 1,
        }
    }
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

fn read_ptr(mem: &dyn GuestMemory, arch: GuestArch, at: u64) -> u64 {
    match arch {
        GuestArch::X64 => mem.read_u64(at).unwrap_or(0),
        GuestArch::X86 => u64::from(mem.read_u32(at).unwrap_or(0)),
    }
}

fn write_ptr(mem: &mut dyn GuestMemory, arch: GuestArch, at: u64, value: u64) {
    let _ = match arch {
        GuestArch::X64 => mem.write_u64(at, value),
        GuestArch::X86 => mem.write_u32(at, value as u32),
    };
}

/// Read a SID from guest memory into a byte vector.
fn read_sid(mem: &dyn GuestMemory, address: u64) -> Option<Vec<u8>> {
    if address == 0 {
        return None;
    }
    let revision = mem.read_u8(address).ok()?;
    let count = mem.read_u8(address + 1).ok()?;
    if revision != 1 || count > 15 {
        return None;
    }
    let length = 8 + u64::from(count) * 4;
    let mut bytes = vec![0u8; length as usize];
    mem.read(address, &mut bytes).ok()?;
    Some(bytes)
}

/// Read an ACL from guest memory into a byte vector.
fn read_acl(mem: &dyn GuestMemory, address: u64) -> Option<Vec<u8>> {
    if address == 0 {
        return None;
    }
    let revision = mem.read_u8(address).ok()?;
    let size = u64::from(mem.read_u16(address + 2).ok()?);
    if (revision != 2 && revision != 4) || size < 8 || size > 0x1_0000 {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    mem.read(address, &mut bytes).ok()?;
    Some(bytes)
}

/// `S-1-5-18` (LocalSystem).
fn local_system_sid() -> Vec<u8> {
    well_known_sid([0, 0, 0, 0, 0, 5], &[18])
}

/// `S-1-1-0` (Everyone).
fn everyone_sid() -> Vec<u8> {
    well_known_sid([0, 0, 0, 0, 0, 1], &[0])
}

fn well_known_sid(authority: [u8; 6], sub_authorities: &[u32]) -> Vec<u8> {
    let mut sid = vec![1, sub_authorities.len() as u8];
    sid.extend_from_slice(&authority);
    for sub in sub_authorities {
        sid.extend_from_slice(&sub.to_le_bytes());
    }
    sid
}

/// Build an `ACCESS_ALLOWED_ACE` for `sid` with `mask`.
fn allowed_ace(sid: &[u8], mask: u32, flags: u8) -> Vec<u8> {
    let size = 8 + sid.len() as u16;
    let mut ace = Vec::with_capacity(size as usize);
    ace.push(ACCESS_ALLOWED_ACE_TYPE);
    ace.push(flags);
    ace.extend_from_slice(&size.to_le_bytes());
    ace.extend_from_slice(&mask.to_le_bytes());
    ace.extend_from_slice(sid);
    ace
}

/// Build an ACL header around already-encoded ACEs.
fn build_acl(aces: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = 8 + aces.iter().map(Vec::len).sum::<usize>();
    let mut acl = Vec::with_capacity(total);
    acl.push(ACL_REVISION);
    acl.push(0);
    acl.extend_from_slice(&(total as u16).to_le_bytes());
    acl.extend_from_slice(&(aces.len() as u16).to_le_bytes());
    acl.extend_from_slice(&0u16.to_le_bytes());
    for ace in aces {
        acl.extend_from_slice(ace);
    }
    acl
}

/// Encode a self-relative security descriptor owning `owner`, `group` and
/// `dacl` (each optional).
fn build_self_relative_descriptor(
    arch: GuestArch,
    owner: Option<&[u8]>,
    group: Option<&[u8]>,
    dacl: Option<&[u8]>,
) -> Vec<u8> {
    let layout = descriptor_layout(arch);
    let mut block = vec![0u8; layout.size as usize];
    block[0] = SECURITY_DESCRIPTOR_REVISION;
    let mut control = SE_SELF_RELATIVE;
    let mut cursor = layout.size;
    let mut offsets: [Option<u64>; 3] = [None; 3];
    for (slot, bytes) in [owner, group, dacl].into_iter().enumerate() {
        if let Some(bytes) = bytes {
            offsets[slot] = Some(cursor);
            block.extend_from_slice(bytes);
            while block.len() % 4 != 0 {
                block.push(0);
            }
            cursor = block.len() as u64;
        }
    }
    if let Some(offset) = offsets[2] {
        control |= SE_DACL_PRESENT;
        write_offset(&mut block, layout.dacl, offset);
    }
    if let Some(offset) = offsets[0] {
        write_offset(&mut block, layout.owner, offset);
    }
    if let Some(offset) = offsets[1] {
        write_offset(&mut block, layout.group, offset);
    }
    block[2..4].copy_from_slice(&control.to_le_bytes());
    block
}

fn write_offset(block: &mut [u8], at: u64, offset: u64) {
    let value = offset as u32;
    block[at as usize..at as usize + 4].copy_from_slice(&value.to_le_bytes());
}

/// One modelled access token (`OpenProcessToken` and friends).
#[derive(Clone, Debug)]
pub(crate) struct TokenState {
    pub(crate) user_sid: Vec<u8>,
    pub(crate) impersonation: bool,
    pub(crate) level: u32,
}

/// The sandbox account SID (`S-1-5-21-<domain>-1001`).
pub(crate) fn sandbox_user_sid() -> Vec<u8> {
    well_known_sid(
        [0, 0, 0, 0, 0, 5],
        &[21, 0x2A3B_4C5D, 0x1F2E_3D4C, 0x0B1A_2938, 1001],
    )
}

fn sandbox_users_sid() -> Vec<u8> {
    well_known_sid([0, 0, 0, 0, 0, 5], &[32, 545])
}

fn sandbox_admins_sid() -> Vec<u8> {
    well_known_sid([0, 0, 0, 0, 0, 5], &[32, 544])
}

/// Read a NUL-terminated wide guest string (for named-object APIs).
fn read_wide_guest(mem: &dyn GuestMemory, address: u64) -> String {
    if address == 0 {
        return String::new();
    }
    let mut units = Vec::new();
    for index in 0..4096u64 {
        match mem.read_u16(address + index * 2) {
            Ok(0) | Err(_) => break,
            Ok(unit) => units.push(unit),
        }
    }
    String::from_utf16_lossy(&units)
}

impl Win32 {
    fn security_arch(&self) -> GuestArch {
        self.arch()
    }

    fn descriptor_layout(&self) -> SecurityDescriptorLayout {
        descriptor_layout(self.security_arch())
    }

    fn write_ptr_at(&mut self, at: u64, value: u64) {
        let arch = self.security_arch();
        write_ptr(&mut self.memory, arch, at, value);
    }

    fn read_ptr_at(&self, at: u64) -> u64 {
        read_ptr(&self.memory, self.security_arch(), at)
    }

    // ----- access tokens --------------------------------------------------

    fn mint_token(&mut self, impersonation: bool, level: u32, user_sid: Vec<u8>) -> u64 {
        let handle = self.handles.insert(crate::handle::KernelObject::File {
            name: "token".into(),
        });
        self.tokens.insert(
            handle,
            TokenState {
                user_sid,
                impersonation,
                level,
            },
        );
        handle
    }

    fn alloc_guest_bytes(&mut self, bytes: &[u8]) -> u64 {
        let at = match self.memory.allocate(bytes.len() as u64, nexarch_common::Protect::ReadWrite) {
            Ok(at) => at,
            Err(_) => return 0,
        };
        let _ = self.memory.write(at, bytes);
        at
    }

    /// `OpenProcessToken(hProcess, DesiredAccess, TokenHandle)`.
    pub(crate) fn security_open_process_token(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) == 0 || arg(args, 2) == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let handle = self.mint_token(false, 0, sandbox_user_sid());
        self.write_ptr_at(arg(args, 2), handle);
        self.last_error = 0;
        1
    }

    /// `OpenThreadToken(hThread, DesiredAccess, OpenAsSelf, TokenHandle)`.
    pub(crate) fn security_open_thread_token(&mut self, args: &[u64]) -> u64 {
        if arg(args, 3) == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let Some(state) = self.tokens.get(&self.impersonated_token).cloned() else {
            self.last_error = 1344; // ERROR_NO_TOKEN
            return 0;
        };
        let handle = self.mint_token(true, state.level, state.user_sid);
        self.write_ptr_at(arg(args, 3), handle);
        self.last_error = 0;
        1
    }

    /// `DuplicateToken(ExistingTokenHandle, ImpersonationLevel, DuplicateTokenHandle)`.
    pub(crate) fn security_duplicate_token(&mut self, args: &[u64]) -> u64 {
        let Some(state) = self.tokens.get(&arg(args, 0)).cloned() else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        if arg(args, 2) == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let handle = self.mint_token(true, arg(args, 1) as u32, state.user_sid);
        self.write_ptr_at(arg(args, 2), handle);
        self.last_error = 0;
        1
    }

    /// Write an allocated SID pointer + attributes word (SID_AND_ATTRIBUTES).
    fn write_sid_and_attributes(&mut self, at: u64, sid: &[u8], attributes: u32) -> bool {
        let sid_ptr = self.alloc_guest_bytes(sid);
        if sid_ptr == 0 {
            return false;
        }
        self.write_ptr_at(at, sid_ptr);
        let attr_at = at + if self.security_arch() == GuestArch::X64 { 8 } else { 4 };
        self.memory.write_u32(attr_at, attributes).is_ok()
    }

    /// `GetTokenInformation(TokenHandle, TokenInformationClass, TokenInformation, TokenInformationLength, ReturnLength)`.
    pub(crate) fn security_get_token_information(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let class = arg(args, 1) as u32;
        let buffer = arg(args, 2);
        let capacity = arg(args, 3) as usize;
        let ret_ptr = arg(args, 4);
        let Some(state) = self.tokens.get(&handle).cloned() else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        let x64 = self.security_arch() == GuestArch::X64;
        let sid_attr_size: usize = if x64 { 16 } else { 8 };
        let ptr_size: usize = if x64 { 8 } else { 4 };
        // Real TOKEN_INFORMATION_CLASS numbers (winnt.h) — the old map
        // was invented (privileges at 4, default-DACL at 8, type at 18,
        // level at 19), so correct guest queries failed or misread.
        // Two-pass: compute `needed` WITHOUT allocating guest SID/ACL
        // copies, so sizing queries (buffer==NULL) leak nothing.
        let needed: usize = match class {
            1 | 4 | 5 => sid_attr_size, // User / Owner / PrimaryGroup
            2 => (if x64 { 8 } else { 4 }) + 3 * sid_attr_size, // Groups
            3 => 4,                      // Privileges (count only, zero entries)
            6 => ptr_size,               // DefaultDacl (PACL)
            7 => 16,                     // Source (name[8] + LUID)
            8 | 9 | 12 | 20 => 4,        // Type / ImpersonationLevel / SessionId / Elevation
            _ => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        if ret_ptr != 0 {
            let _ = self.memory.write_u32(ret_ptr, needed as u32);
        }
        if buffer == 0 || capacity < needed {
            self.last_error = 122; // ERROR_INSUFFICIENT_BUFFER
            return 0;
        }
        // Build the payload lazily per class.
        let mut payload: Vec<u8> = Vec::new();
        let ok = match class {
            1 | 4 | 5 => {
                let sid = match class {
                    1 | 4 => state.user_sid.clone(),
                    _ => sandbox_users_sid(),
                };
                let sid_ptr = self.alloc_guest_bytes(&sid);
                if sid_ptr == 0 {
                    self.last_error = ERROR_NOT_ENOUGH_MEMORY;
                    return 0;
                }
                payload.resize(sid_attr_size, 0);
                let ptr_bytes = if x64 { sid_ptr.to_le_bytes().to_vec() } else { (sid_ptr as u32).to_le_bytes().to_vec() };
                payload[..ptr_bytes.len()].copy_from_slice(&ptr_bytes);
                let attr_at = if x64 { 8 } else { 4 };
                payload[attr_at..attr_at + 4].copy_from_slice(&7u32.to_le_bytes()); // SE_GROUP_ENABLED|MANDATORY|LOGON_ID-ish
                true
            }
            2 => {
                // TOKEN_GROUPS: Everyone + Users + Administrators.
                let groups = [everyone_sid(), sandbox_users_sid(), sandbox_admins_sid()];
                let header = if x64 { 8 } else { 4 };
                payload.resize(header + groups.len() * sid_attr_size, 0);
                payload[..4].copy_from_slice(&(groups.len() as u32).to_le_bytes());
                for (index, sid) in groups.iter().enumerate() {
                    let at = header + index * sid_attr_size;
                    let sid_ptr = self.alloc_guest_bytes(sid);
                    if sid_ptr == 0 {
                        self.last_error = ERROR_NOT_ENOUGH_MEMORY;
                        return 0;
                    }
                    let ptr_bytes = if x64 { sid_ptr.to_le_bytes().to_vec() } else { (sid_ptr as u32).to_le_bytes().to_vec() };
                    payload[at..at + ptr_bytes.len()].copy_from_slice(&ptr_bytes);
                    let attr_at = at + if x64 { 8 } else { 4 };
                    payload[attr_at..attr_at + 4].copy_from_slice(&7u32.to_le_bytes());
                }
                true
            }
            3 => {
                // TOKEN_PRIVILEGES with zero entries (PrivilegeCount).
                payload.resize(4, 0);
                true
            }
            7 => {
                // TOKEN_SOURCE: zeroed name + LUID.
                payload.resize(16, 0);
                true
            }
            6 => {
                // TOKEN_DEFAULT_DACL: pointer to an empty ACL.
                let acl = build_acl(&[]);
                let acl_ptr = self.alloc_guest_bytes(&acl);
                if acl_ptr == 0 {
                    self.last_error = ERROR_NOT_ENOUGH_MEMORY;
                    return 0;
                }
                payload = if x64 { acl_ptr.to_le_bytes().to_vec() } else { (acl_ptr as u32).to_le_bytes().to_vec() };
                true
            }
            12 | 20 => {
                // TokenSessionId (0) / TokenElevation (not elevated).
                payload = 0u32.to_le_bytes().to_vec();
                true
            }
            8 => {
                // TokenType: Primary=1, Impersonation=2.
                let kind: u32 = if state.impersonation { 2 } else { 1 };
                payload = kind.to_le_bytes().to_vec();
                true
            }
            9 => {
                // TokenImpersonationLevel.
                payload = state.level.to_le_bytes().to_vec();
                true
            }
            _ => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        if !ok {
            self.last_error = ERROR_NOT_ENOUGH_MEMORY;
            return 0;
        }
        debug_assert_eq!(payload.len(), needed);
        let _ = self.memory.write(buffer, &payload);
        self.last_error = 0;
        1
    }

    /// `ImpersonateLoggedOnUser(hToken)`.
    pub(crate) fn security_impersonate_logged_on_user(&mut self, args: &[u64]) -> u64 {
        let token = arg(args, 0);
        if self.tokens.contains_key(&token) {
            self.impersonated_token = token;
            self.last_error = 0;
            1
        } else {
            self.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }

    /// `RevertToSelf()`.
    pub(crate) fn security_revert_to_self(&mut self, _args: &[u64]) -> u64 {
        self.impersonated_token = 0;
        self.last_error = 0;
        1
    }

    /// `GetEffectiveRightsFromAclW(pAcl, pTrustee, pAccessRights)`.
    pub(crate) fn security_get_effective_rights(&mut self, args: &[u64]) -> u64 {
        if arg(args, 0) == 0 || arg(args, 2) == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write_u32(arg(args, 2), 0x001F_01FF); // GENERIC_ALL-ish
        self.last_error = 0;
        1
    }

    /// `LookupAccountSidW(lpSystemName, Sid, Name, lpcchName, ReferencedDomainName, lpcchReferencedDomainName, peUse)`.
    pub(crate) fn security_lookup_account_sid_w(&mut self, args: &[u64]) -> u64 {
        let Some(sid) = read_sid(&self.memory, arg(args, 1)) else {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        };
        let (name, domain, use_kind): (&str, &str, u32) = if sid == sandbox_user_sid() {
            ("user", "NEXARCH", 1) // SidTypeUser
        } else if sid == local_system_sid() {
            ("SYSTEM", "NT AUTHORITY", 5) // SidTypeWellKnownGroup
        } else if sid == everyone_sid() {
            ("Everyone", "", 5)
        } else if sid == sandbox_admins_sid() {
            ("Administrators", "BUILTIN", 4) // SidTypeAlias
        } else if sid == sandbox_users_sid() {
            ("Users", "BUILTIN", 4)
        } else {
            ("user", "NEXARCH", 1)
        };
        let write_part = |win32: &mut Win32, buffer: u64, size_ptr: u64, text: &str| -> bool {
            let needed = text.encode_utf16().count() as u64 + 1;
            let capacity = if size_ptr != 0 {
                u64::from(win32.memory.read_u32(size_ptr).unwrap_or(0))
            } else {
                0
            };
            if size_ptr != 0 {
                let _ = win32.memory.write_u32(size_ptr, needed as u32);
            }
            if buffer == 0 || capacity < needed {
                return false;
            }
            let mut bytes = Vec::new();
            for unit in text.encode_utf16().chain(std::iter::once(0)) {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            win32.memory.write(buffer, &bytes).is_ok()
        };
        let name_ok = write_part(self, arg(args, 2), arg(args, 3), name);
        let domain_ok = write_part(self, arg(args, 4), arg(args, 5), domain);
        if arg(args, 6) != 0 {
            let _ = self.memory.write_u32(arg(args, 6), use_kind);
        }
        if name_ok && domain_ok {
            self.last_error = 0;
            1
        } else {
            self.last_error = 122;
            0
        }
    }

    /// `GetNamedSecurityInfoW(pObjectName, ObjectType, SecurityInformation, ppsidOwner, ppsidGroup, ppDacl, ppSacl)`.
    pub(crate) fn security_get_named_security_info_w(&mut self, args: &[u64]) -> u64 {
        let name = read_wide_guest(&self.memory, arg(args, 0));
        if name.is_empty() {
            return 87; // ERROR_INVALID_PARAMETER
        }
        let exists = self
            .files
            .policy()
            .resolve(&name)
            .is_ok_and(|r| r.host_path.exists());
        if !exists {
            return 2; // ERROR_FILE_NOT_FOUND
        }
        let security_info = arg(args, 2);
        if security_info & 0x1 != 0 && arg(args, 3) != 0 {
            let sid = self.alloc_guest_bytes(&sandbox_user_sid());
            self.write_ptr_at(arg(args, 3), sid);
        }
        if security_info & 0x2 != 0 && arg(args, 4) != 0 {
            let sid = self.alloc_guest_bytes(&sandbox_users_sid());
            self.write_ptr_at(arg(args, 4), sid);
        }
        if security_info & 0x4 != 0 && arg(args, 5) != 0 {
            let acl = build_acl(&[
                allowed_ace(&sandbox_user_sid(), 0x001F_01FF, 0),
                allowed_ace(&everyone_sid(), 0x0012_0089, 0),
            ]);
            let acl_ptr = self.alloc_guest_bytes(&acl);
            self.write_ptr_at(arg(args, 5), acl_ptr);
        }
        if security_info & 0x8 != 0 && arg(args, 6) != 0 {
            self.write_ptr_at(arg(args, 6), 0);
        }
        0
    }

    /// `SetNamedSecurityInfoW`: accepted for existing objects (ACLs are
    /// recorded, not enforced — see module docs).
    pub(crate) fn security_set_named_security_info_w(&mut self, args: &[u64]) -> u64 {
        let name = read_wide_guest(&self.memory, arg(args, 0));
        if name.is_empty() {
            return 87;
        }
        let exists = self
            .files
            .policy()
            .resolve(&name)
            .is_ok_and(|r| r.host_path.exists());
        if exists { 0 } else { 2 }
    }

    /// `AllocateLocallyUniqueId(lpLuid)`.
    pub(crate) fn security_allocate_locally_unique_id(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 0);
        if out == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let luid = self.next_luid;
        self.next_luid = self.next_luid.wrapping_add(1);
        let _ = self.memory.write_u64(out, luid);
        self.last_error = 0;
        1
    }

    /// `LookupPrivilegeValueA(lpSystemName, lpName, lpLuid)`.
    pub(crate) fn security_lookup_privilege_value_a(&mut self, args: &[u64]) -> u64 {
        let name = self
            .memory
            .read_cstring(arg(args, 1), 128)
            .unwrap_or_default();
        let out = arg(args, 2);
        if out == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let index: Option<u64> = match name.as_str() {
            "SeCreateTokenPrivilege" => Some(2),
            "SeAssignPrimaryTokenPrivilege" => Some(3),
            "SeLockMemoryPrivilege" => Some(4),
            "SeIncreaseQuotaPrivilege" => Some(5),
            "SeMachineAccountPrivilege" => Some(6),
            "SeTcbPrivilege" => Some(7),
            "SeSecurityPrivilege" => Some(8),
            "SeTakeOwnershipPrivilege" => Some(9),
            "SeLoadDriverPrivilege" => Some(10),
            "SeSystemProfilePrivilege" => Some(11),
            "SeSystemtimePrivilege" => Some(12),
            "SeProfileSingleProcessPrivilege" => Some(13),
            "SeIncreaseBasePriorityPrivilege" => Some(14),
            "SeCreatePagefilePrivilege" => Some(15),
            "SeCreatePermanentPrivilege" => Some(16),
            "SeBackupPrivilege" => Some(17),
            "SeRestorePrivilege" => Some(18),
            "SeShutdownPrivilege" => Some(19),
            "SeDebugPrivilege" => Some(20),
            "SeAuditPrivilege" => Some(21),
            "SeSystemEnvironmentPrivilege" => Some(22),
            "SeChangeNotifyPrivilege" => Some(23),
            "SeRemoteShutdownPrivilege" => Some(24),
            "SeUndockPrivilege" => Some(25),
            "SeSyncAgentPrivilege" => Some(26),
            "SeEnableDelegationPrivilege" => Some(27),
            "SeManageVolumePrivilege" => Some(28),
            "SeImpersonatePrivilege" => Some(29),
            "SeCreateGlobalPrivilege" => Some(30),
            "SeTrustedCredManAccessPrivilege" => Some(31),
            "SeRelabelPrivilege" => Some(32),
            "SeIncreaseWorkingSetPrivilege" => Some(33),
            "SeTimeZonePrivilege" => Some(34),
            "SeCreateSymbolicLinkPrivilege" => Some(35),
            "SeDelegateSessionUserImpersonatePrivilege" => Some(36),
            _ => None,
        };
        match index {
            Some(value) => {
                let _ = self.memory.write_u64(out, value);
                self.last_error = 0;
                1
            }
            None => {
                self.last_error = 1313; // ERROR_NO_SUCH_PRIVILEGE
                0
            }
        }
    }

    /// `PrivilegeCheck(ClientToken, RequiredPrivileges, Result)`: the
    /// sandbox token holds no privileges.
    pub(crate) fn security_privilege_check(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) == 0 || arg(args, 2) == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write_u32(arg(args, 2), 0);
        self.last_error = 0;
        1
    }

    /// `EventRegister(ProviderId, EnableCallback, CallbackContext, RegistrationHandle)` (ETW).
    pub(crate) fn security_event_register(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 3);
        if out == 0 {
            return 87;
        }
        let handle = self.next_etw_handle;
        self.next_etw_handle = self.next_etw_handle.wrapping_add(1).max(1);
        self.etw_providers.insert(handle);
        self.write_ptr_at(out, handle);
        0
    }

    /// `EventUnregister(RegistrationHandle)` (ETW).
    pub(crate) fn security_event_unregister(&mut self, args: &[u64]) -> u64 {
        self.etw_providers.remove(&arg(args, 0));
        0
    }

    /// `EventWriteTransfer(RegistrationHandle, EventDescriptor, ActivityId, DataCount, DataDescriptors)` (ETW).
    pub(crate) fn security_event_write(&mut self, args: &[u64]) -> u64 {
        if self.etw_providers.contains(&arg(args, 0)) {
            0
        } else {
            6 // ERROR_INVALID_HANDLE
        }
    }

    /// `EventSetInformation(RegistrationHandle, InformationClass, EventInformation, InformationLength)` (ETW).
    pub(crate) fn security_event_set_information(&mut self, args: &[u64]) -> u64 {
        if self.etw_providers.contains(&arg(args, 0)) {
            0
        } else {
            6
        }
    }

    /// `TraceMessage(RegistrationHandle, MessageHandle, MessageGuid, MessageStringCount, ...)` (ETW):
    /// providers are inert; a registered handle accepts the event.
    pub(crate) fn security_trace_message(&mut self, args: &[u64]) -> u64 {
        if self.etw_providers.contains(&arg(args, 0)) {
            0
        } else {
            6
        }
    }

    /// `RegNotifyChangeKeyValue`: registry change notification is not
    /// modelled; fail honestly.
    pub(crate) fn security_reg_notify_change_key_value(
        &mut self,
        _args: &[u64],
    ) -> u64 {
        50 // ERROR_NOT_SUPPORTED
    }

    // ----- security descriptors -----------------------------------------

    /// `InitializeSecurityDescriptor(pSecurityDescriptor, dwRevision)`.
    pub(crate) fn security_initialize_sd(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        let revision = arg(args, 1);
        if descriptor == 0 || revision != u64::from(SECURITY_DESCRIPTOR_REVISION) {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let size = self.descriptor_layout().size;
        let _ = self.memory.write(descriptor, &vec![0u8; size as usize]);
        let _ = self.memory.write_u8(descriptor, SECURITY_DESCRIPTOR_REVISION);
        self.last_error = 0;
        1
    }

    /// `SetSecurityDescriptorDacl(pSD, bDaclPresent, pDacl, bDaclDefaulted)`.
    pub(crate) fn security_set_sd_dacl(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let present = arg(args, 1) != 0;
        let dacl = arg(args, 2);
        let defaulted = arg(args, 3) != 0;
        let layout = self.descriptor_layout();
        let mut control = self.memory.read_u16(descriptor + 2).unwrap_or(0);
        control &= !(SE_DACL_PRESENT | SE_DACL_DEFAULTED);
        if present {
            control |= SE_DACL_PRESENT;
        }
        if defaulted {
            control |= SE_DACL_DEFAULTED;
        }
        let _ = self.memory.write_u16(descriptor + 2, control);
        self.write_ptr_at(descriptor + layout.dacl, if present { dacl } else { 0 });
        self.last_error = 0;
        1
    }

    /// `GetSecurityDescriptorDacl(pSD, lpbDaclPresent, pDacl, lpbDaclDefaulted)`.
    pub(crate) fn security_get_sd_dacl(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let layout = self.descriptor_layout();
        let control = self.memory.read_u16(descriptor + 2).unwrap_or(0);
        let present = control & SE_DACL_PRESENT != 0;
        let dacl = if present {
            self.read_ptr_at(descriptor + layout.dacl)
        } else {
            0
        };
        let defaulted = control & SE_DACL_DEFAULTED != 0;
        if arg(args, 1) != 0 {
            let _ = self.memory.write_u32(arg(args, 1), u32::from(present));
        }
        if arg(args, 2) != 0 {
            let ptr = arg(args, 2);
            self.write_ptr_at(ptr, dacl);
        }
        if arg(args, 3) != 0 {
            let _ = self.memory.write_u32(arg(args, 3), u32::from(defaulted));
        }
        self.last_error = 0;
        1
    }

    /// Shared `GetSecurityDescriptorOwner/Group/Sacl`.
    fn security_get_sd_component(&mut self, args: &[u64], which: u8) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let layout = self.descriptor_layout();
        let (at, present_bit, defaulted_bit) = match which {
            0 => (layout.owner, 0, SE_OWNER_DEFAULTED),
            1 => (layout.group, 0, SE_GROUP_DEFAULTED),
            _ => (layout.sacl, SE_SACL_PRESENT, SE_SACL_DEFAULTED),
        };
        let control = self.memory.read_u16(descriptor + 2).unwrap_or(0);
        let present = present_bit == 0 || control & present_bit != 0;
        let pointer = if present { self.read_ptr_at(descriptor + at) } else { 0 };
        if arg(args, 1) != 0 {
            let out = arg(args, 1);
            self.write_ptr_at(out, pointer);
        }
        if arg(args, 2) != 0 {
            let _ = self
                .memory
                .write_u32(arg(args, 2), u32::from(control & defaulted_bit != 0));
        }
        self.last_error = 0;
        1
    }

    /// `GetSecurityDescriptorOwner(pSD, ppsidOwner, lpbOwnerDefaulted)`.
    pub(crate) fn security_get_sd_owner(&mut self, args: &[u64]) -> u64 {
        self.security_get_sd_component(args, 0)
    }

    /// `GetSecurityDescriptorGroup(pSD, ppsidGroup, lpbGroupDefaulted)`.
    pub(crate) fn security_get_sd_group(&mut self, args: &[u64]) -> u64 {
        self.security_get_sd_component(args, 1)
    }

    /// `GetSecurityDescriptorSacl(pSD, lpbSaclPresent, pSacl, lpbSaclDefaulted)`.
    pub(crate) fn security_get_sd_sacl(&mut self, args: &[u64]) -> u64 {
        self.security_get_sd_component(args, 2)
    }

    /// `GetSecurityDescriptorControl(pSD, pControl, pRevision)`.
    pub(crate) fn security_get_sd_control(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        if descriptor == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let revision = self.memory.read_u8(descriptor).unwrap_or(0);
        let control = self.memory.read_u16(descriptor + 2).unwrap_or(0);
        if arg(args, 1) != 0 {
            let _ = self.memory.write_u16(arg(args, 1), control);
        }
        if arg(args, 2) != 0 {
            let _ = self.memory.write_u16(arg(args, 2), u16::from(revision));
        }
        self.last_error = 0;
        1
    }

    /// `IsValidSecurityDescriptor(pSD)`.
    pub(crate) fn security_is_valid_sd(&mut self, args: &[u64]) -> u64 {
        let descriptor = arg(args, 0);
        let valid = descriptor != 0
            && self.memory.read_u8(descriptor).unwrap_or(0) == SECURITY_DESCRIPTOR_REVISION;
        u64::from(valid)
    }

    // ----- SIDs ----------------------------------------------------------

    /// `GetLengthSid(pSid)`.
    pub(crate) fn security_get_length_sid(&mut self, args: &[u64]) -> u64 {
        read_sid(&self.memory, arg(args, 0)).map_or(0, |sid| sid.len() as u64)
    }

    /// `IsValidSid(pSid)`.
    pub(crate) fn security_is_valid_sid(&mut self, args: &[u64]) -> u64 {
        u64::from(read_sid(&self.memory, arg(args, 0)).is_some())
    }

    /// `CopySid(nDestinationSidLength, pDestinationSid, pSourceSid)`.
    pub(crate) fn security_copy_sid(&mut self, args: &[u64]) -> u64 {
        let capacity = arg(args, 0);
        let destination = arg(args, 1);
        let Some(source) = read_sid(&self.memory, arg(args, 2)) else {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        };
        if destination == 0 || capacity < source.len() as u64 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write(destination, &source);
        self.last_error = 0;
        1
    }

    /// `GetSidSubAuthority(pSid, nSubAuthority)`: address of the entry.
    pub(crate) fn security_get_sid_sub_authority(&mut self, args: &[u64]) -> u64 {
        let sid = arg(args, 0);
        let index = arg(args, 1);
        let Some(bytes) = read_sid(&self.memory, sid) else {
            return 0;
        };
        let count = u64::from(bytes[1]);
        if index >= count {
            return 0;
        }
        sid + 8 + index * 4
    }

    /// `AllocateAndInitializeSid(pIdentifierAuthority, nSubAuthorityCount,
    /// sub0..sub7, pSid)`.
    pub(crate) fn security_allocate_sid(&mut self, args: &[u64]) -> u64 {
        let authority_ptr = arg(args, 0);
        let count = arg(args, 1);
        let out = arg(args, 10);
        if authority_ptr == 0 || out == 0 || count > 8 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let mut authority = [0u8; 6];
        if self.memory.read(authority_ptr, &mut authority).is_err() {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let length = 8 + count * 4;
        let handle = self.heap.default_handle();
        let Ok(sid) = self.heap.alloc(handle, length) else {
            self.last_error = ERROR_NOT_ENOUGH_MEMORY;
            return 0;
        };
        let _ = self.memory.write_u8(sid, 1);
        let _ = self.memory.write_u8(sid + 1, count as u8);
        let _ = self.memory.write(sid + 2, &authority);
        for i in 0..count {
            let sub = arg(args, 2 + i as usize) as u32;
            let _ = self.memory.write_u32(sid + 8 + i * 4, sub);
        }
        self.write_ptr_at(out, sid);
        self.last_error = 0;
        1
    }

    /// `FreeSid(pSid)`.
    pub(crate) fn security_free_sid(&mut self, args: &[u64]) -> u64 {
        let sid = arg(args, 0);
        if sid != 0 {
            let _ = self.heap.free(self.heap.default_handle(), sid);
        }
        0
    }

    /// `ConvertStringSidToSidW(StringSid, ppSid)`: parse `S-1-5-18-...`.
    pub(crate) fn security_convert_string_sid(&mut self, args: &[u64]) -> u64 {
        let text_ptr = arg(args, 0);
        let out = arg(args, 1);
        if text_ptr == 0 || out == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let text = match crate::string::read_wide_cstring(&self.memory, text_ptr, 256) {
            Ok(text) => text,
            Err(_) => {
                self.last_error = ERROR_INVALID_SID as u32;
                return 0;
            }
        };
        let mut parts = text.trim().split('-');
        if parts.next() != Some("S") {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        }
        let Some(revision) = parts.next().and_then(|p| p.parse::<u8>().ok()) else {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        };
        let Some(authority) = parts.next().and_then(|p| p.parse::<u64>().ok()) else {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        };
        if revision != 1 || authority > 0xffff_ffff_ffff {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        }
        let mut sub_authorities = Vec::new();
        for part in parts {
            match part.parse::<u32>() {
                Ok(value) => sub_authorities.push(value),
                Err(_) => {
                    self.last_error = ERROR_INVALID_SID as u32;
                    return 0;
                }
            }
        }
        if sub_authorities.len() > 15 {
            self.last_error = ERROR_INVALID_SID as u32;
            return 0;
        }
        let authority_bytes = authority.to_be_bytes();
        let length = 8 + sub_authorities.len() as u64 * 4;
        let handle = self.heap.default_handle();
        let Ok(sid) = self.heap.alloc(handle, length) else {
            self.last_error = ERROR_NOT_ENOUGH_MEMORY;
            return 0;
        };
        let _ = self.memory.write_u8(sid, revision);
        let _ = self.memory.write_u8(sid + 1, sub_authorities.len() as u8);
        let _ = self.memory.write(sid + 2, &authority_bytes[2..]);
        for (i, sub) in sub_authorities.iter().enumerate() {
            let _ = self.memory.write_u32(sid + 8 + i as u64 * 4, *sub);
        }
        self.write_ptr_at(out, sid);
        self.last_error = 0;
        1
    }

    /// `BuildTrusteeWithSidW(pTrustee, pSid)`: zero the TRUSTEE and set the
    /// SID form with `ptstrName = pSid`.
    pub(crate) fn security_build_trustee_with_sid(&mut self, args: &[u64]) -> u64 {
        let trustee = arg(args, 0);
        let sid = arg(args, 1);
        if trustee == 0 {
            return 0;
        }
        let arch = self.security_arch();
        let size = if arch == GuestArch::X64 { 32 } else { 20 };
        let _ = self.memory.write(trustee, &vec![0u8; size]);
        let form_at = if arch == GuestArch::X64 { 12 } else { 8 };
        let name_at = if arch == GuestArch::X64 { 24 } else { 16 };
        let _ = self.memory.write_u32(trustee + form_at, TRUSTEE_IS_SID);
        write_ptr(&mut self.memory, arch, trustee + name_at, sid);
        0
    }

    // ----- ACLs ----------------------------------------------------------

    /// `InitializeAcl(pAcl, nAclLength, dwAclRevision)`.
    pub(crate) fn security_initialize_acl(&mut self, args: &[u64]) -> u64 {
        let acl = arg(args, 0);
        let length = arg(args, 1);
        let revision = arg(args, 2);
        // ACL length is a u16 field (max 64 KiB); an uncapped guest
        // length forced a huge host allocation before any validation.
        if acl == 0 || length < 8 || length > u64::from(u16::MAX) || (revision != 2 && revision != 4) {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let _ = self.memory.write(acl, &vec![0u8; length as usize]);
        let _ = self.memory.write_u8(acl, revision as u8);
        let _ = self.memory.write_u16(acl + 2, length as u16);
        self.last_error = 0;
        1
    }

    /// `IsValidAcl(pAcl)`.
    pub(crate) fn security_is_valid_acl(&mut self, args: &[u64]) -> u64 {
        u64::from(read_acl(&self.memory, arg(args, 0)).is_some())
    }

    /// `SetEntriesInAclA/W(cCountOfExplicitEntries, pListOfExplicitEntries,
    /// pOldAcl, pNewAcl)`.
    pub(crate) fn security_set_entries_in_acl(&mut self, args: &[u64]) -> u64 {
        let count = arg(args, 0).min(1024);
        let entries = arg(args, 1);
        let old_acl = arg(args, 2);
        let out = arg(args, 3);
        if out == 0 {
            return ERROR_INVALID_PARAMETER_CODE;
        }
        self.write_ptr_at(out, 0);
        let arch = self.security_arch();
        let x64 = arch == GuestArch::X64;
        let entry_stride = if x64 { 48 } else { 32 };
        let trustee_at = if x64 { 16 } else { 12 };
        let trustee_form_at = trustee_at + if x64 { 12 } else { 8 };
        let trustee_name_at = trustee_at + if x64 { 24 } else { 16 };
        let mut aces: Vec<Vec<u8>> = Vec::new();
        for index in 0..count {
            let entry = entries + index * entry_stride;
            let mask = self.memory.read_u32(entry).unwrap_or(0);
            let mode = self.memory.read_u32(entry + 4).unwrap_or(0);
            let inheritance = self.memory.read_u32(entry + 8).unwrap_or(0);
            let form = self.memory.read_u32(entry + trustee_form_at).unwrap_or(0);
            if form != TRUSTEE_IS_SID {
                return ERROR_INVALID_PARAMETER_CODE;
            }
            let sid_ptr = self.read_ptr_at(entry + trustee_name_at);
            let Some(sid) = read_sid(&self.memory, sid_ptr) else {
                return ERROR_INVALID_SID;
            };
            let ace_type = match mode {
                GRANT_ACCESS | SET_ACCESS => Some(ACCESS_ALLOWED_ACE_TYPE),
                DENY_ACCESS => Some(ACCESS_DENIED_ACE_TYPE),
                SET_AUDIT_SUCCESS | SET_AUDIT_FAILURE => Some(SYSTEM_AUDIT_ACE_TYPE),
                REVOKE_ACCESS => None,
                _ => return ERROR_INVALID_PARAMETER_CODE,
            };
            if let Some(ace_type) = ace_type {
                let flags = (inheritance & 0xff) as u8;
                let size = 8 + sid.len() as u16;
                let mut ace = Vec::with_capacity(size as usize);
                ace.push(ace_type);
                ace.push(flags);
                ace.extend_from_slice(&size.to_le_bytes());
                ace.extend_from_slice(&mask.to_le_bytes());
                ace.extend_from_slice(&sid);
                aces.push(ace);
            }
        }
        if old_acl != 0 {
            if let Some(old) = read_acl(&self.memory, old_acl) {
                let count_old = u16::from_le_bytes([old[4], old[5]]) as usize;
                let mut cursor = 8usize;
                for _ in 0..count_old {
                    if cursor + 4 > old.len() {
                        break;
                    }
                    let size = u16::from_le_bytes([old[cursor + 2], old[cursor + 3]]) as usize;
                    if size < 4 || cursor + size > old.len() {
                        break;
                    }
                    aces.push(old[cursor..cursor + size].to_vec());
                    cursor += size;
                }
            }
        }
        let acl = build_acl(&aces);
        let handle = self.heap.default_handle();
        let Ok(address) = self.heap.alloc(handle, acl.len() as u64) else {
            return ERROR_NOT_ENOUGH_MEMORY_CODE;
        };
        let _ = self.memory.write(address, &acl);
        self.write_ptr_at(out, address);
        ERROR_SUCCESS_CODE
    }

    // ----- per-object security info -------------------------------------

    fn security_handle_valid(&self, handle: u64) -> bool {
        self.files.is_open(handle)
            || self.registry.is_open(handle)
            || self.handles.get(handle).is_some()
    }

    /// `GetSecurityInfo(handle, objectType, securityInfo, ppOwner, ppGroup,
    /// ppDacl, ppSacl, ppSecurityDescriptor)`.
    pub(crate) fn security_get_security_info(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let info = arg(args, 2) as u32;
        if !self.security_handle_valid(handle) {
            self.last_error = ERROR_INVALID_HANDLE;
            return ERROR_INVALID_HANDLE_CODE;
        }
        let stored = self.security.stored.get(&handle).cloned().unwrap_or_default();
        let owner = stored.owner.unwrap_or_else(local_system_sid);
        let group = stored.group.unwrap_or_else(everyone_sid);
        let dacl = stored.dacl.unwrap_or_else(|| {
            build_acl(&[allowed_ace(&everyone_sid(), 0x001f_01ff, 0)])
        });
        let owner = if info & OWNER_SECURITY_INFORMATION != 0 {
            Some(owner)
        } else {
            None
        };
        let group = if info & GROUP_SECURITY_INFORMATION != 0 {
            Some(group)
        } else {
            None
        };
        let dacl = if info & DACL_SECURITY_INFORMATION != 0 {
            Some(dacl)
        } else {
            None
        };
        let arch = self.security_arch();
        let layout = descriptor_layout(arch);
        let block = build_self_relative_descriptor(
            arch,
            owner.as_deref(),
            group.as_deref(),
            dacl.as_deref(),
        );
        let handle_heap = self.heap.default_handle();
        let Ok(address) = self.heap.alloc(handle_heap, block.len() as u64) else {
            return ERROR_NOT_ENOUGH_MEMORY_CODE;
        };
        let _ = self.memory.write(address, &block);
        // Outputs are absolute pointers into the descriptor.
        let owner_offset = u32::from_le_bytes(
            block[layout.owner as usize..layout.owner as usize + 4]
                .try_into()
                .unwrap_or([0; 4]),
        ) as u64;
        let group_offset = u32::from_le_bytes(
            block[layout.group as usize..layout.group as usize + 4]
                .try_into()
                .unwrap_or([0; 4]),
        ) as u64;
        let dacl_offset = u32::from_le_bytes(
            block[layout.dacl as usize..layout.dacl as usize + 4]
                .try_into()
                .unwrap_or([0; 4]),
        ) as u64;
        for (ptr, offset) in [
            (arg(args, 3), owner_offset),
            (arg(args, 4), group_offset),
            (arg(args, 5), dacl_offset),
        ] {
            if ptr != 0 {
                self.write_ptr_at(ptr, if offset == 0 { 0 } else { address + offset });
            }
        }
        if arg(args, 6) != 0 {
            let ptr = arg(args, 6);
            self.write_ptr_at(ptr, 0); // no SACL is modelled
        }
        if arg(args, 7) != 0 {
            let ptr = arg(args, 7);
            self.write_ptr_at(ptr, address);
        }
        self.last_error = 0;
        ERROR_SUCCESS_CODE
    }

    /// `SetSecurityInfo(handle, objectType, securityInfo, psidOwner,
    /// psidGroup, pDacl, pSacl)`: records the values for later queries.
    pub(crate) fn security_set_security_info(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let info = arg(args, 2) as u32;
        if !self.security_handle_valid(handle) {
            self.last_error = ERROR_INVALID_HANDLE;
            return ERROR_INVALID_HANDLE_CODE;
        }
        let mut stored = self.security.stored.get(&handle).cloned().unwrap_or_default();
        if info & OWNER_SECURITY_INFORMATION != 0 {
            stored.owner = read_sid(&self.memory, arg(args, 3));
        }
        if info & GROUP_SECURITY_INFORMATION != 0 {
            stored.group = read_sid(&self.memory, arg(args, 4));
        }
        if info & DACL_SECURITY_INFORMATION != 0 {
            stored.dacl = read_acl(&self.memory, arg(args, 5));
        }
        self.security.stored.insert(handle, stored);
        self.last_error = 0;
        ERROR_SUCCESS_CODE
    }

    // ----- event log -----------------------------------------------------

    /// `RegisterEventSourceW(lpUNCServerName, lpSourceName)`.
    pub(crate) fn security_register_event_source(&mut self, args: &[u64]) -> u64 {
        let source_ptr = arg(args, 1);
        if source_ptr == 0 {
            self.last_error = ERROR_INVALID_PARAMETER;
            return 0;
        }
        let source = match crate::string::read_wide_cstring(&self.memory, source_ptr, 256) {
            Ok(source) => source,
            Err(_) => {
                self.last_error = ERROR_INVALID_PARAMETER;
                return 0;
            }
        };
        let handle = self.security.next_event_source;
        self.security.next_event_source += 1;
        self.security.event_sources.insert(handle, source);
        self.last_error = 0;
        handle
    }

    /// `ReportEventW(hEventLog, wType, wCategory, dwEventID, lpUserSid,
    /// wNumStrings, dwDataSize, lpStrings, lpRawData)`.
    pub(crate) fn security_report_event(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        let Some(source) = self.security.event_sources.get(&handle).cloned() else {
            self.last_error = ERROR_INVALID_HANDLE;
            return 0;
        };
        let event_type = arg(args, 1) as u16;
        let category = arg(args, 2) as u16;
        let event_id = arg(args, 3) as u32;
        let user_sid = arg(args, 4);
        let string_count = arg(args, 5).min(64);
        let data_size = arg(args, 6).min(1 << 16);
        let strings_ptr = arg(args, 7);
        let data_ptr = arg(args, 8);
        let mut strings = Vec::new();
        let arch = self.security_arch();
        for i in 0..string_count {
            let ptr = read_ptr(&self.memory, arch, strings_ptr + i * arch.bytes() as u64);
            if ptr == 0 {
                strings.push(String::new());
            } else {
                strings.push(
                    crate::string::read_wide_cstring(&self.memory, ptr, 4096).unwrap_or_default(),
                );
            }
        }
        let mut data = vec![0u8; data_size as usize];
        if data_size > 0 {
            let _ = self.memory.read(data_ptr, &mut data);
        }
        if self.security.event_log.len() >= 1024 {
            self.security.event_log.remove(0);
        }
        self.security.event_log.push(EventRecord {
            source,
            event_type,
            category,
            event_id,
            user_sid,
            strings,
            data,
        });
        self.last_error = 0;
        1
    }

    /// `DeregisterEventSource(hEventLog)`.
    pub(crate) fn security_deregister_event_source(&mut self, args: &[u64]) -> u64 {
        let handle = arg(args, 0);
        if self.security.event_sources.remove(&handle).is_some() {
            1
        } else {
            self.last_error = ERROR_INVALID_HANDLE;
            0
        }
    }

    // ----- secur32 (SSPI) -------------------------------------------------

    fn sspi_write_handle(&mut self, at: u64, value: u64) {
        if at != 0 {
            self.write_ptr_at(at, value);
        }
    }

    /// `AcquireCredentialsHandleW`: no security package is modelled, so the
    /// handle is cleared and `SEC_E_UNSUPPORTED_FUNCTION` is returned.
    pub(crate) fn sspi_acquire_credentials(&mut self, args: &[u64]) -> u64 {
        self.sspi_write_handle(arg(args, 7), 0);
        let expiry = arg(args, 8);
        if expiry != 0 {
            let _ = self.memory.write_u64(expiry, 0);
            let _ = self.memory.write_u64(expiry + 8, 0);
        }
        SEC_E_UNSUPPORTED_FUNCTION
    }

    /// `FreeCredentialsHandle`.
    pub(crate) fn sspi_free_credentials(&mut self, _args: &[u64]) -> u64 {
        SEC_E_INVALID_HANDLE
    }

    /// `InitializeSecurityContextW`.
    ///
    /// Params: 0 phCredential, 1 phContext, 2 pszTargetName,
    /// 3 fContextReq, 4 Reserved1, 5 TargetDataRep, 6 pInput,
    /// 7 Reserved2, 8 pOutput, 9 phNewContext (out), 10 ptsExpiry
    /// (out, 8-byte TimeStamp). The old code wrote the context handle
    /// to arg 8 (pOutput — corrupting the guest output descriptor)
    /// and an expiry to a nonexistent arg 11.
    pub(crate) fn sspi_initialize_context(&mut self, args: &[u64]) -> u64 {
        self.sspi_write_handle(arg(args, 9), 0);
        if arg(args, 10) != 0 {
            let _ = self.memory.write_u64(arg(args, 10), 0);
        }
        SEC_E_UNSUPPORTED_FUNCTION
    }

    /// `DeleteSecurityContext`.
    pub(crate) fn sspi_delete_context(&mut self, _args: &[u64]) -> u64 {
        SEC_E_INVALID_HANDLE
    }

    /// `FreeContextBuffer`: release a buffer handed out by a package (none
    /// are), so only heap blocks are freed.
    pub(crate) fn sspi_free_context_buffer(&mut self, args: &[u64]) -> u64 {
        let ptr = arg(args, 0);
        if ptr == 0 {
            return SEC_E_INVALID_HANDLE;
        }
        if self.heap.free(self.heap.default_handle(), ptr) {
            0
        } else {
            SEC_E_INVALID_HANDLE
        }
    }

    /// `QueryContextAttributesW`.
    pub(crate) fn sspi_query_context_attributes(&mut self, args: &[u64]) -> u64 {
        if arg(args, 2) != 0 {
            let size = match arg(args, 1) as u32 {
                0 => 20, // SECPKG_ATTR_SIZES (SecPkgContext_Sizes: 5 DWORDs)
                _ => 0,
            };
            let _ = self.memory.write(arg(args, 2), &vec![0u8; size as usize]);
        }
        SEC_E_INVALID_TOKEN
    }

    /// `QuerySecurityPackageInfoW(pszPackageName, ppPackageInfo)`.
    pub(crate) fn sspi_query_package_info(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            self.write_ptr_at(arg(args, 1), 0);
        }
        SEC_E_SECPKG_NOT_FOUND
    }

    // ----- ncrypt --------------------------------------------------------

    /// `NCryptOpenStorageProvider(phProvider, pszProviderName, dwFlags)`.
    pub(crate) fn ncrypt_open_provider(&mut self, args: &[u64]) -> u64 {
        let out = arg(args, 0);
        if out == 0 {
            return NTE_INVALID_HANDLE;
        }
        let handle = self.security.next_ncrypt;
        self.security.next_ncrypt += 1;
        self.security.ncrypt_objects.insert(handle);
        self.write_ptr_at(out, handle);
        ERROR_SUCCESS_CODE
    }

    /// `NCryptIsAlgSupported(hProvider, pszAlgId, dwFlags)`: no asymmetric
    /// algorithms are modelled, so every algorithm reports
    /// `NTE_NOT_SUPPORTED`.
    pub(crate) fn ncrypt_is_alg_supported(&mut self, args: &[u64]) -> u64 {
        if !self.security.ncrypt_objects.contains(&arg(args, 0)) {
            return NTE_INVALID_HANDLE;
        }
        NTE_NOT_SUPPORTED
    }

    /// `NCryptOpenKey(...)`: no persisted keys exist.
    pub(crate) fn ncrypt_open_key(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            self.write_ptr_at(arg(args, 1), 0);
        }
        NTE_BAD_KEYSET
    }

    /// `NCryptCreatePersistedKey(...)`: key creation is not modelled.
    pub(crate) fn ncrypt_create_key(&mut self, args: &[u64]) -> u64 {
        if arg(args, 1) != 0 {
            self.write_ptr_at(arg(args, 1), 0);
        }
        NTE_NOT_SUPPORTED
    }

    /// `NCryptFinalizeKey(hKey, dwFlags)`.
    pub(crate) fn ncrypt_finalize_key(&mut self, _args: &[u64]) -> u64 {
        NTE_INVALID_HANDLE
    }

    /// `NCryptImportKey(...)`.
    pub(crate) fn ncrypt_import_key(&mut self, args: &[u64]) -> u64 {
        if arg(args, 4) != 0 {
            self.write_ptr_at(arg(args, 4), 0);
        }
        NTE_NOT_SUPPORTED
    }

    /// `NCryptExportKey(...)`.
    pub(crate) fn ncrypt_export_key(&mut self, args: &[u64]) -> u64 {
        if arg(args, 6) != 0 {
            let _ = self.memory.write_u32(arg(args, 6), 0);
        }
        NTE_INVALID_HANDLE
    }

    /// `NCryptGetProperty(...)`.
    pub(crate) fn ncrypt_get_property(&mut self, args: &[u64]) -> u64 {
        if arg(args, 4) != 0 {
            let _ = self.memory.write_u32(arg(args, 4), 0);
        }
        NTE_INVALID_HANDLE
    }

    /// `NCryptSignHash(...)`.
    pub(crate) fn ncrypt_sign_hash(&mut self, args: &[u64]) -> u64 {
        if arg(args, 6) != 0 {
            let _ = self.memory.write_u32(arg(args, 6), 0);
        }
        NTE_INVALID_HANDLE
    }

    /// `NCryptFreeObject(hObject)`.
    pub(crate) fn ncrypt_free_object(&mut self, args: &[u64]) -> u64 {
        if self.security.ncrypt_objects.remove(&arg(args, 0)) {
            ERROR_SUCCESS_CODE
        } else {
            NTE_INVALID_HANDLE
        }
    }
}

// ----- thunks ------------------------------------------------------------

macro_rules! thunk {
    ($name:ident, $method:ident) => {
        fn $name(w: &mut Win32, args: &[u64]) -> u64 {
            w.$method(args)
        }
    };
}

thunk!(initialize_sd, security_initialize_sd);
thunk!(set_sd_dacl, security_set_sd_dacl);
thunk!(get_sd_dacl, security_get_sd_dacl);
thunk!(get_sd_owner, security_get_sd_owner);
thunk!(get_sd_group, security_get_sd_group);
thunk!(get_sd_sacl, security_get_sd_sacl);
thunk!(get_sd_control, security_get_sd_control);
thunk!(is_valid_sd, security_is_valid_sd);
thunk!(initialize_acl, security_initialize_acl);
thunk!(is_valid_acl, security_is_valid_acl);
thunk!(is_valid_sid, security_is_valid_sid);
thunk!(get_length_sid, security_get_length_sid);
thunk!(copy_sid, security_copy_sid);
thunk!(get_sid_sub_authority, security_get_sid_sub_authority);
thunk!(allocate_sid, security_allocate_sid);
thunk!(free_sid, security_free_sid);
thunk!(convert_string_sid, security_convert_string_sid);
thunk!(build_trustee_with_sid, security_build_trustee_with_sid);
thunk!(set_entries_in_acl, security_set_entries_in_acl);
thunk!(get_security_info, security_get_security_info);
thunk!(set_security_info, security_set_security_info);
thunk!(register_event_source, security_register_event_source);
thunk!(report_event, security_report_event);
thunk!(deregister_event_source, security_deregister_event_source);
thunk!(open_process_token, security_open_process_token);
thunk!(open_thread_token, security_open_thread_token);
thunk!(duplicate_token, security_duplicate_token);
thunk!(get_token_information, security_get_token_information);
thunk!(impersonate_logged_on_user, security_impersonate_logged_on_user);
thunk!(revert_to_self, security_revert_to_self);
thunk!(get_effective_rights, security_get_effective_rights);
thunk!(lookup_account_sid_w, security_lookup_account_sid_w);
thunk!(get_named_security_info_w, security_get_named_security_info_w);
thunk!(set_named_security_info_w, security_set_named_security_info_w);
thunk!(allocate_locally_unique_id, security_allocate_locally_unique_id);
thunk!(privilege_check, security_privilege_check);
thunk!(lookup_privilege_value_a, security_lookup_privilege_value_a);
thunk!(event_register, security_event_register);
thunk!(event_unregister, security_event_unregister);
thunk!(event_write, security_event_write);
thunk!(event_set_information, security_event_set_information);
thunk!(trace_message, security_trace_message);
thunk!(
    reg_notify_change_key_value,
    security_reg_notify_change_key_value
);
thunk!(acquire_credentials, sspi_acquire_credentials);
thunk!(free_credentials, sspi_free_credentials);
thunk!(initialize_context, sspi_initialize_context);
thunk!(delete_context, sspi_delete_context);
thunk!(free_context_buffer, sspi_free_context_buffer);
thunk!(query_context_attributes, sspi_query_context_attributes);
thunk!(query_package_info, sspi_query_package_info);
thunk!(ncrypt_provider_open, ncrypt_open_provider);
thunk!(ncrypt_alg_supported, ncrypt_is_alg_supported);
thunk!(ncrypt_key_open, ncrypt_open_key);
thunk!(ncrypt_key_create, ncrypt_create_key);
thunk!(ncrypt_key_finalize, ncrypt_finalize_key);
thunk!(ncrypt_key_import, ncrypt_import_key);
thunk!(ncrypt_key_export, ncrypt_export_key);
thunk!(ncrypt_property_get, ncrypt_get_property);
thunk!(ncrypt_sign, ncrypt_sign_hash);
thunk!(ncrypt_free, ncrypt_free_object);

/// Register the advapi32 security tail, event log, secur32 and ncrypt
/// exports (idempotent).
pub fn register_security_modules(win32: &mut Win32) {
    if win32
        .proc_address("advapi32.dll", "InitializeSecurityDescriptor")
        .is_some()
    {
        return;
    }
    let advapi: &[(&str, crate::api::NativeThunk)] = &[
        ("InitializeSecurityDescriptor", initialize_sd),
        ("SetSecurityDescriptorDacl", set_sd_dacl),
        ("GetSecurityDescriptorDacl", get_sd_dacl),
        ("GetSecurityDescriptorOwner", get_sd_owner),
        ("GetSecurityDescriptorGroup", get_sd_group),
        ("GetSecurityDescriptorSacl", get_sd_sacl),
        ("GetSecurityDescriptorControl", get_sd_control),
        ("IsValidSecurityDescriptor", is_valid_sd),
        ("InitializeAcl", initialize_acl),
        ("IsValidAcl", is_valid_acl),
        ("IsValidSid", is_valid_sid),
        ("GetLengthSid", get_length_sid),
        ("CopySid", copy_sid),
        ("GetSidSubAuthority", get_sid_sub_authority),
        ("AllocateAndInitializeSid", allocate_sid),
        ("FreeSid", free_sid),
        ("ConvertStringSidToSidW", convert_string_sid),
        ("BuildTrusteeWithSidW", build_trustee_with_sid),
        ("SetEntriesInAclA", set_entries_in_acl),
        ("SetEntriesInAclW", set_entries_in_acl),
        ("GetSecurityInfo", get_security_info),
        ("SetSecurityInfo", set_security_info),
        ("RegisterEventSourceW", register_event_source),
        ("ReportEventW", report_event),
        ("DeregisterEventSource", deregister_event_source),
        ("OpenProcessToken", open_process_token),
        ("OpenThreadToken", open_thread_token),
        ("DuplicateToken", duplicate_token),
        ("GetTokenInformation", get_token_information),
        ("ImpersonateLoggedOnUser", impersonate_logged_on_user),
        ("RevertToSelf", revert_to_self),
        ("GetEffectiveRightsFromAclW", get_effective_rights),
        ("LookupAccountSidW", lookup_account_sid_w),
        ("GetNamedSecurityInfoW", get_named_security_info_w),
        ("SetNamedSecurityInfoW", set_named_security_info_w),
        ("AllocateLocallyUniqueId", allocate_locally_unique_id),
        ("PrivilegeCheck", privilege_check),
        ("LookupPrivilegeValueA", lookup_privilege_value_a),
        ("LookupPrivilegeValueW", lookup_privilege_value_a),
        ("EventRegister", event_register),
        ("EventUnregister", event_unregister),
        ("EventWriteTransfer", event_write),
        ("EventSetInformation", event_set_information),
        ("TraceMessage", trace_message),
        ("RegNotifyChangeKeyValue", reg_notify_change_key_value),
    ];
    for &(name, thunk) in advapi {
        let _ = win32.register_native_export("advapi32.dll", name, thunk);
    }
    let _ = win32.register_native_export(
        "api-ms-win-security-lsalookup-ansi-l2-1-0.dll",
        "LookupPrivilegeValueA",
        lookup_privilege_value_a,
    );
    let secur32: &[(&str, crate::api::NativeThunk)] = &[
        ("AcquireCredentialsHandleW", acquire_credentials),
        ("FreeCredentialsHandle", free_credentials),
        ("InitializeSecurityContextW", initialize_context),
        ("DeleteSecurityContext", delete_context),
        ("FreeContextBuffer", free_context_buffer),
        ("QueryContextAttributesW", query_context_attributes),
        ("QuerySecurityPackageInfoW", query_package_info),
    ];
    for &(name, thunk) in secur32 {
        let _ = win32.register_native_export("secur32.dll", name, thunk);
    }
    let ncrypt: &[(&str, crate::api::NativeThunk)] = &[
        ("NCryptOpenStorageProvider", ncrypt_provider_open),
        ("NCryptIsAlgSupported", ncrypt_alg_supported),
        ("NCryptOpenKey", ncrypt_key_open),
        ("NCryptCreatePersistedKey", ncrypt_key_create),
        ("NCryptFinalizeKey", ncrypt_key_finalize),
        ("NCryptImportKey", ncrypt_key_import),
        ("NCryptExportKey", ncrypt_key_export),
        ("NCryptGetProperty", ncrypt_property_get),
        ("NCryptSignHash", ncrypt_sign),
        ("NCryptFreeObject", ncrypt_free),
    ];
    for &(name, thunk) in ncrypt {
        let _ = win32.register_native_export("ncrypt.dll", name, thunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::Protect;

    fn allocate(w: &mut Win32, size: u64) -> u64 {
        w.memory.allocate(size, Protect::ReadWrite).unwrap()
    }

    #[test]
    fn token_lifecycle_named_security_and_etw() {
        let mut w = Win32::new();
        let read_ptr = |w: &Win32, at: u64| -> u64 {
            if w.arch() == GuestArch::X64 {
                w.memory.read_u64(at).unwrap_or(0)
            } else {
                u64::from(w.memory.read_u32(at).unwrap_or(0))
            }
        };
        let out = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "OpenProcessToken",
                &[u64::MAX, 0xF01FF, out]
            ),
            Some(1)
        );
        let token = read_ptr(&w, out);
        assert_ne!(token, 0);
        // TokenType (8) = primary (1).
        let buf = allocate(&mut w, 64);
        let ret = allocate(&mut w, 4);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "GetTokenInformation",
                &[token, 8, buf, 64, ret]
            ),
            Some(1)
        );
        assert_eq!(w.memory.read_u32(ret).unwrap(), 4);
        assert_eq!(w.memory.read_u32(buf).unwrap(), 1);
        // TokenUser (1): SID pointer written.
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "GetTokenInformation",
                &[token, 1, buf, 64, ret]
            ),
            Some(1)
        );
        assert_ne!(read_ptr(&w, buf), 0);
        // Duplicate -> impersonation level 2.
        let out2 = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "DuplicateToken",
                &[token, 2, out2]
            ),
            Some(1)
        );
        let dup = read_ptr(&w, out2);
        assert_ne!(dup, 0);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "GetTokenInformation",
                &[dup, 9, buf, 64, ret]
            ),
            Some(1)
        );
        assert_eq!(w.memory.read_u32(buf).unwrap(), 2);
        // Impersonate -> OpenThreadToken works; revert -> fails NO_TOKEN.
        assert_eq!(
            w.dispatch("advapi32.dll", "ImpersonateLoggedOnUser", &[dup]),
            Some(1)
        );
        let out3 = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "OpenThreadToken",
                &[0, 0xF01FF, 0, out3]
            ),
            Some(1)
        );
        assert_eq!(
            w.dispatch("advapi32.dll", "RevertToSelf", &[]),
            Some(1)
        );
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "OpenThreadToken",
                &[0, 0xF01FF, 0, out3]
            ),
            Some(0)
        );
        assert_eq!(w.last_error, 1344);
        // PrivilegeCheck: nothing held.
        let privset = allocate(&mut w, 16);
        let result = allocate(&mut w, 4);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "PrivilegeCheck",
                &[token, privset, result]
            ),
            Some(1)
        );
        assert_eq!(w.memory.read_u32(result).unwrap(), 0);
        // AllocateLocallyUniqueId increments.
        let luid1 = allocate(&mut w, 8);
        let luid2 = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch("advapi32.dll", "AllocateLocallyUniqueId", &[luid1]),
            Some(1)
        );
        assert_eq!(
            w.dispatch("advapi32.dll", "AllocateLocallyUniqueId", &[luid2]),
            Some(1)
        );
        assert_ne!(
            w.memory.read_u64(luid1).unwrap(),
            w.memory.read_u64(luid2).unwrap()
        );
        // LookupAccountSidW for the sandbox user SID.
        let sid = allocate(&mut w, 64);
        w.memory.write(sid, &sandbox_user_sid()).unwrap();
        let name_buf = allocate(&mut w, 128);
        let name_size = allocate(&mut w, 4);
        let dom_buf = allocate(&mut w, 128);
        let dom_size = allocate(&mut w, 4);
        let use_out = allocate(&mut w, 4);
        w.memory.write_u32(name_size, 64).unwrap();
        w.memory.write_u32(dom_size, 64).unwrap();
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "LookupAccountSidW",
                &[0, sid, name_buf, name_size, dom_buf, dom_size, use_out]
            ),
            Some(1)
        );
        assert_eq!(w.memory.read_u32(use_out).unwrap(), 1);
        let first = w.memory.read_u16(name_buf).unwrap();
        assert_eq!(char::from_u32(u32::from(first)), Some('u'));
        // Named security info against a sandbox file.
        let host_root =
            std::env::temp_dir().join(format!("nexarch-sectest-{}", std::process::id()));
        std::fs::create_dir_all(&host_root).unwrap();
        std::fs::write(host_root.join("obj.txt"), b"x").unwrap();
        w.set_sandbox_policy(crate::files::SandboxPolicy::with_root("C:\\", &host_root));
        let obj = allocate(&mut w, 64);
        for (i, unit) in "C:\\obj.txt"
            .encode_utf16()
            .chain(std::iter::once(0))
            .enumerate()
        {
            w.memory.write_u16(obj + i as u64 * 2, unit).unwrap();
        }
        let owner_out = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "GetNamedSecurityInfoW",
                &[obj, 1, 0x1, owner_out, 0, 0, 0]
            ),
            Some(0)
        );
        assert_ne!(read_ptr(&w, owner_out), 0);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "SetNamedSecurityInfoW",
                &[obj, 1, 0x4, 0, 0, 0, 0]
            ),
            Some(0)
        );
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "RegNotifyChangeKeyValue",
                &[0, 1, 0, 0, 0]
            ),
            Some(50)
        );
        // ETW register/write/unregister.
        let guid = allocate(&mut w, 16);
        let reg_out = allocate(&mut w, 8);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "EventRegister",
                &[guid, 0, 0, reg_out]
            ),
            Some(0)
        );
        let handle = read_ptr(&w, reg_out);
        assert_ne!(handle, 0);
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "EventWriteTransfer",
                &[handle, 0, 0, 0, 0]
            ),
            Some(0)
        );
        assert_eq!(
            w.dispatch("advapi32.dll", "EventUnregister", &[handle]),
            Some(0)
        );
        assert_eq!(
            w.dispatch(
                "advapi32.dll",
                "EventWriteTransfer",
                &[handle, 0, 0, 0, 0]
            ),
            Some(6)
        );
        let _ = std::fs::remove_dir_all(&host_root);
    }

    #[test]
    fn descriptor_layout_matches_pointer_width() {
        assert_eq!(descriptor_layout(GuestArch::X86).size, 20);
        assert_eq!(descriptor_layout(GuestArch::X86).dacl, 16);
        assert_eq!(descriptor_layout(GuestArch::X64).size, 40);
        assert_eq!(descriptor_layout(GuestArch::X64).dacl, 32);
    }

    #[test]
    fn initialize_and_set_dacl_round_trip_x64() {
        let mut w = Win32::new();
        let sd = allocate(&mut w, 0x30);
        let acl = allocate(&mut w, 0x40);
        assert_eq!(w.security_initialize_sd(&[sd, 1]), 1);
        assert_eq!(w.memory.read_u8(sd).unwrap(), 1);
        assert_eq!(w.security_initialize_acl(&[acl, 0x40, 2]), 1);
        assert_eq!(w.memory.read_u16(acl + 2).unwrap(), 0x40);
        assert_eq!(w.security_set_sd_dacl(&[sd, 1, acl, 0]), 1);
        assert_eq!(w.memory.read_u16(sd + 2).unwrap(), SE_DACL_PRESENT);
        assert_eq!(w.memory.read_u64(sd + 32).unwrap(), acl);
        let present = allocate(&mut w, 4);
        let out_acl = allocate(&mut w, 8);
        let defaulted = allocate(&mut w, 4);
        assert_eq!(
            w.security_get_sd_dacl(&[sd, present, out_acl, defaulted]),
            1
        );
        assert_eq!(w.memory.read_u32(present).unwrap(), 1);
        assert_eq!(w.memory.read_u64(out_acl).unwrap(), acl);
        assert_eq!(w.memory.read_u32(defaulted).unwrap(), 0);
        // Setting present = FALSE clears the pointer.
        assert_eq!(w.security_set_sd_dacl(&[sd, 0, acl, 1]), 1);
        assert_eq!(w.memory.read_u16(sd + 2).unwrap(), SE_DACL_DEFAULTED);
        assert_eq!(w.memory.read_u64(sd + 32).unwrap(), 0);
        assert_eq!(w.security_get_sd_dacl(&[sd, present, out_acl, defaulted]), 1);
        assert_eq!(w.memory.read_u32(present).unwrap(), 0);
        assert_eq!(w.memory.read_u32(defaulted).unwrap(), 1);
    }

    #[test]
    fn descriptor_layout_x86_uses_32_bit_slots() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let sd = allocate(&mut w, 0x20);
        let acl = allocate(&mut w, 0x20);
        assert_eq!(w.security_initialize_sd(&[sd, 1]), 1);
        assert_eq!(w.security_set_sd_dacl(&[sd, 1, acl, 0]), 1);
        assert_eq!(w.memory.read_u32(sd + 16).unwrap(), acl as u32);
        let out = allocate(&mut w, 4);
        assert_eq!(w.security_get_sd_dacl(&[sd, 0, out, 0]), 1);
        assert_eq!(u64::from(w.memory.read_u32(out).unwrap()), acl);
        // Revision must be 1.
        assert_eq!(w.security_initialize_sd(&[sd, 2]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_PARAMETER);
    }

    #[test]
    fn owner_and_group_accessors() {
        let mut w = Win32::new();
        let sd = allocate(&mut w, 0x30);
        assert_eq!(w.security_initialize_sd(&[sd, 1]), 1);
        let out = allocate(&mut w, 8);
        assert_eq!(w.security_get_sd_owner(&[sd, out, 0]), 1);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
        let control = allocate(&mut w, 4);
        let revision = allocate(&mut w, 4);
        assert_eq!(w.security_get_sd_control(&[sd, control, revision]), 1);
        assert_eq!(w.memory.read_u16(control).unwrap(), 0);
        assert_eq!(w.memory.read_u16(revision).unwrap(), 1);
        assert_eq!(w.security_is_valid_sd(&[sd]), 1);
        assert_eq!(w.security_is_valid_sd(&[0]), 0);
    }

    #[test]
    fn allocate_initialize_and_free_sid() {
        let mut w = Win32::new();
        // SECURITY_NT_AUTHORITY = {0,0,0,0,0,5}: 6 bytes big-endian.
        let authority = allocate(&mut w, 6);
        w.memory.write(authority, &[0, 0, 0, 0, 0, 5]).unwrap();
        let out = allocate(&mut w, 8);
        assert_eq!(
            w.security_allocate_sid(&[authority, 2, 32, 544, 0, 0, 0, 0, 0, 0, out]),
            1
        );
        let sid = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u8(sid).unwrap(), 1);
        assert_eq!(w.memory.read_u8(sid + 1).unwrap(), 2);
        assert_eq!(w.memory.read_u8(sid + 7).unwrap(), 5);
        assert_eq!(w.memory.read_u32(sid + 8).unwrap(), 32);
        assert_eq!(w.memory.read_u32(sid + 12).unwrap(), 544);
        assert_eq!(w.security_get_length_sid(&[sid]), 16);
        assert_eq!(w.security_is_valid_sid(&[sid]), 1);
        let sub = w.security_get_sid_sub_authority(&[sid, 1]);
        assert_eq!(sub, sid + 12);
        assert_eq!(w.memory.read_u32(sub).unwrap(), 544);
        assert_eq!(w.security_get_sid_sub_authority(&[sid, 2]), 0);
        // CopySid honors the destination capacity.
        let copy = allocate(&mut w, 16);
        assert_eq!(w.security_copy_sid(&[8, copy, sid]), 0);
        assert_eq!(w.security_copy_sid(&[16, copy, sid]), 1);
        assert_eq!(w.memory.read_u32(copy + 12).unwrap(), 544);
        assert_eq!(w.security_free_sid(&[sid]), 0);
        // Too many sub-authorities is a parameter error.
        assert_eq!(
            w.security_allocate_sid(&[authority, 9, 0, 0, 0, 0, 0, 0, 0, 0, out]),
            0
        );
    }

    #[test]
    fn string_sid_parsing() {
        let mut w = Win32::new();
        let text = allocate(&mut w, 0x40);
        crate::string::write_wide_cstring(&mut w.memory, text, "S-1-5-18").unwrap();
        let out = allocate(&mut w, 8);
        assert_eq!(w.security_convert_string_sid(&[text, out]), 1);
        let sid = w.memory.read_u64(out).unwrap();
        assert_eq!(w.memory.read_u8(sid + 1).unwrap(), 1);
        assert_eq!(w.memory.read_u8(sid + 7).unwrap(), 5);
        assert_eq!(w.memory.read_u32(sid + 8).unwrap(), 18);
        assert_eq!(w.security_is_valid_sid(&[sid]), 1);
        // Malformed input fails with ERROR_INVALID_SID.
        crate::string::write_wide_cstring(&mut w.memory, text, "not-a-sid").unwrap();
        assert_eq!(w.security_convert_string_sid(&[text, out]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_SID as u32);
    }

    #[test]
    fn set_entries_in_acl_builds_aces() {
        let mut w = Win32::new();
        // A SID for Everyone (S-1-1-0).
        let sid = allocate(&mut w, 12);
        w.memory.write(sid, &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        let entries = allocate(&mut w, 0x30);
        w.memory.write_u32(entries, 0x0010_0000).unwrap(); // mask
        w.memory.write_u32(entries + 4, GRANT_ACCESS).unwrap();
        w.memory.write_u32(entries + 8, 0).unwrap();
        w.memory.write_u32(entries + 16 + 12, TRUSTEE_IS_SID).unwrap();
        w.memory.write_u64(entries + 16 + 24, sid).unwrap();
        let out = allocate(&mut w, 8);
        assert_eq!(w.security_set_entries_in_acl(&[1, entries, 0, out]), 0);
        let acl = w.memory.read_u64(out).unwrap();
        assert_ne!(acl, 0);
        assert_eq!(w.memory.read_u8(acl).unwrap(), ACL_REVISION);
        assert_eq!(w.memory.read_u16(acl + 4).unwrap(), 1);
        let ace_size = w.memory.read_u16(acl + 8 + 2).unwrap();
        assert_eq!(u64::from(ace_size), 8 + 12);
        assert_eq!(w.memory.read_u8(acl + 8).unwrap(), ACCESS_ALLOWED_ACE_TYPE);
        assert_eq!(w.memory.read_u32(acl + 8 + 4).unwrap(), 0x0010_0000);
    }

    #[test]
    fn set_entries_in_acl_x86_layout() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let sid = allocate(&mut w, 12);
        w.memory.write(sid, &[1, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0]).unwrap();
        // x86 EXPLICIT_ACCESS is 32 bytes: mask @0, mode @4, inheritance @8,
        // TRUSTEE @12 (form @20, ptstrName @28).
        let entries = allocate(&mut w, 0x20);
        w.memory.write_u32(entries, 0x1234).unwrap();
        w.memory.write_u32(entries + 4, DENY_ACCESS).unwrap();
        w.memory.write_u32(entries + 20, TRUSTEE_IS_SID).unwrap();
        w.memory.write_u32(entries + 28, sid as u32).unwrap();
        let out = allocate(&mut w, 4);
        assert_eq!(w.security_set_entries_in_acl(&[1, entries, 0, out]), 0);
        let acl = u64::from(w.memory.read_u32(out).unwrap());
        assert_ne!(acl, 0);
        assert_eq!(w.memory.read_u8(acl + 8).unwrap(), ACCESS_DENIED_ACE_TYPE);
        assert_eq!(w.memory.read_u32(acl + 12).unwrap(), 0x1234);
        assert_eq!(w.memory.read_u16(acl + 4).unwrap(), 1);
    }

    #[test]
    fn get_and_set_security_info_record_per_handle() {
        let mut w = Win32::new();
        // Use a thread handle as the object handle.
        let handle = w.call(crate::api::ApiFn::GetCurrentThread, &[]);
        let sd_out = allocate(&mut w, 8);
        let dacl_out = allocate(&mut w, 8);
        assert_eq!(
            w.security_get_security_info(&[handle, 1, u64::from(DACL_SECURITY_INFORMATION), 0, 0, dacl_out, 0, sd_out]),
            0
        );
        let sd = w.memory.read_u64(sd_out).unwrap();
        assert_ne!(sd, 0);
        let dacl = w.memory.read_u64(dacl_out).unwrap();
        assert_ne!(dacl, 0);
        assert_eq!(w.memory.read_u16(dacl + 4).unwrap(), 1);
        // Replace the DACL with an empty one and read it back.
        let empty = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u8(empty, ACL_REVISION).unwrap();
        w.memory.write_u16(empty + 2, 8).unwrap();
        assert_eq!(
            w.security_set_security_info(&[handle, 1, u64::from(DACL_SECURITY_INFORMATION), 0, 0, empty, 0]),
            0
        );
        assert_eq!(
            w.security_get_security_info(&[handle, 1, u64::from(DACL_SECURITY_INFORMATION), 0, 0, dacl_out, 0, sd_out]),
            0
        );
        // The returned DACL is a fresh copy with the recorded contents.
        let recorded = w.memory.read_u64(dacl_out).unwrap();
        assert_ne!(recorded, 0);
        assert_eq!(w.memory.read_u8(recorded).unwrap(), ACL_REVISION);
        assert_eq!(w.memory.read_u16(recorded + 2).unwrap(), 8);
        // Invalid handle.
        assert_eq!(
            w.security_get_security_info(&[0xdead, 1, u64::from(DACL_SECURITY_INFORMATION), 0, 0, 0, 0, sd_out]),
            u64::from(ERROR_INVALID_HANDLE)
        );
    }

    #[test]
    fn get_security_info_x86_writes_32_bit_descriptor() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let handle = w.call(crate::api::ApiFn::GetCurrentThread, &[]);
        let sd_out = allocate(&mut w, 4);
        let dacl_out = allocate(&mut w, 4);
        assert_eq!(
            w.security_get_security_info(
                &[handle, 1, u64::from(DACL_SECURITY_INFORMATION), 0, 0, dacl_out, 0, sd_out]
            ),
            0
        );
        // x86 SECURITY_DESCRIPTOR: 20 bytes, Dacl offset at 16, 32-bit outputs.
        let sd = u64::from(w.memory.read_u32(sd_out).unwrap());
        assert_ne!(sd, 0);
        assert_eq!(w.memory.read_u8(sd).unwrap(), SECURITY_DESCRIPTOR_REVISION);
        let dacl_offset = u64::from(w.memory.read_u32(sd + 16).unwrap());
        assert_ne!(dacl_offset, 0);
        let dacl = u64::from(w.memory.read_u32(dacl_out).unwrap());
        assert_eq!(dacl, sd + dacl_offset);
        assert_eq!(w.memory.read_u8(dacl).unwrap(), ACL_REVISION);
    }

    #[test]
    fn event_source_reports_and_deregisters() {
        let mut w = Win32::new();
        let name = allocate(&mut w, 0x40);
        crate::string::write_wide_cstring(&mut w.memory, name, "NexTest").unwrap();
        let handle = w.security_register_event_source(&[0, name]);
        assert_ne!(handle, 0);
        let message = allocate(&mut w, 0x40);
        crate::string::write_wide_cstring(&mut w.memory, message, "boom").unwrap();
        let strings = allocate(&mut w, 8);
        w.memory.write_u64(strings, message).unwrap();
        assert_eq!(w.security_report_event(&[handle, 1, 2, 42, 0, 1, 0, strings, 0]), 1);
        assert_eq!(w.security.event_log.len(), 1);
        assert_eq!(w.security.event_log[0].event_id, 42);
        assert_eq!(w.security.event_log[0].strings, vec!["boom".to_owned()]);
        assert_eq!(w.security_deregister_event_source(&[handle]), 1);
        assert!(w.security.event_sources.is_empty());
        // Reporting to a closed source fails.
        assert_eq!(w.security_report_event(&[handle, 1, 2, 43, 0, 0, 0, 0, 0]), 0);
        assert_eq!(w.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn sspi_and_ncrypt_report_unsupported() {
        let mut w = Win32::new();
        let cred = allocate(&mut w, 8);
        w.memory.write_u64(cred, 0xdead).unwrap();
        assert_eq!(
            w.sspi_acquire_credentials(&[0, 0, 0, 0, 0, 0, 0, cred, 0]),
            SEC_E_UNSUPPORTED_FUNCTION
        );
        assert_eq!(w.memory.read_u64(cred).unwrap(), 0);
        assert_eq!(w.sspi_free_credentials(&[cred]), SEC_E_INVALID_HANDLE);
        assert_eq!(w.sspi_query_package_info(&[0, cred]), SEC_E_SECPKG_NOT_FOUND);
        assert_eq!(w.sspi_delete_context(&[0]), SEC_E_INVALID_HANDLE);

        let provider = allocate(&mut w, 8);
        assert_eq!(w.ncrypt_open_provider(&[provider, 0, 0]), 0);
        let provider_handle = w.memory.read_u64(provider).unwrap();
        assert_ne!(provider_handle, 0);
        assert_eq!(w.ncrypt_is_alg_supported(&[provider_handle, 0, 0]), NTE_NOT_SUPPORTED);
        let key = allocate(&mut w, 8);
        assert_eq!(w.ncrypt_open_key(&[provider_handle, key, 0, 0, 0]), NTE_BAD_KEYSET);
        assert_eq!(w.memory.read_u64(key).unwrap(), 0);
        assert_eq!(w.ncrypt_free_object(&[provider_handle]), 0);
        assert_eq!(w.ncrypt_free_object(&[provider_handle]), NTE_INVALID_HANDLE);
    }

    #[test]
    fn security_exports_dispatch_by_name() {
        let mut w = Win32::new();
        let sd = allocate(&mut w, 0x30);
        assert_eq!(
            w.dispatch("advapi32.dll", "InitializeSecurityDescriptor", &[sd, 1]),
            Some(1)
        );
        assert_eq!(
            w.dispatch("advapi32.dll", "GetSecurityDescriptorDacl", &[sd, 0, 0, 0]),
            Some(1)
        );
        assert_eq!(
            w.dispatch("secur32.dll", "QuerySecurityPackageInfoW", &[0, 0]),
            Some(SEC_E_SECPKG_NOT_FOUND)
        );
        assert_eq!(
            w.dispatch("ncrypt.dll", "NCryptFreeObject", &[0]),
            Some(NTE_INVALID_HANDLE)
        );
    }
}
