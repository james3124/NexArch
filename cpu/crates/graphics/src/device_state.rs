//! Stateful D3D device model (Milestone 3, WP3.1).
//!
//! [`DeviceState`] is the explicit, typed record of everything a guest has
//! bound on a [`crate::GraphicsDevice`]: viewports, scissor rects, blend,
//! depth/stencil, rasterizer, samplers, textures, shaders, vertex layout,
//! vertex/index buffers and render targets. It replaces the historical
//! behaviour where state-setting tokens were validated and thrown away.
//!
//! # How state flows
//!
//! * Guests (or the `d3d9`/`d3d10`/`d3d11`/`d3d12` token translators) issue
//!   [`StateUpdate`]s. [`DeviceState::apply`] validates the *resulting*
//!   combination transactionally: an unsupported combination is rejected with
//!   a precise [`NexError`] and the previous state is left untouched.
//! * `apply` reports the [`DirtyFlags`] that actually changed. Re-applying the
//!   current value is a no-op (empty flags, no revision bump), so callers emit
//!   only the renderer changes a draw requires.
//! * [`StateSnapshot`] + [`StateDiff`] are the diagnostics/test surface:
//!   snapshot before a sequence, diff afterwards to see exactly what changed.
//!
//! # Generation differences
//!
//! D3D9 exposes scalar render states on a single render target, D3D10/11 use
//! separate immutable state objects (8 render targets, independent blend only
//! on D3D11), and D3D12 folds state into pipeline state objects addressed
//! through root signatures. Those differences are explicit in
//! [`ApiCapabilities`] (see [`GraphicsApi::capabilities`]); validation consults
//! the table of the device's generation instead of forcing one model on all
//! four APIs. The table describes the *effective* limits of this CPU device
//! model: where a generation allows a feature the CPU renderer cannot honour
//! (off-screen render targets, stencil operations, depth bias, instancing,
//! compute, UAVs, bundles, ...), the corresponding flag is `false`, the
//! feature is listed in [`ApiCapabilities::unsupported_features`], and binding
//! it fails loudly rather than rendering a silently wrong frame.
//!
//! # Routing into the CPU renderer
//!
//! Not every field has a distinct downstream knob in `gfx-engine`/`gfx-3d`;
//! the routing performed by `GraphicsDevice` at draw time is:
//!
//! * shader state → the packed material key of the draw (pixel shader wins,
//!   then vertex shader, then the draw's inline material);
//! * texture slot 0 → the instance texture when the draw carries none;
//! * sampler wrap `Clamp` → per-vertex UV clamping (the engine sampler is
//!   `Repeat`; `Mirror`/`Border` addressing is rejected);
//! * rasterizer cull mode → triangle winding fed to `gfx_3d` (front/back are
//!   swapped by `front_counter_clockwise`; `CullMode::None` submits both
//!   windings because the pipeline keeps only positive-area faces);
//! * depth `Never` / disabled / `Always` → the 3D pass is skipped or split so
//!   the rasterizer's per-pass depth scratch gives painter's-order semantics;
//! * viewport/scissor → clipping of 2D rects and scissored clears. The engine
//!   `Frame` always projects 3D to the full framebuffer, so a non-default
//!   viewport (or an enabled scissor) combined with a triangle draw is
//!   rejected at `execute` time instead of being silently ignored;
//! * blend → 2D rects: enabled `SrcAlpha/InvSrcAlpha` uses the alpha-blending
//!   display-list path, disabled uses overwrite fills (including alpha);
//! * render targets → binding an off-screen target (a WP3.2
//!   [`crate::framebuffer::RenderTargetHandle`]) is recorded, but any draw or
//!   clear issued while one is bound is rejected: the engine frame can only
//!   render into the default surface target.
//!
//! Buffer/texture/sampler bindings deliberately reuse the WP3.2 resource
//! types ([`crate::buffers::BufferHandle`], [`crate::resources::VertexBufferBinding`],
//! [`crate::textures::SamplerDesc`], …) so the state model and the resource
//! manager never invent parallel handle vocabularies;
//! `GraphicsDevice::bind_managed_*` helpers keep the two in sync.

use core::ops::{BitOr, BitOrAssign};

use gfx_core::{Rect, Rgba8};
use gfx_tex::Wrap;
use nexarch_common::{NexError, Result};

use crate::GraphicsApi;
use crate::buffers::VertexLayout;
use crate::framebuffer::{DepthStencilHandle, RenderTargetHandle};
pub use crate::rasterizer::CullMode;
use crate::textures::{FilterMode, SamplerDesc};

/// Index element format, shared with the WP3.2 buffer store.
pub use crate::buffers::IndexFormat;

/// Maximum simultaneous color render targets any supported generation exposes.
pub const MAX_RENDER_TARGETS: usize = 8;
/// Highest viewport/scissor count any supported generation exposes.
pub const MAX_VIEWPORTS: usize = 16;

/// Color blend factors (`D3D11_BLEND` values), named once for all generations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlendFactor {
    Zero,
    One,
    SrcColor,
    InvSrcColor,
    SrcAlpha,
    InvSrcAlpha,
    DestAlpha,
    InvDestAlpha,
    DestColor,
    InvDestColor,
    SrcAlphaSat,
    BlendFactorConst,
    InvBlendFactorConst,
}

impl BlendFactor {
    /// Short stable name for diagnostics.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zero => "Zero",
            Self::One => "One",
            Self::SrcColor => "SrcColor",
            Self::InvSrcColor => "InvSrcColor",
            Self::SrcAlpha => "SrcAlpha",
            Self::InvSrcAlpha => "InvSrcAlpha",
            Self::DestAlpha => "DestAlpha",
            Self::InvDestAlpha => "InvDestAlpha",
            Self::DestColor => "DestColor",
            Self::InvDestColor => "InvDestColor",
            Self::SrcAlphaSat => "SrcAlphaSat",
            Self::BlendFactorConst => "BlendFactor",
            Self::InvBlendFactorConst => "InvBlendFactor",
        }
    }

    /// Decode a `D3D11_BLEND*` value (also the D3D10 numbering).
    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Zero),
            2 => Some(Self::One),
            3 => Some(Self::SrcColor),
            4 => Some(Self::InvSrcColor),
            5 => Some(Self::SrcAlpha),
            6 => Some(Self::InvSrcAlpha),
            7 => Some(Self::DestAlpha),
            8 => Some(Self::InvDestAlpha),
            9 => Some(Self::DestColor),
            10 => Some(Self::InvDestColor),
            11 => Some(Self::SrcAlphaSat),
            12 => Some(Self::BlendFactorConst),
            13 => Some(Self::InvBlendFactorConst),
            _ => None,
        }
    }
}

/// Blend arithmetic (`D3D11_BLEND_OP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BlendOp {
    Add,
    Subtract,
    RevSubtract,
    Min,
    Max,
}

impl BlendOp {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::Subtract => "Subtract",
            Self::RevSubtract => "RevSubtract",
            Self::Min => "Min",
            Self::Max => "Max",
        }
    }

    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Add),
            2 => Some(Self::Subtract),
            3 => Some(Self::RevSubtract),
            4 => Some(Self::Min),
            5 => Some(Self::Max),
            _ => None,
        }
    }
}

/// Depth/stencil comparison function (`D3D11_COMPARISON_FUNC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComparisonFunc {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl ComparisonFunc {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Never => "Never",
            Self::Less => "Less",
            Self::Equal => "Equal",
            Self::LessEqual => "LessEqual",
            Self::Greater => "Greater",
            Self::NotEqual => "NotEqual",
            Self::GreaterEqual => "GreaterEqual",
            Self::Always => "Always",
        }
    }

    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Never),
            2 => Some(Self::Less),
            3 => Some(Self::Equal),
            4 => Some(Self::LessEqual),
            5 => Some(Self::Greater),
            6 => Some(Self::NotEqual),
            7 => Some(Self::GreaterEqual),
            8 => Some(Self::Always),
            _ => None,
        }
    }
}

/// Stencil update operation (`D3D11_STENCIL_OP`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StencilOp {
    Keep,
    Zero,
    Replace,
    IncSat,
    DecSat,
    Inc,
    Dec,
    Invert,
}

impl StencilOp {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Keep => "Keep",
            Self::Zero => "Zero",
            Self::Replace => "Replace",
            Self::IncSat => "IncSat",
            Self::DecSat => "DecSat",
            Self::Inc => "Inc",
            Self::Dec => "Dec",
            Self::Invert => "Invert",
        }
    }

    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Keep),
            2 => Some(Self::Zero),
            3 => Some(Self::Replace),
            4 => Some(Self::IncSat),
            5 => Some(Self::DecSat),
            6 => Some(Self::Inc),
            7 => Some(Self::Dec),
            8 => Some(Self::Invert),
            _ => None,
        }
    }
}

/// Texture addressing mode (`D3D11_TEXTURE_ADDRESS_MODE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AddressMode {
    Clamp,
    Wrap,
    Mirror,
    Border,
    MirrorOnce,
}

impl AddressMode {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Clamp => "Clamp",
            Self::Wrap => "Wrap",
            Self::Mirror => "Mirror",
            Self::Border => "Border",
            Self::MirrorOnce => "MirrorOnce",
        }
    }

    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            1 => Some(Self::Clamp),
            2 => Some(Self::Wrap),
            3 => Some(Self::Mirror),
            4 => Some(Self::Border),
            5 => Some(Self::MirrorOnce),
            _ => None,
        }
    }

    /// The `gfx_tex` wrap this mode lowers to, if the CPU sampler has one.
    /// `Mirror`/`Border`/`MirrorOnce` have no `gfx_tex::Wrap` equivalent and
    /// are rejected by device validation.
    #[must_use]
    pub const fn wrap(self) -> Option<Wrap> {
        match self {
            Self::Clamp => Some(Wrap::Clamp),
            Self::Wrap => Some(Wrap::Repeat),
            Self::Mirror | Self::Border | Self::MirrorOnce => None,
        }
    }

    /// Address mode for a `gfx_tex` wrap (the inverse of [`Self::wrap`] for
    /// the two modes the CPU sampler supports).
    #[must_use]
    pub const fn from_wrap(wrap: Wrap) -> Self {
        match wrap {
            Wrap::Clamp => Self::Clamp,
            Wrap::Repeat => Self::Wrap,
        }
    }
}

impl IndexFormat {
    /// Alignment (bytes) required of a byte offset into the index buffer.
    #[must_use]
    pub const fn alignment(self) -> u32 {
        match self {
            Self::Uint16 => 2,
            Self::Uint32 => 4,
        }
    }

    /// Decode this crate's state-token vocabulary (`0`=Uint16, `1`=Uint32).
    #[must_use]
    pub const fn from_token(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Uint16),
            1 => Some(Self::Uint32),
            _ => None,
        }
    }
}

/// Triangle fill mode (`D3D11_FILL_MODE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FillMode {
    Solid,
    Wireframe,
}

