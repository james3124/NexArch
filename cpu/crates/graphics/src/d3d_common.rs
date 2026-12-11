//! Shared, pure decoding helpers for the four D3D command-token translators.
//!
//! The translators receive only `u32` words (a guest-side command stream), so
//! they cannot dereference guest pointers. Their inline draw format therefore
//! carries vertices directly:
//!
//! ```text
//! args[0]        vertex_count (3..=4096)
//! args[1]        packed material key (gfx_shade::MaterialKey bits)
//! args[2]        texture handle low 32 bits (0 / u32::MAX pair = no texture)
//! args[3]        texture handle high 32 bits
//! args[4]        index_count (indexed draws only; must be a multiple of 3)
//! args[4..]      non-indexed vertices, or args[5..] for indexed draws:
//!                  vertex_count * 6 words per vertex:
//!                  x_bits, y_bits, z_bits, u_bits, v_bits, packed Rgba8
//! after vertices index_count words of u32 indices (indexed draws only)
//! ```
//!
//! Normals are synthesised as +Z (the CPU rasterizer's default front face) and
//! all bounds are checked. This keeps every translator free of side effects
//! and directly unit-testable.
//!
//! # WP3.4 modern (D3D10/D3D11) token vocabulary
//!
//! The modern translators are *stateful* ([`crate::d3d10`]/[`crate::d3d11`]
//! `*Translator` types) and build on the WP3.1 [`crate::device_state`] model:
//! the token decoders below produce `device_state` state objects and the
//! translators apply them as [`crate::device_state::StateUpdate`]s, so there
//! is exactly one state model in the crate. What this module adds on top is
//! the token wire format: input-layout decoding (semantics/DXGI formats,
//! `APPEND` resolution, overlap checks, bridging to
//! [`crate::buffers::VertexLayout`]), resource-update box/pitch validation
//! against a registered [`ResourceDesc`], draw-call validation against a
//! bound [`crate::device_state::DeviceState`], and the D3D9 transformed-draw
//! decoder.

use gfx_3d::Vertex;
use gfx_core::{Rect, Rgba8, Vec2, Vec3};
use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::buffers::{
    VertexElement as BufferVertexElement, VertexFormat, VertexLayout, VertexUsage,
};
use crate::device_state::{
    AddressMode, BlendFactor, BlendOp, BlendState, BlendTargetState, ComparisonFunc, DepthState,
    DepthStencilState, DeviceState, FillMode, MAX_RENDER_TARGETS, RasterizerState, SamplerState,
    StencilFaceState, StencilOp, StencilState, Viewport,
};
use crate::textures::FilterMode;

/// Upper bound on inline vertices in one translated draw.
pub(crate) const MAX_VERTICES: usize = 4096;
/// Number of `u32` words in one inline vertex.
const WORDS_PER_VERTEX: usize = 6;
/// Starting index of the vertex words in a draw argument list.
const VERTEX_START: usize = 4;

pub(crate) fn clear(args: &[u32]) -> Result<D3DCommand> {
    let color = args.first().ok_or(NexError::InvalidConfig(
        "D3D clear requires a packed color word",
    ))?;
    Ok(D3DCommand::Clear {
        color: Rgba8::from_u32(*color),
    })
}

pub(crate) fn texture_words(low: u32, high: u32) -> Option<u64> {
    if low == 0 && high == 0 {
        return None;
    }
    if low == u32::MAX && high == u32::MAX {
        return None;
    }
    Some((u64::from(high) << 32) | u64::from(low))
}

pub(crate) fn state_texture(args: &[u32]) -> Result<()> {
    if args.len() < 2 {
        return Err(NexError::InvalidConfig(
            "D3D set-texture requires low and high handle words",
        ));
    }
    Ok(())
}

pub(crate) fn state_render_target(args: &[u32]) -> Result<()> {
    if args.is_empty() {
        return Err(NexError::InvalidConfig(
            "D3D set-render-target requires a target slot word",
        ));
    }
    Ok(())
}

fn read_f32(args: &[u32], index: usize) -> Result<f32> {
    let bits = *args
        .get(index)
        .ok_or(NexError::InvalidConfig("D3D draw: truncated vertex data"))?;
    let value = f32::from_bits(bits);
    if value.is_finite() {
        Ok(value)
    } else {
        Err(NexError::InvalidConfig(
            "D3D draw: non-finite vertex coordinate",
        ))
    }
}

/// Decode the inline draw format shared by all four translators.
pub(crate) fn draw(args: &[u32], indexed: bool) -> Result<D3DCommand> {
    let vertex_count = *args
        .first()
        .ok_or(NexError::InvalidConfig("D3D draw: missing vertex count"))?
        as usize;
    if !(3..=MAX_VERTICES).contains(&vertex_count) {
        return Err(NexError::InvalidConfig(
            "D3D draw: vertex count out of range",
        ));
    }
    let material = *args
        .get(1)
        .ok_or(NexError::InvalidConfig("D3D draw: missing material key"))?;
    let texture = texture_words(
        *args.get(2).ok_or(NexError::InvalidConfig(
            "D3D draw: missing texture low word",
        ))?,
        *args.get(3).ok_or(NexError::InvalidConfig(
            "D3D draw: missing texture high word",
        ))?,
    );

    let index_count = if indexed {
        let count = *args
            .get(4)
            .ok_or(NexError::InvalidConfig("D3D draw: missing index count"))?
            as usize;
        if count == 0 || count % 3 != 0 {
            return Err(NexError::InvalidConfig(
                "D3D indexed draw: index count must be a non-zero multiple of three",
            ));
        }
        count
    } else {
        if vertex_count % 3 != 0 {
            return Err(NexError::InvalidConfig(
                "D3D draw: non-indexed vertex count must be a multiple of three",
            ));
        }
        vertex_count
    };

    let vertex_start = if indexed {
        VERTEX_START + 1
    } else {
        VERTEX_START
    };
    let vertex_words = vertex_count
        .checked_mul(WORDS_PER_VERTEX)
        .ok_or(NexError::InvalidConfig("D3D draw: vertex data too large"))?;
    let vertex_end = vertex_start
        .checked_add(vertex_words)
        .ok_or(NexError::InvalidConfig("D3D draw: vertex data too large"))?;
    let index_start = if indexed { vertex_end } else { 0 };
    let index_end = index_start
        .checked_add(index_count)
        .ok_or(NexError::InvalidConfig("D3D draw: index data too large"))?;
    if args.len() < index_end {
        return Err(NexError::InvalidConfig(
            "D3D draw: truncated draw arguments",
        ));
    }

    let mut vertices = Vec::with_capacity(vertex_count);
    for i in 0..vertex_count {
        let base = vertex_start + i * WORDS_PER_VERTEX;
        let color = Rgba8::from_u32(args[base + 5]);
        vertices.push(Vertex::new(
            Vec3::new(
                read_f32(args, base)?,
                read_f32(args, base + 1)?,
                read_f32(args, base + 2)?,
            ),
            Vec3::new(0.0, 0.0, 1.0),
            Vec2::new(read_f32(args, base + 3)?, read_f32(args, base + 4)?),
            color,
        ));
    }

    let indices = if indexed {
        let mut out = Vec::with_capacity(index_count);
        for &index in &args[index_start..index_end] {
            let index = index as usize;
            if index >= vertex_count {
                return Err(NexError::InvalidConfig(
                    "D3D indexed draw: index out of range",
                ));
            }
            out.push(index as u32);
        }
        out
    } else {
        (0..vertex_count).map(|i| i as u32).collect()
    };

    Ok(D3DCommand::DrawTriangles {
        vertices,
        indices,
        material,
        texture,
    })
}

// ---------------------------------------------------------------------------
// WP3.4 modern (D3D10/D3D11) token vocabulary (see module docs).
// ---------------------------------------------------------------------------

/// Word getter for the token decoders below.
pub(crate) fn word(args: &[u32], index: usize, what: &'static str) -> Result<u32> {
    args.get(index)
        .copied()
        .ok_or(NexError::InvalidConfig(what))
}

pub(crate) fn f32_word(args: &[u32], index: usize, what: &'static str) -> Result<f32> {
    let value = f32::from_bits(word(args, index, what)?);
    if value.is_finite() {
        Ok(value)
    } else {
        Err(NexError::InvalidConfig(what))
    }
}

/// DXGI format codes used by input layouts (subset with known texel sizes).
pub mod dxgi_code {
    pub const R32G32B32A32_FLOAT: u32 = 2;
    pub const R32G32B32A32_UINT: u32 = 3;
    pub const R32G32B32_FLOAT: u32 = 6;
    pub const R16G16B16A16_UNORM: u32 = 10;
    pub const R16G16B16A16_FLOAT: u32 = 13;
    pub const R32G32_FLOAT: u32 = 15;
    pub const R8G8B8A8_UNORM: u32 = 28;
    pub const R8G8B8A8_UNORM_SRGB: u32 = 29;
    pub const R32_FLOAT: u32 = 41;
    pub const R16_FLOAT: u32 = 54;
    pub const B8G8R8A8_UNORM: u32 = 87;
    pub const B8G8R8A8_UNORM_SRGB: u32 = 91;
}

