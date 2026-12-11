//! Vertex-buffer layout decoding (D3D9 declarations and a generic layout).
//!
//! A [`VertexLayout`] records each element's stream, byte offset, format and
//! usage, computes the stride, and decodes raw little-endian vertex bytes into
//! [`gfx_3d::Vertex`]. All bounds are checked; unknown element types are
//! rejected with [`NexError::Unsupported`].

use gfx_3d::{Mesh, Vertex};
use gfx_core::{Handle, Rgba8, Vec2, Vec3};
use nexarch_common::{NexError, Result};

use crate::resources::{
    ConstantBufferBinding, IndexBufferBinding, ResourceManager, VertexBufferBinding, budget_error,
    in_use_error, stale_error,
};

/// `D3DDECLTYPE_*` values.
pub mod decl_type {
    pub const FLOAT1: u8 = 0;
    pub const FLOAT2: u8 = 1;
    pub const FLOAT3: u8 = 2;
    pub const FLOAT4: u8 = 3;
    pub const D3DCOLOR: u8 = 4;
    pub const UBYTE4: u8 = 5;
    pub const SHORT2: u8 = 6;
    pub const SHORT4: u8 = 7;
    pub const UBYTE4N: u8 = 8;
    pub const SHORT2N: u8 = 9;
    pub const SHORT4N: u8 = 10;
    pub const USHORT2N: u8 = 11;
    pub const USHORT4N: u8 = 12;
}

/// D3D9 flexible-vertex-format (FVF) bits handled by
/// [`VertexLayout::from_d3d9_fvf`].
pub mod fvf {
    /// `D3DFVF_XYZ` — untransformed float3 position.
    pub const XYZ: u32 = 0x0000_0002;
    /// `D3DFVF_XYZRHW` — transformed position (x, y, rhw as float3).
    pub const XYZRHW: u32 = 0x0000_0004;
    /// `D3DFVF_NORMAL` — float3 normal (lit path only).
    pub const NORMAL: u32 = 0x0000_0010;
    /// `D3DFVF_DIFFUSE` — D3DCOLOR diffuse (present in XYZRHW layouts).
    pub const DIFFUSE: u32 = 0x0000_0040;
    /// `D3DFVF_SPECULAR` — D3DCOLOR specular (recorded, not shaded here).
    pub const SPECULAR: u32 = 0x0000_0080;
    /// Texture-coordinate count lives in bits 8..12 (`D3DFVF_TEXn`).
    pub const TEX_COUNT_SHIFT: u32 = 8;
    /// Mask covering every bit this translator understands.
    pub const KNOWN_MASK: u32 =
        XYZ | XYZRHW | NORMAL | DIFFUSE | SPECULAR | (0xFu32 << TEX_COUNT_SHIFT);
}

/// `D3DDECLUSAGE_*` values relevant to the CPU renderer.
pub mod decl_usage {
    pub const POSITION: u8 = 0;
    pub const NORMAL: u8 = 3;
    pub const TEXCOORD: u8 = 5;
    pub const COLOR: u8 = 6;
}

/// Size of one `D3DVERTEXELEMENT9` record in bytes.
pub const DECL_ELEMENT_SIZE: usize = 8;

/// Element storage format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexFormat {
    Float1,
    Float2,
    Float3,
    Float4,
    D3DColor,
    UByte4,
    UByte4N,
    UShort2N,
    UShort4N,
}

impl VertexFormat {
    /// Bytes occupied by one element.
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Float1 => 4,
            Self::Float2 => 8,
            Self::Float3 => 12,
            Self::Float4 => 16,
            Self::D3DColor | Self::UByte4 | Self::UByte4N => 4,
            Self::UShort2N => 4,
            Self::UShort4N => 8,
        }
    }

    fn from_d3d9(value: u8) -> Result<Self> {
        match value {
            decl_type::FLOAT1 => Ok(Self::Float1),
            decl_type::FLOAT2 => Ok(Self::Float2),
            decl_type::FLOAT3 => Ok(Self::Float3),
            decl_type::FLOAT4 => Ok(Self::Float4),
            decl_type::D3DCOLOR => Ok(Self::D3DColor),
            decl_type::UBYTE4 => Ok(Self::UByte4),
            decl_type::UBYTE4N => Ok(Self::UByte4N),
            decl_type::USHORT2N => Ok(Self::UShort2N),
            decl_type::USHORT4N => Ok(Self::UShort4N),
            decl_type::SHORT2 | decl_type::SHORT4 | decl_type::SHORT2N | decl_type::SHORT4N => Err(
                NexError::Unsupported("vertex declaration: signed SHORT element types"),
            ),
            _ => Err(NexError::Unsupported(
                "vertex declaration: unknown element type",
            )),
        }
    }
}

/// What one element feeds in the CPU vertex format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexUsage {
    Position,
    Normal,
    TexCoord,
    Color,
    Ignored(u8),
}

impl VertexUsage {
    fn from_d3d9(usage: u8) -> Self {
        match usage {
            decl_usage::POSITION => Self::Position,
            decl_usage::NORMAL => Self::Normal,
            decl_usage::TEXCOORD => Self::TexCoord,
            decl_usage::COLOR => Self::Color,
            other => Self::Ignored(other),
        }
    }
}

/// One decoded declaration element.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexElement {
    pub stream: u16,
    pub offset: u16,
    pub format: VertexFormat,
    pub usage: VertexUsage,
    pub usage_index: u8,
}

/// A vertex layout: element list plus the derived interleaved stride.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VertexLayout {
    pub stride: u32,
    pub elements: Vec<VertexElement>,
}

impl VertexLayout {
    /// Parse a `D3DVERTEXELEMENT9[]` declaration. A `0xFFFF` stream/offset
    /// record terminates the array; the first stream's stride is returned.
    pub fn from_d3d9_declaration(bytes: &[u8]) -> Result<Self> {
        if bytes.len() % DECL_ELEMENT_SIZE != 0 {
            return Err(NexError::InvalidConfig(
                "vertex declaration length is not a multiple of 8 bytes",
            ));
        }
        let mut elements = Vec::new();
        let mut stride = 0usize;
        for record in bytes.chunks_exact(DECL_ELEMENT_SIZE) {
            let stream = u16::from_le_bytes([record[0], record[1]]);
            let offset = u16::from_le_bytes([record[2], record[3]]);
            if stream == u16::MAX && offset == u16::MAX {
                break;
            }
            let format = VertexFormat::from_d3d9(record[4])?;
            let usage = VertexUsage::from_d3d9(record[6]);
            let element = VertexElement {
                stream,
                offset,
                format,
                usage,
                usage_index: record[7],
            };
            let end = (offset as usize)
                .checked_add(format.size())
                .ok_or(NexError::InvalidConfig("vertex element offset overflow"))?;
            if end > u32::MAX as usize {
                return Err(NexError::InvalidConfig("vertex element offset too large"));
            }
            stride = stride.max(end);
            elements.push(element);
        }
        // A stride is always whole 32-bit words; decoders may rely on that.
        stride = stride.div_ceil(4) * 4;
        Ok(Self {
            stride: u32::try_from(stride)
                .map_err(|_| NexError::InvalidConfig("vertex stride too large"))?,
            elements,
        })
    }

    /// Decode interleaved vertices. Extra trailing bytes (less than a stride)
    /// are ignored; a non-zero byte count smaller than a stride is an error.
    pub fn decode_vertices(&self, bytes: &[u8]) -> Result<Vec<Vertex>> {
        let stride = self.stride as usize;
        if stride == 0 {
            if bytes.is_empty() {
                return Ok(Vec::new());
            }
            return Err(NexError::InvalidConfig("vertex layout has no elements"));
        }
        if bytes.len() < stride {
            return Err(NexError::InvalidConfig(
                "vertex buffer is shorter than one stride",
            ));
        }
        let count = bytes.len() / stride;
        let mut out = Vec::with_capacity(count);
        for vertex_index in 0..count {
            let base = vertex_index * stride;
            let mut vertex = Vertex::default();
            for element in &self.elements {
                let at = base
                    .checked_add(element.offset as usize)
                    .ok_or(NexError::InvalidConfig("vertex element offset overflow"))?;
                let slice =
                    bytes
                        .get(at..at + element.format.size())
                        .ok_or(NexError::InvalidConfig(
                            "vertex element runs past the stride",
                        ))?;
                apply_element(&mut vertex, *element, slice)?;
            }
            out.push(vertex);
        }
        Ok(out)
    }