impl FillMode {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Wireframe => "Wireframe",
        }
    }

    #[must_use]
    pub const fn from_d3d11(value: u32) -> Option<Self> {
        match value {
            2 => Some(Self::Wireframe),
            3 => Some(Self::Solid),
            _ => None,
        }
    }
}

/// One viewport: pixel rect plus the depth interval it maps into.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub rect: Rect,
    pub min_depth: f32,
    pub max_depth: f32,
}

impl Viewport {
    #[must_use]
    pub const fn new(rect: Rect, min_depth: f32, max_depth: f32) -> Self {
        Self {
            rect,
            min_depth,
            max_depth,
        }
    }

    /// The full-surface viewport for `width`×`height`.
    #[must_use]
    pub fn full(width: u32, height: u32) -> Self {
        Self {
            rect: Rect::new(0, 0, rect_dim(width), rect_dim(height)),
            min_depth: 0.0,
            max_depth: 1.0,
        }
    }
}

fn rect_dim(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// One scissor rectangle. `enabled == false` means the rect is not tested.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Scissor {
    pub enabled: bool,
    pub rect: Rect,
}

impl Scissor {
    #[must_use]
    pub const fn new(enabled: bool, rect: Rect) -> Self {
        Self { enabled, rect }
    }

    #[must_use]
    pub const fn disabled(rect: Rect) -> Self {
        Self {
            enabled: false,
            rect,
        }
    }
}

/// Blend state for one render target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlendTargetState {
    pub enabled: bool,
    pub src_factor: BlendFactor,
    pub dst_factor: BlendFactor,
    pub op: BlendOp,
    pub src_alpha_factor: BlendFactor,
    pub dst_alpha_factor: BlendFactor,
    pub alpha_op: BlendOp,
    /// Color-channel write mask (`RGBAWmask` bits); only `0xF` is routable.
    pub write_mask: u8,
}

impl Default for BlendTargetState {
    fn default() -> Self {
        Self {
            enabled: false,
            src_factor: BlendFactor::SrcAlpha,
            dst_factor: BlendFactor::InvSrcAlpha,
            op: BlendOp::Add,
            src_alpha_factor: BlendFactor::One,
            dst_alpha_factor: BlendFactor::Zero,
            alpha_op: BlendOp::Add,
            write_mask: 0xF,
        }
    }
}

/// Full blend state: per-target descriptors plus the constant factor.
///
/// On devices without independent blend every target must carry the same
/// descriptor; D3D9 additionally collapses all targets onto target 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlendState {
    pub targets: [BlendTargetState; MAX_RENDER_TARGETS],
    pub blend_factor: Rgba8,
    pub alpha_to_coverage: bool,
    pub independent_blend: bool,
}

impl BlendState {
    /// One descriptor shared by every target, blending disabled.
    #[must_use]
    pub const fn uniform(target: BlendTargetState) -> Self {
        Self {
            targets: [target; MAX_RENDER_TARGETS],
            blend_factor: Rgba8::TRANSPARENT,
            alpha_to_coverage: false,
            independent_blend: false,
        }
    }

    #[must_use]
    pub const fn target(self, index: usize) -> Option<BlendTargetState> {
        if index < MAX_RENDER_TARGETS {
            Some(self.targets[index])
        } else {
            None
        }
    }
}

impl Default for BlendState {
    fn default() -> Self {
        Self::uniform(BlendTargetState::default())
    }
}

/// Depth-test state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepthState {
    pub test_enabled: bool,
    pub write_enabled: bool,
    pub func: ComparisonFunc,
}

impl Default for DepthState {
    fn default() -> Self {
        Self {
            test_enabled: true,
            write_enabled: true,
            func: ComparisonFunc::Less,
        }
    }
}

/// Stencil state for one face (front or back).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StencilFaceState {
    pub fail_op: StencilOp,
    pub depth_fail_op: StencilOp,
    pub pass_op: StencilOp,
    pub func: ComparisonFunc,
}

impl Default for StencilFaceState {
    fn default() -> Self {
        Self {
            fail_op: StencilOp::Keep,
            depth_fail_op: StencilOp::Keep,
            pass_op: StencilOp::Keep,
            func: ComparisonFunc::Always,
        }
    }
}

/// Stencil state. The CPU rasterizer has no stencil buffer, so an enabled
/// stencil is only accepted in its no-op form (`Keep` ops + `Always`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StencilState {
    pub enabled: bool,
    pub read_mask: u8,
    pub write_mask: u8,
    /// Reference value compared against the stencil buffer.
    pub reference: u8,
    pub front: StencilFaceState,
    pub back: StencilFaceState,
}

impl Default for StencilState {
    fn default() -> Self {
        Self {
            enabled: false,
            read_mask: 0xFF,
            write_mask: 0xFF,
            reference: 0,
            front: StencilFaceState::default(),
            back: StencilFaceState::default(),
        }
    }
}

/// Combined depth + stencil state (a D3D10+ state object; the D3D9 scalar
/// render states `ZENABLE`/`ZWRITEENABLE`/`ZFUNC`/`STENCILENABLE`/… are
/// folded into this same structure).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DepthStencilState {
    pub depth: DepthState,
    pub stencil: StencilState,
}

/// Rasterizer state. `scissor_enabled` is kept in sync with the scissor
/// rectangles by [`DeviceState::apply`]: it is the D3D10+ rasterizer-object
/// spelling of the same switch D3D9 exposes as `RS_SCISSORENABLE`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterizerState {
    pub cull_mode: CullMode,
    pub front_counter_clockwise: bool,
    pub fill_mode: FillMode,
    pub depth_bias: i32,
    pub slope_scaled_depth_bias: f32,
    pub depth_clip_enabled: bool,
    pub scissor_enabled: bool,
    pub multisample_enabled: bool,
    pub antialiased_line_enabled: bool,
}

impl RasterizerState {
    /// Cull mode after applying `front_counter_clockwise`: with CCW naming
    /// the guest's front faces are the ones this pipeline calls back faces.
    #[must_use]
    pub const fn effective_cull(self) -> CullMode {
        if !self.front_counter_clockwise {
            return self.cull_mode;
        }
        match self.cull_mode {
            CullMode::None => CullMode::None,
            CullMode::Front => CullMode::Back,
            CullMode::Back => CullMode::Front,
        }
    }
}

impl Default for RasterizerState {
    fn default() -> Self {
        Self {
            cull_mode: CullMode::Back,
            front_counter_clockwise: false,
            fill_mode: FillMode::Solid,
            depth_bias: 0,
            slope_scaled_depth_bias: 0.0,
            depth_clip_enabled: true,
            scissor_enabled: false,
            multisample_enabled: false,
            antialiased_line_enabled: false,
        }
    }
}

/// Sampler state for one slot. The filter reuses the WP3.2
/// [`crate::textures::FilterMode`]; `max_lod: None` means unbounded, matching
/// [`SamplerDesc`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SamplerState {
    pub filter: FilterMode,
    pub address_u: AddressMode,
    pub address_v: AddressMode,
    pub address_w: AddressMode,
    pub mip_lod_bias: f32,
    pub max_anisotropy: u32,
    /// Optional comparison function (percentage-closer filtering). The CPU
    /// sampler has no comparison sampling, so `Some(_)` is rejected.
    pub comparison_func: Option<ComparisonFunc>,
    pub min_lod: f32,
    pub max_lod: Option<f32>,
    pub border_color: Rgba8,
}

impl Default for SamplerState {
    fn default() -> Self {
        Self {
            filter: FilterMode::Bilinear,
            address_u: AddressMode::Wrap,
            address_v: AddressMode::Wrap,
            address_w: AddressMode::Wrap,
            mip_lod_bias: 0.0,
            max_anisotropy: 1,
            comparison_func: None,
            min_lod: 0.0,
            max_lod: None,
            border_color: Rgba8::TRANSPARENT,
        }
    }
}

impl From<SamplerDesc> for SamplerState {
    fn from(desc: SamplerDesc) -> Self {
        let address = AddressMode::from_wrap(desc.wrap);
        Self {
            filter: desc.filter,
            address_u: address,
            address_v: address,
            address_w: address,
            mip_lod_bias: desc.mip_lod_bias,
            max_anisotropy: 1,
            comparison_func: None,
            min_lod: desc.min_lod,
            max_lod: desc.max_lod,
            border_color: Rgba8::TRANSPARENT,
        }
    }
}

impl SamplerState {
    /// The WP3.2 sampler descriptor for this state, when every axis uses the
    /// same supported addressing mode (the descriptor has one wrap for all
    /// axes) and no comparison sampling is requested.
    #[must_use]
    pub fn to_sampler_desc(self) -> Option<SamplerDesc> {
        let wrap = self.address_u.wrap()?;
        if self.address_v.wrap() != Some(wrap) || self.address_w.wrap() != Some(wrap) {
            return None;
        }
        if self.comparison_func.is_some() || self.max_anisotropy != 1 {
            return None;
        }
        Some(SamplerDesc {
            filter: self.filter,
            wrap,
            mip_lod_bias: self.mip_lod_bias,
            min_lod: self.min_lod,
            max_lod: self.max_lod,
        })
    }
}

/// Bound shader pair. Each entry is packed `gfx_shade::MaterialKey` bits as
/// produced by the DXBC translator, or `None` when unbound.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShaderState {
    pub vertex_shader: Option<u64>,
    pub pixel_shader: Option<u64>,
}

impl ShaderState {
    /// The material key a draw should use under this shader binding: pixel
    /// shader first, then vertex shader, then the draw's inline material.
    #[must_use]
    pub const fn effective_material(self, inline_material: u32) -> u32 {
        match self.pixel_shader {
            Some(key) => key as u32,
            None => match self.vertex_shader {
                Some(key) => key as u32,
                None => inline_material,
            },
        }
    }
}

/// Bound index buffer (WP3.2 binding record: buffer handle, byte offset,
/// element format).
pub use crate::resources::IndexBufferBinding;
/// Bound vertex buffer (WP3.2 binding record: buffer handle, byte offset,
/// effective stride).
pub use crate::resources::VertexBufferBinding;

/// Bound color render targets plus the depth-stencil target, as WP3.2
/// [`RenderTargetHandle`]s / [`DepthStencilHandle`]s.
///
/// `None` in slot 0 is the default surface target — the only target the CPU
/// engine frame can render into. Binding off-screen targets is recorded here
/// (and in the resource manager), but `GraphicsDevice` rejects draws and
/// clears issued while one is bound.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RenderTargetState {
    pub color_targets: [Option<RenderTargetHandle>; MAX_RENDER_TARGETS],
    pub depth_stencil_target: Option<DepthStencilHandle>,
}

impl RenderTargetState {
    /// Number of non-default color targets bound.
    #[must_use]
    pub fn bound_count(self) -> usize {
        self.color_targets.iter().filter(|t| t.is_some()).count()
    }
}