/// Bytes per texel for the DXGI codes in [`dxgi_code`]; `None` for unknown
/// or block-compressed formats (which are never valid input elements).
#[must_use]
pub const fn dxgi_format_size(format: u32) -> Option<usize> {
    match format {
        dxgi_code::R32G32B32A32_FLOAT | dxgi_code::R32G32B32A32_UINT => Some(16),
        dxgi_code::R32G32B32_FLOAT => Some(12),
        dxgi_code::R16G16B16A16_UNORM | dxgi_code::R16G16B16A16_FLOAT | dxgi_code::R32G32_FLOAT => {
            Some(8)
        }
        dxgi_code::R8G8B8A8_UNORM
        | dxgi_code::R8G8B8A8_UNORM_SRGB
        | dxgi_code::R32_FLOAT
        | dxgi_code::B8G8R8A8_UNORM
        | dxgi_code::B8G8R8A8_UNORM_SRGB => Some(4),
        dxgi_code::R16_FLOAT => Some(2),
        _ => None,
    }
}

/// `D3D11_APPEND_ALIGNED_ELEMENT` token value.
pub const APPEND_ALIGNED_ELEMENT: u32 = u32::MAX;

/// Semantic codes for the input-layout token words (NexArch wire values).
pub mod semantic_code {
    pub const POSITION: u32 = 0;
    pub const NORMAL: u32 = 1;
    pub const TEXCOORD: u32 = 2;
    pub const COLOR: u32 = 3;
    pub const TANGENT: u32 = 4;
    pub const BINORMAL: u32 = 5;
    pub const BLENDINDICES: u32 = 6;
    pub const BLENDWEIGHT: u32 = 7;
}

fn semantic_name(code: u32) -> String {
    match code {
        semantic_code::POSITION => "POSITION".to_owned(),
        semantic_code::NORMAL => "NORMAL".to_owned(),
        semantic_code::TEXCOORD => "TEXCOORD".to_owned(),
        semantic_code::COLOR => "COLOR".to_owned(),
        semantic_code::TANGENT => "TANGENT".to_owned(),
        semantic_code::BINORMAL => "BINORMAL".to_owned(),
        semantic_code::BLENDINDICES => "BLENDINDICES".to_owned(),
        semantic_code::BLENDWEIGHT => "BLENDWEIGHT".to_owned(),
        other => format!("SEM{other}"),
    }
}

/// Per-element input classification (`D3D11_INPUT_CLASSIFICATION`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputClassification {
    PerVertexData,
    PerInstanceData,
}

impl InputClassification {
    pub fn from_token(value: u32) -> Result<Self> {
        match value {
            0 => Ok(Self::PerVertexData),
            1 => Ok(Self::PerInstanceData),
            _ => Err(NexError::InvalidConfig(
                "input layout: unknown input classification",
            )),
        }
    }
}

/// One D3D10/D3D11 input-layout element.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputElement {
    pub semantic_name: String,
    pub semantic_index: u8,
    /// DXGI format code (see [`dxgi_code`]).
    pub format: u32,
    pub input_slot: u8,
    /// Byte offset in the slot; [`APPEND_ALIGNED_ELEMENT`] is resolved by
    /// [`InputLayout::new`] to the end of the previous element in the slot.
    pub aligned_byte_offset: u32,
    pub classification: InputClassification,
    pub instance_data_step_rate: u32,
}

impl InputElement {
    #[must_use]
    pub fn new(
        semantic_name: impl Into<String>,
        semantic_index: u8,
        format: u32,
        input_slot: u8,
        aligned_byte_offset: u32,
    ) -> Self {
        Self {
            semantic_name: semantic_name.into(),
            semantic_index,
            format,
            input_slot,
            aligned_byte_offset,
            classification: InputClassification::PerVertexData,
            instance_data_step_rate: 0,
        }
    }

    #[must_use]
    pub fn per_instance(mut self, step_rate: u32) -> Self {
        self.classification = InputClassification::PerInstanceData;
        self.instance_data_step_rate = step_rate;
        self
    }
}

/// A validated D3D10/D3D11 input layout with resolved byte offsets. The
/// translators bridge it to the WP3.1 state model as a
/// [`crate::buffers::VertexLayout`] (see [`Self::to_vertex_layout`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputLayout {
    pub elements: Vec<InputElement>,
}

impl InputLayout {
    /// Validate elements and resolve `APPEND` offsets (see type docs).
    pub fn new(elements: Vec<InputElement>) -> Result<Self> {
        if elements.is_empty() {
            return Err(NexError::InvalidConfig(
                "input layout: at least one element is required",
            ));
        }
        if elements.len() > 32 {
            return Err(NexError::InvalidConfig(
                "input layout: too many elements (max 32)",
            ));
        }
        let mut resolved: Vec<InputElement> = Vec::with_capacity(elements.len());
        for mut element in elements {
            if element.semantic_name.is_empty()
                || !element
                    .semantic_name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(NexError::InvalidConfig(
                    "input layout: semantic name must be non-empty ASCII",
                ));
            }
            let size = dxgi_format_size(element.format).ok_or(NexError::Unsupported(
                "input layout: unknown or compressed DXGI format code",
            ))?;
            match element.classification {
                InputClassification::PerVertexData if element.instance_data_step_rate != 0 => {
                    return Err(NexError::InvalidConfig(
                        "input layout: per-vertex elements must have step rate 0",
                    ));
                }
                InputClassification::PerInstanceData if element.instance_data_step_rate == 0 => {
                    return Err(NexError::InvalidConfig(
                        "input layout: per-instance elements require a non-zero step rate",
                    ));
                }
                _ => {}
            }
            if element.aligned_byte_offset == APPEND_ALIGNED_ELEMENT {
                element.aligned_byte_offset = resolved
                    .iter()
                    .filter(|prev| prev.input_slot == element.input_slot)
                    .map(|prev| {
                        prev.aligned_byte_offset + dxgi_format_size(prev.format).unwrap_or(0) as u32
                    })
                    .max()
                    .unwrap_or(0);
            }
            let start = element.aligned_byte_offset as usize;
            let end = start.checked_add(size).ok_or(NexError::InvalidConfig(
                "input layout: element offset overflow",
            ))?;
            if end > u16::MAX as usize {
                return Err(NexError::InvalidConfig(
                    "input layout: element runs past the 16-bit vertex stride space",
                ));
            }
            let overlaps = resolved.iter().any(|prev| {
                if prev.input_slot != element.input_slot {
                    return false;
                }
                let prev_start = prev.aligned_byte_offset as usize;
                let prev_end = prev_start + dxgi_format_size(prev.format).unwrap_or(0);
                start < prev_end && prev_start < end
            });
            if overlaps {
                return Err(NexError::InvalidConfig(
                    "input layout: elements overlap within an input slot",
                ));
            }
            resolved.push(element);
        }
        Ok(Self { elements: resolved })
    }

    /// Stride (bytes) of one input slot: the furthest element end, or 0.
    #[must_use]
    pub fn stride(&self, input_slot: u8) -> u32 {
        self.elements
            .iter()
            .filter(|e| e.input_slot == input_slot)
            .map(|e| e.aligned_byte_offset + dxgi_format_size(e.format).unwrap_or(0) as u32)
            .max()
            .unwrap_or(0)
    }

    /// Element for a semantic (case-insensitive name match).
    #[must_use]
    pub fn element(&self, semantic: &str, index: u8) -> Option<&InputElement> {
        self.elements
            .iter()
            .find(|e| e.semantic_index == index && e.semantic_name.eq_ignore_ascii_case(semantic))
    }

    /// Require every shader input semantic to be present in the layout.
    pub fn validate_shader_inputs(&self, inputs: &[(&str, u8)]) -> Result<()> {
        for &(name, index) in inputs {
            if self.element(name, index).is_none() {
                return Err(NexError::Unsupported(
                    "input layout: shader input semantic is not present in the layout",
                ));
            }
        }
        Ok(())
    }

    /// Bridge to the interleaved [`VertexLayout`] decoder in
    /// [`crate::buffers`] (and thus to `device_state::StateUpdate::VertexLayout`):
    /// POSITION/NORMAL/TEXCOORD/COLOR elements map to the CPU vertex fields,
    /// everything else decodes as ignored padding.
    pub fn to_vertex_layout(&self, input_slot: u8) -> Result<VertexLayout> {
        let stride = self.stride(input_slot);
        if stride == 0 {
            return Err(NexError::InvalidConfig(
                "input layout: no elements in the requested slot",
            ));
        }
        let mut elements = Vec::new();
        for element in self.elements.iter().filter(|e| e.input_slot == input_slot) {
            let format = match element.format {
                dxgi_code::R32G32B32A32_FLOAT | dxgi_code::R32G32B32A32_UINT => {
                    VertexFormat::Float4
                }
                dxgi_code::R32G32B32_FLOAT => VertexFormat::Float3,
                dxgi_code::R32G32_FLOAT => VertexFormat::Float2,
                dxgi_code::R32_FLOAT => VertexFormat::Float1,
                dxgi_code::R8G8B8A8_UNORM
                | dxgi_code::R8G8B8A8_UNORM_SRGB
                | dxgi_code::B8G8R8A8_UNORM
                | dxgi_code::B8G8R8A8_UNORM_SRGB => VertexFormat::D3DColor,
                dxgi_code::R16G16B16A16_UNORM => VertexFormat::UShort4N,
                _ => VertexFormat::Float4,
            };
            let usage = if element.semantic_name.eq_ignore_ascii_case("POSITION") {
                VertexUsage::Position
            } else if element.semantic_name.eq_ignore_ascii_case("NORMAL") {
                VertexUsage::Normal
            } else if element.semantic_name.eq_ignore_ascii_case("TEXCOORD") {
                VertexUsage::TexCoord
            } else if element.semantic_name.eq_ignore_ascii_case("COLOR") {
                VertexUsage::Color
            } else {
                VertexUsage::Ignored(255)
            };
            elements.push(BufferVertexElement {
                stream: input_slot as u16,
                #[allow(clippy::cast_possible_truncation)]
                offset: element.aligned_byte_offset as u16,
                format,
                usage,
                usage_index: element.semantic_index,
            });
        }
        Ok(VertexLayout { stride, elements })
    }
}

