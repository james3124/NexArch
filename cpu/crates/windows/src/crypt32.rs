//! Crypt32 certificate parsing and guest `CERT_CONTEXT` construction.
//!
//! The certificate store surface used to be entirely inert: `CertOpenSystemStore`
//! returned a handle and every enumeration returned NULL.  This module parses
//! real X.509 DER (RFC 5280) and materialises the Windows structures a guest
//! expects:
//!
//! * [`Certificate`] - the fields `CERT_INFO` exposes (version, serial,
//!   signature algorithm, issuer/subject names, validity, public key,
//!   unique ids and extensions).
//! * [`build_context`] - allocates a `CERT_CONTEXT`, its `CERT_INFO`, and every
//!   variable-length blob in guest memory, returning the guest address and the
//!   allocation record used by `CertFreeCertificateContext`.
//!
//! Structure layouts follow the platform headers for both guest pointer
//! widths; the caller passes the session [`GuestArch`].

use nexarch_common::{GuestArch, GuestMemory, Protect, Result};

use crate::memory::WindowsMemory;

const TAG_BOOLEAN: u8 = 0x01;
const TAG_INTEGER: u8 = 0x02;
const TAG_BIT_STRING: u8 = 0x03;
const TAG_OCTET_STRING: u8 = 0x04;
const TAG_OID: u8 = 0x06;
const TAG_UTC_TIME: u8 = 0x17;
const TAG_GENERALIZED_TIME: u8 = 0x18;
const TAG_SEQUENCE: u8 = 0x30;

/// Seconds between the Windows epoch (1601-01-01) and the Unix epoch.
const FILETIME_EPOCH_OFFSET: i64 = 11_644_473_600;

/// An `AlgorithmIdentifier` as stored in `CERT_INFO`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlgorithmIdentifier {
    /// Dotted object id, e.g. `1.2.840.113549.1.1.11`.
    pub oid: String,
    /// The encoded parameters TLV (usually `NULL`), empty when absent.
    pub parameters: Vec<u8>,
}

/// A parsed `SubjectPublicKeyInfo`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublicKeyInfo {
    /// Key algorithm and its parameters.
    pub algorithm: AlgorithmIdentifier,
    /// The public key bits, without the unused-bit count byte.
    pub public_key: Vec<u8>,
    /// Number of padding bits in the final key byte.
    pub unused_bits: u32,
}

/// One X.509 v3 extension.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extension {
    /// Extension object id.
    pub oid: String,
    /// Whether the extension is marked critical.
    pub critical: bool,
    /// The inner DER value (content of the extension's OCTET STRING).
    pub value: Vec<u8>,
}

/// The certificate fields `CERT_INFO` exposes to guest code.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Certificate {
    /// Zero-based version: v1 = 0, v2 = 1, v3 = 2.
    pub version: u32,
    /// Raw INTEGER content bytes of the serial number.
    pub serial_number: Vec<u8>,
    /// Signature algorithm copied from `tbsCertificate`.
    pub signature_algorithm: AlgorithmIdentifier,
    /// Full DER of the issuer `Name`.
    pub issuer: Vec<u8>,
    /// `notBefore` as a Windows `FILETIME`.
    pub not_before: u64,
    /// `notAfter` as a Windows `FILETIME`.
    pub not_after: u64,
    /// Full DER of the subject `Name`.
    pub subject: Vec<u8>,
    /// Subject public key and algorithm.
    pub subject_public_key_info: PublicKeyInfo,
    /// `issuerUniqueID` (bit string content, unused-bit count).
    pub issuer_unique_id: Option<(Vec<u8>, u32)>,
    /// `subjectUniqueID` (bit string content, unused-bit count).
    pub subject_unique_id: Option<(Vec<u8>, u32)>,
    /// Parsed extensions in certificate order.
    pub extensions: Vec<Extension>,
}

/// One DER TLV: its tag, content bytes and the complete encoding.
#[derive(Clone, Copy, Debug)]
struct Tlv<'a> {
    tag: u8,
    content: &'a [u8],
    raw: &'a [u8],
}