/// One incremental state change.
#[derive(Clone, Debug, PartialEq)]
pub enum StateUpdate {
    Viewports(Vec<Viewport>),
    Scissors(Vec<Scissor>),
    Blend(BlendState),
    DepthStencil(DepthStencilState),
    Rasterizer(RasterizerState),
    Sampler {
        slot: u32,
        state: SamplerState,
    },
    Texture {
        slot: u32,
        texture: Option<u64>,
    },
    Shaders(ShaderState),
    VertexBuffer {
        slot: u32,
        binding: Option<VertexBufferBinding>,
    },
    VertexLayout(Option<VertexLayout>),
    IndexBuffer(Option<IndexBufferBinding>),
    RenderTargets(RenderTargetState),
}

/// Bitset of state categories. [`DeviceState::apply`] returns the subset that
/// actually changed, so a redundant bind emits nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct DirtyFlags(u32);

impl DirtyFlags {
    pub const EMPTY: Self = Self(0);
    pub const VIEWPORT: Self = Self(1 << 0);
    pub const SCISSOR: Self = Self(1 << 1);
    pub const BLEND: Self = Self(1 << 2);
    pub const DEPTH_STENCIL: Self = Self(1 << 3);
    pub const RASTERIZER: Self = Self(1 << 4);
    pub const SAMPLER: Self = Self(1 << 5);
    pub const TEXTURE: Self = Self(1 << 6);
    pub const SHADER: Self = Self(1 << 7);
    pub const VERTEX_BUFFERS: Self = Self(1 << 8);
    pub const VERTEX_LAYOUT: Self = Self(1 << 9);
    pub const INDEX_BUFFER: Self = Self(1 << 10);
    pub const RENDER_TARGETS: Self = Self(1 << 11);
    pub const DEPTH_STENCIL_TARGET: Self = Self(1 << 12);

    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Names of the set categories, in declaration order (diagnostics).
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        const ALL: [(DirtyFlags, &str); 13] = [
            (DirtyFlags::VIEWPORT, "viewport"),
            (DirtyFlags::SCISSOR, "scissor"),
            (DirtyFlags::BLEND, "blend"),
            (DirtyFlags::DEPTH_STENCIL, "depth-stencil"),
            (DirtyFlags::RASTERIZER, "rasterizer"),
            (DirtyFlags::SAMPLER, "sampler"),
            (DirtyFlags::TEXTURE, "texture"),
            (DirtyFlags::SHADER, "shader"),
            (DirtyFlags::VERTEX_BUFFERS, "vertex-buffers"),
            (DirtyFlags::VERTEX_LAYOUT, "vertex-layout"),
            (DirtyFlags::INDEX_BUFFER, "index-buffer"),
            (DirtyFlags::RENDER_TARGETS, "render-targets"),
            (DirtyFlags::DEPTH_STENCIL_TARGET, "depth-stencil-target"),
        ];
        ALL.iter()
            .filter(|(flag, _)| self.contains(*flag))
            .map(|(_, name)| *name)
            .collect()
    }
}

impl BitOr for DirtyFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl BitOrAssign for DirtyFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

/// Effective per-generation limits of this CPU device model. See the module
/// docs: generation model differences (D3D9 scalar states/single target,
/// D3D11 multiple viewports + independent blend, D3D12 pipeline state) are
/// encoded here, intersected with what the CPU renderer can honour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiCapabilities {
    pub api: GraphicsApi,
    pub max_render_targets: u32,
    pub max_viewports: u32,
    pub max_scissor_rects: u32,
    pub max_vertex_buffers: u32,
    pub max_texture_slots: u32,
    pub max_sampler_slots: u32,
    pub supports_multiple_render_targets: bool,
    /// D3D10+ expose blend/depth-stencil/rasterizer/sampler as separate
    /// state objects; D3D9 programmes the same state through scalar
    /// render states and texture-stage states.
    pub supports_separate_state_objects: bool,
    /// D3D11 only (`IndependentBlendEnable`).
    pub supports_independent_blend: bool,
    /// Per-target blend descriptors exist (D3D10+). Without independent
    /// blend they must all be identical.
    pub supports_separate_blend_per_target: bool,
    pub supports_non_indexed_draws: bool,
    pub supports_indexed_draws: bool,
    pub supports_32bit_indices: bool,
    pub supports_instancing: bool,
    pub supports_fixed_function_state: bool,
    pub supports_input_layouts: bool,
    pub supports_pipeline_state_objects: bool,
    pub supports_root_signatures: bool,
    pub supports_compute: bool,
    pub supports_unordered_access_views: bool,
    pub supports_stream_output: bool,
    pub supports_tessellation: bool,
    pub supports_bundles: bool,
    pub supports_alpha_to_coverage: bool,
    pub supports_depth_bias: bool,
    pub supports_anisotropic_filtering: bool,
    pub supports_mirror_addressing: bool,
    pub supports_border_addressing: bool,
    /// Features the generation defines but this CPU backend rejects, with a
    /// short reason each (surfaced in diagnostics).
    pub unsupported_features: &'static [&'static str],
}

const CAPS_D3D9: ApiCapabilities = ApiCapabilities {
    api: GraphicsApi::D3D9,
    max_render_targets: 1,
    max_viewports: 1,
    max_scissor_rects: 1,
    max_vertex_buffers: 16,
    max_texture_slots: 8,
    max_sampler_slots: 8,
    supports_multiple_render_targets: false,
    supports_separate_state_objects: false,
    supports_independent_blend: false,
    supports_separate_blend_per_target: false,
    supports_non_indexed_draws: true,
    supports_indexed_draws: true,
    supports_32bit_indices: true,
    supports_instancing: false,
    supports_fixed_function_state: true,
    supports_input_layouts: false,
    supports_pipeline_state_objects: false,
    supports_root_signatures: false,
    supports_compute: false,
    supports_unordered_access_views: false,
    supports_stream_output: false,
    supports_tessellation: false,
    supports_bundles: false,
    supports_alpha_to_coverage: false,
    supports_depth_bias: false,
    supports_anisotropic_filtering: false,
    supports_mirror_addressing: false,
    supports_border_addressing: false,
    unsupported_features: &[
        "multiple render targets (D3D9 exposes a single color target)",
        "multiple viewports/scissor rects (D3D9 exposes one viewport)",
        "separate blend/depth-stencil/rasterizer state objects (D3D9 uses scalar render states)",
        "independent blend",
        "pipeline state objects, root signatures and bundles",
        "compute dispatch and unordered access views",
    ],
};

const CAPS_D3D10: ApiCapabilities = ApiCapabilities {
    api: GraphicsApi::D3D10,
    max_render_targets: 8,
    max_viewports: 1,
    max_scissor_rects: 1,
    max_vertex_buffers: 16,
    max_texture_slots: 128,
    max_sampler_slots: 16,
    supports_multiple_render_targets: true,
    supports_separate_state_objects: true,
    supports_independent_blend: false,
    supports_separate_blend_per_target: true,
    supports_non_indexed_draws: true,
    supports_indexed_draws: true,
    supports_32bit_indices: true,
    supports_instancing: false,
    supports_fixed_function_state: false,
    supports_input_layouts: true,
    supports_pipeline_state_objects: false,
    supports_root_signatures: false,
    supports_compute: false,
    supports_unordered_access_views: false,
    supports_stream_output: false,
    supports_tessellation: false,
    supports_bundles: false,
    supports_alpha_to_coverage: false,
    supports_depth_bias: false,
    supports_anisotropic_filtering: false,
    supports_mirror_addressing: false,
    supports_border_addressing: false,
    unsupported_features: &[
        "independent blend (D3D11 adds IndependentBlendEnable)",
        "multiple viewports/scissor rects (D3D10 exposes one)",
        "pipeline state objects, root signatures and bundles",
        "compute dispatch and unordered access views",
        "stream output and tessellation on the CPU backend",
    ],
};

const CAPS_D3D11: ApiCapabilities = ApiCapabilities {
    api: GraphicsApi::D3D11,
    max_render_targets: 8,
    max_viewports: 16,
    max_scissor_rects: 16,
    max_vertex_buffers: 16,
    max_texture_slots: 128,
    max_sampler_slots: 16,
    supports_multiple_render_targets: true,
    supports_separate_state_objects: true,
    supports_independent_blend: true,
    supports_separate_blend_per_target: true,
    supports_non_indexed_draws: true,
    supports_indexed_draws: true,
    supports_32bit_indices: true,
    supports_instancing: false,
    supports_fixed_function_state: false,
    supports_input_layouts: true,
    supports_pipeline_state_objects: false,
    supports_root_signatures: false,
    supports_compute: false,
    supports_unordered_access_views: false,
    supports_stream_output: false,
    supports_tessellation: false,
    supports_bundles: false,
    supports_alpha_to_coverage: false,
    supports_depth_bias: false,
    supports_anisotropic_filtering: false,
    supports_mirror_addressing: false,
    supports_border_addressing: false,
    unsupported_features: &[
        "pipeline state objects, root signatures and bundles (D3D12 concepts)",
        "compute dispatch and unordered access views on the CPU backend",
        "stream output and tessellation on the CPU backend",
        "instanced draws on the CPU backend",
    ],
};

const CAPS_D3D12: ApiCapabilities = ApiCapabilities {
    api: GraphicsApi::D3D12,
    max_render_targets: 8,
    max_viewports: 16,
    max_scissor_rects: 16,
    max_vertex_buffers: 16,
    max_texture_slots: 128,
    max_sampler_slots: 16,
    supports_multiple_render_targets: true,
    supports_separate_state_objects: true,
    supports_independent_blend: false,
    supports_separate_blend_per_target: true,
    // The D3D12 translator subset is deliberately indexed-only (see d3d12).
    supports_non_indexed_draws: false,
    supports_indexed_draws: true,
    supports_32bit_indices: true,
    supports_instancing: false,
    supports_fixed_function_state: false,
    supports_input_layouts: true,
    supports_pipeline_state_objects: true,
    supports_root_signatures: false,
    supports_compute: false,
    supports_unordered_access_views: false,
    supports_stream_output: false,
    supports_tessellation: false,
    supports_bundles: false,
    supports_alpha_to_coverage: false,
    supports_depth_bias: false,
    supports_anisotropic_filtering: false,
    supports_mirror_addressing: false,
    supports_border_addressing: false,
    unsupported_features: &[
        "independent blend (D3D12 pipeline blend descriptors must be uniform)",
        "non-indexed draws in the D3D12 translation subset (use indexed draws)",
        "root signatures on the CPU backend (state is modelled directly)",
        "command bundles and compute dispatch on the CPU backend",
        "instanced draws on the CPU backend",
    ],
};

impl GraphicsApi {
    /// Effective capability table for this generation on the CPU device.
    #[must_use]
    pub const fn capabilities(self) -> ApiCapabilities {
        match self {
            Self::D3D9 => CAPS_D3D9,
            Self::D3D10 => CAPS_D3D10,
            Self::D3D11 => CAPS_D3D11,
            Self::D3D12 => CAPS_D3D12,
        }
    }

    /// The capability tables of every generation, in D3D9..D3D12 order.
    #[must_use]
    pub const fn all_capabilities() -> [ApiCapabilities; 4] {
        [CAPS_D3D9, CAPS_D3D10, CAPS_D3D11, CAPS_D3D12]
    }
}