/// Primitive topology codes understood by the modern translators.
pub mod topology_code {
    #[allow(dead_code)]
    pub const UNDEFINED: u32 = 0;
    pub const POINT_LIST: u32 = 1;
    pub const LINE_LIST: u32 = 2;
    pub const LINE_STRIP: u32 = 3;
    pub const TRIANGLE_LIST: u32 = 4;
    pub const TRIANGLE_STRIP: u32 = 5;
}

/// Primitive topology (only `TriangleList` reaches the rasterizer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
    TriangleList,
}

impl Topology {
    pub fn from_token(value: u32) -> Result<Self> {
        match value {
            topology_code::TRIANGLE_LIST => Ok(Self::TriangleList),
            topology_code::POINT_LIST
            | topology_code::LINE_LIST
            | topology_code::LINE_STRIP
            | topology_code::TRIANGLE_STRIP => Err(NexError::Unsupported(
                "D3D10/11 topology: only triangle lists are supported by the CPU rasterizer",
            )),
            _ => Err(NexError::InvalidConfig(
                "D3D10/11 topology: unknown topology code",
            )),
        }
    }
}

/// Resource dimension for [`ResourceDesc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceDimension {
    Buffer,
    Texture1d,
    Texture2d,
    Texture3d,
}

/// Registered resource description used to validate updates. The modern
/// translators keep a small registry of these (raw handle → description);
/// texel payloads themselves travel through
/// [`crate::GraphicsDevice::update_texture`] / the WP3.2 resource manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceDesc {
    pub raw: u64,
    pub dimension: ResourceDimension,
    /// Width (or byte width for buffers), height, depth (1 for 2D).
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub mip_levels: u32,
    pub array_size: u32,
    /// DXGI format code (ignored for buffers).
    pub format: u32,
}

impl ResourceDesc {
    #[must_use]
    pub fn texture_2d(raw: u64, width: u32, height: u32, format: u32) -> Self {
        Self {
            raw,
            dimension: ResourceDimension::Texture2d,
            width,
            height,
            depth: 1,
            mip_levels: 1,
            array_size: 1,
            format,
        }
    }

    #[must_use]
    pub const fn buffer(raw: u64, byte_width: u32) -> Self {
        Self {
            raw,
            dimension: ResourceDimension::Buffer,
            width: byte_width,
            height: 1,
            depth: 1,
            mip_levels: 1,
            array_size: 1,
            format: 0,
        }
    }

    /// Dimensions of one mip level.
    #[must_use]
    pub fn mip_dimensions(&self, level: u32) -> (u32, u32, u32) {
        let shrink = |dim: u32| -> u32 {
            if level == 0 {
                dim
            } else if dim <= 1 {
                1
            } else {
                // Repeated halving; level is bounded by mip_levels <= 32
                // in every validated descriptor used here.
                let shifted = dim >> level.min(31);
                shifted.max(1)
            }
        };
        (
            shrink(self.width),
            shrink(self.height),
            shrink(self.depth.max(1)),
        )
    }

    /// Number of subresources (`mip_levels * array_size`, 1 for buffers).
    #[must_use]
    pub fn subresource_count(&self) -> u32 {
        match self.dimension {
            ResourceDimension::Buffer => 1,
            _ => self.mip_levels.max(1) * self.array_size.max(1),
        }
    }
}

/// A guest resource update (D3D10/11 `UpdateSubresource` shape).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResourceUpdate {
    pub raw: u64,
    pub subresource: u32,
    pub dest_x: u32,
    pub dest_y: u32,
    pub dest_z: u32,
    pub box_width: u32,
    pub box_height: u32,
    pub box_depth: u32,
    pub src_row_pitch: u32,
    pub src_depth_pitch: u32,
    /// Bytes the guest claims are available at the source.
    pub src_bytes: usize,
}

/// Validate `update` against `desc` (subresource range, box vs. mip level,
/// pitch and source byte count). See [`ResourceUpdate`].
pub fn validate_resource_update(desc: &ResourceDesc, update: &ResourceUpdate) -> Result<()> {
    if update.raw != desc.raw {
        return Err(NexError::InvalidConfig(
            "resource update: raw handle does not match the descriptor",
        ));
    }
    if update.subresource >= desc.subresource_count() {
        return Err(NexError::InvalidConfig(
            "resource update: subresource index out of range for the descriptor",
        ));
    }
    if update.box_width == 0 || update.box_height == 0 || update.box_depth == 0 {
        return Err(NexError::InvalidConfig(
            "resource update: box dimensions must be non-zero",
        ));
    }
    match desc.dimension {
        ResourceDimension::Buffer => {
            let end = update
                .dest_x
                .checked_add(update.box_width)
                .ok_or(NexError::InvalidConfig("resource update: box overflow"))?;
            if end > desc.width {
                return Err(NexError::InvalidConfig(
                    "resource update: byte range runs past the buffer",
                ));
            }
            if (update.src_bytes as u64) < u64::from(update.box_width) {
                return Err(NexError::InvalidConfig(
                    "resource update: source byte count is smaller than the box",
                ));
            }
            Ok(())
        }
        _ => {
            let level = if desc.mip_levels <= 1 {
                0
            } else {
                update.subresource % desc.mip_levels.max(1)
            };
            let (mw, mh, md) = desc.mip_dimensions(level);
            if update.dest_x + update.box_width > mw
                || update.dest_y + update.box_height > mh
                || update.dest_z + update.box_depth > md
            {
                return Err(NexError::InvalidConfig(
                    "resource update: box runs past the mip level dimensions",
                ));
            }
            let row_needed = match dxgi_format_size(desc.format) {
                Some(bpt) => (update.box_width as usize)
                    .checked_mul(bpt)
                    .ok_or(NexError::InvalidConfig("resource update: pitch overflow"))?,
                None => {
                    // Block-compressed: 8 bytes per 4x4 block row segment.
                    if update.box_width % 4 != 0 || update.box_height % 4 != 0 {
                        return Err(NexError::InvalidConfig(
                            "resource update: compressed formats require a block-aligned box",
                        ));
                    }
                    (update.box_width as usize / 4) * 8
                }
            };
            if (update.src_row_pitch as usize) < row_needed || update.src_row_pitch == 0 {
                return Err(NexError::InvalidConfig(
                    "resource update: row pitch is smaller than one box row",
                ));
            }
            let depth_pitch = if update.src_depth_pitch == 0 {
                update.src_row_pitch as usize * update.box_height as usize
            } else {
                update.src_depth_pitch as usize
            };
            let required = depth_pitch
                .checked_mul((update.box_depth.saturating_sub(1)) as usize)
                .and_then(|n| {
                    n.checked_add(
                        (update.src_row_pitch as usize) * (update.box_height as usize - 1),
                    )
                })
                .and_then(|n| n.checked_add(row_needed))
                .ok_or(NexError::InvalidConfig("resource update: size overflow"))?;
            if update.src_bytes < required {
                return Err(NexError::InvalidConfig(
                    "resource update: source byte count is smaller than pitch * box",
                ));
            }
            Ok(())
        }
    }
}

/// A validated modern draw call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawCall {
    pub topology: Topology,
    pub indexed: bool,
    /// `start_index_location` for indexed, `start_vertex_location` otherwise.
    pub start: u32,
    /// Index count (indexed) or vertex count (non-indexed).
    pub count: u32,
    pub base_vertex_location: i32,
}

/// Validate an indexed draw against a bound [`DeviceState`].
/// (Kept for direct `DeviceState` callers; the token translators use
/// [`require_draw_bindings`] with translator-local buffer metadata.)
#[allow(dead_code)]
pub(crate) fn validate_draw_indexed(
    state: &DeviceState,
    topology: Topology,
    start_index_location: u32,
    index_count: u32,
    base_vertex_location: i32,
) -> Result<DrawCall> {
    if state.vertex_layout.is_none() {
        return Err(NexError::InvalidConfig(
            "draw: no input layout bound (set one with OP_SET_INPUT_LAYOUT)",
        ));
    }
    if state.index_buffer.is_none() {
        return Err(NexError::InvalidConfig(
            "indexed draw: no index buffer bound",
        ));
    }
    if index_count == 0 || index_count % 3 != 0 {
        return Err(NexError::InvalidConfig(
            "indexed draw: index count must be a non-zero multiple of three (triangle list)",
        ));
    }
    Ok(DrawCall {
        topology,
        indexed: true,
        start: start_index_location,
        count: index_count,
        base_vertex_location,
    })
}

/// Validate a non-indexed draw against a bound [`DeviceState`].
#[allow(dead_code)]
pub(crate) fn validate_draw(
    state: &DeviceState,
    topology: Topology,
    vertex_count: u32,
    start_vertex_location: u32,
) -> Result<DrawCall> {
    if state.vertex_layout.is_none() {
        return Err(NexError::InvalidConfig(
            "draw: no input layout bound (set one with OP_SET_INPUT_LAYOUT)",
        ));
    }
    if vertex_count == 0 || vertex_count % 3 != 0 {
        return Err(NexError::InvalidConfig(
            "draw: vertex count must be a non-zero multiple of three (triangle list)",
        ));
    }
    Ok(DrawCall {
        topology,
        indexed: false,
        start: start_vertex_location,
        count: vertex_count,
        base_vertex_location: 0,
    })
}

/// Instanced draws are an explicit unsupported diagnostic in this layer.
#[allow(dead_code)]
pub(crate) fn validate_draw_instanced(
    _vertex_count_per_instance: u32,
    _instance_count: u32,
    _start_vertex_location: u32,
    _start_instance_location: u32,
) -> Result<DrawCall> {
    Err(NexError::Unsupported(
        "D3D10/11 instanced draws are not supported by the CPU renderer",
    ))
}