/// Minimal DER reader (definite lengths only; that is all X.509 uses).
#[derive(Clone, Copy, Debug)]
struct Der<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Der<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn read_tlv(&mut self) -> Option<Tlv<'a>> {
        let start = self.pos;
        let tag = *self.data.get(self.pos)?;
        self.pos += 1;
        let first = *self.data.get(self.pos)?;
        self.pos += 1;
        let len = if first & 0x80 == 0 {
            usize::from(first)
        } else {
            let count = usize::from(first & 0x7f);
            // X.509 lengths are small; reject indefinite (count 0) and absurd
            // encodings instead of looping.
            if count == 0 || count > 4 {
                return None;
            }
            let mut len = 0usize;
            for _ in 0..count {
                len = (len << 8) | usize::from(*self.data.get(self.pos)?);
                self.pos += 1;
            }
            len
        };
        let end = self.pos.checked_add(len)?;
        let content = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(Tlv {
            tag,
            content,
            raw: &self.data[start..end],
        })
    }
}

/// Parse an X.509 DER certificate. Returns `None` for malformed input.
#[must_use]
pub fn parse_certificate(der: &[u8]) -> Option<Certificate> {
    let mut outer = Der::new(der);
    let certificate = outer.read_tlv()?;
    if certificate.tag != TAG_SEQUENCE || !outer.is_empty() {
        return None;
    }
    let mut body = Der::new(certificate.content);
    let tbs = body.read_tlv()?;
    if tbs.tag != TAG_SEQUENCE {
        return None;
    }
    // signatureAlgorithm and signatureValue are validated for shape only; the
    // CERT_INFO signature algorithm comes from the TBS copy, as on Windows.
    if body.read_tlv()?.tag != TAG_SEQUENCE {
        return None;
    }
    if body.read_tlv()?.tag != TAG_BIT_STRING {
        return None;
    }
    if !body.is_empty() {
        return None;
    }
    parse_tbs(tbs.content)
}

fn parse_tbs(data: &[u8]) -> Option<Certificate> {
    let mut d = Der::new(data);
    let mut cert = Certificate::default();
    let mut field = d.read_tlv()?;
    if field.tag == 0xa0 {
        // version [0] EXPLICIT INTEGER DEFAULT v1
        let mut version = Der::new(field.content);
        let value = version.read_tlv()?;
        if value.tag != TAG_INTEGER {
            return None;
        }
        cert.version = decode_small_uint(value.content)?;
        field = d.read_tlv()?;
    }
    if field.tag != TAG_INTEGER {
        return None;
    }
    cert.serial_number = field.content.to_vec();

    let algorithm = d.read_tlv()?;
    if algorithm.tag != TAG_SEQUENCE {
        return None;
    }
    cert.signature_algorithm = parse_algorithm(algorithm.content)?;

    let issuer = d.read_tlv()?;
    if issuer.tag != TAG_SEQUENCE {
        return None;
    }
    cert.issuer = issuer.raw.to_vec();

    let validity = d.read_tlv()?;
    if validity.tag != TAG_SEQUENCE {
        return None;
    }
    let mut times = Der::new(validity.content);
    cert.not_before = parse_time(times.read_tlv()?)?;
    cert.not_after = parse_time(times.read_tlv()?)?;
    if !times.is_empty() {
        return None;
    }

    let subject = d.read_tlv()?;
    if subject.tag != TAG_SEQUENCE {
        return None;
    }
    cert.subject = subject.raw.to_vec();

    let spki = d.read_tlv()?;
    if spki.tag != TAG_SEQUENCE {
        return None;
    }
    cert.subject_public_key_info = parse_public_key_info(spki.content)?;

    while !d.is_empty() {
        let field = d.read_tlv()?;
        match field.tag {
            0x81 => cert.issuer_unique_id = Some(parse_implicit_bit_string(field.content)?),
            0x82 => cert.subject_unique_id = Some(parse_implicit_bit_string(field.content)?),
            0xa3 => cert.extensions = parse_extensions(field.content)?,
            _ => return None,
        }
    }
    Some(cert)
}