    /// Build a layout from a D3D9 FVF word.
    ///
    /// * `XYZ` → float3 `POSITION`; `NORMAL` adds float3 `NORMAL`;
    /// * `XYZRHW` → float3 position, float1 ignored (the rhw word), and a
    ///   `DIFFUSE` D3DCOLOR when that bit is set — callers routing these
    ///   vertices themselves (screen space) are the transformed path;
    /// * `DIFFUSE` / `SPECULAR` add D3DCOLOR elements (diffuse is decoded
    ///   into the vertex colour, specular is ignored by the decoder);
    /// * texture coordinates are float2 per count in bits 8..12 (max 8),
    ///   only index 0 is decoded into `uv`.
    ///
    /// Unknown FVF bits are an explicit [`NexError::Unsupported`].
    pub fn from_d3d9_fvf(fvf: u32) -> Result<Self> {
        if fvf & !fvf::KNOWN_MASK != 0 {
            return Err(NexError::Unsupported(
                "D3D9 FVF: bits outside XYZ/XYZRHW/NORMAL/DIFFUSE/SPECULAR/TEXn are not supported",
            ));
        }
        let has_xyz = fvf & fvf::XYZ != 0;
        let has_rhw = fvf & fvf::XYZRHW != 0;
        if has_xyz == has_rhw {
            return Err(NexError::InvalidConfig(
                "D3D9 FVF: exactly one of XYZ / XYZRHW must be set",
            ));
        }
        if has_rhw && fvf & fvf::NORMAL != 0 {
            return Err(NexError::InvalidConfig(
                "D3D9 FVF: transformed vertices cannot carry normals",
            ));
        }
        let tex_count = (fvf >> fvf::TEX_COUNT_SHIFT) & 0xF;
        if tex_count > 8 {
            return Err(NexError::Unsupported(
                "D3D9 FVF: more than 8 texture coordinate sets are not supported",
            ));
        }
        let mut elements = Vec::new();
        let mut offset: u16 = 0;
        let push = |elements: &mut Vec<VertexElement>,
                    format: VertexFormat,
                    usage: VertexUsage,
                    index: u8,
                    offset: &mut u16| {
            elements.push(VertexElement {
                stream: 0,
                offset: *offset,
                format,
                usage,
                usage_index: index,
            });
            *offset = offset.saturating_add(format.size() as u16);
        };
        push(
            &mut elements,
            VertexFormat::Float3,
            VertexUsage::Position,
            0,
            &mut offset,
        );
        if has_rhw {
            push(
                &mut elements,
                VertexFormat::Float1,
                VertexUsage::Ignored(0),
                0,
                &mut offset,
            );
        }
        if fvf & fvf::NORMAL != 0 {
            push(
                &mut elements,
                VertexFormat::Float3,
                VertexUsage::Normal,
                0,
                &mut offset,
            );
        }
        if fvf & fvf::DIFFUSE != 0 {
            push(
                &mut elements,
                VertexFormat::D3DColor,
                VertexUsage::Color,
                0,
                &mut offset,
            );
        }
        if fvf & fvf::SPECULAR != 0 {
            push(
                &mut elements,
                VertexFormat::D3DColor,
                VertexUsage::Ignored(1),
                0,
                &mut offset,
            );
        }
        for i in 0..tex_count {
            push(
                &mut elements,
                VertexFormat::Float2,
                VertexUsage::TexCoord,
                i as u8,
                &mut offset,
            );
        }
        Ok(Self {
            stride: u32::from(offset),
            elements,
        })
    }
}

#[allow(clippy::cast_precision_loss)]
#[allow(clippy::cast_sign_loss)]
fn apply_element(vertex: &mut Vertex, element: VertexElement, bytes: &[u8]) -> Result<()> {
    match element.format {
        VertexFormat::D3DColor => {
            let raw: [u8; 4] = bytes
                .try_into()
                .map_err(|_| NexError::InvalidConfig("bad color element"))?;
            if matches!(element.usage, VertexUsage::Color) && element.usage_index == 0 {
                vertex.color = Rgba8::from_u32(u32::from_le_bytes(raw));
            }
        }
        VertexFormat::UByte4 | VertexFormat::UByte4N => {
            let normalized = element.format == VertexFormat::UByte4N;
            let mut values = [0.0f32; 4];
            for (i, slot) in values.iter_mut().enumerate() {
                let byte = bytes[i];
                *slot = if normalized {
                    f32::from(byte) / 255.0
                } else {
                    f32::from(byte)
                };
            }
            assign(vertex, element, &values);
        }
        VertexFormat::UShort2N | VertexFormat::UShort4N => {
            let count = if element.format == VertexFormat::UShort2N {
                2
            } else {
                4
            };
            let mut values = [0.0f32; 4];
            for (i, slot) in values.iter_mut().enumerate().take(count) {
                let at = i * 2;
                let word = u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                *slot = f32::from(word) / 65535.0;
            }
            assign(vertex, element, &values);
        }
        VertexFormat::Float1
        | VertexFormat::Float2
        | VertexFormat::Float3
        | VertexFormat::Float4 => {
            let count = element.format.size() / 4;
            let mut values = [0.0f32; 4];
            for (i, slot) in values.iter_mut().enumerate().take(count) {
                let at = i * 4;
                let raw: [u8; 4] = bytes[at..at + 4]
                    .try_into()
                    .map_err(|_| NexError::InvalidConfig("bad float element"))?;
                *slot = f32::from_le_bytes(raw);
            }
            assign(vertex, element, &values);
        }
    }
    Ok(())
}

fn assign(vertex: &mut Vertex, element: VertexElement, values: &[f32; 4]) {
    match element.usage {
        VertexUsage::Position => {
            vertex.position = Vec3::new(values[0], values[1], values[2]);
        }
        VertexUsage::Normal => {
            vertex.normal = Vec3::new(values[0], values[1], values[2]);
        }
        VertexUsage::TexCoord if element.usage_index == 0 => {
            vertex.uv = Vec2::new(values[0], values[1]);
        }
        VertexUsage::Color if element.usage_index == 0 => {
            vertex.color = Rgba8::from_f32(values[0], values[1], values[2], values[3]);
        }
        VertexUsage::Ignored(_) | VertexUsage::TexCoord | VertexUsage::Color => {}
    }
}

// ---------------------------------------------------------------------------
// WP3.2 managed buffers
// ---------------------------------------------------------------------------

/// Stride of the canonical [`gfx_3d::Vertex`] encoding (see
/// [`encode_vertex`]): position 12 B + normal 12 B + uv 8 B + color 4 B.
pub const VERTEX_STRIDE: usize = 36;

impl VertexLayout {
    /// The layout matching [`encode_vertex`] / [`gfx_3d::Vertex`]:
    /// `POSITION` FLOAT3, `NORMAL` FLOAT3, `TEXCOORD0` FLOAT2, `COLOR0`
    /// D3DCOLOR, tightly packed into a 36-byte stride.
    #[must_use]
    pub fn canonical() -> Self {
        Self {
            stride: u32::try_from(VERTEX_STRIDE).unwrap_or(0),
            elements: vec![
                VertexElement {
                    stream: 0,
                    offset: 0,
                    format: VertexFormat::Float3,
                    usage: VertexUsage::Position,
                    usage_index: 0,
                },
                VertexElement {
                    stream: 0,
                    offset: 12,
                    format: VertexFormat::Float3,
                    usage: VertexUsage::Normal,
                    usage_index: 0,
                },
                VertexElement {
                    stream: 0,
                    offset: 24,
                    format: VertexFormat::Float2,
                    usage: VertexUsage::TexCoord,
                    usage_index: 0,
                },
                VertexElement {
                    stream: 0,
                    offset: 32,
                    format: VertexFormat::D3DColor,
                    usage: VertexUsage::Color,
                    usage_index: 0,
                },
            ],
        }
    }
}

/// Encode one vertex in the canonical 36-byte little-endian layout.
#[must_use]
pub fn encode_vertex(vertex: &Vertex) -> [u8; VERTEX_STRIDE] {
    let mut out = [0u8; VERTEX_STRIDE];
    let floats = [
        vertex.position.x,
        vertex.position.y,
        vertex.position.z,
        vertex.normal.x,
        vertex.normal.y,
        vertex.normal.z,
        vertex.uv.x,
        vertex.uv.y,
    ];
    for (i, value) in floats.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    out[32..36].copy_from_slice(&vertex.color.to_u32().to_le_bytes());
    out
}

/// Decode one vertex from canonical-layout bytes. Rejects non-finite
/// coordinates instead of propagating them into the renderer.
pub fn decode_vertex(bytes: &[u8]) -> Result<Vertex> {
    if bytes.len() != VERTEX_STRIDE {
        return Err(NexError::InvalidConfig(
            "canonical vertex must be exactly 36 bytes",
        ));
    }
    let mut floats = [0.0f32; 8];
    for (i, slot) in floats.iter_mut().enumerate() {
        let raw: [u8; 4] = bytes[i * 4..i * 4 + 4]
            .try_into()
            .map_err(|_| NexError::InvalidConfig("bad vertex float"))?;
        *slot = f32::from_le_bytes(raw);
    }
    if floats.iter().any(|v| !v.is_finite()) {
        return Err(NexError::Graphics(
            "vertex contains a non-finite coordinate".to_string(),
        ));
    }
    let raw: [u8; 4] = bytes[32..36]
        .try_into()
        .map_err(|_| NexError::InvalidConfig("bad vertex color"))?;
    Ok(Vertex::new(
        Vec3::new(floats[0], floats[1], floats[2]),
        Vec3::new(floats[3], floats[4], floats[5]),
        Vec2::new(floats[6], floats[7]),
        Rgba8::from_u32(u32::from_le_bytes(raw)),
    ))
}

/// Encode a vertex slice in canonical layout.
#[must_use]
pub fn encode_vertices(vertices: &[Vertex]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vertices.len() * VERTEX_STRIDE);
    for vertex in vertices {
        out.extend_from_slice(&encode_vertex(vertex));
    }
    out
}