/// Decode `OP_SET_INPUT_LAYOUT` words:
/// `[count, (semantic_code, index, format, slot, offset, class|step<<8) * count]`.
pub(crate) fn decode_input_layout_words(args: &[u32]) -> Result<InputLayout> {
    let count = word(args, 0, "input layout: missing element count")? as usize;
    if count == 0 || count > 16 {
        return Err(NexError::InvalidConfig(
            "input layout: element count out of range (1..=16 in token form)",
        ));
    }
    let needed = 1 + count * 6;
    if args.len() < needed {
        return Err(NexError::InvalidConfig(
            "input layout: truncated element words",
        ));
    }
    let mut elements = Vec::with_capacity(count);
    for i in 0..count {
        let base = 1 + i * 6;
        let code = args[base];
        let index = args[base + 1];
        if index > u32::from(u8::MAX) {
            return Err(NexError::InvalidConfig(
                "input layout: semantic index out of range",
            ));
        }
        let slot = args[base + 3];
        if slot > u32::from(u8::MAX) {
            return Err(NexError::InvalidConfig(
                "input layout: input slot out of range",
            ));
        }
        let step_word = args[base + 5];
        let classification = InputClassification::from_token(step_word & 0xFF)?;
        let mut element = InputElement::new(
            semantic_name(code),
            index as u8,
            args[base + 2],
            slot as u8,
            args[base + 4],
        );
        element.classification = classification;
        element.instance_data_step_rate = step_word >> 8;
        elements.push(element);
    }
    InputLayout::new(elements)
}

/// Decode viewport words `[x, y, w, h (i32 bits), min_depth bits, max_depth bits]`.
pub(crate) fn decode_viewport_words(args: &[u32], what: &'static str) -> Result<Viewport> {
    Ok(Viewport {
        rect: Rect::new(
            word(args, 0, what)? as i32,
            word(args, 1, what)? as i32,
            word(args, 2, what)? as i32,
            word(args, 3, what)? as i32,
        ),
        min_depth: f32_word(args, 4, what)?,
        max_depth: f32_word(args, 5, what)?,
    })
}

/// Decode scissor words `[x, y, w, h]` (i32 bit patterns).
pub(crate) fn decode_scissor_words(args: &[u32]) -> Result<Rect> {
    Ok(Rect::new(
        word(args, 0, "scissor: missing x word")? as i32,
        word(args, 1, "scissor: missing y word")? as i32,
        word(args, 2, "scissor: missing width word")? as i32,
        word(args, 3, "scissor: missing height word")? as i32,
    ))
}

fn bool_word(args: &[u32], index: usize, what: &'static str) -> Result<bool> {
    match word(args, index, what)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(NexError::InvalidConfig(what)),
    }
}

fn factor_word(args: &[u32], index: usize, what: &'static str) -> Result<BlendFactor> {
    BlendFactor::from_d3d11(word(args, index, what)?)
        .ok_or(NexError::InvalidConfig("blend state: unknown blend factor"))
}

fn blend_op_word(args: &[u32], index: usize, what: &'static str) -> Result<BlendOp> {
    BlendOp::from_d3d11(word(args, index, what)?)
        .ok_or(NexError::InvalidConfig("blend state: unknown blend op"))
}

fn func_word(args: &[u32], index: usize, what: &'static str) -> Result<ComparisonFunc> {
    ComparisonFunc::from_d3d11(word(args, index, what)?).ok_or(NexError::InvalidConfig(what))
}

fn mask_word(args: &[u32], index: usize, what: &'static str) -> Result<u8> {
    let value = word(args, index, what)?;
    if value > 0xFF {
        return Err(NexError::InvalidConfig(what));
    }
    #[allow(clippy::cast_possible_truncation)]
    Ok(value as u8)
}

/// Decode blend-state words
/// `[enable, src, dst, op, src_a, dst_a, op_a, write_mask, alpha_to_cov]`
/// into a uniform [`BlendState`] (every target shares the descriptor).
pub(crate) fn decode_blend_words(args: &[u32]) -> Result<BlendState> {
    let target = BlendTargetState {
        enabled: bool_word(args, 0, "blend state: enable must be 0 or 1")?,
        src_factor: factor_word(args, 1, "blend state: missing src blend")?,
        dst_factor: factor_word(args, 2, "blend state: missing dest blend")?,
        op: blend_op_word(args, 3, "blend state: missing blend op")?,
        src_alpha_factor: factor_word(args, 4, "blend state: missing src alpha blend")?,
        dst_alpha_factor: factor_word(args, 5, "blend state: missing dest alpha blend")?,
        alpha_op: blend_op_word(args, 6, "blend state: missing alpha op")?,
        write_mask: mask_word(args, 7, "blend state: write mask must fit in 8 bits")?,
    };
    Ok(BlendState {
        targets: [target; MAX_RENDER_TARGETS],
        blend_factor: Rgba8::TRANSPARENT,
        alpha_to_coverage: bool_word(args, 8, "blend state: alpha-to-coverage must be 0 or 1")?,
        independent_blend: false,
    })
}

/// Decode depth-stencil words (14 words):
/// `[enable, write_mask, func, stencil_enable, read_mask, write_mask,
/// front(fail, zfail, pass, func), back(fail, zfail, pass, func)]`.
pub(crate) fn decode_depth_words(args: &[u32]) -> Result<DepthStencilState> {
    let stencil_op = |index: usize, what: &'static str| -> Result<StencilOp> {
        StencilOp::from_d3d11(word(args, index, what)?)
            .ok_or(NexError::InvalidConfig("depth state: unknown stencil op"))
    };
    let face = |base: usize| -> Result<StencilFaceState> {
        Ok(StencilFaceState {
            fail_op: stencil_op(base, "depth state: bad stencil fail op")?,
            depth_fail_op: stencil_op(base + 1, "depth state: bad stencil depth-fail op")?,
            pass_op: stencil_op(base + 2, "depth state: bad stencil depth-pass op")?,
            func: func_word(args, base + 3, "depth state: bad stencil func")?,
        })
    };
    Ok(DepthStencilState {
        depth: DepthState {
            test_enabled: bool_word(args, 0, "depth state: enable must be 0 or 1")?,
            write_enabled: match word(args, 1, "depth state: missing write mask")? {
                0 => false,
                1 => true,
                _ => {
                    return Err(NexError::InvalidConfig(
                        "depth state: write mask must be 0 or 1",
                    ));
                }
            },
            func: func_word(args, 2, "depth state: missing func")?,
        },
        stencil: StencilState {
            enabled: bool_word(args, 3, "depth state: stencil enable must be 0 or 1")?,
            read_mask: mask_word(args, 4, "depth state: read mask out of range")?,
            write_mask: mask_word(args, 5, "depth state: write mask out of range")?,
            reference: 0,
            front: face(6)?,
            back: face(10)?,
        },
    })
}

/// Decode rasterizer words (10 words, see [`RasterizerState`] fields).
/// Cull codes follow [`crate::rasterizer::cull_mode`] (0 none, 1 front, 2 back).
/// A non-zero `depth_bias_clamp` word has no `device_state` field and is an
/// explicit unsupported case rather than being dropped silently.
pub(crate) fn decode_raster_words(args: &[u32]) -> Result<RasterizerState> {
    let cull_value = word(args, 1, "rasterizer state: missing cull mode")?;
    let cull_mode = crate::rasterizer::cull_mode(cull_value).ok_or(NexError::InvalidConfig(
        "rasterizer state: unknown cull mode",
    ))?;
    let fill_value = word(args, 0, "rasterizer state: missing fill mode")?;
    let fill_mode = FillMode::from_d3d11(fill_value).ok_or(NexError::InvalidConfig(
        "rasterizer state: unknown fill mode",
    ))?;
    let bias_clamp = f32_word(args, 4, "rasterizer state: bad bias clamp")?;
    if bias_clamp != 0.0 {
        return Err(NexError::Unsupported(
            "rasterizer state: depth_bias_clamp has no CPU equivalent",
        ));
    }
    Ok(RasterizerState {
        fill_mode,
        cull_mode,
        front_counter_clockwise: bool_word(args, 2, "rasterizer state: front_ccw must be 0 or 1")?,
        depth_bias: word(args, 3, "rasterizer state: missing depth bias")? as i32,
        slope_scaled_depth_bias: f32_word(args, 5, "rasterizer state: bad slope bias")?,
        depth_clip_enabled: bool_word(args, 6, "rasterizer state: depth_clip must be 0 or 1")?,
        scissor_enabled: bool_word(args, 7, "rasterizer state: scissor must be 0 or 1")?,
        multisample_enabled: bool_word(args, 8, "rasterizer state: multisample must be 0 or 1")?,
        antialiased_line_enabled: bool_word(
            args,
            9,
            "rasterizer state: antialiased lines must be 0 or 1",
        )?,
    })
}