/// Immutable point-in-time copy of [`DeviceState`] without dirty bookkeeping,
/// for diagnostics and tests.
#[derive(Clone, Debug, PartialEq)]
pub struct StateSnapshot {
    pub api: GraphicsApi,
    pub surface_width: u32,
    pub surface_height: u32,
    pub viewports: Vec<Viewport>,
    pub scissor_rects: Vec<Scissor>,
    pub blend: BlendState,
    pub depth_stencil: DepthStencilState,
    pub rasterizer: RasterizerState,
    pub samplers: Vec<SamplerState>,
    pub textures: Vec<Option<u64>>,
    pub shaders: ShaderState,
    pub vertex_buffers: Vec<Option<VertexBufferBinding>>,
    pub vertex_layout: Option<VertexLayout>,
    pub index_buffer: Option<IndexBufferBinding>,
    pub render_targets: RenderTargetState,
}

/// One field-level difference between two snapshots.
#[derive(Clone, Debug, PartialEq)]
pub enum StateChange {
    Api {
        old: GraphicsApi,
        new: GraphicsApi,
    },
    SurfaceSize {
        old: (u32, u32),
        new: (u32, u32),
    },
    Viewports {
        old: Vec<Viewport>,
        new: Vec<Viewport>,
    },
    Scissors {
        old: Vec<Scissor>,
        new: Vec<Scissor>,
    },
    Blend {
        old: BlendState,
        new: BlendState,
    },
    DepthStencil {
        old: DepthStencilState,
        new: DepthStencilState,
    },
    Rasterizer {
        old: RasterizerState,
        new: RasterizerState,
    },
    Sampler {
        slot: u32,
        old: SamplerState,
        new: SamplerState,
    },
    Texture {
        slot: u32,
        old: Option<u64>,
        new: Option<u64>,
    },
    Shaders {
        old: ShaderState,
        new: ShaderState,
    },
    VertexBuffer {
        slot: u32,
        old: Option<VertexBufferBinding>,
        new: Option<VertexBufferBinding>,
    },
    VertexLayout {
        old: Option<VertexLayout>,
        new: Option<VertexLayout>,
    },
    IndexBuffer {
        old: Option<IndexBufferBinding>,
        new: Option<IndexBufferBinding>,
    },
    RenderTargets {
        old: RenderTargetState,
        new: RenderTargetState,
    },
}

impl StateChange {
    /// Dirty category this change belongs to.
    #[must_use]
    pub fn dirty_flag(&self) -> DirtyFlags {
        match self {
            Self::Api { .. } | Self::SurfaceSize { .. } => DirtyFlags::EMPTY,
            Self::Viewports { .. } => DirtyFlags::VIEWPORT,
            Self::Scissors { .. } => DirtyFlags::SCISSOR,
            Self::Blend { .. } => DirtyFlags::BLEND,
            Self::DepthStencil { .. } => DirtyFlags::DEPTH_STENCIL,
            Self::Rasterizer { .. } => DirtyFlags::RASTERIZER,
            Self::Sampler { .. } => DirtyFlags::SAMPLER,
            Self::Texture { .. } => DirtyFlags::TEXTURE,
            Self::Shaders { .. } => DirtyFlags::SHADER,
            Self::VertexBuffer { .. } => DirtyFlags::VERTEX_BUFFERS,
            Self::VertexLayout { .. } => DirtyFlags::VERTEX_LAYOUT,
            Self::IndexBuffer { .. } => DirtyFlags::INDEX_BUFFER,
            Self::RenderTargets { .. } => {
                DirtyFlags::RENDER_TARGETS | DirtyFlags::DEPTH_STENCIL_TARGET
            }
        }
    }
}

/// The result of diffing two snapshots, in deterministic category order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StateDiff {
    pub changes: Vec<StateChange>,
}

impl StateDiff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.changes.len()
    }

    #[must_use]
    pub fn iter(&self) -> impl Iterator<Item = &StateChange> {
        self.changes.iter()
    }

    /// Union of the dirty categories touched by this diff.
    #[must_use]
    pub fn dirty_flags(&self) -> DirtyFlags {
        self.changes
            .iter()
            .fold(DirtyFlags::EMPTY, |acc, change| acc | change.dirty_flag())
    }
}

impl StateSnapshot {
    /// Field-level diff from `self` (older) to `other` (newer).
    #[must_use]
    pub fn diff(&self, other: &Self) -> StateDiff {
        let mut changes = Vec::new();
        if self.api != other.api {
            changes.push(StateChange::Api {
                old: self.api,
                new: other.api,
            });
        }
        let old_size = (self.surface_width, self.surface_height);
        let new_size = (other.surface_width, other.surface_height);
        if old_size != new_size {
            changes.push(StateChange::SurfaceSize {
                old: old_size,
                new: new_size,
            });
        }
        if self.viewports != other.viewports {
            changes.push(StateChange::Viewports {
                old: self.viewports.clone(),
                new: other.viewports.clone(),
            });
        }
        if self.scissor_rects != other.scissor_rects {
            changes.push(StateChange::Scissors {
                old: self.scissor_rects.clone(),
                new: other.scissor_rects.clone(),
            });
        }
        if self.blend != other.blend {
            changes.push(StateChange::Blend {
                old: self.blend,
                new: other.blend,
            });
        }
        if self.depth_stencil != other.depth_stencil {
            changes.push(StateChange::DepthStencil {
                old: self.depth_stencil,
                new: other.depth_stencil,
            });
        }
        if self.rasterizer != other.rasterizer {
            changes.push(StateChange::Rasterizer {
                old: self.rasterizer,
                new: other.rasterizer,
            });
        }
        for slot in 0..self.samplers.len().max(other.samplers.len()) {
            let old = self.samplers.get(slot).copied().unwrap_or_default();
            let new = other.samplers.get(slot).copied().unwrap_or_default();
            if old != new {
                changes.push(StateChange::Sampler {
                    slot: u32::try_from(slot).unwrap_or(u32::MAX),
                    old,
                    new,
                });
            }
        }
        for slot in 0..self.textures.len().max(other.textures.len()) {
            let old = self.textures.get(slot).copied().flatten();
            let new = other.textures.get(slot).copied().flatten();
            if old != new {
                changes.push(StateChange::Texture {
                    slot: u32::try_from(slot).unwrap_or(u32::MAX),
                    old,
                    new,
                });
            }
        }
        if self.shaders != other.shaders {
            changes.push(StateChange::Shaders {
                old: self.shaders,
                new: other.shaders,
            });
        }
        for slot in 0..self.vertex_buffers.len().max(other.vertex_buffers.len()) {
            let old = self.vertex_buffers.get(slot).copied().flatten();
            let new = other.vertex_buffers.get(slot).copied().flatten();
            if old != new {
                changes.push(StateChange::VertexBuffer {
                    slot: u32::try_from(slot).unwrap_or(u32::MAX),
                    old,
                    new,
                });
            }
        }
        if self.vertex_layout != other.vertex_layout {
            changes.push(StateChange::VertexLayout {
                old: self.vertex_layout.clone(),
                new: other.vertex_layout.clone(),
            });
        }
        if self.index_buffer != other.index_buffer {
            changes.push(StateChange::IndexBuffer {
                old: self.index_buffer,
                new: other.index_buffer,
            });
        }
        if self.render_targets != other.render_targets {
            changes.push(StateChange::RenderTargets {
                old: self.render_targets,
                new: other.render_targets,
            });
        }
        StateDiff { changes }
    }
}

/// Diff two snapshots (`older` → `newer`).
#[must_use]
pub fn diff(older: &StateSnapshot, newer: &StateSnapshot) -> StateDiff {
    older.diff(newer)
}

fn changed_flags(old: &DeviceState, new: &DeviceState) -> DirtyFlags {
    let mut flags = DirtyFlags::EMPTY;
    if old.viewports != new.viewports {
        flags |= DirtyFlags::VIEWPORT;
    }
    if old.scissor_rects != new.scissor_rects {
        flags |= DirtyFlags::SCISSOR;
    }
    if old.blend != new.blend {
        flags |= DirtyFlags::BLEND;
    }
    if old.depth_stencil != new.depth_stencil {
        flags |= DirtyFlags::DEPTH_STENCIL;
    }
    if old.rasterizer != new.rasterizer {
        flags |= DirtyFlags::RASTERIZER;
    }
    if old.samplers != new.samplers {
        flags |= DirtyFlags::SAMPLER;
    }
    if old.textures != new.textures {
        flags |= DirtyFlags::TEXTURE;
    }
    if old.shaders != new.shaders {
        flags |= DirtyFlags::SHADER;
    }
    if old.vertex_buffers != new.vertex_buffers {
        flags |= DirtyFlags::VERTEX_BUFFERS;
    }
    if old.vertex_layout != new.vertex_layout {
        flags |= DirtyFlags::VERTEX_LAYOUT;
    }
    if old.index_buffer != new.index_buffer {
        flags |= DirtyFlags::INDEX_BUFFER;
    }
    if old.render_targets != new.render_targets {
        flags |= DirtyFlags::RENDER_TARGETS;
        if old.render_targets.depth_stencil_target != new.render_targets.depth_stencil_target {
            flags |= DirtyFlags::DEPTH_STENCIL_TARGET;
        }
    }
    flags
}

fn graphics_error(message: String) -> NexError {
    NexError::Graphics(message)
}

/// Explicit D3D device state for one generation on one surface size.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceState {
    pub api: GraphicsApi,
    pub surface_width: u32,
    pub surface_height: u32,
    pub viewports: Vec<Viewport>,
    pub scissor_rects: Vec<Scissor>,
    pub blend: BlendState,
    pub depth_stencil: DepthStencilState,
    pub rasterizer: RasterizerState,
    pub samplers: Vec<SamplerState>,
    pub textures: Vec<Option<u64>>,
    pub shaders: ShaderState,
    pub vertex_buffers: Vec<Option<VertexBufferBinding>>,
    pub vertex_layout: Option<VertexLayout>,
    pub index_buffer: Option<IndexBufferBinding>,
    pub render_targets: RenderTargetState,
    /// Categories changed since the last [`Self::clear_dirty`].
    pub dirty: DirtyFlags,
    /// Bumps on every effective (non-no-op) change.
    pub revision: u64,
}

impl DeviceState {
    /// A device state with D3D defaults for `api` on a `width`×`height`
    /// surface. Zero dimensions clamp to 1 (the engine validates real device
    /// creation separately).
    #[must_use]
    pub fn new(api: GraphicsApi, width: u32, height: u32) -> Self {
        let caps = api.capabilities();
        let width = width.max(1);
        let height = height.max(1);
        let full = Viewport::full(width, height);
        Self {
            api,
            surface_width: width,
            surface_height: height,
            viewports: vec![full],
            scissor_rects: vec![Scissor::disabled(full.rect)],
            blend: BlendState::default(),
            depth_stencil: DepthStencilState::default(),
            rasterizer: RasterizerState::default(),
            samplers: vec![SamplerState::default(); caps.max_sampler_slots as usize],
            textures: vec![None; caps.max_texture_slots as usize],
            shaders: ShaderState::default(),
            vertex_buffers: vec![None; caps.max_vertex_buffers as usize],
            vertex_layout: None,
            index_buffer: None,
            render_targets: RenderTargetState::default(),
            dirty: DirtyFlags::EMPTY,
            revision: 0,
        }
    }