/// Decode canonical-layout bytes back into vertices (finite-checked).
pub fn decode_canonical_vertices(bytes: &[u8]) -> Result<Vec<Vertex>> {
    if bytes.len() % VERTEX_STRIDE != 0 {
        return Err(NexError::InvalidConfig(
            "canonical vertex data length is not a multiple of 36",
        ));
    }
    let mut out = Vec::with_capacity(bytes.len() / VERTEX_STRIDE);
    for chunk in bytes.chunks_exact(VERTEX_STRIDE) {
        out.push(decode_vertex(chunk)?);
    }
    Ok(out)
}

/// Which pipeline slot a buffer feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferKind {
    Vertex,
    Index,
    Constant,
    Staging,
}

impl BufferKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Index => "index",
            Self::Constant => "constant",
            Self::Staging => "staging",
        }
    }
}

/// CPU-access / upload policy, mirroring D3D `*_USAGE` semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BufferUsage {
    /// Written once at creation; never CPU-updatable or mappable.
    Immutable,
    /// GPU-resident; CPU writes go through `update_buffer`, CPU map denied.
    Default,
    /// CPU writes through `update_buffer` or a write map.
    Dynamic,
    /// CPU-mappable readback/upload scratch; cannot be bound for drawing.
    Staging,
}

impl BufferUsage {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Immutable => "immutable",
            Self::Default => "default",
            Self::Dynamic => "dynamic",
            Self::Staging => "staging",
        }
    }

    /// Whether `update_buffer` / copy-into may write this buffer.
    #[must_use]
    pub const fn allows_cpu_update(self) -> bool {
        !matches!(self, Self::Immutable)
    }
}

/// Index element width.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexFormat {
    Uint16,
    Uint32,
}

impl IndexFormat {
    #[must_use]
    pub const fn size(self) -> usize {
        match self {
            Self::Uint16 => 2,
            Self::Uint32 => 4,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Uint16 => "r16-uint",
            Self::Uint32 => "r32-uint",
        }
    }
}

/// Access requested from `map_buffer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MapAccess {
    Read,
    Write,
    ReadWrite,
}

impl MapAccess {
    #[must_use]
    pub const fn can_read(self) -> bool {
        matches!(self, Self::Read | Self::ReadWrite)
    }

    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::Write | Self::ReadWrite)
    }
}

/// Creation parameters for [`ResourceManager::create_buffer`].
#[derive(Clone, Debug)]
pub struct BufferSpec {
    pub kind: BufferKind,
    pub usage: BufferUsage,
    pub byte_size: usize,
    /// Vertex stride in bytes; must be 0 for non-vertex kinds.
    pub stride: usize,
    /// Required for index buffers, forbidden for other kinds.
    pub index_format: Option<IndexFormat>,
    /// Optional D3D-style layout for vertex buffers; when present its stride
    /// must equal `stride`.
    pub vertex_layout: Option<VertexLayout>,
    /// Initial contents; when present must be exactly `byte_size` long.
    pub initial_data: Option<Vec<u8>>,
}

impl BufferSpec {
    #[must_use]
    pub const fn new(kind: BufferKind, usage: BufferUsage, byte_size: usize) -> Self {
        Self {
            kind,
            usage,
            byte_size,
            stride: 0,
            index_format: None,
            vertex_layout: None,
            initial_data: None,
        }
    }

    #[must_use]
    pub const fn vertex(byte_size: usize, stride: usize, usage: BufferUsage) -> Self {
        let mut spec = Self::new(BufferKind::Vertex, usage, byte_size);
        spec.stride = stride;
        spec
    }

    #[must_use]
    pub const fn index(byte_size: usize, format: IndexFormat, usage: BufferUsage) -> Self {
        let mut spec = Self::new(BufferKind::Index, usage, byte_size);
        spec.index_format = Some(format);
        spec
    }

    #[must_use]
    pub const fn constant(byte_size: usize, usage: BufferUsage) -> Self {
        Self::new(BufferKind::Constant, usage, byte_size)
    }

    #[must_use]
    pub const fn staging(byte_size: usize) -> Self {
        Self::new(BufferKind::Staging, BufferUsage::Staging, byte_size)
    }

    /// Validate every cross-field rule. No allocation happens here, so a
    /// rejected spec leaves the manager (and its budget) untouched.
    pub fn validate(&self) -> Result<()> {
        if self.byte_size == 0 {
            return Err(NexError::InvalidConfig("buffer byte size must be non-zero"));
        }
        if let Some(data) = &self.initial_data {
            if data.len() != self.byte_size {
                return Err(NexError::Graphics(format!(
                    "buffer initial data is {} bytes but the spec declares {}",
                    data.len(),
                    self.byte_size
                )));
            }
        }
        // Staging kind and staging usage must agree, in both directions.
        if self.kind == BufferKind::Staging && self.usage != BufferUsage::Staging {
            return Err(NexError::Graphics(
                "staging buffers must use BufferUsage::Staging".to_string(),
            ));
        }
        if self.usage == BufferUsage::Staging && self.kind != BufferKind::Staging {
            return Err(NexError::Graphics(
                "BufferUsage::Staging is only valid for staging buffers; \
                 copy into a staging buffer instead of using it for drawing"
                    .to_string(),
            ));
        }
        match self.kind {
            BufferKind::Vertex => {
                if self.stride == 0 {
                    return Err(NexError::InvalidConfig(
                        "vertex buffer stride must be non-zero",
                    ));
                }
                if self.byte_size % self.stride != 0 {
                    return Err(NexError::Graphics(format!(
                        "vertex buffer size {} is not a multiple of stride {}",
                        self.byte_size, self.stride
                    )));
                }
                if let Some(layout) = &self.vertex_layout {
                    if layout.stride as usize != self.stride {
                        return Err(NexError::Graphics(format!(
                            "vertex layout stride {} does not match buffer stride {}",
                            layout.stride, self.stride
                        )));
                    }
                }
                if self.index_format.is_some() {
                    return Err(NexError::InvalidConfig(
                        "only index buffers may carry an index format",
                    ));
                }
            }
            BufferKind::Index => {
                let Some(format) = self.index_format else {
                    return Err(NexError::Graphics(
                        "index buffer requires an IndexFormat (Uint16 or Uint32)".to_string(),
                    ));
                };
                if self.byte_size % format.size() != 0 {
                    return Err(NexError::Graphics(format!(
                        "index buffer size {} is not a multiple of index size {}",
                        self.byte_size,
                        format.size()
                    )));
                }
                if self.stride != 0 {
                    return Err(NexError::InvalidConfig(
                        "only vertex buffers may carry a stride",
                    ));
                }
            }
            BufferKind::Constant => {
                if self.byte_size % 16 != 0 {
                    return Err(NexError::Graphics(format!(
                        "constant buffer size {} is not a multiple of 16 bytes",
                        self.byte_size
                    )));
                }
                if self.stride != 0 || self.index_format.is_some() {
                    return Err(NexError::InvalidConfig(
                        "constant buffers carry no stride or index format",
                    ));
                }
            }
            BufferKind::Staging => {
                if self.stride != 0 || self.index_format.is_some() {
                    return Err(NexError::InvalidConfig(
                        "staging buffers carry no stride or index format",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A managed byte buffer. Contents are only mutated through
/// [`ResourceManager`] operations, which enforce map/bind/usage rules.
#[derive(Clone, Debug)]
pub struct Buffer {
    kind: BufferKind,
    usage: BufferUsage,
    data: Vec<u8>,
    stride: usize,
    index_format: Option<IndexFormat>,
    vertex_layout: Option<VertexLayout>,
    mapped: Option<MapAccess>,
    version: u64,
}

impl Buffer {
    #[must_use]
    pub const fn kind(&self) -> BufferKind {
        self.kind
    }

    #[must_use]
    pub const fn usage(&self) -> BufferUsage {
        self.usage
    }

    #[must_use]
    pub fn size_bytes(&self) -> usize {
        self.data.len()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.data.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    #[must_use]
    pub const fn index_format(&self) -> Option<IndexFormat> {
        self.index_format
    }

    #[must_use]
    pub fn vertex_layout(&self) -> Option<&VertexLayout> {
        self.vertex_layout.as_ref()
    }

    #[must_use]
    pub const fn version(&self) -> u64 {
        self.version
    }

    #[must_use]
    pub const fn is_mapped(&self) -> bool {
        self.mapped.is_some()
    }

    #[must_use]
    pub const fn mapped_access(&self) -> Option<MapAccess> {
        self.mapped
    }

    /// Raw contents. Manager operations still enforce map/bind rules; this
    /// is the read view for already-validated handles.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
}

/// Generational handle to a managed [`Buffer`].
pub type BufferHandle = Handle<Buffer>;

/// Snapshot metadata for one buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferInfo {
    pub handle: BufferHandle,
    pub kind: BufferKind,
    pub usage: BufferUsage,
    pub size_bytes: usize,
    pub stride: usize,
    pub index_format: Option<IndexFormat>,
    pub generation: u32,
    pub version: u64,
    pub mapped: Option<MapAccess>,
}

/// Proof of a successful `map_buffer` call. Tokens are checked against the
/// buffer's live map state on every use, so a token left over from an
/// earlier map/unmap cycle is rejected instead of aliasing the new map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapToken {
    handle: BufferHandle,
    access: MapAccess,
    version_at_map: u64,
}

impl MapToken {
    #[must_use]
    pub const fn handle(&self) -> BufferHandle {
        self.handle
    }

    #[must_use]
    pub const fn access(&self) -> MapAccess {
        self.access
    }

    #[must_use]
    pub const fn version_at_map(&self) -> u64 {
        self.version_at_map
    }
}

/// RAII map guard returned by `map_buffer_guard`; unmaps on drop (or
/// explicitly via [`BufferMapGuard::unmap`]).
pub struct BufferMapGuard<'a> {
    manager: &'a mut ResourceManager,
    token: MapToken,
    finished: bool,
}

impl BufferMapGuard<'_> {
    pub fn bytes(&self) -> Result<&[u8]> {
        self.manager.mapped_bytes(self.token)
    }

    pub fn bytes_mut(&mut self) -> Result<&mut [u8]> {
        self.manager.mapped_bytes_mut(self.token)
    }

    pub fn write(&mut self, offset: usize, data: &[u8]) -> Result<()> {
        self.manager.write_mapped_buffer(self.token, offset, data)
    }

    #[must_use]
    pub const fn token(&self) -> MapToken {
        self.token
    }

    pub fn unmap(mut self) -> Result<()> {
        self.finished = true;
        self.manager.unmap_buffer(self.token)
    }
}

impl Drop for BufferMapGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.manager.unmap_buffer(self.token);
        }
    }
}

/// D3D-style indexed-draw sub-range over a vertex/index buffer pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferDrawRange {
    pub first_index: usize,
    pub index_count: usize,
    pub base_vertex: i32,
}