/// Decode sampler words (10 words). Filter token → [`FilterMode`] mapping:
/// point-magnification filters (0, 1) → `Nearest`, linear magnification
/// (2, 3) → `Bilinear`, mip-linear combinations (4, 5) → `Trilinear`,
/// anisotropic (6) → `Anisotropic` (rejected by `DeviceState` validation),
/// and the comparison variants (0x40..) → `Bilinear` with a comparison
/// function set (also rejected by validation). Address-mode codes follow
/// [`AddressMode::from_d3d11`].
pub(crate) fn decode_sampler_words(args: &[u32]) -> Result<(u32, SamplerState)> {
    let slot = word(args, 0, "sampler state: missing slot")?;
    let filter_token = word(args, 1, "sampler state: missing filter")?;
    let (filter, comparison) = match filter_token {
        0 | 1 => (FilterMode::Nearest, false),
        2 | 3 => (FilterMode::Bilinear, false),
        4 | 5 => (FilterMode::Trilinear, false),
        6 => (FilterMode::Anisotropic, false),
        0x40..=0x46 => (FilterMode::Bilinear, true),
        _ => return Err(NexError::InvalidConfig("sampler state: unknown filter")),
    };
    let address = |index: usize, what: &'static str| -> Result<AddressMode> {
        AddressMode::from_d3d11(word(args, index, what)?).ok_or(NexError::InvalidConfig(
            "sampler state: unknown address mode",
        ))
    };
    let func = func_word(args, 7, "sampler state: missing comparison func")?;
    let max_lod_bits = f32_word(args, 9, "sampler state: bad max lod")?;
    Ok((
        slot,
        SamplerState {
            filter,
            address_u: address(2, "sampler state: missing addr U")?,
            address_v: address(3, "sampler state: missing addr V")?,
            address_w: address(4, "sampler state: missing addr W")?,
            mip_lod_bias: f32_word(args, 5, "sampler state: bad mip bias")?,
            max_anisotropy: word(args, 6, "sampler state: missing anisotropy")?,
            comparison_func: if comparison { Some(func) } else { None },
            min_lod: f32_word(args, 8, "sampler state: bad min lod")?,
            max_lod: if max_lod_bits == f32::MAX {
                None
            } else {
                Some(max_lod_bits)
            },
            border_color: Rgba8::TRANSPARENT,
        },
    ))
}

/// Decode resource-update words (12 words, see [`ResourceUpdate`] fields).
pub(crate) fn decode_resource_update_words(args: &[u32]) -> Result<ResourceUpdate> {
    Ok(ResourceUpdate {
        raw: texture_words(
            word(args, 0, "resource update: missing handle low word")?,
            word(args, 1, "resource update: missing handle high word")?,
        )
        .unwrap_or(0),
        subresource: word(args, 2, "resource update: missing subresource")?,
        dest_x: word(args, 3, "resource update: missing dest x")?,
        dest_y: word(args, 4, "resource update: missing dest y")?,
        dest_z: word(args, 5, "resource update: missing dest z")?,
        box_width: word(args, 6, "resource update: missing box width")?,
        box_height: word(args, 7, "resource update: missing box height")?,
        box_depth: word(args, 8, "resource update: missing box depth")?,
        src_row_pitch: word(args, 9, "resource update: missing row pitch")?,
        src_depth_pitch: word(args, 10, "resource update: missing depth pitch")?,
        src_bytes: word(args, 11, "resource update: missing source byte count")? as usize,
    })
}

/// Decode a non-indexed transformed draw (D3D9 `XYZRHW` shape): the inline
/// vertex words carry `(x, y, rhw, u, v, color)`; `rhw` must be finite and
/// positive. Texture words must carry the no-texture sentinel in this
/// layer — textured screen-space paths are an explicit unsupported case.
pub(crate) fn transformed_draw(args: &[u32]) -> Result<D3DCommand> {
    let command = draw(args, false)?;
    let D3DCommand::DrawTriangles {
        vertices,
        indices,
        texture,
        ..
    } = command
    else {
        return Err(NexError::InvalidConfig(
            "transformed draw: internal decode mismatch",
        ));
    };
    if texture.is_some() {
        return Err(NexError::Unsupported(
            "D3D9 transformed draw: textured screen-space triangles have no CPU path (flatten the texture first or use a lit/unlit draw)",
        ));
    }
    for vertex in &vertices {
        if !(vertex.position.z > 0.0) {
            return Err(NexError::InvalidConfig(
                "transformed draw: rhw (third word) must be finite and positive",
            ));
        }
    }
    Ok(D3DCommand::DrawTransformed { vertices, indices })
}

// ---------------------------------------------------------------------------
// WP3.1 device-state token decoders.
//
// These decode the per-generation `OP_SET_*` state tokens into
// `D3DCommand::SetState` carrying typed `device_state` updates. Decoding is
// faithful (any D3D11-numbered enum value decodes); generation limits and
// CPU-routability are enforced later by `DeviceState::apply` against the
// device's capability table, so translators neither drop state nor invent
// policy. Word layouts (all little-endian u32 words, floats as bit patterns,
// booleans as 0/1):
//
// ```text
// viewport:       [x, y, w, h, min_depth, max_depth]
// scissor:        [enabled, x, y, w, h]
// blend:          [enabled, src, dst, op, src_alpha, dst_alpha, alpha_op,
//                  write_mask, blend_factor_rgba, alpha_to_coverage,
//                  independent_blend]
// depth-stencil:  [depth_enable, depth_write, depth_func, stencil_enable,
//                  stencil_ref, read_mask, write_mask,
//                  front(fail, depth_fail, pass, func),
//                  back(fail, depth_fail, pass, func)]
// rasterizer:     [cull, front_ccw, depth_bias, slope_scaled_bias,
//                  depth_clip, scissor_enable, multisample, antialiased_line,
//                  fill_mode]
// sampler:        [slot, filter, addr_u, addr_v, addr_w, mip_lod_bias,
//                  max_anisotropy, comparison_func (0xFF = none), min_lod,
//                  max_lod (0xFFFF_FFFF bits = unbounded), border_rgba]
// shader:         [vertex_bound, vertex_material_key, pixel_bound,
//                  pixel_material_key]
// vertex buffer:  [slot, bound, handle_lo, handle_hi, stride, offset]
// index buffer:   [bound, handle_lo, handle_hi, format (0=u16, 1=u32), offset]
// clear depth:    [depth_bits, stencil, flags (1=depth, 2=stencil)]
// ```
// Enum words use the D3D11 numberings (`D3D11_BLEND`, `_BLEND_OP`,
// `_COMPARISON_FUNC`, `_STENCIL_OP`, `_TEXTURE_ADDRESS_MODE`, `_FILL_MODE`);
// cull uses the shared 0/1/2 coding of `rasterizer::cull_mode`; the sampler
// filter word is this crate's vocabulary (0=nearest, 1=bilinear,
// 2=trilinear; 3=anisotropic is rejected here because the CPU sampler has no
// anisotropic mode at all).
// ---------------------------------------------------------------------------

use crate::device_state::{
    AddressMode as DsAddressMode, BlendFactor as DsBlendFactor, BlendOp as DsBlendOp,
    BlendState as DsBlendState, BlendTargetState as DsBlendTargetState,
    ComparisonFunc as DsComparisonFunc, DepthState as DsDepthState,
    DepthStencilState as DsDepthStencilState, FillMode as DsFillMode,
    IndexBufferBinding as DsIndexBufferBinding, IndexFormat as DsIndexFormat,
    RasterizerState as DsRasterizerState, RenderTargetState as DsRenderTargetState,
    SamplerState as DsSamplerState, Scissor as DsScissor, ShaderState as DsShaderState,
    StateUpdate, StencilFaceState as DsStencilFaceState, StencilOp as DsStencilOp,
    StencilState as DsStencilState, VertexBufferBinding as DsVertexBufferBinding,
    Viewport as DsViewport,
};
use crate::textures::FilterMode as DsFilterMode;

fn state_flag(args: &[u32], index: usize, what: &'static str) -> Result<bool> {
    match word(args, index, what)? {
        0 => Ok(false),
        1 => Ok(true),
        value => Err(NexError::Graphics(format!(
            "D3D state token: {what} must be 0 or 1, got {value}"
        ))),
    }
}

fn state_i32(args: &[u32], index: usize, what: &'static str) -> Result<i32> {
    Ok(i32::from_le_bytes(word(args, index, what)?.to_le_bytes()))
}

#[allow(clippy::cast_possible_truncation)]
fn state_mask(args: &[u32], index: usize, what: &'static str) -> Result<u8> {
    let value = word(args, index, what)?;
    if value > 0xFF {
        return Err(NexError::Graphics(format!(
            "D3D state token: {what} mask {value:#x} does not fit in 8 bits"
        )));
    }
    Ok(value as u8)
}

fn state_factor(args: &[u32], index: usize, what: &'static str) -> Result<DsBlendFactor> {
    let value = word(args, index, what)?;
    DsBlendFactor::from_d3d11(value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown blend factor {value} for {what}"
        ))
    })
}

fn state_blend_op(args: &[u32], index: usize, what: &'static str) -> Result<DsBlendOp> {
    let value = word(args, index, what)?;
    DsBlendOp::from_d3d11(value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown blend op {value} for {what}"
        ))
    })
}

fn state_comparison(args: &[u32], index: usize, what: &'static str) -> Result<DsComparisonFunc> {
    let value = word(args, index, what)?;
    DsComparisonFunc::from_d3d11(value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown comparison function {value} for {what}"
        ))
    })
}

fn state_stencil_op(args: &[u32], index: usize, what: &'static str) -> Result<DsStencilOp> {
    let value = word(args, index, what)?;
    DsStencilOp::from_d3d11(value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown stencil op {value} for {what}"
        ))
    })
}

fn state_address(args: &[u32], index: usize, what: &'static str) -> Result<DsAddressMode> {
    let value = word(args, index, what)?;
    DsAddressMode::from_d3d11(value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown texture address mode {value} for {what}"
        ))
    })
}

