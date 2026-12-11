//! The asset cooker: a tiny, dependency-free `.pak` writer and verifier.
//!
//! Format (all integers little-endian):
//!
//! ```text
//! header:  "CPGF" | u16 version=1 | u16 flags | u32 entry_count | u32 reserved
//! entry:   name[24] | u32 kind | u32 offset | u32 len | u32 crc32
//! data:    the entry payloads, `offset` bytes from the end of the entry table
//! ```
//!
//! The runtime side is `gfx_mem::Pak`, which maps 64 KiB pages on demand; the
//! cooker pads nothing because page boundaries are a property of file offsets,
//! not of entries.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use gfx_3d::Mesh;
use gfx_core::Rgba8;
use gfx_mem::{PAK_PAGE_SIZE, Pak};
use gfx_tex::Texture;

/// File magic.
pub const MAGIC: [u8; 4] = *b"CPGF";
/// Current format version.
pub const VERSION: u16 = 1;
/// Fixed header size.
pub const HEADER_SIZE: usize = 16;
/// Fixed entry size.
pub const ENTRY_SIZE: usize = 40;
/// Longest entry name, including the terminating zero padding.
pub const NAME_SIZE: usize = 24;

/// Entry payload kinds.
pub mod kind {
    /// `u32 width, u32 height, RGBA8 texels`.
    pub const TEXTURE_RGBA8: u32 = 1;
    /// `u32 vertices, u32 indices`, then 36-byte vertices and `u32` indices.
    pub const MESH: u32 = 2;
    /// UTF-8 text.
    pub const TEXT: u32 = 3;
}

/// One parsed directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: u32,
    /// Byte offset from the start of the data section.
    pub offset: u32,
    pub len: u32,
    pub crc: u32,
}

/// Result of a cook or verify pass.
#[derive(Clone, Debug)]
pub struct CookReport {
    pub path: String,
    pub bytes: usize,
    pub pages: usize,
    pub entries: Vec<Entry>,
    /// Total payload bytes read back and CRC-checked.
    pub verified_bytes: usize,
}

impl CookReport {
    /// True when the report contains at least one entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// CRC-32 (IEEE 802.3), bitwise so it needs no lookup table or crate.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn name_bytes(name: &str) -> [u8; NAME_SIZE] {
    let mut out = [0u8; NAME_SIZE];
    let bytes = name.as_bytes();
    let n = bytes.len().min(NAME_SIZE - 1);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

fn name_from(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn push_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn push_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn read_u32(bytes: &[u8], at: usize) -> io::Result<u32> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pak: truncated u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Serialize a mesh into the cooked payload format.
fn encode_mesh(mesh: &Mesh) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + mesh.vertices.len() * 36 + mesh.indices.len() * 4);
    push_u32(
        &mut out,
        u32::try_from(mesh.vertices.len()).unwrap_or(u32::MAX),
    );
    push_u32(
        &mut out,
        u32::try_from(mesh.indices.len()).unwrap_or(u32::MAX),
    );
    for v in &mesh.vertices {
        for f in [
            v.position.x,
            v.position.y,
            v.position.z,
            v.normal.x,
            v.normal.y,
            v.normal.z,
            v.uv.x,
            v.uv.y,
        ] {
            push_f32(&mut out, f);
        }
        out.extend_from_slice(&[v.color.r, v.color.g, v.color.b, v.color.a]);
    }
    for &i in &mesh.indices {
        push_u32(&mut out, i);
    }
    out
}

fn encode_texture(tex: &Texture) -> Vec<u8> {
    let level = tex.levels.first();
    let (w, h, data) = level.map_or((tex.width, tex.height, &[][..]), |l| {
        (l.width, l.height, l.data.as_slice())
    });
    let mut out = Vec::with_capacity(8 + data.len());
    push_u32(&mut out, w);
    push_u32(&mut out, h);
    out.extend_from_slice(data);
    out
}