    #[must_use]
    pub const fn capabilities(&self) -> ApiCapabilities {
        self.api.capabilities()
    }

    #[must_use]
    pub fn surface_rect(&self) -> Rect {
        Rect::new(
            0,
            0,
            rect_dim(self.surface_width),
            rect_dim(self.surface_height),
        )
    }

    /// True when the single viewport covers the whole surface (the only
    /// viewport the engine `Frame` can project 3D into).
    #[must_use]
    pub fn is_default_viewport(&self) -> bool {
        self.viewports.len() == 1
            && self.viewports.first().copied()
                == Some(Viewport::full(self.surface_width, self.surface_height))
    }

    #[must_use]
    pub fn any_scissor_enabled(&self) -> bool {
        self.scissor_rects.iter().any(|s| s.enabled)
    }

    /// Viewport `index`, if one was set. Viewports beyond the list fall back
    /// to no viewport (callers treat that as fully clipped).
    #[must_use]
    pub fn viewport(&self, index: usize) -> Option<&Viewport> {
        self.viewports.get(index)
    }

    /// Effective scissor for viewport `index`: the matching rect, or a
    /// disabled full-surface rect when none was set for that index.
    #[must_use]
    pub fn scissor(&self, index: usize) -> Scissor {
        self.scissor_rects
            .get(index)
            .copied()
            .unwrap_or_else(|| Scissor::disabled(self.surface_rect()))
    }

    /// Point-in-time snapshot for diagnostics/tests.
    #[must_use]
    pub fn snapshot(&self) -> StateSnapshot {
        StateSnapshot {
            api: self.api,
            surface_width: self.surface_width,
            surface_height: self.surface_height,
            viewports: self.viewports.clone(),
            scissor_rects: self.scissor_rects.clone(),
            blend: self.blend,
            depth_stencil: self.depth_stencil,
            rasterizer: self.rasterizer,
            samplers: self.samplers.clone(),
            textures: self.textures.clone(),
            shaders: self.shaders,
            vertex_buffers: self.vertex_buffers.clone(),
            vertex_layout: self.vertex_layout.clone(),
            index_buffer: self.index_buffer,
            render_targets: self.render_targets,
        }
    }

    /// Diff `baseline` (an older snapshot) against the current state.
    #[must_use]
    pub fn diff_since(&self, baseline: &StateSnapshot) -> StateDiff {
        baseline.diff(&self.snapshot())
    }

    #[must_use]
    pub const fn is_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub fn clear_dirty(&mut self) {
        self.dirty = DirtyFlags::EMPTY;
    }

    /// Apply one update transactionally. On success returns the categories
    /// that changed (empty for a redundant bind); on failure the state is
    /// untouched and the error names the unsupported combination.
    pub fn apply(&mut self, update: StateUpdate) -> Result<DirtyFlags> {
        let caps = self.capabilities();
        let slot_error = |kind: &str, slot: u32, max: u32| -> Option<NexError> {
            if slot < max {
                None
            } else {
                Some(graphics_error(format!(
                    "{} device state: {kind} slot {slot} exceeds the {} limit of {max} slots",
                    self.api.name(),
                    self.api.name()
                )))
            }
        };
        let mut candidate = self.clone();
        match &update {
            StateUpdate::Viewports(viewports) => candidate.viewports = viewports.clone(),
            StateUpdate::Scissors(scissors) => candidate.scissor_rects = scissors.clone(),
            StateUpdate::Blend(blend) => {
                candidate.blend = *blend;
                if self.api == GraphicsApi::D3D9 {
                    // Scalar render states: one blend for the single target.
                    let target0 = blend.targets[0];
                    for target in &mut candidate.blend.targets[1..] {
                        *target = target0;
                    }
                }
            }
            StateUpdate::DepthStencil(ds) => candidate.depth_stencil = *ds,
            StateUpdate::Rasterizer(rs) => candidate.rasterizer = *rs,
            StateUpdate::Sampler { slot, state } => {
                if let Some(err) = slot_error("sampler", *slot, caps.max_sampler_slots) {
                    return Err(err);
                }
                if let Some(slot_state) = candidate.samplers.get_mut(*slot as usize) {
                    *slot_state = *state;
                }
            }
            StateUpdate::Texture { slot, texture } => {
                if let Some(err) = slot_error("texture", *slot, caps.max_texture_slots) {
                    return Err(err);
                }
                if let Some(slot_tex) = candidate.textures.get_mut(*slot as usize) {
                    *slot_tex = *texture;
                }
            }
            StateUpdate::Shaders(shaders) => candidate.shaders = *shaders,
            StateUpdate::VertexBuffer { slot, binding } => {
                if let Some(err) = slot_error("vertex-buffer", *slot, caps.max_vertex_buffers) {
                    return Err(err);
                }
                if let Some(slot_vb) = candidate.vertex_buffers.get_mut(*slot as usize) {
                    *slot_vb = *binding;
                }
            }
            StateUpdate::VertexLayout(layout) => candidate.vertex_layout = layout.clone(),
            StateUpdate::IndexBuffer(ib) => candidate.index_buffer = *ib,
            StateUpdate::RenderTargets(rt) => candidate.render_targets = *rt,
        }
        normalize_scissor(&mut candidate, &update);
        candidate.validate()?;
        let flags = changed_flags(self, &candidate);
        if flags.is_empty() {
            return Ok(DirtyFlags::EMPTY);
        }
        candidate.revision = self.revision.wrapping_add(1);
        candidate.dirty = self.dirty | flags;
        *self = candidate;
        Ok(flags)
    }

    /// Resize the surface. Default (full-surface) viewport/scissor rects
    /// follow the new size; explicitly set rects are left alone.
    pub fn resize(&mut self, width: u32, height: u32) -> DirtyFlags {
        let width = width.max(1);
        let height = height.max(1);
        if width == self.surface_width && height == self.surface_height {
            return DirtyFlags::EMPTY;
        }
        let mut candidate = self.clone();
        let old_full = Viewport::full(self.surface_width, self.surface_height);
        candidate.surface_width = width;
        candidate.surface_height = height;
        for viewport in &mut candidate.viewports {
            if *viewport == old_full {
                *viewport = Viewport::full(width, height);
            }
        }
        for scissor in &mut candidate.scissor_rects {
            if scissor.rect == old_full.rect {
                scissor.rect = Viewport::full(width, height).rect;
            }
        }
        let flags = changed_flags(self, &candidate)
            | if candidate.viewports != self.viewports {
                DirtyFlags::VIEWPORT
            } else {
                DirtyFlags::EMPTY
            };
        if flags.is_empty() {
            // Size changed but nothing tracked it; still record the new size.
            self.surface_width = width;
            self.surface_height = height;
            return DirtyFlags::EMPTY;
        }
        candidate.revision = self.revision.wrapping_add(1);
        candidate.dirty = self.dirty | flags;
        *self = candidate;
        flags
    }