/// Decode `[x, y, w, h, min_depth, max_depth]` into a single-viewport update.
pub(crate) fn state_viewport(args: &[u32]) -> Result<D3DCommand> {
    let rect = Rect::new(
        state_i32(args, 0, "viewport: missing x")?,
        state_i32(args, 1, "viewport: missing y")?,
        state_i32(args, 2, "viewport: missing width")?,
        state_i32(args, 3, "viewport: missing height")?,
    );
    let viewport = DsViewport::new(
        rect,
        f32_word(args, 4, "viewport: bad min depth")?,
        f32_word(args, 5, "viewport: bad max depth")?,
    );
    Ok(D3DCommand::SetState(StateUpdate::Viewports(vec![viewport])))
}

/// Decode `[enabled, x, y, w, h]` into a single-scissor-rect update.
pub(crate) fn state_scissor(args: &[u32]) -> Result<D3DCommand> {
    let rect = Rect::new(
        state_i32(args, 1, "scissor: missing x")?,
        state_i32(args, 2, "scissor: missing y")?,
        state_i32(args, 3, "scissor: missing width")?,
        state_i32(args, 4, "scissor: missing height")?,
    );
    let scissor = DsScissor::new(state_flag(args, 0, "scissor: enable")?, rect);
    Ok(D3DCommand::SetState(StateUpdate::Scissors(vec![scissor])))
}

/// Decode the 11-word blend token into a uniform per-target blend state.
pub(crate) fn state_blend(args: &[u32]) -> Result<D3DCommand> {
    let target = DsBlendTargetState {
        enabled: state_flag(args, 0, "blend: enable")?,
        src_factor: state_factor(args, 1, "blend: src factor")?,
        dst_factor: state_factor(args, 2, "blend: dst factor")?,
        op: state_blend_op(args, 3, "blend: op")?,
        src_alpha_factor: state_factor(args, 4, "blend: src alpha factor")?,
        dst_alpha_factor: state_factor(args, 5, "blend: dst alpha factor")?,
        alpha_op: state_blend_op(args, 6, "blend: alpha op")?,
        write_mask: state_mask(args, 7, "blend: write")?,
    };
    let blend = DsBlendState {
        targets: [target; crate::device_state::MAX_RENDER_TARGETS],
        blend_factor: Rgba8::from_u32(word(args, 8, "blend: missing blend factor")?),
        alpha_to_coverage: state_flag(args, 9, "blend: alpha-to-coverage")?,
        independent_blend: state_flag(args, 10, "blend: independent blend")?,
    };
    Ok(D3DCommand::SetState(StateUpdate::Blend(blend)))
}

/// Decode the 15-word depth-stencil token.
pub(crate) fn state_depth_stencil(args: &[u32]) -> Result<D3DCommand> {
    let face = |base: usize, what: &'static str| -> Result<DsStencilFaceState> {
        Ok(DsStencilFaceState {
            fail_op: state_stencil_op(args, base, what)?,
            depth_fail_op: state_stencil_op(args, base + 1, what)?,
            pass_op: state_stencil_op(args, base + 2, what)?,
            func: state_comparison(args, base + 3, what)?,
        })
    };
    let depth_stencil = DsDepthStencilState {
        depth: DsDepthState {
            test_enabled: state_flag(args, 0, "depth-stencil: depth enable")?,
            write_enabled: state_flag(args, 1, "depth-stencil: depth write")?,
            func: state_comparison(args, 2, "depth-stencil: depth func")?,
        },
        stencil: DsStencilState {
            enabled: state_flag(args, 3, "depth-stencil: stencil enable")?,
            reference: state_mask(args, 4, "depth-stencil: stencil reference")?,
            read_mask: state_mask(args, 5, "depth-stencil: stencil read")?,
            write_mask: state_mask(args, 6, "depth-stencil: stencil write")?,
            front: face(7, "depth-stencil: front face")?,
            back: face(11, "depth-stencil: back face")?,
        },
    };
    Ok(D3DCommand::SetState(StateUpdate::DepthStencil(
        depth_stencil,
    )))
}

/// Decode the 9-word rasterizer token.
pub(crate) fn state_rasterizer(args: &[u32]) -> Result<D3DCommand> {
    let cull_value = word(args, 0, "rasterizer: missing cull mode")?;
    let cull_mode = crate::rasterizer::cull_mode(cull_value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown rasterizer cull mode {cull_value}"
        ))
    })?;
    let fill_value = word(args, 8, "rasterizer: missing fill mode")?;
    let fill_mode = DsFillMode::from_d3d11(fill_value).ok_or_else(|| {
        NexError::Graphics(format!(
            "D3D state token: unknown rasterizer fill mode {fill_value}"
        ))
    })?;
    let rasterizer = DsRasterizerState {
        cull_mode,
        front_counter_clockwise: state_flag(args, 1, "rasterizer: front_ccw")?,
        fill_mode,
        depth_bias: state_i32(args, 2, "rasterizer: missing depth bias")?,
        slope_scaled_depth_bias: f32_word(args, 3, "rasterizer: bad slope-scaled bias")?,
        depth_clip_enabled: state_flag(args, 4, "rasterizer: depth clip")?,
        scissor_enabled: state_flag(args, 5, "rasterizer: scissor enable")?,
        multisample_enabled: state_flag(args, 6, "rasterizer: multisample")?,
        antialiased_line_enabled: state_flag(args, 7, "rasterizer: antialiased lines")?,
    };
    Ok(D3DCommand::SetState(StateUpdate::Rasterizer(rasterizer)))
}

/// Decode the 11-word sampler token into `(slot, sampler state)`.
pub(crate) fn state_sampler(args: &[u32]) -> Result<D3DCommand> {
    let slot = word(args, 0, "sampler: missing slot")?;
    let filter_value = word(args, 1, "sampler: missing filter")?;
    let filter = match filter_value {
        0 => DsFilterMode::Nearest,
        1 => DsFilterMode::Bilinear,
        2 => DsFilterMode::Trilinear,
        3 => {
            return Err(NexError::Unsupported(
                "D3D state token: anisotropic sampler filtering is not supported by the CPU backend",
            ));
        }
        other => {
            return Err(NexError::Graphics(format!(
                "D3D state token: unknown sampler filter {other}"
            )));
        }
    };
    let comparison_raw = word(args, 7, "sampler: missing comparison func")?;
    let comparison_func = if comparison_raw == u32::MAX {
        None
    } else {
        Some(DsComparisonFunc::from_d3d11(comparison_raw).ok_or_else(|| {
            NexError::Graphics(format!(
                "D3D state token: unknown sampler comparison function {comparison_raw}"
            ))
        })?)
    };
    let max_lod_raw = word(args, 9, "sampler: missing max LOD")?;
    let max_lod = if max_lod_raw == u32::MAX {
        None
    } else {
        Some(f32::from_bits(max_lod_raw))
    };
    let sampler = DsSamplerState {
        filter,
        address_u: state_address(args, 2, "sampler: address U")?,
        address_v: state_address(args, 3, "sampler: address V")?,
        address_w: state_address(args, 4, "sampler: address W")?,
        mip_lod_bias: f32_word(args, 5, "sampler: bad mip LOD bias")?,
        max_anisotropy: word(args, 6, "sampler: missing max anisotropy")?,
        comparison_func,
        min_lod: f32_word(args, 8, "sampler: bad min LOD")?,
        max_lod,
        border_color: Rgba8::from_u32(word(args, 10, "sampler: missing border color")?),
    };
    Ok(D3DCommand::SetState(StateUpdate::Sampler {
        slot,
        state: sampler,
    }))
}

/// Decode `[vertex_bound, vertex_key, pixel_bound, pixel_key]`.
pub(crate) fn state_shader(args: &[u32]) -> Result<D3DCommand> {
    let vertex = if state_flag(args, 0, "shader: vertex bound")? {
        Some(u64::from(word(args, 1, "shader: missing vertex key")?))
    } else {
        None
    };
    let pixel = if state_flag(args, 2, "shader: pixel bound")? {
        Some(u64::from(word(args, 3, "shader: missing pixel key")?))
    } else {
        None
    };
    Ok(D3DCommand::SetState(StateUpdate::Shaders(DsShaderState {
        vertex_shader: vertex,
        pixel_shader: pixel,
    })))
}

/// Decode `[slot, bound, handle_lo, handle_hi, stride, offset]`.
pub(crate) fn state_vertex_buffer(args: &[u32]) -> Result<D3DCommand> {
    let slot = word(args, 0, "vertex buffer: missing slot")?;
    let binding = if state_flag(args, 1, "vertex buffer: bound")? {
        let raw = (u64::from(word(args, 3, "vertex buffer: missing handle high")?) << 32)
            | u64::from(word(args, 2, "vertex buffer: missing handle low")?);
        Some(DsVertexBufferBinding {
            buffer: crate::buffers::BufferHandle::from_raw(raw),
            offset: word(args, 5, "vertex buffer: missing offset")? as usize,
            stride: word(args, 4, "vertex buffer: missing stride")? as usize,
        })
    } else {
        None
    };
    Ok(D3DCommand::SetState(StateUpdate::VertexBuffer {
        slot,
        binding,
    }))
}

/// Decode `[bound, handle_lo, handle_hi, format, offset]`.
pub(crate) fn state_index_buffer(args: &[u32]) -> Result<D3DCommand> {
    let binding = if state_flag(args, 0, "index buffer: bound")? {
        let raw = (u64::from(word(args, 2, "index buffer: missing handle high")?) << 32)
            | u64::from(word(args, 1, "index buffer: missing handle low")?);
        let format_value = word(args, 3, "index buffer: missing format")?;
        let format = DsIndexFormat::from_token(format_value).ok_or_else(|| {
            NexError::Graphics(format!(
                "D3D state token: unknown index buffer format {format_value}"
            ))
        })?;
        Some(DsIndexBufferBinding {
            buffer: crate::buffers::BufferHandle::from_raw(raw),
            offset: word(args, 4, "index buffer: missing offset")? as usize,
            format,
        })
    } else {
        None
    };
    Ok(D3DCommand::SetState(StateUpdate::IndexBuffer(binding)))
}