/// The demo asset set: two textures, a mesh, and a manifest.
#[must_use]
pub fn demo_assets() -> Vec<(String, u32, Vec<u8>)> {
    let checker = Texture::checker(64, 64, Rgba8::rgb(220, 226, 236), Rgba8::rgb(44, 52, 70), 8);
    let ground = Texture::checker(32, 32, Rgba8::rgb(92, 140, 72), Rgba8::rgb(74, 116, 58), 4);
    let cube = Mesh::cube(1.0);

    let mut manifest = String::new();
    manifest.push_str("cpu-gfx demo asset pack\n");
    manifest.push_str("version 1\n");
    manifest.push_str("checker_64.rgba   kind=texture 64x64 rgba8\n");
    manifest.push_str("ground_32.rgba    kind=texture 32x32 rgba8\n");
    manifest.push_str("cube.mesh         kind=mesh    cube, 24 vertices, 36 indices\n");
    manifest.push_str("manifest.txt      kind=text   this file\n");

    vec![
        (
            "checker_64.rgba".to_owned(),
            kind::TEXTURE_RGBA8,
            encode_texture(&checker),
        ),
        (
            "ground_32.rgba".to_owned(),
            kind::TEXTURE_RGBA8,
            encode_texture(&ground),
        ),
        ("cube.mesh".to_owned(), kind::MESH, encode_mesh(&cube)),
        ("manifest.txt".to_owned(), kind::TEXT, manifest.into_bytes()),
    ]
}

/// Write a `.pak` containing `assets`. Returns the entries written.
pub fn write_pak(path: &Path, assets: &[(String, u32, Vec<u8>)]) -> io::Result<CookReport> {
    if assets.len() > u32::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "too many assets",
        ));
    }
    let mut table = Vec::with_capacity(assets.len() * ENTRY_SIZE);
    let mut data = Vec::new();
    let mut entries = Vec::with_capacity(assets.len());
    for (name, kind, payload) in assets {
        let offset = u32::try_from(data.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "asset pack too large"))?;
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "asset too large"))?;
        let crc = crc32(payload);
        table.extend_from_slice(&name_bytes(name));
        push_u32(&mut table, *kind);
        push_u32(&mut table, offset);
        push_u32(&mut table, len);
        push_u32(&mut table, crc);
        data.extend_from_slice(payload);
        entries.push(Entry {
            name: name.clone(),
            kind: *kind,
            offset,
            len,
            crc,
        });
    }

    let mut file_bytes = Vec::with_capacity(HEADER_SIZE + table.len() + data.len());
    file_bytes.extend_from_slice(&MAGIC);
    push_u16(&mut file_bytes, VERSION);
    push_u16(&mut file_bytes, 0);
    push_u32(&mut file_bytes, u32::try_from(assets.len()).unwrap_or(0));
    push_u32(&mut file_bytes, 0);
    file_bytes.extend_from_slice(&table);
    file_bytes.extend_from_slice(&data);

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = fs::File::create(path)?;
    file.write_all(&file_bytes)?;
    file.sync_all()?;

    Ok(CookReport {
        path: path.display().to_string(),
        bytes: file_bytes.len(),
        pages: file_bytes.len().div_ceil(PAK_PAGE_SIZE),
        entries,
        verified_bytes: 0,
    })
}

/// Cook the built-in demo asset set.
pub fn cook_demo(path: &Path) -> io::Result<CookReport> {
    write_pak(path, &demo_assets())
}

/// Read `[start, start + len)` from a `Pak`, copying across page boundaries.
fn read_range(pak: &mut Pak, start: usize, len: usize, frame: u64) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let mut pos = start;
    let end = start + len;
    while pos < end {
        let page = pos / PAK_PAGE_SIZE;
        let within = pos % PAK_PAGE_SIZE;
        let bytes = pak
            .page(page, frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let take = (bytes.len() - within).min(end - pos);
        let chunk = bytes.get(within..within + take).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "pak: page shorter than expected",
            )
        })?;
        out.extend_from_slice(chunk);
        pos += take;
    }
    Ok(out)
}