fn parse_algorithm(data: &[u8]) -> Option<AlgorithmIdentifier> {
    let mut d = Der::new(data);
    let oid = d.read_tlv()?;
    if oid.tag != TAG_OID {
        return None;
    }
    let oid = oid_to_string(oid.content)?;
    let parameters = if d.is_empty() {
        Vec::new()
    } else {
        d.read_tlv()?.raw.to_vec()
    };
    if !d.is_empty() {
        return None;
    }
    Some(AlgorithmIdentifier { oid, parameters })
}

fn parse_public_key_info(data: &[u8]) -> Option<PublicKeyInfo> {
    let mut d = Der::new(data);
    let algorithm = d.read_tlv()?;
    if algorithm.tag != TAG_SEQUENCE {
        return None;
    }
    let algorithm = parse_algorithm(algorithm.content)?;
    let key = d.read_tlv()?;
    if key.tag != TAG_BIT_STRING {
        return None;
    }
    let (&unused, bits) = key.content.split_first()?;
    Some(PublicKeyInfo {
        algorithm,
        public_key: bits.to_vec(),
        unused_bits: u32::from(unused),
    })
}

fn parse_implicit_bit_string(content: &[u8]) -> Option<(Vec<u8>, u32)> {
    let (&unused, bits) = content.split_first()?;
    Some((bits.to_vec(), u32::from(unused)))
}

fn parse_extensions(data: &[u8]) -> Option<Vec<Extension>> {
    let mut outer = Der::new(data);
    let sequence = outer.read_tlv()?;
    if sequence.tag != TAG_SEQUENCE {
        return None;
    }
    let mut d = Der::new(sequence.content);
    let mut extensions = Vec::new();
    while !d.is_empty() {
        let extension = d.read_tlv()?;
        if extension.tag != TAG_SEQUENCE {
            return None;
        }
        let mut e = Der::new(extension.content);
        let oid = e.read_tlv()?;
        if oid.tag != TAG_OID {
            return None;
        }
        let oid = oid_to_string(oid.content)?;
        let mut critical = false;
        let mut value = e.read_tlv()?;
        if value.tag == TAG_BOOLEAN {
            critical = value.content.iter().any(|&b| b != 0);
            value = e.read_tlv()?;
        }
        if value.tag != TAG_OCTET_STRING {
            return None;
        }
        extensions.push(Extension {
            oid,
            critical,
            value: value.content.to_vec(),
        });
    }
    Some(extensions)
}

fn decode_small_uint(bytes: &[u8]) -> Option<u32> {
    if bytes.len() > 4 {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        value = (value << 8) | u32::from(byte);
    }
    Some(value)
}

/// Decode a DER OBJECT IDENTIFIER into dotted decimal form.
#[must_use]
pub fn oid_to_string(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    // Every arc, including the first combined one, uses base-128 encoding.
    let mut values = Vec::new();
    let mut value = 0u64;
    let mut pending = false;
    for &byte in bytes {
        value = value
            .checked_mul(128)?
            .checked_add(u64::from(byte & 0x7f))?;
        pending = byte & 0x80 != 0;
        if !pending {
            values.push(value);
            value = 0;
        }
    }
    if pending {
        return None;
    }
    let first = values.first().copied()?;
    // X is capped at 2: 40*2 + Y covers every arc pair.
    let x = (first / 40).min(2);
    let mut parts = vec![x, first - 40 * x];
    parts.extend_from_slice(&values[1..]);
    Some(
        parts
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join("."),
    )
}

fn two_digits(bytes: &[u8], at: usize) -> Option<u32> {
    let a = *bytes.get(at)?;
    let b = *bytes.get(at + 1)?;
    if !a.is_ascii_digit() || !b.is_ascii_digit() {
        return None;
    }
    Some(u32::from(a - b'0') * 10 + u32::from(b - b'0'))
}