    /// Validate the whole combination. Called on every [`Self::apply`]
    /// candidate and available standalone for diagnostics.
    pub fn validate(&self) -> Result<()> {
        let api = self.api.name();
        let caps = self.capabilities();

        // --- viewports / scissors -------------------------------------------
        if self.viewports.is_empty() {
            return Err(NexError::InvalidConfig(
                "D3D device state: at least one viewport is required",
            ));
        }
        if u32::try_from(self.viewports.len()).unwrap_or(u32::MAX) > caps.max_viewports {
            return Err(graphics_error(format!(
                "{api} device state: {} viewports exceed the {api} limit of {}",
                self.viewports.len(),
                caps.max_viewports
            )));
        }
        for viewport in &self.viewports {
            if viewport.rect.is_empty() {
                return Err(graphics_error(format!(
                    "{api} device state: viewport rect {:?} is empty",
                    viewport.rect
                )));
            }
            let depths_ok = viewport.min_depth.is_finite()
                && viewport.max_depth.is_finite()
                && (0.0..=1.0).contains(&viewport.min_depth)
                && (0.0..=1.0).contains(&viewport.max_depth)
                && viewport.min_depth <= viewport.max_depth;
            if !depths_ok {
                return Err(graphics_error(format!(
                    "{api} device state: viewport depth range {}..={} is outside 0..=1 or inverted",
                    viewport.min_depth, viewport.max_depth
                )));
            }
        }
        if self.scissor_rects.is_empty() {
            return Err(NexError::InvalidConfig(
                "D3D device state: at least one scissor rect slot is required",
            ));
        }
        if u32::try_from(self.scissor_rects.len()).unwrap_or(u32::MAX) > caps.max_scissor_rects {
            return Err(graphics_error(format!(
                "{api} device state: {} scissor rects exceed the {api} limit of {}",
                self.scissor_rects.len(),
                caps.max_scissor_rects
            )));
        }
        for scissor in &self.scissor_rects {
            if scissor.enabled && scissor.rect.is_empty() {
                return Err(graphics_error(format!(
                    "{api} device state: enabled scissor rect {:?} is empty",
                    scissor.rect
                )));
            }
        }

        // --- blend ------------------------------------------------------------
        if self.blend.alpha_to_coverage {
            return Err(graphics_error(format!(
                "{api} device state: alpha-to-coverage blending is not supported by the CPU rasterizer"
            )));
        }
        if self.blend.independent_blend && !caps.supports_independent_blend {
            return Err(graphics_error(format!(
                "{api} device state: independent blend is not supported by {api} (D3D11 adds IndependentBlendEnable); all render targets must share one blend state"
            )));
        }
        if !self.blend.independent_blend
            && self
                .blend
                .targets
                .iter()
                .any(|target| *target != self.blend.targets[0])
        {
            return Err(graphics_error(format!(
                "{api} device state: per-target blend differs between render targets but independent blend is disabled for {api}"
            )));
        }
        for (index, target) in self.blend.targets.iter().enumerate() {
            if target.write_mask != 0xF {
                return Err(graphics_error(format!(
                    "{api} device state: blend write mask {:#04x} for render target {index} is not supported by the CPU backend (only 0xF/RGBA is routable)",
                    target.write_mask
                )));
            }
            if target.enabled {
                if target.src_factor != BlendFactor::SrcAlpha
                    || target.dst_factor != BlendFactor::InvSrcAlpha
                {
                    return Err(graphics_error(format!(
                        "{api} device state: enabled blend factors {}/{} for render target {index} are not supported by the CPU backend (supported combination is SrcAlpha/InvSrcAlpha)",
                        target.src_factor.name(),
                        target.dst_factor.name()
                    )));
                }
                if target.op != BlendOp::Add || target.alpha_op != BlendOp::Add {
                    return Err(graphics_error(format!(
                        "{api} device state: blend ops {}/{} for render target {index} are not supported by the CPU backend (only Add is routable)",
                        target.op.name(),
                        target.alpha_op.name()
                    )));
                }
                let alpha_routed = (target.src_alpha_factor == BlendFactor::One
                    && target.dst_alpha_factor == BlendFactor::Zero)
                    || (target.src_alpha_factor == BlendFactor::SrcAlpha
                        && target.dst_alpha_factor == BlendFactor::InvSrcAlpha);
                if !alpha_routed {
                    return Err(graphics_error(format!(
                        "{api} device state: enabled alpha blend factors {}/{} for render target {index} are not supported by the CPU backend (supported: One/Zero or SrcAlpha/InvSrcAlpha)",
                        target.src_alpha_factor.name(),
                        target.dst_alpha_factor.name()
                    )));
                }
            }
        }

        // --- depth / stencil --------------------------------------------------
        match self.depth_stencil.depth.func {
            ComparisonFunc::Never
            | ComparisonFunc::Less
            | ComparisonFunc::LessEqual
            | ComparisonFunc::Always => {}
            other => {
                return Err(graphics_error(format!(
                    "{api} device state: depth comparison {} is not supported by the CPU rasterizer (supported: Never, Less, LessEqual, Always)",
                    other.name()
                )));
            }
        }
        if self.depth_stencil.stencil.enabled {
            let stencil = &self.depth_stencil.stencil;
            let faces = [stencil.front, stencil.back];
            let face_ok = |face: &StencilFaceState| {
                face.fail_op == StencilOp::Keep
                    && face.depth_fail_op == StencilOp::Keep
                    && face.pass_op == StencilOp::Keep
                    && face.func == ComparisonFunc::Always
            };
            if !faces.iter().all(face_ok) {
                return Err(graphics_error(format!(
                    "{api} device state: stencil operations other than Keep with Always comparison are not supported by the CPU rasterizer (it has no stencil buffer)"
                )));
            }
        }

        // --- rasterizer -------------------------------------------------------
        let rasterizer = &self.rasterizer;
        if rasterizer.fill_mode == FillMode::Wireframe {
            return Err(graphics_error(format!(
                "{api} device state: wireframe rasterizer fill mode is not supported by the CPU backend (only Solid is routable)"
            )));
        }
        if !rasterizer.depth_clip_enabled {
            return Err(graphics_error(format!(
                "{api} device state: depthClipEnable=false is not supported by the CPU backend (near-plane depth clipping is always on)"
            )));
        }
        if rasterizer.multisample_enabled {
            return Err(graphics_error(format!(
                "{api} device state: multisample rasterizer state is not supported by the CPU backend"
            )));
        }
        if rasterizer.antialiased_line_enabled {
            return Err(graphics_error(format!(
                "{api} device state: antialiased-line rasterizer state is not supported by the CPU backend"
            )));
        }
        if !rasterizer.slope_scaled_depth_bias.is_finite() {
            return Err(NexError::InvalidConfig(
                "D3D device state: slope-scaled depth bias must be finite",
            ));
        }
        if rasterizer.depth_bias != 0 || rasterizer.slope_scaled_depth_bias != 0.0 {
            return Err(graphics_error(format!(
                "{api} device state: depth bias {} / slope-scaled bias {} is not supported by the CPU rasterizer",
                rasterizer.depth_bias, rasterizer.slope_scaled_depth_bias
            )));
        }

        // --- samplers ---------------------------------------------------------
        for (slot, sampler) in self.samplers.iter().enumerate() {
            validate_sampler(api, slot, sampler)?;
        }

        // --- shaders ----------------------------------------------------------
        for (stage, key) in [
            ("vertex", self.shaders.vertex_shader),
            ("pixel", self.shaders.pixel_shader),
        ] {
            if let Some(key) = key {
                let variant = (key as u32) & 0xFF;
                if variant > 6 {
                    return Err(graphics_error(format!(
                        "{api} device state: {stage} shader material key {key:#x} has unknown variant {variant} (valid variants are 0..=6)"
                    )));
                }
            }
        }

        // --- vertex layout + buffers -----------------------------------------
        if let Some(layout) = &self.vertex_layout {
            if layout.elements.is_empty() || layout.stride == 0 {
                return Err(graphics_error(format!(
                    "{api} device state: vertex layout has no elements (stride {})",
                    layout.stride
                )));
            }
        }
        for (slot, binding) in self.vertex_buffers.iter().enumerate() {
            if let Some(binding) = binding {
                if binding.stride == 0 {
                    return Err(graphics_error(format!(
                        "{api} device state: vertex buffer slot {slot} has stride 0"
                    )));
                }
                if slot == 0 {
                    if let Some(layout) = &self.vertex_layout {
                        if binding.stride != layout.stride as usize {
                            return Err(graphics_error(format!(
                                "{api} device state: vertex buffer slot 0 stride {} does not match the bound vertex layout stride {}",
                                binding.stride, layout.stride
                            )));
                        }
                    }
                }
            }
        }
        if let Some(index_buffer) = &self.index_buffer {
            let alignment = index_buffer.format.size();
            if alignment > 1 && index_buffer.offset % alignment != 0 {
                return Err(graphics_error(format!(
                    "{api} device state: {} index buffer byte offset {} is not {}-byte aligned",
                    index_buffer.format.name(),
                    index_buffer.offset,
                    alignment
                )));
            }
        }

        // --- render targets ---------------------------------------------------
        // Binding off-screen targets is recorded (the resource manager owns
        // the images); `GraphicsDevice` rejects draws/clears issued while a
        // non-default target is bound, because the engine frame renders only
        // into the surface. Generation limits are still enforced here.
        let targets = &self.render_targets;
        let bound = targets.color_targets.iter().filter(|t| t.is_some()).count();
        if u32::try_from(bound).unwrap_or(u32::MAX) > caps.max_render_targets {
            return Err(graphics_error(format!(
                "{api} device state: {bound} bound color render targets exceed the {api} limit of {}",
                caps.max_render_targets
            )));
        }
        if !caps.supports_multiple_render_targets
            && targets.color_targets[1..].iter().any(|t| t.is_some())
        {
            return Err(graphics_error(format!(
                "{api} device state: {api} exposes a single render target, but additional color targets are bound"
            )));
        }
        Ok(())
    }
}

fn validate_sampler(api: &str, slot: usize, sampler: &SamplerState) -> Result<()> {
    for (axis, mode) in [
        ("U", sampler.address_u),
        ("V", sampler.address_v),
        ("W", sampler.address_w),
    ] {
        if mode.wrap().is_none() {
            return Err(graphics_error(format!(
                "{api} device state: sampler slot {slot} address-{axis} mode {} is not supported by the CPU backend (supported: Clamp, Wrap)",
                mode.name()
            )));
        }
    }
    if sampler.max_anisotropy > 1 {
        return Err(graphics_error(format!(
            "{api} device state: sampler slot {slot} anisotropy {} is not supported by the CPU backend (only anisotropy 1; anisotropic filtering is unavailable)",
            sampler.max_anisotropy
        )));
    }
    if let Some(func) = sampler.comparison_func {
        return Err(graphics_error(format!(
            "{api} device state: sampler slot {slot} comparison function {} is not supported by the CPU backend (no comparison sampling)",
            func.name()
        )));
    }
    if sampler.max_anisotropy == 0 {
        return Err(graphics_error(format!(
            "{api} device state: sampler slot {slot} max anisotropy must be at least 1"
        )));
    }
    if !sampler.mip_lod_bias.is_finite() {
        return Err(NexError::InvalidConfig(
            "D3D device state: sampler mip LOD bias must be finite",
        ));
    }
    if !sampler.min_lod.is_finite() || sampler.min_lod < 0.0 {
        return Err(graphics_error(format!(
            "{api} device state: sampler slot {slot} min LOD {} must be finite and >= 0",
            sampler.min_lod
        )));
    }
    if let Some(max_lod) = sampler.max_lod {
        if !max_lod.is_finite() || max_lod < sampler.min_lod {
            return Err(graphics_error(format!(
                "{api} device state: sampler slot {slot} max LOD {max_lod} is not finite or precedes min LOD {}",
                sampler.min_lod
            )));
        }
    }
    Ok(())
}