/// Open a `.pak`, parse its directory, and CRC-check every payload through
/// `gfx_mem::Pak`'s demand paging.
pub fn verify_pak(path: &Path) -> io::Result<CookReport> {
    let mut pak =
        Pak::open(path).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let file_len = pak.len();
    if file_len < HEADER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pak: file shorter than header",
        ));
    }
    let header = read_range(&mut pak, 0, HEADER_SIZE, 0)?;
    if header[..4] != MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "pak: bad magic"));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("pak: unsupported version {version}"),
        ));
    }
    let count = read_u32(&header, 8)? as usize;
    let table_len = count
        .checked_mul(ENTRY_SIZE)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pak: entry count overflow"))?;
    let data_start = HEADER_SIZE
        .checked_add(table_len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pak: table overflow"))?;
    if data_start > file_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "pak: truncated entry table",
        ));
    }

    let table = read_range(&mut pak, HEADER_SIZE, table_len, 0)?;
    let mut entries = Vec::with_capacity(count);
    let mut verified_bytes = 0usize;
    for i in 0..count {
        let base = i * ENTRY_SIZE;
        let name = name_from(&table[base..base + NAME_SIZE]);
        let kind = read_u32(&table, base + NAME_SIZE)?;
        let offset = read_u32(&table, base + NAME_SIZE + 4)? as usize;
        let len = read_u32(&table, base + NAME_SIZE + 8)? as usize;
        let crc = read_u32(&table, base + NAME_SIZE + 12)?;
        let start = data_start
            .checked_add(offset)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pak: offset overflow"))?;
        if start + len > file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pak: entry {name} runs past EOF"),
            ));
        }
        let payload = read_range(&mut pak, start, len, 1 + i as u64)?;
        let actual = crc32(&payload);
        if actual != crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pak: CRC mismatch for {name} (stored {crc:08x}, got {actual:08x})"),
            ));
        }
        validate_payload(kind, &payload, &name)?;
        verified_bytes += len;
        entries.push(Entry {
            name,
            kind,
            offset: u32::try_from(offset).unwrap_or(u32::MAX),
            len: u32::try_from(len).unwrap_or(u32::MAX),
            crc,
        });
    }

    Ok(CookReport {
        path: path.display().to_string(),
        bytes: file_len,
        pages: pak.page_count(),
        entries,
        verified_bytes,
    })
}

fn validate_payload(kind: u32, payload: &[u8], name: &str) -> io::Result<()> {
    match kind {
        self::kind::TEXTURE_RGBA8 => {
            if payload.len() < 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "texture payload too short",
                ));
            }
            let w = read_u32(payload, 0)? as usize;
            let h = read_u32(payload, 4)? as usize;
            let expected =
                8 + w
                    .checked_mul(h)
                    .and_then(|n| n.checked_mul(4))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "texture size overflow")
                    })?;
            if payload.len() != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "pak: texture {name} has {} bytes, expected {expected}",
                        payload.len()
                    ),
                ));
            }
        }
        self::kind::MESH => {
            if payload.len() < 8 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "mesh payload too short",
                ));
            }
            let verts = read_u32(payload, 0)? as usize;
            let indices = read_u32(payload, 4)? as usize;
            let expected = 8usize
                .checked_add(verts.saturating_mul(36))
                .and_then(|n| n.checked_add(indices.saturating_mul(4)))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mesh size overflow"))?;
            if payload.len() != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "pak: mesh {name} has {} bytes, expected {expected}",
                        payload.len()
                    ),
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("gfx-tools-cook-test");
        fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn cook_and_verify_round_trip() {
        let path = temp_path("demo.pak");
        let cooked = cook_demo(&path).unwrap();
        assert_eq!(cooked.entries.len(), 4);
        let verified = verify_pak(&path).unwrap();
        assert_eq!(verified.entries, cooked.entries);
        assert_eq!(
            verified.verified_bytes,
            cooked.entries.iter().map(|e| e.len as usize).sum()
        );
        assert!(verified.verified_bytes > 10_000);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn corruption_is_detected() {
        let path = temp_path("corrupt.pak");
        cook_demo(&path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&path, &bytes).unwrap();
        assert!(verify_pak(&path).is_err());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn mesh_payload_validates() {
        let assets = demo_assets();
        let mesh = assets.iter().find(|(n, _, _)| n == "cube.mesh").unwrap();
        validate_payload(kind::MESH, &mesh.2, "cube.mesh").unwrap();
        let mut broken = mesh.2.clone();
        broken.push(0);
        assert!(validate_payload(kind::MESH, &broken, "cube.mesh").is_err());
    }
}