impl BufferDrawRange {
    #[must_use]
    pub const fn new(first_index: usize, index_count: usize, base_vertex: i32) -> Self {
        Self {
            first_index,
            index_count,
            base_vertex,
        }
    }

    #[must_use]
    pub const fn full(index_count: usize) -> Self {
        Self {
            first_index: 0,
            index_count,
            base_vertex: 0,
        }
    }
}

fn buffer_stale(handle: BufferHandle) -> NexError {
    stale_error("buffer", handle.index(), handle.generation())
}

fn check_range(offset: usize, len: usize, size: usize, what: &str) -> Result<()> {
    let end = offset
        .checked_add(len)
        .ok_or_else(|| NexError::Graphics(format!("{what} range overflows")))?;
    if end > size {
        return Err(NexError::Graphics(format!(
            "{what} range {offset}..{end} exceeds buffer size {size}; \
             refusing to truncate"
        )));
    }
    Ok(())
}

fn check_finite(vertices: &[Vertex]) -> Result<()> {
    for (i, v) in vertices.iter().enumerate() {
        let finite = v.position.x.is_finite()
            && v.position.y.is_finite()
            && v.position.z.is_finite()
            && v.normal.x.is_finite()
            && v.normal.y.is_finite()
            && v.normal.z.is_finite()
            && v.uv.x.is_finite()
            && v.uv.y.is_finite();
        if !finite {
            return Err(NexError::Graphics(format!(
                "vertex {i} contains a non-finite coordinate"
            )));
        }
    }
    Ok(())
}