/// Decode the legacy set-texture token (`[handle_lo, handle_hi]`, slot 0)
/// into a texture binding update. The `(0,0)`/`(MAX,MAX)` sentinels unbind.
pub(crate) fn state_texture_command(args: &[u32]) -> Result<D3DCommand> {
    let texture = texture_words(
        word(args, 0, "set-texture: missing handle low")?,
        word(args, 1, "set-texture: missing handle high")?,
    );
    Ok(D3DCommand::SetState(StateUpdate::Texture {
        slot: 0,
        texture,
    }))
}

/// Decode a render-target token. Legacy one-word form `[slot]` binds the
/// default target for slot 0 (or a placeholder handle for other slots, which
/// device validation then rejects precisely for single-target generations);
/// the full form is `[slot, handle_lo, handle_hi]` plus optional
/// `[depth_stencil_bound, ds_lo, ds_hi]`.
pub(crate) fn state_render_target_command(args: &[u32]) -> Result<D3DCommand> {
    let slot = word(args, 0, "set-render-target: missing target slot")?;
    let slot_usize = slot as usize;
    if slot_usize >= crate::device_state::MAX_RENDER_TARGETS {
        return Err(NexError::Graphics(format!(
            "D3D state token: render target slot {slot} exceeds the maximum of {} targets",
            crate::device_state::MAX_RENDER_TARGETS
        )));
    }
    let mut targets = DsRenderTargetState::default();
    if args.len() == 1 {
        if slot != 0 {
            targets.color_targets[slot_usize] = Some(
                crate::framebuffer::RenderTargetHandle::from_raw(u64::from(slot)),
            );
        }
        return Ok(D3DCommand::SetState(StateUpdate::RenderTargets(targets)));
    }
    let handle = texture_words(
        word(args, 1, "set-render-target: missing handle low")?,
        word(args, 2, "set-render-target: missing handle high")?,
    );
    targets.color_targets[slot_usize] =
        handle.map(crate::framebuffer::RenderTargetHandle::from_raw);
    if args.len() > 3 && state_flag(args, 3, "set-render-target: depth-stencil bound")? {
        let ds = texture_words(
            word(args, 4, "set-render-target: missing depth-stencil low")?,
            word(args, 5, "set-render-target: missing depth-stencil high")?,
        );
        targets.depth_stencil_target = ds.map(crate::framebuffer::DepthStencilHandle::from_raw);
    }
    Ok(D3DCommand::SetState(StateUpdate::RenderTargets(targets)))
}

/// Decode `[depth_bits, stencil, flags]`; stencil clears are rejected here
/// (no stencil buffer on the CPU backend), depth clears lower to a pass
/// boundary (see [`D3DCommand::ClearDepth`]).
pub(crate) fn clear_depth_command(args: &[u32]) -> Result<D3DCommand> {
    let flags = word(args, 2, "clear-depth: missing flags")?;
    if flags & 0b10 != 0 {
        return Err(NexError::Unsupported(
            "D3D clear-depth-stencil: stencil clears are not supported by the CPU backend (no stencil buffer)",
        ));
    }
    if flags & 0b01 == 0 {
        return Err(NexError::InvalidConfig(
            "D3D clear-depth: flags must request a depth clear",
        ));
    }
    Ok(D3DCommand::ClearDepth {
        depth: f32_word(args, 0, "clear-depth: bad depth value")?,
    })
}