fn four_digits(bytes: &[u8], at: usize) -> Option<i64> {
    let mut value = 0i64;
    for i in 0..4 {
        let byte = *bytes.get(at + i)?;
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    Some(value)
}

/// Days from 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400; // [0, 399]
    let day_of_year = (153 * i64::from(if month > 2 { month - 3 } else { month + 9 }) + 2) / 5
        + i64::from(day)
        - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_time(tlv: Tlv<'_>) -> Option<u64> {
    let bytes = tlv.content;
    let (year, at) = match tlv.tag {
        TAG_UTC_TIME => {
            let yy = two_digits(bytes, 0)?;
            let year = if yy >= 50 {
                i64::from(1900 + yy)
            } else {
                i64::from(2000 + yy)
            };
            (year, 2)
        }
        TAG_GENERALIZED_TIME => (four_digits(bytes, 0)?, 4),
        _ => return None,
    };
    let month = two_digits(bytes, at)?;
    let day = two_digits(bytes, at + 2)?;
    let hour = two_digits(bytes, at + 4)?;
    let minute = two_digits(bytes, at + 6)?;
    // Seconds are optional in UTCTime.
    let second = if bytes.get(at + 8).is_some_and(u8::is_ascii_digit) {
        two_digits(bytes, at + 8)?
    } else {
        0
    };
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let unix = days_from_civil(year, month, day) * 86_400
        + i64::from(hour) * 3600
        + i64::from(minute) * 60
        + i64::from(second);
    let filetime = (unix + FILETIME_EPOCH_OFFSET) * 10_000_000;
    u64::try_from(filetime).ok()
}

/// Guest allocations owned by one `CERT_CONTEXT`.
#[derive(Clone, Debug)]
pub struct CertContextAllocation {
    /// Guest reservations composing the context; freed together.
    pub blocks: Vec<u64>,
    /// The DER certificate this context was built from.
    pub encoded: Vec<u8>,
    /// Live reference count (`CertDuplicateCertificateContext`).
    pub refs: u32,
    /// Position in the store when created by enumeration; `usize::MAX`
    /// otherwise.
    pub enum_index: usize,
}

impl Default for CertContextAllocation {
    fn default() -> Self {
        Self {
            blocks: Vec::new(),
            encoded: Vec::new(),
            refs: 1,
            enum_index: usize::MAX,
        }
    }
}

/// Build a guest `CERT_CONTEXT` (plus `CERT_INFO` and its blobs) for `encoded`.
///
/// Returns the guest address of the context and the allocation record, or
/// `None` when the certificate does not parse.  On failure any partial
/// allocations are released.
pub fn build_context(
    memory: &mut WindowsMemory,
    arch: GuestArch,
    encoded: &[u8],
    store: u64,
) -> Option<(u64, CertContextAllocation)> {
    let certificate = parse_certificate(encoded)?;
    let x64 = arch == GuestArch::X64;
    let mut blocks = Vec::new();
    match build_inner(memory, x64, encoded, store, &certificate, &mut blocks) {
        Some(context) => Some((
            context,
            CertContextAllocation {
                blocks,
                encoded: encoded.to_vec(),
                refs: 1,
                enum_index: usize::MAX,
            },
        )),
        None => {
            for &block in blocks.iter().rev() {
                let _ = memory.free(block);
            }
            None
        }
    }
}

/// Release every guest reservation owned by a context.
pub fn free_context(memory: &mut WindowsMemory, allocation: &CertContextAllocation) {
    for &block in allocation.blocks.iter().rev() {
        let _ = memory.free(block);
    }
}

fn build_inner(
    memory: &mut WindowsMemory,
    x64: bool,
    encoded: &[u8],
    store: u64,
    certificate: &Certificate,
    blocks: &mut Vec<u64>,
) -> Option<u64> {
    let encoded_at = alloc_bytes(memory, blocks, encoded)?;
    let info_size = if x64 { 208 } else { 112 };
    let info_at = alloc_zeroed(memory, blocks, info_size)?;
    fill_cert_info(memory, x64, certificate, info_at, blocks)?;
    let context_size = if x64 { 40 } else { 20 };
    let context_at = alloc_zeroed(memory, blocks, context_size)?;
    let p = ptr_size(x64);
    memory.write_u32(context_at, 1).ok()?; // X509_ASN_ENCODING
    write_ptr(memory, x64, context_at + p, encoded_at).ok()?;
    memory
        .write_u32(context_at + 2 * p, encoded.len() as u32)
        .ok()?;
    write_ptr(memory, x64, context_at + 3 * p, info_at).ok()?;
    write_ptr(memory, x64, context_at + 4 * p, store).ok()?;
    Some(context_at)
}

fn fill_cert_info(
    memory: &mut WindowsMemory,
    x64: bool,
    certificate: &Certificate,
    at: u64,
    blocks: &mut Vec<u64>,
) -> Option<()> {
    let p = ptr_size(x64);
    let blob = 2 * p;
    let algorithm = p + blob;
    let bit_blob = if x64 { 24 } else { 12 };

    memory.write_u32(at, certificate.version).ok()?;

    let mut cursor = at + p;
    write_blob(memory, x64, cursor, blocks, &certificate.serial_number)?;
    cursor += blob;

    write_algorithm(
        memory,
        x64,
        cursor,
        blocks,
        &certificate.signature_algorithm,
    )?;
    cursor += algorithm;

    write_blob(memory, x64, cursor, blocks, &certificate.issuer)?;
    cursor += blob;

    memory.write_u64(cursor, certificate.not_before).ok()?;
    memory.write_u64(cursor + 8, certificate.not_after).ok()?;
    cursor += 16;

    write_blob(memory, x64, cursor, blocks, &certificate.subject)?;
    cursor += blob;

    write_algorithm(
        memory,
        x64,
        cursor,
        blocks,
        &certificate.subject_public_key_info.algorithm,
    )?;
    cursor += algorithm;

    write_bit_blob(
        memory,
        x64,
        cursor,
        blocks,
        &certificate.subject_public_key_info.public_key,
        certificate.subject_public_key_info.unused_bits,
    )?;
    cursor += bit_blob;

    write_optional_bit_blob(
        memory,
        x64,
        cursor,
        blocks,
        certificate.issuer_unique_id.as_ref(),
    )?;
    cursor += bit_blob;
    write_optional_bit_blob(
        memory,
        x64,
        cursor,
        blocks,
        certificate.subject_unique_id.as_ref(),
    )?;
    cursor += bit_blob;

    memory
        .write_u32(cursor, certificate.extensions.len() as u32)
        .ok()?;
    let extension_array_at = align_up(cursor + 4, p);
    if !certificate.extensions.is_empty() {
        let extension_size = if x64 { 32 } else { 16 };
        let array = alloc_zeroed(
            memory,
            blocks,
            extension_size * certificate.extensions.len() as u64,
        )?;
        for (index, extension) in certificate.extensions.iter().enumerate() {
            fill_extension(
                memory,
                x64,
                array + extension_size * index as u64,
                extension,
                blocks,
            )?;
        }
        write_ptr(memory, x64, extension_array_at, array).ok()?;
    }
    Some(())
}

fn fill_extension(
    memory: &mut WindowsMemory,
    x64: bool,
    at: u64,
    extension: &Extension,
    blocks: &mut Vec<u64>,
) -> Option<()> {
    let p = ptr_size(x64);
    let oid = alloc_cstring(memory, blocks, &extension.oid)?;
    write_ptr(memory, x64, at, oid).ok()?;
    let critical_at = at + p;
    memory
        .write_u32(critical_at, if extension.critical { 1 } else { 0 })
        .ok()?;
    let value_at = align_up(critical_at + 4, p);
    write_blob(memory, x64, value_at, blocks, &extension.value)
}

fn write_algorithm(
    memory: &mut WindowsMemory,
    x64: bool,
    at: u64,
    blocks: &mut Vec<u64>,
    algorithm: &AlgorithmIdentifier,
) -> Option<()> {
    let p = ptr_size(x64);
    let oid = alloc_cstring(memory, blocks, &algorithm.oid)?;
    write_ptr(memory, x64, at, oid).ok()?;
    write_blob(memory, x64, at + p, blocks, &algorithm.parameters)
}

fn write_optional_bit_blob(
    memory: &mut WindowsMemory,
    x64: bool,
    at: u64,
    blocks: &mut Vec<u64>,
    value: Option<&(Vec<u8>, u32)>,
) -> Option<()> {
    if let Some((bits, unused)) = value {
        write_bit_blob(memory, x64, at, blocks, bits, *unused)
    } else {
        Some(())
    }
}

fn write_bit_blob(
    memory: &mut WindowsMemory,
    x64: bool,
    at: u64,
    blocks: &mut Vec<u64>,
    data: &[u8],
    unused_bits: u32,
) -> Option<()> {
    write_blob(memory, x64, at, blocks, data)?;
    memory.write_u32(at + 2 * ptr_size(x64), unused_bits).ok()
}

/// Write a `CRYPT_DATA_BLOB`-shaped field: `DWORD cbData` then `BYTE *pbData`
/// at the next pointer-aligned offset.
fn write_blob(
    memory: &mut WindowsMemory,
    x64: bool,
    at: u64,
    blocks: &mut Vec<u64>,
    data: &[u8],
) -> Option<()> {
    let p = ptr_size(x64);
    let pointer = alloc_bytes(memory, blocks, data)?;
    memory.write_u32(at, data.len() as u32).ok()?;
    write_ptr(memory, x64, at + p, pointer).ok()
}

fn alloc_bytes(memory: &mut WindowsMemory, blocks: &mut Vec<u64>, data: &[u8]) -> Option<u64> {
    if data.is_empty() {
        return Some(0);
    }
    let at = memory
        .allocate(data.len() as u64, Protect::ReadWrite)
        .ok()?;
    blocks.push(at);
    memory.write(at, data).ok()?;
    Some(at)
}

fn alloc_zeroed(memory: &mut WindowsMemory, blocks: &mut Vec<u64>, size: u64) -> Option<u64> {
    let at = memory.allocate(size, Protect::ReadWrite).ok()?;
    blocks.push(at);
    memory.write(at, &vec![0u8; size as usize]).ok()?;
    Some(at)
}

fn alloc_cstring(memory: &mut WindowsMemory, blocks: &mut Vec<u64>, text: &str) -> Option<u64> {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    alloc_bytes(memory, blocks, &bytes)
}

fn write_ptr(memory: &mut WindowsMemory, x64: bool, at: u64, value: u64) -> Result<()> {
    if x64 {
        memory.write_u64(at, value)
    } else {
        memory.write_u32(at, value as u32)
    }
}

const fn ptr_size(x64: bool) -> u64 {
    if x64 {
        8
    } else {
        4
    }
}

const fn align_up(value: u64, alignment: u64) -> u64 {
    (value + alignment - 1) & !(alignment - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT1: &[u8] = include_bytes!("../tests/data/cert1.der");
    const CERT2: &[u8] = include_bytes!("../tests/data/cert2.der");

    #[test]
    fn parses_a_real_certificate() {
        let cert = parse_certificate(CERT1).expect("cert1 parses");
        assert_eq!(cert.version, 2, "v3 certificate");
        assert_eq!(cert.serial_number, [0x12, 0x34, 0xab, 0xcd]);
        assert_eq!(cert.signature_algorithm.oid, "1.2.840.113549.1.1.11");
        assert_eq!(
            cert.subject_public_key_info.algorithm.oid,
            "1.2.840.113549.1.1.1"
        );
        assert_eq!(cert.subject_public_key_info.unused_bits, 0);
        assert!(!cert.subject_public_key_info.public_key.is_empty());
        // Names are kept as complete DER SEQUENCEs.
        assert_eq!(cert.issuer.first(), Some(&0x30));
        assert_eq!(cert.subject.first(), Some(&0x30));
        assert_eq!(cert.subject, cert.issuer, "self-signed");
        assert!(cert.not_after > cert.not_before);
        // Ten years minus the leap-day difference, in 100ns units.
        let span = cert.not_after - cert.not_before;
        assert!((span / 10_000_000) >= 3650 * 86_400 - 86_400);
        assert!(
            cert.extensions
                .iter()
                .any(|e| e.oid == "2.5.29.19" && e.critical),
            "basic constraints"
        );
        assert!(cert.extensions.iter().any(|e| e.oid == "2.5.29.14"));
    }

    #[test]
    fn second_certificate_differs() {
        let first = parse_certificate(CERT1).unwrap();
        let second = parse_certificate(CERT2).unwrap();
        assert_ne!(first.serial_number, second.serial_number);
        assert_ne!(first.subject, second.subject);
        assert_eq!(second.serial_number, [0x00, 0xff, 0x00, 0xff]);
    }

    #[test]
    fn filetime_matches_calendar_conversion() {
        // 2026-12-08T07:11:41Z from `openssl x509 -dates` for cert1.
        let expected_unix = {
            let days = days_from_civil(2026, 12, 8);
            days * 86_400 + 7 * 3600 + 11 * 60 + 41
        };
        let cert = parse_certificate(CERT1).unwrap();
        let unix = (cert.not_before / 10_000_000) as i64 - FILETIME_EPOCH_OFFSET;
        assert_eq!(unix, expected_unix);
    }

    #[test]
    fn parses_utc_and_generalized_times() {
        let utc = Tlv {
            tag: TAG_UTC_TIME,
            content: b"491231235959Z",
            raw: b"",
        };
        let generalized = Tlv {
            tag: TAG_GENERALIZED_TIME,
            content: b"20500101000000Z",
            raw: b"",
        };
        assert_eq!(
            parse_time(utc),
            Some((2_524_607_999 + FILETIME_EPOCH_OFFSET as u64) * 10_000_000)
        );
        assert!(parse_time(generalized).unwrap() > parse_time(utc).unwrap());
        // Two-digit year pivot: 50 -> 1950, 49 -> 2049.
        let y50 = Tlv {
            tag: TAG_UTC_TIME,
            content: b"500101000000Z",
            raw: b"",
        };
        let y49 = Tlv {
            tag: TAG_UTC_TIME,
            content: b"490101000000Z",
            raw: b"",
        };
        assert!(parse_time(y50).unwrap() < parse_time(y49).unwrap());
    }

    #[test]
    fn decodes_object_identifiers() {
        assert_eq!(
            oid_to_string(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]),
            Some("1.2.840.113549.1.1.11".to_owned())
        );
        assert_eq!(
            oid_to_string(&[0x55, 0x1d, 0x13]),
            Some("2.5.29.19".to_owned())
        );
        // 2.100.3: first byte 180, then 3.
        assert_eq!(
            oid_to_string(&[0x81, 0x34, 0x03]),
            Some("2.100.3".to_owned())
        );
        assert_eq!(oid_to_string(&[]), None);
        // Trailing continuation bit is malformed.
        assert_eq!(oid_to_string(&[0x2a, 0x86]), None);
    }

    #[test]
    fn rejects_malformed_der() {
        assert_eq!(parse_certificate(&[]), None);
        assert_eq!(parse_certificate(&[0x30, 0x80]), None, "indefinite length");
        assert_eq!(parse_certificate(&[0x30, 0x03, 0x02, 0x01]), None, "short");
        assert_eq!(parse_certificate(b"not a certificate"), None);
        let mut truncated = CERT1[..CERT1.len() - 1].to_vec();
        truncated.pop();
        assert_eq!(parse_certificate(&truncated), None);
    }
}