fn decode_indices(buffer: &Buffer) -> Result<Vec<u32>> {
    let format = buffer.index_format().ok_or_else(|| {
        NexError::Graphics("buffer has no index format; it is not an index buffer".to_string())
    })?;
    let size = format.size();
    if buffer.data.len() % size != 0 {
        return Err(NexError::Graphics(format!(
            "index buffer size {} is not a multiple of {size}",
            buffer.data.len()
        )));
    }
    let mut out = Vec::with_capacity(buffer.data.len() / size);
    match format {
        IndexFormat::Uint32 => {
            for chunk in buffer.data.chunks_exact(4) {
                out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
        IndexFormat::Uint16 => {
            for chunk in buffer.data.chunks_exact(2) {
                out.push(u32::from(u16::from_le_bytes([chunk[0], chunk[1]])));
            }
        }
    }
    Ok(out)
}

impl ResourceManager {
    /// Create a buffer from a validated [`BufferSpec`], charging the buffer
    /// budget. On any error the manager is left untouched.
    pub fn create_buffer(&mut self, spec: BufferSpec) -> Result<BufferHandle> {
        spec.validate()?;
        self.check_buffer_budget(spec.byte_size)?;
        let data = spec.initial_data.unwrap_or_else(|| vec![0; spec.byte_size]);
        let buffer = Buffer {
            kind: spec.kind,
            usage: spec.usage,
            data,
            stride: spec.stride,
            index_format: spec.index_format,
            vertex_layout: spec.vertex_layout,
            mapped: None,
            version: 1,
        };
        Ok(self.buffers.insert(buffer))
    }

    /// Create a vertex buffer from raw bytes with an explicit stride.
    pub fn create_vertex_buffer(
        &mut self,
        data: &[u8],
        stride: usize,
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        let mut spec = BufferSpec::vertex(data.len(), stride, usage);
        spec.initial_data = Some(data.to_vec());
        self.create_buffer(spec)
    }

    /// Create a vertex buffer whose bytes are decoded with `layout` when a
    /// mesh is materialised (see `mesh_from_buffers`).
    pub fn create_vertex_buffer_with_layout(
        &mut self,
        data: &[u8],
        layout: VertexLayout,
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        let stride = layout.stride as usize;
        let mut spec = BufferSpec::vertex(data.len(), stride, usage);
        spec.vertex_layout = Some(layout);
        spec.initial_data = Some(data.to_vec());
        self.create_buffer(spec)
    }

    /// Create a vertex buffer from typed vertices (canonical 36-byte stride).
    pub fn create_vertex_buffer_from_vertices(
        &mut self,
        vertices: &[Vertex],
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        if vertices.is_empty() {
            return Err(NexError::InvalidConfig(
                "vertex buffer requires at least one vertex",
            ));
        }
        check_finite(vertices)?;
        self.create_vertex_buffer(&encode_vertices(vertices), VERTEX_STRIDE, usage)
    }

    /// Create an index buffer from raw bytes in the given element format.
    pub fn create_index_buffer(
        &mut self,
        data: &[u8],
        format: IndexFormat,
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        let mut spec = BufferSpec::index(data.len(), format, usage);
        spec.initial_data = Some(data.to_vec());
        self.create_buffer(spec)
    }

    /// Create a `Uint32` index buffer from typed indices.
    pub fn create_index_buffer_from_indices(
        &mut self,
        indices: &[u32],
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        if indices.is_empty() {
            return Err(NexError::InvalidConfig(
                "index buffer requires at least one index",
            ));
        }
        let mut data = Vec::with_capacity(indices.len() * 4);
        for &index in indices {
            data.extend_from_slice(&index.to_le_bytes());
        }
        self.create_index_buffer(&data, IndexFormat::Uint32, usage)
    }

    /// Create a `Uint16` index buffer from typed indices.
    pub fn create_index_buffer_from_u16(
        &mut self,
        indices: &[u16],
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        if indices.is_empty() {
            return Err(NexError::InvalidConfig(
                "index buffer requires at least one index",
            ));
        }
        let mut data = Vec::with_capacity(indices.len() * 2);
        for &index in indices {
            data.extend_from_slice(&index.to_le_bytes());
        }
        self.create_index_buffer(&data, IndexFormat::Uint16, usage)
    }

    /// Create a constant buffer. Size must be a multiple of 16 bytes.
    pub fn create_constant_buffer(
        &mut self,
        data: &[u8],
        usage: BufferUsage,
    ) -> Result<BufferHandle> {
        let mut spec = BufferSpec::constant(data.len(), usage);
        spec.initial_data = Some(data.to_vec());
        self.create_buffer(spec)
    }

    /// Create a zero-filled CPU-mappable staging buffer.
    pub fn create_staging_buffer(&mut self, byte_size: usize) -> Result<BufferHandle> {
        self.create_buffer(BufferSpec::staging(byte_size))
    }

    /// Resolve a live buffer handle or report it stale.
    pub fn buffer(&self, handle: BufferHandle) -> Result<&Buffer> {
        self.buffers.get(handle).ok_or_else(|| buffer_stale(handle))
    }

    pub fn buffer_info(&self, handle: BufferHandle) -> Result<BufferInfo> {
        let buffer = self.buffer(handle)?;
        Ok(BufferInfo {
            handle,
            kind: buffer.kind,
            usage: buffer.usage,
            size_bytes: buffer.data.len(),
            stride: buffer.stride,
            index_format: buffer.index_format,
            generation: handle.generation(),
            version: buffer.version,
            mapped: buffer.mapped,
        })
    }

    /// Contents of a live, unmapped buffer.
    pub fn buffer_data(&self, handle: BufferHandle) -> Result<&[u8]> {
        let buffer = self.buffer(handle)?;
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(format!(
                "buffer {}:{} is mapped; unmap it before reading its contents",
                handle.index(),
                handle.generation()
            )));
        }
        Ok(&buffer.data)
    }

    /// Whether the buffer currently has an outstanding map.
    pub fn is_mapped(&self, handle: BufferHandle) -> Result<bool> {
        Ok(self.buffer(handle)?.mapped.is_some())
    }

    /// Write `data` at `offset`. Rejected for immutable buffers, mapped
    /// buffers, and any range running past the end (never truncated).
    pub fn update_buffer(
        &mut self,
        handle: BufferHandle,
        offset: usize,
        data: &[u8],
    ) -> Result<()> {
        let buffer = self
            .buffers
            .get_mut(handle)
            .ok_or_else(|| buffer_stale(handle))?;
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "buffer is mapped; write through write_mapped_buffer or unmap first".to_string(),
            ));
        }
        if !buffer.usage.allows_cpu_update() {
            return Err(NexError::Graphics(format!(
                "{} buffer is immutable; CPU updates are only allowed at creation",
                buffer.kind.name()
            )));
        }
        check_range(offset, data.len(), buffer.data.len(), "update")?;
        if data.is_empty() {
            return Ok(());
        }
        buffer.data[offset..offset + data.len()].copy_from_slice(data);
        buffer.version = buffer.version.wrapping_add(1);
        Ok(())
    }

    /// Replace a whole vertex buffer's contents from typed vertices. The
    /// encoded size must match the existing allocation exactly.
    pub fn update_vertex_buffer_from_vertices(
        &mut self,
        handle: BufferHandle,
        vertices: &[Vertex],
    ) -> Result<()> {
        if vertices.is_empty() {
            return Err(NexError::InvalidConfig(
                "vertex update requires at least one vertex",
            ));
        }
        check_finite(vertices)?;
        let buffer = self.buffer(handle)?;
        if buffer.kind != BufferKind::Vertex {
            return Err(NexError::Graphics(format!(
                "buffer is a {} buffer, not a vertex buffer",
                buffer.kind.name()
            )));
        }
        if buffer.stride != VERTEX_STRIDE {
            return Err(NexError::Graphics(format!(
                "vertex buffer stride {} is not the canonical {VERTEX_STRIDE}; \
                 use update_buffer with layout-encoded bytes",
                buffer.stride
            )));
        }
        self.update_buffer(handle, 0, &encode_vertices(vertices))
    }

    /// Read a byte range out of a live, unmapped buffer.
    pub fn read_buffer(&self, handle: BufferHandle, offset: usize, len: usize) -> Result<Vec<u8>> {
        let buffer = self.buffer(handle)?;
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "buffer is mapped; read through mapped_bytes or unmap first".to_string(),
            ));
        }
        check_range(offset, len, buffer.data.len(), "read")?;
        Ok(buffer.data[offset..offset + len].to_vec())
    }

    /// Copy `len` bytes between buffers. Both must be live and unmapped; the
    /// destination must accept CPU writes. Overlapping same-buffer copies
    /// behave as if staged through a temporary.
    pub fn copy_buffer(
        &mut self,
        src: BufferHandle,
        src_offset: usize,
        dst: BufferHandle,
        dst_offset: usize,
        len: usize,
    ) -> Result<()> {
        {
            let source = self.buffer(src)?;
            if source.mapped.is_some() {
                return Err(NexError::Graphics(
                    "copy source buffer is mapped".to_string(),
                ));
            }
            check_range(src_offset, len, source.data.len(), "copy source")?;
        }
        {
            let dest = self.buffer(dst)?;
            if dest.mapped.is_some() {
                return Err(NexError::Graphics(
                    "copy destination buffer is mapped".to_string(),
                ));
            }
            if !dest.usage.allows_cpu_update() {
                return Err(NexError::Graphics(format!(
                    "copy destination is an immutable {} buffer",
                    dest.kind.name()
                )));
            }
            check_range(dst_offset, len, dest.data.len(), "copy destination")?;
        }
        if len == 0 {
            return Ok(());
        }
        let staged: Vec<u8> = {
            let source = self.buffer(src)?;
            source.data[src_offset..src_offset + len].to_vec()
        };
        let dest = self.buffers.get_mut(dst).ok_or_else(|| buffer_stale(dst))?;
        dest.data[dst_offset..dst_offset + len].copy_from_slice(&staged);
        dest.version = dest.version.wrapping_add(1);
        Ok(())
    }

    /// `copy_buffer` specialised for readback: destination must be staging.
    pub fn copy_buffer_to_staging(
        &mut self,
        src: BufferHandle,
        src_offset: usize,
        staging: BufferHandle,
        dst_offset: usize,
        len: usize,
    ) -> Result<()> {
        let dest = self.buffer(staging)?;
        if dest.kind != BufferKind::Staging {
            return Err(NexError::Graphics(format!(
                "copy destination is a {} buffer, not a staging buffer",
                dest.kind.name()
            )));
        }
        self.copy_buffer(src, src_offset, staging, dst_offset, len)
    }

    /// Map a buffer for CPU access. `Default` buffers are not mappable,
    /// `Immutable` buffers are not mappable at all, `Dynamic` buffers are
    /// write-only, and `Staging` buffers accept every access.
    pub fn map_buffer(&mut self, handle: BufferHandle, access: MapAccess) -> Result<MapToken> {
        let buffer = self
            .buffers
            .get_mut(handle)
            .ok_or_else(|| buffer_stale(handle))?;
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "buffer is already mapped; unmap it before mapping again".to_string(),
            ));
        }
        match buffer.usage {
            BufferUsage::Immutable => {
                return Err(NexError::Graphics(
                    "immutable buffers cannot be mapped".to_string(),
                ));
            }
            BufferUsage::Default => {
                return Err(NexError::Graphics(
                    "default-usage buffers are not CPU-mappable; use update_buffer \
                     or copy through a staging buffer"
                        .to_string(),
                ));
            }
            BufferUsage::Dynamic => {
                if access != MapAccess::Write {
                    return Err(NexError::Graphics(
                        "dynamic buffers support write-only CPU mapping".to_string(),
                    ));
                }
            }
            BufferUsage::Staging => {}
        }
        buffer.mapped = Some(access);
        Ok(MapToken {
            handle,
            access,
            version_at_map: buffer.version,
        })
    }

    fn mapped_buffer(&self, token: MapToken) -> Result<&Buffer> {
        let buffer = self.buffer(token.handle)?;
        match buffer.mapped {
            Some(access) if access == token.access => Ok(buffer),
            _ => Err(NexError::Graphics(
                "map token does not match the buffer's current map; \
                 the buffer was unmapped or remapped"
                    .to_string(),
            )),
        }
    }

    /// Read the currently mapped contents named by `token`.
    pub fn mapped_bytes(&self, token: MapToken) -> Result<&[u8]> {
        if !token.access.can_read() {
            return Err(NexError::Graphics(
                "buffer is mapped write-only; mapped_bytes requires a read map".to_string(),
            ));
        }
        Ok(self.mapped_buffer(token)?.data.as_slice())
    }

    /// Mutably borrow the currently mapped contents named by `token`.
    pub fn mapped_bytes_mut(&mut self, token: MapToken) -> Result<&mut [u8]> {
        if !token.access.can_write() {
            return Err(NexError::Graphics(
                "buffer is mapped read-only; mapped_bytes_mut requires a write map".to_string(),
            ));
        }
        let buffer = self
            .buffers
            .get_mut(token.handle)
            .ok_or_else(|| buffer_stale(token.handle))?;
        match buffer.mapped {
            Some(access) if access == token.access => Ok(&mut buffer.data),
            _ => Err(NexError::Graphics(
                "map token does not match the buffer's current map; \
                 the buffer was unmapped or remapped"
                    .to_string(),
            )),
        }
    }

    /// Write through an outstanding map, range-checked like `update_buffer`.
    pub fn write_mapped_buffer(
        &mut self,
        token: MapToken,
        offset: usize,
        data: &[u8],
    ) -> Result<()> {
        if !token.access.can_write() {
            return Err(NexError::Graphics("buffer is mapped read-only".to_string()));
        }
        let buffer = self
            .buffers
            .get_mut(token.handle)
            .ok_or_else(|| buffer_stale(token.handle))?;
        match buffer.mapped {
            Some(access) if access == token.access => {}
            _ => {
                return Err(NexError::Graphics(
                    "map token does not match the buffer's current map; \
                     the buffer was unmapped or remapped"
                        .to_string(),
                ));
            }
        }
        check_range(offset, data.len(), buffer.data.len(), "mapped write")?;
        if data.is_empty() {
            return Ok(());
        }
        buffer.data[offset..offset + data.len()].copy_from_slice(data);
        buffer.version = buffer.version.wrapping_add(1);
        Ok(())
    }

    /// End an outstanding map. A second unmap with the same token fails.
    pub fn unmap_buffer(&mut self, token: MapToken) -> Result<()> {
        let buffer = self
            .buffers
            .get_mut(token.handle)
            .ok_or_else(|| buffer_stale(token.handle))?;
        match buffer.mapped {
            Some(access) if access == token.access => {
                buffer.mapped = None;
                Ok(())
            }
            _ => Err(NexError::Graphics(
                "buffer is not mapped with this token (already unmapped?)".to_string(),
            )),
        }
    }

    /// RAII variant of [`ResourceManager::map_buffer`].
    pub fn map_buffer_guard<'a>(
        &'a mut self,
        handle: BufferHandle,
        access: MapAccess,
    ) -> Result<BufferMapGuard<'a>> {
        let token = self.map_buffer(handle, access)?;
        Ok(BufferMapGuard {
            manager: self,
            token,
            finished: false,
        })
    }

    /// Destroy a buffer, returning it and reclaiming its budget. Rejected
    /// while the buffer is mapped or bound anywhere.
    pub fn destroy_buffer(&mut self, handle: BufferHandle) -> Result<Buffer> {
        let buffer = self.buffer(handle)?;
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "buffer is mapped; unmap it before destroying it".to_string(),
            ));
        }
        if self.buffer_is_bound(handle) {
            return Err(in_use_error("buffer"));
        }
        self.buffers
            .remove(handle)
            .ok_or_else(|| buffer_stale(handle))
    }

    // -- bindings ------------------------------------------------------------

    /// Bind (or replace) the vertex buffer in `slot`. `stride` 0 means "the
    /// buffer's own stride"; a non-zero stride must match it exactly.
    pub fn bind_vertex_buffer(
        &mut self,
        slot: u32,
        handle: BufferHandle,
        offset: usize,
        stride: usize,
    ) -> Result<()> {
        let buffer = self.buffer(handle)?;
        if buffer.kind != BufferKind::Vertex {
            return Err(NexError::Graphics(format!(
                "cannot bind a {} buffer as a vertex buffer",
                buffer.kind.name()
            )));
        }
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "cannot bind a mapped buffer".to_string(),
            ));
        }
        let effective = if stride == 0 { buffer.stride } else { stride };
        if effective == 0 {
            return Err(NexError::InvalidConfig(
                "vertex buffer stride must be non-zero",
            ));
        }
        if buffer.stride != 0 && stride != 0 && stride != buffer.stride {
            return Err(NexError::Graphics(format!(
                "bind stride {stride} does not match the vertex buffer's stride {}",
                buffer.stride
            )));
        }
        if offset >= buffer.data.len() {
            return Err(NexError::Graphics(format!(
                "vertex buffer offset {offset} is outside the {}-byte buffer",
                buffer.data.len()
            )));
        }
        if (buffer.data.len() - offset) % effective != 0 {
            return Err(NexError::Graphics(format!(
                "vertex buffer offset {offset} leaves a partial vertex at stride {effective}"
            )));
        }
        self.bindings.vertex_buffers.insert(
            slot,
            VertexBufferBinding {
                buffer: handle,
                offset,
                stride: effective,
            },
        );
        Ok(())
    }

    /// Remove a vertex-buffer binding; returns whether one was present.
    pub fn unbind_vertex_buffer(&mut self, slot: u32) -> bool {
        self.bindings.vertex_buffers.remove(&slot).is_some()
    }

    #[must_use]
    pub fn bound_vertex_buffer(&self, slot: u32) -> Option<VertexBufferBinding> {
        self.bindings.vertex_buffers.get(&slot).copied()
    }

    /// Bind the single index buffer. `format` must equal the buffer's own
    /// index format recorded at creation.
    pub fn bind_index_buffer(
        &mut self,
        handle: BufferHandle,
        offset: usize,
        format: IndexFormat,
    ) -> Result<()> {
        let buffer = self.buffer(handle)?;
        if buffer.kind != BufferKind::Index {
            return Err(NexError::Graphics(format!(
                "cannot bind a {} buffer as an index buffer",
                buffer.kind.name()
            )));
        }
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "cannot bind a mapped buffer".to_string(),
            ));
        }
        match buffer.index_format {
            Some(declared) if declared == format => {}
            Some(declared) => {
                return Err(NexError::Graphics(format!(
                    "index format {} does not match the buffer's declared format {}",
                    format.name(),
                    declared.name()
                )));
            }
            None => {
                return Err(NexError::Graphics(
                    "index buffer has no declared index format".to_string(),
                ));
            }
        }
        if offset % format.size() != 0 {
            return Err(NexError::Graphics(format!(
                "index buffer offset {offset} is not aligned to {} bytes",
                format.size()
            )));
        }
        if offset >= buffer.data.len() || (buffer.data.len() - offset) % format.size() != 0 {
            return Err(NexError::Graphics(format!(
                "index buffer offset {offset} is outside or misaligns the {}-byte buffer",
                buffer.data.len()
            )));
        }
        self.bindings.index_buffer = Some(IndexBufferBinding {
            buffer: handle,
            offset,
            format,
        });
        Ok(())
    }

    pub fn unbind_index_buffer(&mut self) -> bool {
        self.bindings.index_buffer.take().is_some()
    }

    #[must_use]
    pub const fn bound_index_buffer(&self) -> Option<IndexBufferBinding> {
        self.bindings.index_buffer
    }

    /// Bind a whole constant buffer in `slot`.
    pub fn bind_constant_buffer(&mut self, slot: u32, handle: BufferHandle) -> Result<()> {
        let size = self.buffer(handle)?.data.len();
        self.bind_constant_buffer_range(slot, handle, 0, size)
    }

    /// Bind a 16-byte-aligned sub-range of a constant buffer.
    pub fn bind_constant_buffer_range(
        &mut self,
        slot: u32,
        handle: BufferHandle,
        offset: usize,
        byte_len: usize,
    ) -> Result<()> {
        let buffer = self.buffer(handle)?;
        if buffer.kind != BufferKind::Constant {
            return Err(NexError::Graphics(format!(
                "cannot bind a {} buffer as a constant buffer",
                buffer.kind.name()
            )));
        }
        if buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "cannot bind a mapped buffer".to_string(),
            ));
        }
        if byte_len == 0 || byte_len % 16 != 0 || offset % 16 != 0 {
            return Err(NexError::Graphics(
                "constant buffer bindings require a non-zero 16-byte-aligned range".to_string(),
            ));
        }
        check_range(offset, byte_len, buffer.data.len(), "constant binding")?;
        self.bindings.constant_buffers.insert(
            slot,
            ConstantBufferBinding {
                buffer: handle,
                offset,
                byte_len,
            },
        );
        Ok(())
    }

    pub fn unbind_constant_buffer(&mut self, slot: u32) -> bool {
        self.bindings.constant_buffers.remove(&slot).is_some()
    }

    #[must_use]
    pub fn bound_constant_buffer(&self, slot: u32) -> Option<ConstantBufferBinding> {
        self.bindings.constant_buffers.get(&slot).copied()
    }

    // -- mesh connection -----------------------------------------------------

    /// Materialise a [`Mesh`] from a vertex/index buffer pair.
    ///
    /// Vertex decoding uses the layout recorded at creation, or the
    /// canonical 36-byte layout when the buffer stride is 36 and no layout
    /// was recorded. Anything else is an error rather than a guess. Index
    /// values are validated against the vertex count, and the index count
    /// must be a non-zero multiple of three.
    pub fn mesh_from_buffers(&self, vb: BufferHandle, ib: BufferHandle) -> Result<Mesh> {
        let index_count = {
            let buffer = self.buffer(ib)?;
            if buffer.kind != BufferKind::Index {
                return Err(NexError::Graphics(format!(
                    "expected an index buffer, found a {} buffer",
                    buffer.kind.name()
                )));
            }
            buffer.data.len() / buffer.index_format.map_or(4, IndexFormat::size)
        };
        self.mesh_from_buffers_range(vb, ib, BufferDrawRange::full(index_count))
    }

    /// [`ResourceManager::mesh_from_buffers`] over a sub-range, with D3D
    /// `base_vertex` rebasing (checked; out-of-range results are rejected).
    pub fn mesh_from_buffers_range(
        &self,
        vb: BufferHandle,
        ib: BufferHandle,
        range: BufferDrawRange,
    ) -> Result<Mesh> {
        let vertex_buffer = self.buffer(vb)?;
        if vertex_buffer.kind != BufferKind::Vertex {
            return Err(NexError::Graphics(format!(
                "expected a vertex buffer, found a {} buffer",
                vertex_buffer.kind.name()
            )));
        }
        if vertex_buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "vertex buffer is mapped; unmap it before drawing from it".to_string(),
            ));
        }
        let vertices = if let Some(layout) = &vertex_buffer.vertex_layout {
            layout.decode_vertices(&vertex_buffer.data)?
        } else if vertex_buffer.stride == VERTEX_STRIDE {
            VertexLayout::canonical().decode_vertices(&vertex_buffer.data)?
        } else {
            return Err(NexError::Graphics(format!(
                "vertex buffer stride {} has no recorded layout; create it with \
                 create_vertex_buffer_with_layout or the canonical {}-byte stride",
                vertex_buffer.stride, VERTEX_STRIDE
            )));
        };
        if vertices.is_empty() {
            return Err(NexError::InvalidConfig(
                "vertex buffer contains no vertices",
            ));
        }
        check_finite(&vertices)?;

        let index_buffer = self.buffer(ib)?;
        if index_buffer.kind != BufferKind::Index {
            return Err(NexError::Graphics(format!(
                "expected an index buffer, found a {} buffer",
                index_buffer.kind.name()
            )));
        }
        if index_buffer.mapped.is_some() {
            return Err(NexError::Graphics(
                "index buffer is mapped; unmap it before drawing from it".to_string(),
            ));
        }
        let indices = decode_indices(index_buffer)?;
        if range.index_count == 0 || range.index_count % 3 != 0 {
            return Err(NexError::Graphics(format!(
                "draw index count {} is not a non-zero multiple of three",
                range.index_count
            )));
        }
        let end = range
            .first_index
            .checked_add(range.index_count)
            .ok_or_else(|| NexError::Graphics("draw index range overflows".to_string()))?;
        if end > indices.len() {
            return Err(NexError::Graphics(format!(
                "draw index range {}..{end} exceeds the {} indices in the buffer",
                range.first_index,
                indices.len()
            )));
        }
        let mut rebased = Vec::with_capacity(range.index_count);
        for &raw in &indices[range.first_index..end] {
            let adjusted = i64::from(raw) + i64::from(range.base_vertex);
            if adjusted < 0 || adjusted as usize >= vertices.len() {
                return Err(NexError::Graphics(format!(
                    "index {raw} with base vertex {} resolves outside the {} vertices",
                    range.base_vertex,
                    vertices.len()
                )));
            }
            rebased.push(adjusted as u32);
        }
        Ok(Mesh::new(vertices, rebased))
    }

    /// Encode a [`Mesh`] into a fresh vertex/index buffer pair. Validation
    /// (non-empty, index range, finiteness) and the combined budget charge
    /// happen before either buffer is created, so failure creates nothing.
    pub fn create_mesh_buffers(
        &mut self,
        mesh: &Mesh,
        usage: BufferUsage,
    ) -> Result<(BufferHandle, BufferHandle)> {
        if mesh.vertices.is_empty() {
            return Err(NexError::InvalidConfig("mesh has no vertices"));
        }
        if mesh.indices.is_empty() || mesh.indices.len() % 3 != 0 {
            return Err(NexError::InvalidConfig(
                "mesh index count must be a non-zero multiple of three",
            ));
        }
        if let Some(&bad) = mesh
            .indices
            .iter()
            .find(|&&i| i as usize >= mesh.vertices.len())
        {
            return Err(NexError::Graphics(format!(
                "mesh index {bad} is outside its {} vertices",
                mesh.vertices.len()
            )));
        }
        check_finite(&mesh.vertices)?;
        let vertex_bytes = mesh.vertices.len() * VERTEX_STRIDE;
        let index_bytes = mesh.indices.len() * 4;
        let total = vertex_bytes
            .checked_add(index_bytes)
            .ok_or_else(|| budget_error("buffer", usize::MAX, self.buffer_budget))?;
        self.check_buffer_budget(total)?;
        let vb = self.create_vertex_buffer_from_vertices(&mesh.vertices, usage)?;
        let ib = self.create_index_buffer_from_indices(&mesh.indices, usage)?;
        Ok((vb, ib))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn element(stream: u16, offset: u16, ty: u8, usage: u8, index: u8) -> [u8; 8] {
        [
            stream as u8,
            (stream >> 8) as u8,
            offset as u8,
            (offset >> 8) as u8,
            ty,
            0,
            usage,
            index,
        ]
    }

    #[test]
    fn parse_declaration_and_decode_vertices() {
        let mut decl = Vec::new();
        decl.extend(element(0, 0, decl_type::FLOAT3, decl_usage::POSITION, 0));
        decl.extend(element(0, 12, decl_type::FLOAT3, decl_usage::NORMAL, 0));
        decl.extend(element(0, 24, decl_type::FLOAT2, decl_usage::TEXCOORD, 0));
        decl.extend(element(0, 32, decl_type::D3DCOLOR, decl_usage::COLOR, 0));
        decl.extend([0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        let layout = VertexLayout::from_d3d9_declaration(&decl).unwrap();
        assert_eq!(layout.stride, 36);
        assert_eq!(layout.elements.len(), 4);

        let mut vertices = Vec::new();
        vertices.extend(1.0f32.to_le_bytes());
        vertices.extend(2.0f32.to_le_bytes());
        vertices.extend(3.0f32.to_le_bytes());
        vertices.extend(0f32.to_le_bytes());
        vertices.extend(1f32.to_le_bytes());
        vertices.extend(0f32.to_le_bytes());
        vertices.extend(0.25f32.to_le_bytes());
        vertices.extend(0.75f32.to_le_bytes());
        vertices.extend(Rgba8::RED.to_u32().to_le_bytes());
        let decoded = layout.decode_vertices(&vertices).unwrap();
        assert_eq!(decoded.len(), 1);
        let v = decoded[0];
        assert_eq!(v.position, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(v.normal, Vec3::new(0.0, 1.0, 0.0));
        assert_eq!(v.uv, Vec2::new(0.25, 0.75));
        assert_eq!(v.color, Rgba8::RED);
    }

    #[test]
    fn unsupported_and_malformed_declarations() {
        assert!(matches!(
            VertexLayout::from_d3d9_declaration(&element(
                0,
                0,
                decl_type::SHORT2,
                decl_usage::POSITION,
                0
            )),
            Err(NexError::Unsupported(_))
        ));
        assert!(VertexLayout::from_d3d9_declaration(&[0, 1, 2]).is_err());
        let layout = VertexLayout::from_d3d9_declaration(&element(
            0,
            0,
            decl_type::FLOAT4,
            decl_usage::POSITION,
            0,
        ))
        .unwrap();
        assert!(layout.decode_vertices(&[0; 3]).is_err());
    }

    #[test]
    fn fvf_lit_layout_decodes_position_normal_uv_color() {
        // XYZ | NORMAL | DIFFUSE | TEX1
        let fvf = fvf::XYZ | fvf::NORMAL | fvf::DIFFUSE | (1 << fvf::TEX_COUNT_SHIFT);
        let layout = VertexLayout::from_d3d9_fvf(fvf).unwrap();
        assert_eq!(layout.stride, 12 + 12 + 4 + 8);
        let mut bytes = Vec::new();
        bytes.extend(1.0f32.to_le_bytes());
        bytes.extend(2.0f32.to_le_bytes());
        bytes.extend(3.0f32.to_le_bytes());
        bytes.extend(0.0f32.to_le_bytes());
        bytes.extend(1.0f32.to_le_bytes());
        bytes.extend(0.0f32.to_le_bytes());
        bytes.extend(Rgba8::BLUE.to_u32().to_le_bytes());
        bytes.extend(0.5f32.to_le_bytes());
        bytes.extend(0.25f32.to_le_bytes());
        let vertices = layout.decode_vertices(&bytes).unwrap();
        assert_eq!(vertices[0].normal, Vec3::new(0.0, 1.0, 0.0));
        assert_eq!(vertices[0].color, Rgba8::BLUE);
        assert_eq!(vertices[0].uv, Vec2::new(0.5, 0.25));
    }

    #[test]
    fn fvf_transformed_layout_skips_rhw_word() {
        // XYZRHW | DIFFUSE | TEX1 : position(12) rhw(4) diffuse(4) uv(8)
        let fvf = fvf::XYZRHW | fvf::DIFFUSE | (1 << fvf::TEX_COUNT_SHIFT);
        let layout = VertexLayout::from_d3d9_fvf(fvf).unwrap();
        assert_eq!(layout.stride, 28);
        assert!(matches!(
            VertexLayout::from_d3d9_fvf(fvf::XYZ | fvf::XYZRHW),
            Err(NexError::InvalidConfig(_))
        ));
        assert!(matches!(
            VertexLayout::from_d3d9_fvf(fvf::XYZ | 0x8000_0000),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            VertexLayout::from_d3d9_fvf(fvf::XYZRHW | fvf::NORMAL),
            Err(NexError::InvalidConfig(_))
        ));
    }

    fn sample_vertices() -> Vec<Vertex> {
        let v = |x: f32, y: f32| {
            Vertex::new(
                Vec3::new(x, y, 0.0),
                Vec3::new(0.0, 0.0, 1.0),
                Vec2::new(x + 1.0, y + 1.0),
                Rgba8::WHITE,
            )
        };
        vec![v(-0.5, -0.5), v(0.5, -0.5), v(0.5, 0.5), v(-0.5, 0.5)]
    }

    #[test]
    fn canonical_vertex_round_trip_and_layout() {
        let vertices = sample_vertices();
        let bytes = encode_vertices(&vertices);
        assert_eq!(bytes.len(), 4 * VERTEX_STRIDE);
        assert_eq!(decode_canonical_vertices(&bytes).unwrap(), vertices);
        assert_eq!(decode_vertex(&bytes[..35]).is_err(), true);
        assert_eq!(VertexLayout::canonical().stride, 36);
        assert_eq!(
            VertexLayout::canonical().decode_vertices(&bytes).unwrap(),
            vertices
        );
        let mut bad = bytes.clone();
        bad[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(decode_canonical_vertices(&bad).is_err());
    }

    #[test]
    fn buffer_create_update_copy_bind_unbind_destroy_reuse() {
        let mut m = ResourceManager::with_budgets(4096, 4096);
        let vertices = sample_vertices();
        let (vb, ib) = m
            .create_mesh_buffers(
                &Mesh::new(vertices.clone(), vec![0, 1, 2, 0, 2, 3]),
                BufferUsage::Default,
            )
            .unwrap();
        assert_eq!(m.buffer_info(vb).unwrap().size_bytes, 36 * 4);
        assert_eq!(m.buffer_info(vb).unwrap().stride, 36);
        assert_eq!(
            m.buffer_info(ib).unwrap().index_format,
            Some(IndexFormat::Uint32)
        );
        assert_eq!(m.budget_snapshot().buffer_bytes, 36 * 4 + 24);

        // Mesh round-trips through the buffers exactly.
        let mesh = m.mesh_from_buffers(vb, ib).unwrap();
        assert_eq!(mesh.vertices, vertices);
        assert_eq!(mesh.indices, vec![0, 1, 2, 0, 2, 3]);

        // Bind/unbind, wrong-kind and stride-mismatch rejection.
        m.bind_vertex_buffer(0, vb, 0, 36).unwrap();
        m.bind_index_buffer(ib, 0, IndexFormat::Uint32).unwrap();
        assert!(m.bind_vertex_buffer(1, vb, 0, 12).is_err());
        assert!(m.bind_vertex_buffer(1, ib, 0, 0).is_err());
        assert!(m.bind_index_buffer(ib, 0, IndexFormat::Uint16).is_err());
        assert_eq!(m.bound_vertex_buffer(0).unwrap().buffer, vb);
        // Bound resources cannot be destroyed.
        assert!(m.destroy_buffer(vb).is_err());
        assert!(m.destroy_buffer(ib).is_err());
        assert!(m.unbind_vertex_buffer(0));
        assert!(m.unbind_index_buffer());
        assert!(!m.unbind_vertex_buffer(0));

        // Update + copy through staging, with range checks.
        let mut moved = vertices.clone();
        moved[0].position = Vec3::new(9.0, 9.0, 9.0);
        m.update_vertex_buffer_from_vertices(vb, &moved).unwrap();
        assert_eq!(m.mesh_from_buffers(vb, ib).unwrap().vertices, moved);
        assert!(m.update_buffer(vb, 36 * 4 - 1, &[0, 0]).is_err());
        let staging = m.create_staging_buffer(16).unwrap();
        m.copy_buffer_to_staging(vb, 0, staging, 0, 16).unwrap();
        assert_eq!(
            m.read_buffer(staging, 0, 16).unwrap(),
            encode_vertices(&moved[0..1])[..16]
        );

        // Destroy frees budget; the recycled slot must not alias the stale
        // handle, and new handles get a fresh generation.
        let stale = vb;
        m.destroy_buffer(vb).unwrap();
        assert!(m.buffer(stale).is_err());
        assert!(m.buffer_data(stale).is_err());
        m.destroy_buffer(ib).unwrap();
        m.destroy_buffer(staging).unwrap();
        assert_eq!(m.budget_snapshot().buffer_bytes, 0);
        let (vb2, _ib2) = m
            .create_mesh_buffers(&Mesh::new(vertices, vec![0, 1, 2]), BufferUsage::Default)
            .unwrap();
        // The arena free list is LIFO, so the next allocation may reuse the
        // staging slot first; what must hold is that the stale handle is
        // rejected and never aliases the new buffer.
        assert_ne!(vb2, stale);
        assert!(m.buffer(stale).is_err());
        assert!(m.buffer(vb2).is_ok());
    }

    #[test]
    fn map_unmap_semantics_by_usage() {
        let mut m = ResourceManager::new();
        let dynamic = m
            .create_vertex_buffer_from_vertices(&sample_vertices(), BufferUsage::Dynamic)
            .unwrap();
        // Dynamic: write-only.
        assert!(m.map_buffer(dynamic, MapAccess::Read).is_err());
        let token = m.map_buffer(dynamic, MapAccess::Write).unwrap();
        assert!(m.mapped_bytes(token).is_err());
        m.write_mapped_buffer(token, 0, &[1, 2, 3, 4]).unwrap();
        assert!(m.update_buffer(dynamic, 0, &[9]).is_err(), "mapped update");
        assert!(
            m.map_buffer(dynamic, MapAccess::Write).is_err(),
            "double map"
        );
        assert!(m.destroy_buffer(dynamic).is_err(), "mapped destroy");
        m.unmap_buffer(token).unwrap();
        assert!(m.unmap_buffer(token).is_err(), "double unmap");
        assert!(m.mapped_bytes(token).is_err(), "stale token after unmap");
        assert_eq!(&m.buffer_data(dynamic).unwrap()[..4], &[1, 2, 3, 4]);

        // Default: not mappable, but update_buffer works.
        let default = m
            .create_vertex_buffer_from_vertices(&sample_vertices(), BufferUsage::Default)
            .unwrap();
        assert!(m.map_buffer(default, MapAccess::Write).is_err());
        m.update_buffer(default, 0, &[7]).unwrap();

        // Immutable: neither update nor map.
        let immutable = m.create_staging_buffer(0);
        assert!(immutable.is_err());
        let mut spec = BufferSpec::vertex(36, 36, BufferUsage::Immutable);
        spec.initial_data = Some(vec![5; 36]);
        let immutable = m.create_buffer(spec).unwrap();
        assert!(m.update_buffer(immutable, 0, &[0]).is_err());
        assert!(m.map_buffer(immutable, MapAccess::Write).is_err());
        assert_eq!(m.buffer_data(immutable).unwrap()[0], 5);

        // Staging: full read/write map + RAII guard.
        let staging = m.create_staging_buffer(8).unwrap();
        {
            let mut guard = m.map_buffer_guard(staging, MapAccess::ReadWrite).unwrap();
            guard.write(0, &[1, 2, 3]).unwrap();
            assert_eq!(&guard.bytes().unwrap()[..3], &[1, 2, 3]);
            guard.unmap().unwrap();
        }
        assert!(!m.is_mapped(staging).unwrap());
        assert_eq!(&m.buffer_data(staging).unwrap()[..3], &[1, 2, 3]);
        // Guard drop unmaps implicitly.
        {
            let guard = m.map_buffer_guard(staging, MapAccess::Read).unwrap();
            assert_eq!(&guard.bytes().unwrap()[..3], &[1, 2, 3]);
            drop(guard);
        }
        assert!(!m.is_mapped(staging).unwrap());
    }

    #[test]
    fn invalid_specs_and_mesh_ranges_are_rejected_without_side_effects() {
        let mut m = ResourceManager::with_budgets(1024, 1024);
        // Constant size, staging usage, zero size, stride multiple.
        assert!(
            m.create_constant_buffer(&[0; 12], BufferUsage::Default)
                .is_err()
        );
        assert!(m.create_buffer(BufferSpec::staging(0)).is_err());
        let mut bad = BufferSpec::vertex(36, 36, BufferUsage::Staging);
        assert!(m.create_buffer(bad.clone()).is_err());
        bad.usage = BufferUsage::Default;
        bad.kind = BufferKind::Staging;
        assert!(m.create_buffer(bad).is_err());
        assert!(
            m.create_vertex_buffer(&[0; 10], 36, BufferUsage::Default)
                .is_err()
        );
        assert_eq!(m.budget_snapshot().buffer_count, 0);

        let vertices = sample_vertices();
        let (vb, ib) = m
            .create_mesh_buffers(
                &Mesh::new(vertices, vec![0, 1, 2, 0, 2, 3]),
                BufferUsage::Default,
            )
            .unwrap();
        // Range draws: partial triangle counts and base rebasing.
        let tri = m
            .mesh_from_buffers_range(vb, ib, BufferDrawRange::new(0, 3, 0))
            .unwrap();
        assert_eq!(tri.indices, vec![0, 1, 2]);
        assert!(
            m.mesh_from_buffers_range(vb, ib, BufferDrawRange::new(0, 4, 0))
                .is_err()
        );
        assert!(
            m.mesh_from_buffers_range(vb, ib, BufferDrawRange::new(3, 3, 0))
                .is_ok()
        );
        assert!(
            m.mesh_from_buffers_range(vb, ib, BufferDrawRange::new(4, 3, 0))
                .is_err()
        );
        // Out-of-range indices in the buffer are rejected, never clamped.
        let bad_ib = m
            .create_index_buffer_from_indices(&[0, 1, 99], BufferUsage::Default)
            .unwrap();
        assert!(m.mesh_from_buffers(vb, bad_ib).is_err());
        // Constant binding alignment.
        let cb = m
            .create_constant_buffer(&[0; 32], BufferUsage::Dynamic)
            .unwrap();
        m.bind_constant_buffer_range(2, cb, 16, 16).unwrap();
        assert!(m.bind_constant_buffer_range(2, cb, 4, 16).is_err());
        assert!(m.destroy_buffer(cb).is_err(), "bound constant buffer");
        assert!(m.unbind_constant_buffer(2));
        m.destroy_buffer(cb).unwrap();
    }

    #[test]
    fn buffer_budget_is_enforced_atomically() {
        let mut m = ResourceManager::with_budgets(40, 1024);
        // 36-byte vertex buffer fits, a second one would exceed.
        m.create_vertex_buffer(&[0; 36], 36, BufferUsage::Default)
            .unwrap();
        assert!(
            m.create_vertex_buffer(&[0; 36], 36, BufferUsage::Default)
                .is_err()
        );
        assert_eq!(m.budget_snapshot().buffer_bytes, 36);
        // Mesh creation charges both buffers before creating either.
        let mesh = Mesh::new(sample_vertices(), vec![0, 1, 2]);
        assert!(m.create_mesh_buffers(&mesh, BufferUsage::Default).is_err());
        assert_eq!(m.budget_snapshot().buffer_bytes, 36);
    }

    #[test]
    fn stale_and_forged_handles_never_alias() {
        let mut m = ResourceManager::new();
        let a = m
            .create_vertex_buffer_from_vertices(&sample_vertices(), BufferUsage::Default)
            .unwrap();
        let forged = Handle::<Buffer>::from_raw(a.to_raw().wrapping_add(1 << 32));
        assert!(m.buffer(forged).is_err());
        m.destroy_buffer(a).unwrap();
        let b = m
            .create_vertex_buffer_from_vertices(&sample_vertices(), BufferUsage::Default)
            .unwrap();
        assert_eq!(b.index(), a.index());
        assert!(m.buffer(a).is_err(), "stale handle aliased recycled slot");
        assert!(m.update_buffer(a, 0, &[1]).is_err());
    }
}