/// Keep the rasterizer object's scissor switch and the scissor rectangles in
/// sync (see [`RasterizerState`]): a rasterizer update drives every rect, a
/// scissor-rect update drives the rasterizer switch.
fn normalize_scissor(state: &mut DeviceState, update: &StateUpdate) {
    match update {
        StateUpdate::Rasterizer(_) => {
            let enabled = state.rasterizer.scissor_enabled;
            for scissor in &mut state.scissor_rects {
                scissor.enabled = enabled;
            }
        }
        StateUpdate::Scissors(_) => {
            state.rasterizer.scissor_enabled = state.any_scissor_enabled();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffers::VertexElement;
    use gfx_core::Handle;

    fn state(api: GraphicsApi) -> DeviceState {
        DeviceState::new(api, 64, 48)
    }

    fn layout(stride: u32) -> VertexLayout {
        VertexLayout {
            stride,
            elements: vec![VertexElement {
                stream: 0,
                offset: 0,
                format: crate::buffers::VertexFormat::Float3,
                usage: crate::buffers::VertexUsage::Position,
                usage_index: 0,
            }],
        }
    }

    #[test]
    fn capability_tables_differ_by_generation() {
        let d3d9 = GraphicsApi::D3D9.capabilities();
        let d3d10 = GraphicsApi::D3D10.capabilities();
        let d3d11 = GraphicsApi::D3D11.capabilities();
        let d3d12 = GraphicsApi::D3D12.capabilities();

        assert_eq!(d3d9.max_render_targets, 1);
        assert_eq!(d3d9.max_viewports, 1);
        assert!(!d3d9.supports_separate_state_objects);
        assert!(d3d9.supports_fixed_function_state);
        assert!(!d3d9.supports_multiple_render_targets);

        assert_eq!(d3d10.max_render_targets, 8);
        assert_eq!(d3d10.max_viewports, 1);
        assert!(d3d10.supports_separate_state_objects);
        assert!(!d3d10.supports_independent_blend);
        assert!(d3d10.supports_input_layouts);

        assert_eq!(d3d11.max_viewports, 16);
        assert!(d3d11.supports_independent_blend);
        assert!(d3d11.supports_non_indexed_draws);

        assert!(d3d12.supports_pipeline_state_objects);
        assert!(!d3d12.supports_non_indexed_draws);
        assert!(!d3d12.supports_independent_blend);
        assert!(d3d12.supports_indexed_draws);

        let all = GraphicsApi::all_capabilities();
        assert_eq!(all.len(), 4);
        for (i, caps) in all.iter().enumerate() {
            assert_eq!(
                caps.api,
                [
                    GraphicsApi::D3D9,
                    GraphicsApi::D3D10,
                    GraphicsApi::D3D11,
                    GraphicsApi::D3D12
                ][i]
            );
            assert!(!caps.unsupported_features.is_empty(), "{}", caps.api.name());
            assert!(!caps.supports_instancing);
            assert!(!caps.supports_depth_bias);
        }
    }

    #[test]
    fn defaults_are_generation_defaults() {
        let mut s = state(GraphicsApi::D3D11);
        assert_eq!(s.viewports, vec![Viewport::full(64, 48)]);
        assert!(s.is_default_viewport());
        assert!(!s.any_scissor_enabled());
        assert!(!s.blend.targets[0].enabled);
        assert_eq!(s.depth_stencil.depth.func, ComparisonFunc::Less);
        assert!(!s.depth_stencil.stencil.enabled);
        assert_eq!(s.rasterizer.cull_mode, CullMode::Back);
        assert_eq!(s.samplers.len(), 16);
        assert_eq!(s.textures.len(), 128);
        assert_eq!(s.vertex_buffers.len(), 16);
        assert!(s.validate().is_ok());
        assert_eq!(s.revision, 0);

        let d3d9 = state(GraphicsApi::D3D9);
        assert_eq!(d3d9.samplers.len(), 8);
        assert_eq!(d3d9.textures.len(), 8);
        assert!(d3d9.validate().is_ok());

        // Redundant bind: no dirty flags, no revision bump.
        let flags = s
            .apply(StateUpdate::Rasterizer(RasterizerState::default()))
            .unwrap();
        assert!(flags.is_empty());
        assert_eq!(s.revision, 0);
        assert!(!s.is_dirty());
        s.clear_dirty();
    }

    #[test]
    fn each_family_applies_and_dirties_only_itself() {
        let mut s = state(GraphicsApi::D3D11);

        let flags = s
            .apply(StateUpdate::Viewports(vec![Viewport::new(
                Rect::new(4, 4, 32, 24),
                0.0,
                1.0,
            )]))
            .unwrap();
        assert_eq!(flags, DirtyFlags::VIEWPORT);
        assert_eq!(s.dirty, DirtyFlags::VIEWPORT);

        let mut blend_target = BlendTargetState::default();
        blend_target.enabled = true;
        let mut blend = BlendState::uniform(blend_target);
        blend.blend_factor = Rgba8::new(1, 2, 3, 4);
        let flags = s.apply(StateUpdate::Blend(blend)).unwrap();
        assert_eq!(flags, DirtyFlags::BLEND);
        assert!(s.blend.targets[0].enabled);

        let mut ds = DepthStencilState::default();
        ds.depth.func = ComparisonFunc::Always;
        ds.depth.write_enabled = false;
        let flags = s.apply(StateUpdate::DepthStencil(ds)).unwrap();
        assert_eq!(flags, DirtyFlags::DEPTH_STENCIL);
        assert!(!s.depth_stencil.depth.write_enabled);

        let mut rs = RasterizerState::default();
        rs.cull_mode = CullMode::Front;
        rs.front_counter_clockwise = true;
        let flags = s.apply(StateUpdate::Rasterizer(rs)).unwrap();
        assert_eq!(flags, DirtyFlags::RASTERIZER);
        assert_eq!(s.rasterizer.effective_cull(), CullMode::Back);

        let mut sampler = SamplerState::default();
        sampler.address_u = AddressMode::Clamp;
        sampler.filter = FilterMode::Trilinear;
        let flags = s
            .apply(StateUpdate::Sampler {
                slot: 2,
                state: sampler,
            })
            .unwrap();
        assert_eq!(flags, DirtyFlags::SAMPLER);
        assert_eq!(s.samplers[2].address_u, AddressMode::Clamp);
        assert_eq!(s.samplers[2].address_u.wrap(), Some(Wrap::Clamp));

        let flags = s
            .apply(StateUpdate::Texture {
                slot: 1,
                texture: Some(0x1122_3344_5566_7788),
            })
            .unwrap();
        assert_eq!(flags, DirtyFlags::TEXTURE);
        assert_eq!(s.textures[1], Some(0x1122_3344_5566_7788));

        let key = u64::from(0x0003_0001u32);
        let flags = s
            .apply(StateUpdate::Shaders(ShaderState {
                vertex_shader: None,
                pixel_shader: Some(key),
            }))
            .unwrap();
        assert_eq!(flags, DirtyFlags::SHADER);
        assert_eq!(s.shaders.effective_material(0), 0x0003_0001);

        let binding = VertexBufferBinding {
            buffer: Handle::from_raw(42),
            stride: 20,
            offset: 4,
        };
        let flags = s
            .apply(StateUpdate::VertexBuffer {
                slot: 0,
                binding: Some(binding),
            })
            .unwrap();
        assert_eq!(flags, DirtyFlags::VERTEX_BUFFERS);

        // Layout lands after the buffer; stride must agree (20 == 20).
        let flags = s
            .apply(StateUpdate::VertexLayout(Some(layout(20))))
            .unwrap();
        assert_eq!(flags, DirtyFlags::VERTEX_LAYOUT);
        assert_eq!(s.vertex_layout.as_ref().map(|l| l.stride), Some(20));

        let index_buffer = IndexBufferBinding {
            buffer: Handle::from_raw(7),
            format: IndexFormat::Uint32,
            offset: 8,
        };
        let flags = s
            .apply(StateUpdate::IndexBuffer(Some(index_buffer)))
            .unwrap();
        assert_eq!(flags, DirtyFlags::INDEX_BUFFER);

        // Unbinding everything reports each category once more.
        assert_eq!(s.revision, 10);
        let flags = s
            .apply(StateUpdate::Texture {
                slot: 1,
                texture: None,
            })
            .unwrap();
        assert!(flags.contains(DirtyFlags::TEXTURE));
    }

    #[test]
    fn scissor_and_rasterizer_switches_stay_in_sync() {
        let mut s = state(GraphicsApi::D3D11);
        let flags = s
            .apply(StateUpdate::Scissors(vec![Scissor::new(
                true,
                Rect::new(0, 0, 16, 16),
            )]))
            .unwrap();
        assert!(flags.contains(DirtyFlags::SCISSOR));
        assert!(flags.contains(DirtyFlags::RASTERIZER));
        assert!(s.rasterizer.scissor_enabled);
        assert!(s.any_scissor_enabled());

        // Rasterizer update with scissor off disables the rects.
        let flags = s
            .apply(StateUpdate::Rasterizer(RasterizerState::default()))
            .unwrap();
        assert!(flags.contains(DirtyFlags::SCISSOR));
        assert!(flags.contains(DirtyFlags::RASTERIZER));
        assert!(!s.rasterizer.scissor_enabled);
        assert!(!s.any_scissor_enabled());
        assert_eq!(s.scissor_rects[0].rect, Rect::new(0, 0, 16, 16));
    }

    #[test]
    fn invalid_combinations_are_rejected_transactionally() {
        let mut s = state(GraphicsApi::D3D11);
        let before = s.snapshot();
        let revision = s.revision;

        let cases: Vec<(StateUpdate, &str)> = vec![
            (
                StateUpdate::Viewports(vec![Viewport::new(Rect::EMPTY, 0.0, 1.0)]),
                "empty",
            ),
            (
                StateUpdate::Viewports(vec![Viewport::new(Rect::new(0, 0, 8, 8), 0.75, 0.25)]),
                "depth range",
            ),
            (
                StateUpdate::Viewports(vec![Viewport::new(Rect::new(0, 0, 8, 8), f32::NAN, 1.0)]),
                "depth range",
            ),
            (
                StateUpdate::Scissors(vec![Scissor::new(true, Rect::EMPTY)]),
                "scissor",
            ),
            (
                StateUpdate::DepthStencil(DepthStencilState {
                    depth: DepthState {
                        func: ComparisonFunc::Greater,
                        ..DepthState::default()
                    },
                    ..DepthStencilState::default()
                }),
                "Greater",
            ),
            (
                StateUpdate::DepthStencil(DepthStencilState {
                    depth: DepthState::default(),
                    stencil: StencilState {
                        enabled: true,
                        front: StencilFaceState {
                            pass_op: StencilOp::Replace,
                            ..StencilFaceState::default()
                        },
                        ..StencilState::default()
                    },
                }),
                "stencil",
            ),
            (
                StateUpdate::Rasterizer(RasterizerState {
                    depth_bias: 2,
                    ..RasterizerState::default()
                }),
                "depth bias",
            ),
            (
                StateUpdate::Rasterizer(RasterizerState {
                    fill_mode: FillMode::Wireframe,
                    ..RasterizerState::default()
                }),
                "wireframe",
            ),
            (
                StateUpdate::Rasterizer(RasterizerState {
                    multisample_enabled: true,
                    ..RasterizerState::default()
                }),
                "multisample",
            ),
            (
                StateUpdate::Sampler {
                    slot: 0,
                    state: SamplerState {
                        address_u: AddressMode::Mirror,
                        ..SamplerState::default()
                    },
                },
                "Mirror",
            ),
            (
                StateUpdate::Sampler {
                    slot: 0,
                    state: SamplerState {
                        filter: FilterMode::Bilinear,
                        max_anisotropy: 4,
                        ..SamplerState::default()
                    },
                },
                "anisotropy",
            ),
            (
                StateUpdate::Sampler {
                    slot: 0,
                    state: SamplerState {
                        comparison_func: Some(ComparisonFunc::Less),
                        ..SamplerState::default()
                    },
                },
                "comparison",
            ),
            (
                StateUpdate::Sampler {
                    slot: 99,
                    state: SamplerState::default(),
                },
                "slot",
            ),
            (
                StateUpdate::Texture {
                    slot: 999,
                    texture: None,
                },
                "slot",
            ),
            (
                StateUpdate::Shaders(ShaderState {
                    vertex_shader: Some(0xFF),
                    pixel_shader: None,
                }),
                "variant",
            ),
            (
                StateUpdate::VertexBuffer {
                    slot: 0,
                    binding: Some(VertexBufferBinding {
                        buffer: Handle::from_raw(1),
                        stride: 0,
                        offset: 0,
                    }),
                },
                "stride 0",
            ),
            (
                StateUpdate::IndexBuffer(Some(IndexBufferBinding {
                    buffer: Handle::from_raw(1),
                    format: IndexFormat::Uint32,
                    offset: 2,
                })),
                "aligned",
            ),
        ];

        for (update, needle) in cases {
            let err = s.apply(update.clone()).unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "expected {needle:?} in {err}, for {update:?}"
            );
            assert_eq!(
                s.snapshot(),
                before,
                "failed apply mutated state: {update:?}"
            );
            assert_eq!(s.revision, revision);
        }
    }

    #[test]
    fn generation_specific_rejections() {
        // D3D9: single target / single viewport / no independent blend.
        let mut d3d9 = state(GraphicsApi::D3D9);
        let mut targets = [None; MAX_RENDER_TARGETS];
        targets[1] = Some(Handle::from_raw(3));
        let err = d3d9
            .apply(StateUpdate::RenderTargets(RenderTargetState {
                color_targets: targets,
                depth_stencil_target: None,
            }))
            .unwrap_err();
        assert!(err.to_string().contains("single render target"), "{err}");

        let err = d3d9
            .apply(StateUpdate::Viewports(vec![
                Viewport::full(64, 48),
                Viewport::full(32, 48),
            ]))
            .unwrap_err();
        assert!(err.to_string().contains("viewports exceed"), "{err}");

        // D3D10: differing per-target blend without independent blend.
        let mut d3d10 = state(GraphicsApi::D3D10);
        let mut blend = BlendState::default();
        blend.targets[1].enabled = true;
        let err = d3d10.apply(StateUpdate::Blend(blend)).unwrap_err();
        assert!(err.to_string().contains("independent blend"), "{err}");

        let mut blend = BlendState::default();
        blend.independent_blend = true;
        // Keep targets uniform so only the independent-blend rule fires.
        blend.targets = [blend.targets[0]; MAX_RENDER_TARGETS];
        let err = d3d10.apply(StateUpdate::Blend(blend)).unwrap_err();
        assert!(err.to_string().contains("independent blend"), "{err}");

        // D3D11 accepts both independent blend and 16 viewports.
        let mut d3d11 = state(GraphicsApi::D3D11);
        let mut blend = BlendState::default();
        blend.independent_blend = true;
        blend.targets[1].enabled = true;
        d3d11.apply(StateUpdate::Blend(blend)).unwrap();
        let viewports: Vec<Viewport> = (0..16).map(|_| Viewport::full(64, 48)).collect();
        d3d11.apply(StateUpdate::Viewports(viewports)).unwrap();
        let err = d3d11
            .apply(StateUpdate::Viewports(vec![Viewport::full(64, 48); 17]))
            .unwrap_err();
        assert!(err.to_string().contains("viewports exceed"), "{err}");

        // D3D11 may *bind* off-screen targets in the state model (the
        // resource manager owns the images); GraphicsDevice rejects draws
        // issued while one is bound.
        let mut targets = [None; MAX_RENDER_TARGETS];
        targets[0] = Some(Handle::from_raw(11));
        targets[1] = Some(Handle::from_raw(12));
        let flags = d3d11
            .apply(StateUpdate::RenderTargets(RenderTargetState {
                color_targets: targets,
                depth_stencil_target: Some(Handle::from_raw(13)),
            }))
            .unwrap();
        assert!(flags.contains(DirtyFlags::RENDER_TARGETS));
        assert!(flags.contains(DirtyFlags::DEPTH_STENCIL_TARGET));
        assert_eq!(d3d11.render_targets.bound_count(), 2);

        // D3D9 blend update collapses targets onto target 0.
        let mut blend = BlendState::default();
        blend.targets[1].enabled = true;
        blend.targets[2].src_factor = BlendFactor::SrcColor;
        d3d9.apply(StateUpdate::Blend(blend)).unwrap();
        assert_eq!(d3d9.blend.targets[1], d3d9.blend.targets[0]);
        assert!(!d3d9.blend.targets[1].enabled);
    }

    #[test]
    fn blend_validation_variants() {
        let mut s = state(GraphicsApi::D3D11);
        // Enabled with an unsupported factor pair.
        let mut target = BlendTargetState::default();
        target.enabled = true;
        target.src_factor = BlendFactor::SrcColor;
        let err = s
            .apply(StateUpdate::Blend(BlendState::uniform(target)))
            .unwrap_err();
        assert!(err.to_string().contains("SrcColor"), "{err}");

        // Partial write mask.
        let mut target = BlendTargetState::default();
        target.write_mask = 0b0111;
        let err = s
            .apply(StateUpdate::Blend(BlendState::uniform(target)))
            .unwrap_err();
        assert!(err.to_string().contains("write mask"), "{err}");

        // Alpha-to-coverage.
        let mut blend = BlendState::default();
        blend.alpha_to_coverage = true;
        let err = s.apply(StateUpdate::Blend(blend)).unwrap_err();
        assert!(err.to_string().contains("alpha-to-coverage"), "{err}");

        // The routed combination applies cleanly.
        let mut target = BlendTargetState::default();
        target.enabled = true;
        s.apply(StateUpdate::Blend(BlendState::uniform(target)))
            .unwrap();
        assert!(s.blend.targets[0].enabled);
    }

    #[test]
    fn vertex_layout_stride_must_match_slot0() {
        let mut s = state(GraphicsApi::D3D11);
        s.apply(StateUpdate::VertexLayout(Some(layout(24))))
            .unwrap();
        let err = s
            .apply(StateUpdate::VertexBuffer {
                slot: 0,
                binding: Some(VertexBufferBinding {
                    buffer: Handle::from_raw(1),
                    stride: 12,
                    offset: 0,
                }),
            })
            .unwrap_err();
        assert!(err.to_string().contains("layout stride"), "{err}");
        // Other slots are not governed by the (stream-0) layout stride.
        s.apply(StateUpdate::VertexBuffer {
            slot: 1,
            binding: Some(VertexBufferBinding {
                buffer: Handle::from_raw(1),
                stride: 12,
                offset: 0,
            }),
        })
        .unwrap();
    }

    #[test]
    fn snapshot_diff_reports_each_change_once() {
        let mut s = state(GraphicsApi::D3D11);
        let before = s.snapshot();
        assert!(before.diff(&s.snapshot()).is_empty());
        assert_eq!(diff(&before, &before).dirty_flags(), DirtyFlags::EMPTY);

        s.apply(StateUpdate::Viewports(vec![Viewport::new(
            Rect::new(2, 2, 32, 32),
            0.0,
            1.0,
        )]))
        .unwrap();
        let mut sampler = SamplerState::default();
        sampler.address_v = AddressMode::Clamp;
        s.apply(StateUpdate::Sampler {
            slot: 3,
            state: sampler,
        })
        .unwrap();
        s.apply(StateUpdate::Texture {
            slot: 0,
            texture: Some(55),
        })
        .unwrap();
        s.apply(StateUpdate::Shaders(ShaderState {
            vertex_shader: Some(1),
            pixel_shader: None,
        }))
        .unwrap();

        let forward = s.diff_since(&before);
        assert_eq!(forward.len(), 4, "{forward:?}");
        assert_eq!(
            forward.dirty_flags(),
            DirtyFlags::VIEWPORT | DirtyFlags::SAMPLER | DirtyFlags::TEXTURE | DirtyFlags::SHADER
        );
        assert!(matches!(forward.changes[0], StateChange::Viewports { .. }));
        assert!(matches!(
            forward.changes[1],
            StateChange::Sampler { slot: 3, .. }
        ));
        assert!(matches!(
            forward.changes[2],
            StateChange::Texture {
                slot: 0,
                new: Some(55),
                ..
            }
        ));
        assert!(matches!(forward.changes[3], StateChange::Shaders { .. }));

        // Reverse diff flips old/new.
        let reverse = diff(&s.snapshot(), &before);
        assert_eq!(reverse.len(), 4);
        assert!(matches!(
            reverse.changes[2],
            StateChange::Texture {
                old: Some(55),
                new: None,
                ..
            }
        ));
    }

    #[test]
    fn resize_follows_default_rects_only() {
        let mut s = state(GraphicsApi::D3D11);
        let flags = s.resize(128, 96);
        assert!(flags.contains(DirtyFlags::VIEWPORT));
        assert!(flags.contains(DirtyFlags::SCISSOR));
        assert_eq!(s.viewports, vec![Viewport::full(128, 96)]);
        assert_eq!(s.surface_rect(), Rect::new(0, 0, 128, 96));
        assert!(s.resize(128, 96).is_empty());

        // A custom viewport survives a resize untouched (800x600 surface,
        // 100x100 viewport at origin: not the old full rect).
        let mut s = DeviceState::new(GraphicsApi::D3D11, 800, 600);
        s.apply(StateUpdate::Viewports(vec![Viewport::new(
            Rect::new(0, 0, 100, 100),
            0.0,
            1.0,
        )]))
        .unwrap();
        let flags = s.resize(1024, 768);
        assert!(!flags.contains(DirtyFlags::VIEWPORT));
        assert_eq!(s.viewports[0].rect, Rect::new(0, 0, 100, 100));
        assert_eq!(s.surface_width, 1024);
    }

    #[test]
    fn dirty_flag_names_and_bits() {
        let flags = DirtyFlags::VIEWPORT | DirtyFlags::TEXTURE;
        assert_eq!(
            flags.bits(),
            DirtyFlags::VIEWPORT.bits() | DirtyFlags::TEXTURE.bits()
        );
        assert_eq!(flags.names(), vec!["viewport", "texture"]);
        assert!(flags.contains(DirtyFlags::VIEWPORT));
        assert!(!flags.contains(DirtyFlags::BLEND));
        assert!(DirtyFlags::EMPTY.names().is_empty());
    }

    #[test]
    fn enum_decoders_round_trip_d3d11_values() {
        assert_eq!(BlendFactor::from_d3d11(5), Some(BlendFactor::SrcAlpha));
        assert_eq!(BlendFactor::from_d3d11(0), None);
        assert_eq!(BlendOp::from_d3d11(3), Some(BlendOp::RevSubtract));
        assert_eq!(ComparisonFunc::from_d3d11(8), Some(ComparisonFunc::Always));
        assert_eq!(StencilOp::from_d3d11(2), Some(StencilOp::Zero));
        assert_eq!(AddressMode::from_d3d11(2), Some(AddressMode::Wrap));
        assert_eq!(AddressMode::Wrap.wrap(), Some(Wrap::Repeat));
        assert_eq!(AddressMode::Mirror.wrap(), None);
        assert_eq!(FillMode::from_d3d11(3), Some(FillMode::Solid));
        assert_eq!(FillMode::from_d3d11(1), None);
        assert_eq!(FilterMode::Trilinear.name(), "trilinear");
        assert_eq!(IndexFormat::from_token(1), Some(IndexFormat::Uint32));
        assert_eq!(IndexFormat::Uint16.alignment(), 2);
        // WP3.2 sampler descriptors convert both ways when axes agree.
        let desc = SamplerDesc {
            filter: FilterMode::Nearest,
            wrap: Wrap::Clamp,
            mip_lod_bias: 0.5,
            min_lod: 0.0,
            max_lod: Some(2.0),
        };
        let sampler_state = SamplerState::from(desc);
        assert_eq!(sampler_state.filter, FilterMode::Nearest);
        assert_eq!(sampler_state.address_u, AddressMode::Clamp);
        assert_eq!(sampler_state.to_sampler_desc(), Some(desc));
        let mixed = SamplerState {
            address_v: AddressMode::Wrap,
            ..sampler_state
        };
        assert_eq!(mixed.to_sampler_desc(), None);
        let rs = RasterizerState {
            cull_mode: CullMode::Front,
            front_counter_clockwise: true,
            ..RasterizerState::default()
        };
        assert_eq!(rs.effective_cull(), CullMode::Back);
    }
}