/// Draw validation for the stateful token translators, whose vertex/index
/// buffer bindings are translator-local metadata (the geometry payload
/// travels inline; see the module docs). `layout_bound` refers to the
/// bridged `VertexLayout` in the translator's `DeviceState`.
pub(crate) fn require_draw_bindings(
    layout_bound: bool,
    index_bound: bool,
    indexed: bool,
    count: u32,
    topology: Topology,
    start: u32,
    base_vertex_location: i32,
) -> Result<DrawCall> {
    if !layout_bound {
        return Err(NexError::InvalidConfig(
            "draw: no input layout bound (set one with OP_SET_INPUT_LAYOUT)",
        ));
    }
    if indexed && !index_bound {
        return Err(NexError::InvalidConfig(
            "indexed draw: no index buffer bound",
        ));
    }
    if count == 0 || count % 3 != 0 {
        return Err(NexError::InvalidConfig(
            "draw: count must be a non-zero multiple of three (triangle list)",
        ));
    }
    Ok(DrawCall {
        topology,
        indexed,
        start,
        count,
        base_vertex_location,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GraphicsApi;
    use crate::device_state::StateUpdate;

    fn f32_bits(v: f32) -> u32 {
        v.to_bits()
    }

    #[test]
    fn texture_word_sentinel_means_no_texture() {
        assert_eq!(texture_words(0, 0), None);
        assert_eq!(texture_words(u32::MAX, u32::MAX), None);
        assert_eq!(texture_words(7, 2), Some(0x0000_0002_0000_0007));
    }

    #[test]
    fn wp31_state_decoders_produce_typed_updates() {
        use crate::device_state::{
            BlendFactor as DsBlendFactor, SamplerState as DsSamplerState, StateUpdate,
        };

        // Blend: enabled SrcAlpha/InvSrcAlpha/Add, mask 0xF, factor colour.
        let blend = state_blend(&[1, 5, 6, 1, 2, 1, 1, 0xF, 0x1122_3344, 0, 0]).unwrap();
        assert!(matches!(
            blend,
            D3DCommand::SetState(StateUpdate::Blend(ref b))
                if b.targets[0].enabled
                    && b.targets[0].src_factor == DsBlendFactor::SrcAlpha
                    && b.targets[0].dst_factor == DsBlendFactor::InvSrcAlpha
                    && b.targets[7] == b.targets[0]
                    && b.blend_factor == Rgba8::from_u32(0x1122_3344)
        ));
        assert!(state_blend(&[1, 99, 6, 1, 2, 1, 1, 0xF, 0, 0, 0]).is_err());
        assert!(state_blend(&[2, 5, 6, 1, 2, 1, 1, 0xF, 0, 0, 0]).is_err());
        assert!(state_blend(&[1, 5]).is_err());

        // Depth-stencil: depth Less via D3D11 code 2, stencil Always/Keep.
        let ds_words = [1, 1, 2, 0, 0, 0xFF, 0xFF, 1, 1, 1, 8, 1, 1, 1, 8];
        assert!(matches!(
            state_depth_stencil(&ds_words).unwrap(),
            D3DCommand::SetState(StateUpdate::DepthStencil(ref ds))
                if ds.depth.test_enabled
                    && ds.depth.write_enabled
                    && ds.stencil.read_mask == 0xFF
                    && ds.stencil.front.func
                        == crate::device_state::ComparisonFunc::Always
        ));
        assert!(state_depth_stencil(&ds_words[..10]).is_err());

        // Sampler: slot/filter/address/lod plumbing + anisotropic rejection.
        let sampler_words = [2, 2, 1, 2, 2, 0, 1, 0xFFFF_FFFF, 0, 0xFFFF_FFFF, 0];
        assert!(matches!(
            state_sampler(&sampler_words).unwrap(),
            D3DCommand::SetState(StateUpdate::Sampler { slot: 2, state })
                if state == DsSamplerState {
                    filter: crate::textures::FilterMode::Trilinear,
                    address_u: crate::device_state::AddressMode::Clamp,
                    max_lod: None,
                    comparison_func: None,
                    ..DsSamplerState::default()
                }
        ));
        let mut aniso = sampler_words;
        aniso[1] = 3;
        assert!(matches!(
            state_sampler(&aniso),
            Err(nexarch_common::NexError::Unsupported(_))
        ));

        // Shader + buffer binds.
        assert!(matches!(
            state_shader(&[1, 0x0003_0001, 0, 0]).unwrap(),
            D3DCommand::SetState(StateUpdate::Shaders(ref s))
                if s.vertex_shader == Some(0x0003_0001) && s.pixel_shader.is_none()
        ));
        assert!(matches!(
            state_vertex_buffer(&[1, 1, 5, 2, 36, 8]).unwrap(),
            D3DCommand::SetState(StateUpdate::VertexBuffer { slot: 1, binding: Some(b) })
                if b.buffer.to_raw() == 0x0000_0002_0000_0005 && b.stride == 36 && b.offset == 8
        ));
        assert!(matches!(
            state_vertex_buffer(&[1, 0, 0, 0, 0, 0]).unwrap(),
            D3DCommand::SetState(StateUpdate::VertexBuffer {
                slot: 1,
                binding: None
            })
        ));
        assert!(matches!(
            state_index_buffer(&[1, 5, 2, 1, 4]).unwrap(),
            D3DCommand::SetState(StateUpdate::IndexBuffer(Some(b)))
                if b.format == crate::device_state::IndexFormat::Uint32 && b.offset == 4
        ));
        assert!(state_index_buffer(&[1, 5, 2, 9, 4]).is_err());
    }

    #[test]
    fn indexed_draw_decodes_vertices_indices_and_material() {
        let mut args = vec![3u32, 0x0102, 7, 2, 3];
        for (x, y) in [(-0.5f32, -0.5f32), (0.5, -0.5), (0.0, 0.5)] {
            args.extend([
                f32_bits(x),
                f32_bits(y),
                f32_bits(0.0),
                f32_bits(0.0),
                f32_bits(0.0),
                Rgba8::WHITE.to_u32(),
            ]);
        }
        args.extend([2, 0, 1]);
        let D3DCommand::DrawTriangles {
            vertices,
            indices,
            material,
            texture,
        } = draw(&args, true).unwrap()
        else {
            panic!("expected a triangle draw");
        };
        assert_eq!(vertices.len(), 3);
        assert_eq!(indices, vec![2, 0, 1]);
        assert_eq!(material, 0x0102);
        assert_eq!(texture, Some(0x0000_0002_0000_0007));
        assert_eq!(vertices[0].position.x, -0.5);
    }

    #[test]
    fn malformed_draw_arguments_are_errors() {
        assert!(draw(&[], false).is_err());
        assert!(draw(&[2, 0, 0, 0], false).is_err());
        let mut args = vec![3u32, 0, 0, 0, 3];
        for _ in 0..3 {
            args.extend([0, 0, 0, 0, 0, 0]);
        }
        args.extend([0, 1, 3]);
        assert!(draw(&args, true).is_err(), "out-of-range index");
        assert!(
            draw(&args[..args.len() - 1], true).is_err(),
            "truncated indices"
        );
    }

    #[test]
    fn input_layout_resolves_append_offsets_and_rejects_overlap() {
        let layout = InputLayout::new(vec![
            InputElement::new("POSITION", 0, dxgi_code::R32G32B32_FLOAT, 0, 0),
            InputElement::new(
                "TEXCOORD",
                0,
                dxgi_code::R32G32_FLOAT,
                0,
                APPEND_ALIGNED_ELEMENT,
            ),
            InputElement::new("COLOR", 0, dxgi_code::R8G8B8A8_UNORM, 0, 20),
        ])
        .unwrap();
        assert_eq!(layout.stride(0), 24);
        assert_eq!(
            layout.element("texcoord", 0).unwrap().aligned_byte_offset,
            12
        );
        layout
            .validate_shader_inputs(&[("POSITION", 0), ("COLOR", 0)])
            .unwrap();
        assert!(layout.validate_shader_inputs(&[("NORMAL", 0)]).is_err());

        let overlapping = InputLayout::new(vec![
            InputElement::new("POSITION", 0, dxgi_code::R32G32B32_FLOAT, 0, 0),
            InputElement::new("NORMAL", 0, dxgi_code::R32G32B32_FLOAT, 0, 4),
        ]);
        assert!(matches!(overlapping, Err(NexError::InvalidConfig(_))));
        let bad_step = InputLayout::new(vec![
            InputElement::new("POSITION", 0, dxgi_code::R32G32B32_FLOAT, 0, 0).per_instance(0),
        ]);
        assert!(bad_step.is_err());
    }

    #[test]
    fn input_layout_bridges_to_vertex_decoder() {
        let layout = InputLayout::new(vec![
            InputElement::new("POSITION", 0, dxgi_code::R32G32B32_FLOAT, 0, 0),
            InputElement::new("TEXCOORD", 0, dxgi_code::R32G32_FLOAT, 0, 12),
            InputElement::new("COLOR", 0, dxgi_code::R8G8B8A8_UNORM, 0, 20),
        ])
        .unwrap();
        let decoded_layout = layout.to_vertex_layout(0).unwrap();
        assert_eq!(decoded_layout.stride, 24);
        let mut bytes = Vec::new();
        bytes.extend(1.0f32.to_le_bytes());
        bytes.extend(2.0f32.to_le_bytes());
        bytes.extend(3.0f32.to_le_bytes());
        bytes.extend(0.25f32.to_le_bytes());
        bytes.extend(0.75f32.to_le_bytes());
        bytes.extend(Rgba8::RED.to_u32().to_le_bytes());
        let vertices = decoded_layout.decode_vertices(&bytes).unwrap();
        assert_eq!(vertices[0].position, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(vertices[0].uv, Vec2::new(0.25, 0.75));
        assert_eq!(vertices[0].color, Rgba8::RED);
    }

    #[test]
    fn state_decoders_feed_device_state_validation() {
        let mut state = DeviceState::new(GraphicsApi::D3D11, 64, 64);
        // Identity blend applies; re-applying is a no-op (empty dirty flags).
        let blend = decode_blend_words(&[0, 2, 1, 1, 2, 1, 1, 0x0F, 0]).unwrap();
        assert!(
            !state
                .apply(StateUpdate::Blend(blend.clone()))
                .unwrap()
                .is_empty()
        );
        assert!(state.apply(StateUpdate::Blend(blend)).unwrap().is_empty());
        // Wireframe is rejected by device_state validation.
        let raster =
            decode_raster_words(&[2, 2, 0, 0, 0.0f32.to_bits(), 0.0f32.to_bits(), 1, 0, 0, 0])
                .unwrap();
        assert!(state.apply(StateUpdate::Rasterizer(raster)).is_err());
        // Depth: stencil enabled with non-Keep ops is rejected.
        let depth = decode_depth_words(&[1, 1, 4, 1, 0xFF, 0xFF, 3, 1, 1, 4, 1, 1, 1, 8]).unwrap();
        assert!(state.apply(StateUpdate::DepthStencil(depth)).is_err());
    }

    #[test]
    fn modern_draw_validation_requires_layout_and_index_buffer() {
        let mut state = DeviceState::new(GraphicsApi::D3D11, 64, 64);
        let topo = Topology::TriangleList;
        assert!(validate_draw_indexed(&state, topo, 0, 3, 0).is_err());
        let layout = InputLayout::new(vec![InputElement::new(
            "POSITION",
            0,
            dxgi_code::R32G32B32_FLOAT,
            0,
            0,
        )])
        .unwrap();
        state
            .apply(StateUpdate::VertexLayout(Some(
                layout.to_vertex_layout(0).unwrap(),
            )))
            .unwrap();
        assert!(
            validate_draw_indexed(&state, topo, 0, 3, 0).is_err(),
            "no index buffer"
        );
        state
            .apply(StateUpdate::IndexBuffer(Some(
                crate::resources::IndexBufferBinding {
                    buffer: crate::buffers::BufferHandle::from_raw(9),
                    offset: 0,
                    format: crate::buffers::IndexFormat::Uint32,
                },
            )))
            .unwrap();
        let call = validate_draw_indexed(&state, topo, 0, 3, 0).unwrap();
        assert!(call.indexed && call.count == 3);
        assert!(
            validate_draw(&state, topo, 4, 0).is_err(),
            "not a multiple of three"
        );
        assert!(matches!(
            validate_draw_instanced(3, 2, 0, 0),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn resource_update_validation_uses_mip_dimensions_and_pitch() {
        let mut desc = ResourceDesc::texture_2d(7, 8, 8, dxgi_code::R8G8B8A8_UNORM);
        desc.mip_levels = 2;
        let good = ResourceUpdate {
            raw: 7,
            subresource: 1, // mip 1 is 4x4
            dest_x: 0,
            dest_y: 0,
            dest_z: 0,
            box_width: 4,
            box_height: 4,
            box_depth: 1,
            src_row_pitch: 16,
            src_depth_pitch: 0,
            src_bytes: 64,
        };
        validate_resource_update(&desc, &good).unwrap();
        let too_wide = ResourceUpdate {
            box_width: 5,
            ..good
        };
        assert!(validate_resource_update(&desc, &too_wide).is_err());
        let short_source = ResourceUpdate {
            src_bytes: 63,
            ..good
        };
        assert!(validate_resource_update(&desc, &short_source).is_err());
        let unknown = ResourceUpdate { raw: 8, ..good };
        assert!(validate_resource_update(&desc, &unknown).is_err());
    }

    #[test]
    fn token_decoders_round_trip() {
        let layout_words = [
            2u32,
            semantic_code::POSITION,
            0,
            dxgi_code::R32G32B32_FLOAT,
            0,
            0,
            0,
            semantic_code::TEXCOORD,
            0,
            dxgi_code::R32G32_FLOAT,
            0,
            APPEND_ALIGNED_ELEMENT,
            0,
        ];
        let layout = decode_input_layout_words(&layout_words).unwrap();
        assert_eq!(layout.stride(0), 20);
        let viewport =
            decode_viewport_words(&[0, 0, 64, 32, 0.0f32.to_bits(), 1.0f32.to_bits()], "vp")
                .unwrap();
        assert_eq!((viewport.rect.w, viewport.rect.h), (64, 32));
        let blend = decode_blend_words(&[0, 2, 1, 1, 2, 1, 1, 0x0F, 0]).unwrap();
        assert!(!blend.targets[0].enabled);
        let (slot, sampler) = decode_sampler_words(&[
            3,
            5,
            1,
            1,
            1,
            0.0f32.to_bits(),
            1,
            8,
            0.0f32.to_bits(),
            f32::MAX.to_bits(),
        ])
        .unwrap();
        assert_eq!(slot, 3);
        assert_eq!(sampler.filter, FilterMode::Trilinear);
        assert_eq!(sampler.max_lod, None);
    }

    #[test]
    fn transformed_draw_validates_rhw_and_texture_sentinel() {
        let mut args = vec![3u32, 0, 0, 0];
        for _ in 0..3 {
            args.extend([
                4.0f32.to_bits(),
                4.0f32.to_bits(),
                1.0f32.to_bits(), // rhw
                0.0f32.to_bits(),
                0.0f32.to_bits(),
                Rgba8::WHITE.to_u32(),
            ]);
        }
        assert!(matches!(
            transformed_draw(&args),
            Ok(D3DCommand::DrawTransformed { .. })
        ));
        let mut textured = args.clone();
        textured[2] = 5;
        assert!(matches!(
            transformed_draw(&textured),
            Err(NexError::Unsupported(_))
        ));
    }
}
