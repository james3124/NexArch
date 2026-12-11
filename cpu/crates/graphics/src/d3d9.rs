//! D3D9 command-token translation and the fixed-function state model (WP3.4).
//!
//! Tokens are the NexArch wire opcodes for guest D3D9 calls (not vtbl slots).
//!
//! # Supported subset (free function [`translate`])
//!
//! `Clear`, non-indexed and indexed triangle draws, transformed
//! (`XYZRHW`, screen-space) and lit draws, `Present`, `SetRenderTarget`
//! (slot 0 only) and `SetTexture` (legacy shape: two handle words, stage 0).
//! The free function is *stateless*: state tokens are validated (including
//! the CPU-support rules below) and either return `Ok(None)` or, for the
//! scalar render states that fold into the WP3.1
//! [`crate::device_state`] model, `Ok(Some(D3DCommand::SetState(..)))`.
//! Stateful behaviour (texture-stage bindings filling draws, WORLD /
//! TEXTURE0 matrices baking into vertices, lighting affecting lit draws)
//! lives in [`D3d9Translator`] / [`D3d9State`].
//!
//! # Unsupported (explicit diagnostics, never silent approximation)
//!
//! `BeginScene`/`EndScene`, `StretchRect`, guest lights
//! (`OP_SET_LIGHT`), custom VIEW/PROJECTION transforms at draw time,
//! fog / alpha-test / scissor-test enables, non-solid fill, flat shading,
//! texture stages 1.. other than DISABLE, non-MODULATE stage ops,
//! non-white materials, and every unknown token.
//!
//! See [`crate::coverage`] for the machine-readable version of this table.

use gfx_3d::Vertex;
use gfx_core::{Mat4, Rgba8, Vec3, Vec4};
use gfx_shade::{MaterialKey, Variant};
use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::device_state::{
    BlendFactor, BlendOp, BlendState, BlendTargetState, ComparisonFunc, DepthState,
    DepthStencilState, MAX_RENDER_TARGETS, RasterizerState, StateUpdate,
};
use crate::rasterizer::CullMode;
use crate::trace::{TraceEvent, TraceEventKind};
use crate::{d3d_common, device_state};

/// Clear the current render target: `args[0]` is a packed `A8R8G8B8` color.
pub const OP_CLEAR: u32 = 0x0901;
/// Non-indexed triangle draw with inline vertices (see `d3d_common`).
pub const OP_DRAW_PRIMITIVE: u32 = 0x0902;
/// Indexed triangle draw with inline vertices and indices.
pub const OP_DRAW_INDEXED: u32 = 0x0903;
/// Present marker (the frame is submitted by `GraphicsDevice::present`).
pub const OP_PRESENT: u32 = 0x0904;
/// Set the active render target; `args[0]` is a target slot word.
pub const OP_SET_RENDER_TARGET: u32 = 0x0905;
/// Bind a texture; `args[0..2]` are the low/high words of a raw handle.
pub const OP_SET_TEXTURE: u32 = 0x0906;
/// Recognised but intentionally unsupported: no CPU equivalent of BeginScene.
pub const OP_BEGIN_SCENE: u32 = 0x0907;
/// Recognised but intentionally unsupported: no direct stretch blit path.
pub const OP_STRETCH_RECT: u32 = 0x0908;
/// `SetRenderState(state, value)`: `args = [state_id, value]`.
pub const OP_SET_RENDER_STATE: u32 = 0x0909;
/// `SetTextureStageState(stage, state, value)`.
pub const OP_SET_TEXTURE_STAGE_STATE: u32 = 0x090A;
/// `SetTransform(which, matrix)`: `args = [which, 16 f32 words column-major]`.
pub const OP_SET_TRANSFORM: u32 = 0x090B;
/// `SetMaterial(diffuse_rgba, emissive_rgba)`.
pub const OP_SET_MATERIAL: u32 = 0x090C;
/// Recognised but unsupported: guest lights (the engine has one fixed light).
pub const OP_SET_LIGHT: u32 = 0x090D;
/// Transformed (`XYZRHW`) non-indexed draw; vertex words are
/// `(x, y, rhw, u, v, color)` in screen pixels.
pub const OP_DRAW_TRANSFORMED: u32 = 0x090E;
/// Lit indexed draw; the material key is derived from the fixed-function
/// state (lighting / specular / stage-0 colour op) instead of `args[1]`.
pub const OP_DRAW_LIT: u32 = 0x090F;
/// Set viewport: `[x, y, w, h, min_depth_bits, max_depth_bits]` (WP3.1).
pub const OP_SET_VIEWPORT: u32 = 0x0910;
/// Set scissor rect: `[enabled, x, y, w, h]` (WP3.1).
pub const OP_SET_SCISSOR: u32 = 0x0911;
/// Set blend state (11 words, see `d3d_common::state_blend`).
pub const OP_SET_BLEND: u32 = 0x0912;
/// Set combined depth/stencil state (15 words, see `d3d_common`).
pub const OP_SET_DEPTH_STENCIL: u32 = 0x0913;
/// Set rasterizer state (9 words, see `d3d_common`).
pub const OP_SET_RASTERIZER: u32 = 0x0914;
/// Set sampler state (11 words, see `d3d_common`).
pub const OP_SET_SAMPLER: u32 = 0x0915;
/// Set shaders: `[vertex_bound, vertex_key, pixel_bound, pixel_key]`.
pub const OP_SET_SHADER: u32 = 0x0916;
/// Bind a vertex buffer: `[slot, bound, handle_lo, handle_hi, stride, offset]`.
pub const OP_SET_VERTEX_BUFFER: u32 = 0x0917;
/// Bind the index buffer: `[bound, handle_lo, handle_hi, format, offset]`.
pub const OP_SET_INDEX_BUFFER: u32 = 0x0918;
/// Clear depth only: `[depth_bits, stencil, flags]` (stencil flag rejected).
pub const OP_CLEAR_DEPTH: u32 = 0x0919;

/// Short aliases used by generic test harnesses.
pub const CLEAR: u32 = OP_CLEAR;
pub const DRAW_PRIMITIVE: u32 = OP_DRAW_PRIMITIVE;
pub const DRAW_INDEXED: u32 = OP_DRAW_INDEXED;
pub const PRESENT: u32 = OP_PRESENT;
pub const SET_RENDER_TARGET: u32 = OP_SET_RENDER_TARGET;
pub const SET_TEXTURE: u32 = OP_SET_TEXTURE;
pub const SET_RENDER_STATE: u32 = OP_SET_RENDER_STATE;
pub const SET_TEXTURE_STAGE_STATE: u32 = OP_SET_TEXTURE_STAGE_STATE;
pub const SET_TRANSFORM: u32 = OP_SET_TRANSFORM;
pub const SET_MATERIAL: u32 = OP_SET_MATERIAL;
pub const DRAW_TRANSFORMED: u32 = OP_DRAW_TRANSFORMED;
pub const DRAW_LIT: u32 = OP_DRAW_LIT;
pub const SET_VIEWPORT: u32 = OP_SET_VIEWPORT;
pub const SET_SCISSOR: u32 = OP_SET_SCISSOR;
pub const SET_BLEND: u32 = OP_SET_BLEND;
pub const SET_DEPTH_STENCIL: u32 = OP_SET_DEPTH_STENCIL;
pub const SET_RASTERIZER: u32 = OP_SET_RASTERIZER;
pub const SET_SAMPLER: u32 = OP_SET_SAMPLER;
pub const SET_SHADER: u32 = OP_SET_SHADER;
pub const SET_VERTEX_BUFFER: u32 = OP_SET_VERTEX_BUFFER;
pub const SET_INDEX_BUFFER: u32 = OP_SET_INDEX_BUFFER;
pub const CLEAR_DEPTH: u32 = OP_CLEAR_DEPTH;

/// D3D9 render-state ids understood by the fixed-function model
/// (the classic `D3DRENDERSTATETYPE` numbering for the supported subset).
pub mod render_state {
    pub const ZENABLE: u32 = 1;
    pub const FILLMODE: u32 = 2;
    pub const SHADEMODE: u32 = 3;
    pub const ZWRITEENABLE: u32 = 4;
    pub const ALPHATESTENABLE: u32 = 5;
    pub const SRCBLEND: u32 = 7;
    pub const DESTBLEND: u32 = 8;
    pub const CULLMODE: u32 = 9;
    pub const ZFUNC: u32 = 10;
    pub const ALPHABLENDENABLE: u32 = 14;
    pub const FOGENABLE: u32 = 15;
    pub const SPECULARENABLE: u32 = 16;
    pub const ZBIAS: u32 = 24;
    pub const STENCILENABLE: u32 = 52;
    pub const COLORVERTEX: u32 = 135;
    pub const LIGHTING: u32 = 137;
    pub const AMBIENT: u32 = 139;
    pub const NORMALIZENORMALS: u32 = 146;
    pub const SCISSORTESTENABLE: u32 = 155;
}

/// Texture-stage-state ids (NexArch wire values; `COLOROP`..`ALPHAARG3`
/// use the D3D9 `D3DTSS_*` numbers 1..=8).
pub mod texture_stage_state {
    pub const COLOROP: u32 = 1;
    pub const COLORARG1: u32 = 2;
    pub const COLORARG2: u32 = 3;
    pub const COLORARG3: u32 = 4;
    pub const ALPHAOP: u32 = 5;
    pub const ALPHAARG1: u32 = 6;
    pub const ALPHAARG2: u32 = 7;
    pub const ALPHAARG3: u32 = 8;
    pub const ADDRESSU: u32 = 16;
    pub const ADDRESSV: u32 = 17;
    pub const MAGFILTER: u32 = 18;
    pub const MINFILTER: u32 = 19;
    pub const MIPFILTER: u32 = 20;
}

/// `D3DTOP_*` stage colour/alpha operations.
pub mod texture_op {
    pub const DISABLE: u32 = 1;
    pub const SELECTARG1: u32 = 2;
    pub const SELECTARG2: u32 = 3;
    pub const MODULATE: u32 = 4;
}

/// Transform slots for `OP_SET_TRANSFORM`.
pub mod transform_kind {
    pub const WORLD: u32 = 0;
    pub const VIEW: u32 = 1;
    pub const PROJECTION: u32 = 2;
    pub const TEXTURE0: u32 = 3;
}

/// One texture stage's fixed-function state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureStageState {
    pub color_op: u32,
    pub alpha_op: u32,
    pub color_arg1: u32,
    pub color_arg2: u32,
    /// Address codes follow the project wrap table (1 = clamp, 3 = repeat).
    pub address_u: u32,
    pub address_v: u32,
    pub mag_filter: u32,
    pub min_filter: u32,
    pub mip_filter: u32,
    pub texture: Option<u64>,
}

impl TextureStageState {
    const fn disabled() -> Self {
        Self {
            color_op: texture_op::DISABLE,
            alpha_op: texture_op::DISABLE,
            color_arg1: 2,
            color_arg2: 1,
            address_u: 3,
            address_v: 3,
            mag_filter: 2,
            min_filter: 2,
            mip_filter: 2,
            texture: None,
        }
    }

    const fn stage0_default() -> Self {
        Self {
            color_op: texture_op::MODULATE,
            alpha_op: texture_op::MODULATE,
            ..Self::disabled()
        }
    }
}

/// Which vertex path a draw takes under the fixed-function state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VertexPath {
    /// `XYZRHW` screen-space vertices (no transform, no lighting).
    Transformed,
    /// Untransformed vertices shaded with the fixed directional light.
    UntransformedLit,
    /// Untransformed vertices shaded unlit.
    UntransformedUnlit,
}

/// The D3D9 fixed-function device state (WP3.4): scalar render states, the
/// eight texture stages, world/view/projection/texture0 transforms and the
/// (white-only) material. Defaults are the documented D3D9 defaults for the
/// supported subset. Setters validate eagerly and report whether the value
/// actually changed.
#[derive(Clone, Debug, PartialEq)]
pub struct D3d9State {
    render_states: Vec<(u32, u32)>,
    stages: [TextureStageState; 8],
    world: Mat4,
    view: Mat4,
    projection: Mat4,
    texture0: Mat4,
    material_diffuse: Rgba8,
    material_emissive: Rgba8,
}

impl Default for D3d9State {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d9State {
    #[must_use]
    pub fn new() -> Self {
        let mut stages = [TextureStageState::disabled(); 8];
        stages[0] = TextureStageState::stage0_default();
        Self {
            render_states: Vec::new(),
            stages,
            world: Mat4::IDENTITY,
            view: Mat4::IDENTITY,
            projection: Mat4::IDENTITY,
            texture0: Mat4::IDENTITY,
            material_diffuse: Rgba8::WHITE,
            material_emissive: Rgba8::TRANSPARENT,
        }
    }

    /// Documented D3D9 default for a render state (0 for ids outside the
    /// supported subset).
    #[must_use]
    pub const fn default_render_state(state: u32) -> u32 {
        match state {
            render_state::ZENABLE => 1,
            render_state::FILLMODE => 3,
            render_state::SHADEMODE => 2,
            render_state::ZWRITEENABLE => 1,
            render_state::SRCBLEND => 2,
            render_state::DESTBLEND => 1,
            render_state::CULLMODE => 3,
            render_state::ZFUNC => 4,
            render_state::AMBIENT => 0x0020_2020,
            render_state::COLORVERTEX | render_state::LIGHTING => 1,
            _ => 0,
        }
    }

    /// Current value of a render state (override or documented default).
    #[must_use]
    pub fn get_render_state(&self, state: u32) -> u32 {
        self.render_states
            .iter()
            .rev()
            .find(|(id, _)| *id == state)
            .map(|(_, value)| *value)
            .unwrap_or_else(|| Self::default_render_state(state))
    }

    pub fn stage_state(&self, stage: usize) -> Option<TextureStageState> {
        self.stages.get(stage).copied()
    }

    /// Texture bound to a stage.
    #[must_use]
    pub fn stage_texture(&self, stage: usize) -> Option<u64> {
        self.stages.get(stage).and_then(|s| s.texture)
    }

    #[must_use]
    pub const fn world_matrix(&self) -> Mat4 {
        self.world
    }

    #[must_use]
    pub const fn view_matrix(&self) -> Mat4 {
        self.view
    }

    #[must_use]
    pub const fn projection_matrix(&self) -> Mat4 {
        self.projection
    }

    #[must_use]
    pub const fn texture0_matrix(&self) -> Mat4 {
        self.texture0
    }

    #[must_use]
    pub const fn material_diffuse(&self) -> Rgba8 {
        self.material_diffuse
    }

    /// Whether the fixed-function lighting path is on (`LIGHTING` state).
    #[must_use]
    pub fn lighting_enabled(&self) -> bool {
        self.get_render_state(render_state::LIGHTING) != 0
    }

    /// Vertex path for a draw: transformed tokens always take the
    /// screen-space path; untransformed draws follow the lighting switch.
    #[must_use]
    pub fn vertex_path(&self, transformed: bool) -> VertexPath {
        if transformed {
            VertexPath::Transformed
        } else if self.lighting_enabled() {
            VertexPath::UntransformedLit
        } else {
            VertexPath::UntransformedUnlit
        }
    }

    /// True when a non-identity VIEW or PROJECTION matrix is set. Draws are
    /// rejected in that case: the device camera is owned by
    /// `GraphicsDevice::set_camera`, and silently ignoring the guest matrix
    /// would render the wrong frame.
    #[must_use]
    pub fn has_custom_view_projection(&self) -> bool {
        self.view != Mat4::IDENTITY || self.projection != Mat4::IDENTITY
    }

    /// Material key for a lit draw under the current state.
    #[must_use]
    pub fn lit_material_key(&self, textured: bool) -> u32 {
        let specular = self.get_render_state(render_state::SPECULARENABLE) != 0;
        let variant = if !self.lighting_enabled() {
            if textured {
                Variant::UnlitTex
            } else {
                Variant::Unlit
            }
        } else if textured {
            if specular {
                Variant::Lit1SpecTex
            } else {
                Variant::Lit1Tex
            }
        } else if specular {
            Variant::Lit1SpecTex
        } else {
            Variant::Lit1
        };
        MaterialKey::new(variant, 0).0
    }

    /// Fold the current scalar depth states into a `device_state` update.
    fn folded_depth(&self) -> DepthStencilState {
        DepthStencilState {
            depth: DepthState {
                test_enabled: self.get_render_state(render_state::ZENABLE) != 0,
                write_enabled: self.get_render_state(render_state::ZWRITEENABLE) != 0,
                func: ComparisonFunc::from_d3d11(self.get_render_state(render_state::ZFUNC))
                    .unwrap_or(ComparisonFunc::LessEqual),
            },
            stencil: device_state::StencilState::default(),
        }
    }

    /// Fold the current scalar blend states into a `device_state` update.
    fn folded_blend(&self) -> BlendState {
        let enabled = self.get_render_state(render_state::ALPHABLENDENABLE) != 0;
        let factor = |state: u32, fallback: BlendFactor| -> BlendFactor {
            BlendFactor::from_d3d11(self.get_render_state(state)).unwrap_or(fallback)
        };
        let target = BlendTargetState {
            enabled,
            src_factor: factor(render_state::SRCBLEND, BlendFactor::One),
            dst_factor: factor(render_state::DESTBLEND, BlendFactor::Zero),
            op: BlendOp::Add,
            src_alpha_factor: factor(render_state::SRCBLEND, BlendFactor::One),
            dst_alpha_factor: factor(render_state::DESTBLEND, BlendFactor::Zero),
            alpha_op: BlendOp::Add,
            write_mask: 0x0F,
        };
        BlendState {
            targets: [target; MAX_RENDER_TARGETS],
            blend_factor: Rgba8::TRANSPARENT,
            alpha_to_coverage: false,
            independent_blend: false,
        }
    }

    /// Fold the current cull/fill/scissor states into a rasterizer update.
    /// D3D9 cull codes: 1 NONE, 2 CW, 3 CCW (the default). The device-state
    /// rasterizer keeps the pipeline's front faces; CCW fronts therefore map
    /// to `Back` culling with `front_counter_clockwise = false`, exactly
    /// like the D3D11 default that the conformance quad is wound for.
    fn folded_rasterizer(&self) -> RasterizerState {
        let cull_mode = match self.get_render_state(render_state::CULLMODE) {
            1 => CullMode::None,
            2 => CullMode::Front,
            _ => CullMode::Back,
        };
        RasterizerState {
            cull_mode,
            front_counter_clockwise: false,
            fill_mode: device_state::FillMode::Solid,
            depth_bias: 0,
            slope_scaled_depth_bias: 0.0,
            depth_clip_enabled: true,
            scissor_enabled: self.get_render_state(render_state::SCISSORTESTENABLE) != 0,
            multisample_enabled: false,
            antialiased_line_enabled: false,
        }
    }

    /// Validate one render-state assignment against the CPU rules without
    /// applying it (used by the stateless free translator).
    pub fn validate_render_state_value(&self, state: u32, value: u32) -> Result<()> {
        let mut probe = self.clone();
        probe.set_render_state(state, value)?;
        Ok(())
    }

    /// Set one scalar render state. Returns `(changed, folded_update)`:
    /// depth/blend/cull/scissor-relevant states also produce the matching
    /// [`StateUpdate`] for the WP3.1 device model; purely fixed-function
    /// states (lighting, fog-off, ambient, ...) return `None` and are
    /// consumed by the D3D9 translator itself. Unsupported combinations are
    /// rejected transactionally (the stored value is left untouched).
    pub fn set_render_state(
        &mut self,
        state: u32,
        value: u32,
    ) -> Result<(bool, Option<StateUpdate>)> {
        // Eager single-value rules.
        match state {
            render_state::ZENABLE => {
                if value != 1 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state ZENABLE: only 1 (TRUE) is supported; disabling depth or USEW has no CPU equivalent",
                    ));
                }
            }
            render_state::ZWRITEENABLE => {
                if value != 1 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state ZWRITEENABLE: disabling depth writes is not supported by the CPU rasterizer",
                    ));
                }
            }
            render_state::ZFUNC => {
                if !matches!(value, 1 | 2 | 4 | 8) {
                    return Err(NexError::Unsupported(
                        "D3D9 render state ZFUNC: only NEVER/LESS/LESSEQUAL/ALWAYS comparisons are supported by the CPU rasterizer",
                    ));
                }
            }
            render_state::FILLMODE => {
                if value != 3 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state FILLMODE: only SOLID (3) is supported; point/wireframe fill has no CPU equivalent",
                    ));
                }
            }
            render_state::SHADEMODE => {
                if value == 1 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state SHADEMODE: FLAT shading is not supported (the CPU pipeline interpolates, Gouraud)",
                    ));
                }
                if value != 2 {
                    return Err(NexError::InvalidConfig(
                        "D3D9 render state SHADEMODE: unknown value (expected 2 = GOURAUD)",
                    ));
                }
            }
            render_state::ALPHATESTENABLE | render_state::FOGENABLE => {
                if value != 0 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state: alpha-test and fog enables have no CPU equivalent; keep them disabled",
                    ));
                }
            }
            render_state::SCISSORTESTENABLE => {
                if value != 0 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state SCISSORTESTENABLE: scissor testing on 3D draws is not supported by the CPU rasterizer (scissor clip exists for 2D clears/rects via device_state)",
                    ));
                }
            }
            render_state::STENCILENABLE => {
                if value != 0 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state STENCILENABLE: stencil testing is not supported (no stencil buffer)",
                    ));
                }
            }
            render_state::ZBIAS => {
                if value != 0 {
                    return Err(NexError::Unsupported(
                        "D3D9 render state ZBIAS: depth bias is not supported by the CPU rasterizer",
                    ));
                }
            }
            render_state::CULLMODE => {
                if !matches!(value, 1..=3) {
                    return Err(NexError::InvalidConfig(
                        "D3D9 render state CULLMODE: expected 1 (NONE), 2 (CW) or 3 (CCW)",
                    ));
                }
            }
            render_state::SRCBLEND => {
                if !(1..=11).contains(&value) {
                    return Err(NexError::InvalidConfig(
                        "D3D9 render state SRCBLEND: factor code out of range (1..=11)",
                    ));
                }
            }
            render_state::DESTBLEND => {
                if !(1..=11).contains(&value) {
                    return Err(NexError::InvalidConfig(
                        "D3D9 render state DESTBLEND: factor code out of range (1..=11)",
                    ));
                }
            }
            render_state::ALPHABLENDENABLE
            | render_state::SPECULARENABLE
            | render_state::COLORVERTEX
            | render_state::LIGHTING
            | render_state::NORMALIZENORMALS => {
                if value > 1 {
                    return Err(NexError::InvalidConfig(
                        "D3D9 render state: boolean states must be 0 or 1",
                    ));
                }
            }
            render_state::AMBIENT => {}
            _ => {
                return Err(NexError::Unsupported(
                    "D3D9 render state: id is outside the supported fixed-function subset (see d3d9::render_state)",
                ));
            }
        }

        // Cross-field blend rule: enabling alpha blending is only routable
        // as SrcAlpha/InvSrcAlpha (the WP3.1 device-state rule). Validate
        // against the candidate values before committing anything.
        if matches!(
            state,
            render_state::ALPHABLENDENABLE | render_state::SRCBLEND | render_state::DESTBLEND
        ) {
            let enabled = if state == render_state::ALPHABLENDENABLE {
                value != 0
            } else {
                self.get_render_state(render_state::ALPHABLENDENABLE) != 0
            };
            let src = if state == render_state::SRCBLEND {
                value
            } else {
                self.get_render_state(render_state::SRCBLEND)
            };
            let dst = if state == render_state::DESTBLEND {
                value
            } else {
                self.get_render_state(render_state::DESTBLEND)
            };
            if enabled && !(src == 5 && dst == 6) {
                return Err(NexError::Unsupported(
                    "D3D9 blend: enabled alpha blending is only supported as SRCALPHA/INVSRCALPHA on the CPU backend; keep ALPHABLENDENABLE off for opaque work",
                ));
            }
        }

        let changed = self.get_render_state(state) != value;
        if let Some(slot) = self.render_states.iter_mut().find(|(id, _)| *id == state) {
            slot.1 = value;
        } else {
            self.render_states.push((state, value));
        }
        let folded = match state {
            render_state::ZENABLE
            | render_state::ZWRITEENABLE
            | render_state::ZFUNC
            | render_state::STENCILENABLE => Some(StateUpdate::DepthStencil(self.folded_depth())),
            render_state::ALPHABLENDENABLE | render_state::SRCBLEND | render_state::DESTBLEND => {
                Some(StateUpdate::Blend(self.folded_blend()))
            }
            render_state::CULLMODE | render_state::FILLMODE => {
                Some(StateUpdate::Rasterizer(self.folded_rasterizer()))
            }
            render_state::SCISSORTESTENABLE => {
                Some(StateUpdate::Rasterizer(self.folded_rasterizer()))
            }
            _ => None,
        };
        Ok((changed, folded))
    }

    /// Set one texture-stage state. Only stage 0 has a colour path
    /// (`MODULATE`/`DISABLE`); later stages must stay disabled.
    pub fn set_texture_stage_state(&mut self, stage: u32, state: u32, value: u32) -> Result<bool> {
        let stage = stage as usize;
        let slot = self.stages.get_mut(stage).ok_or(NexError::InvalidConfig(
            "D3D9 texture stage: stage index out of range (0..8)",
        ))?;
        let is_stage0 = stage == 0;
        let changed = match state {
            texture_stage_state::COLOROP | texture_stage_state::ALPHAOP => {
                let current = if state == texture_stage_state::COLOROP {
                    slot.color_op
                } else {
                    slot.alpha_op
                };
                let supported = is_stage0
                    && matches!(value, texture_op::DISABLE | texture_op::MODULATE)
                    || (!is_stage0 && value == texture_op::DISABLE);
                if !is_stage0 && value != texture_op::DISABLE {
                    return Err(NexError::Unsupported(
                        "D3D9 texture stages: only stage 0 has a colour path; stages 1.. must stay DISABLE",
                    ));
                }
                if !supported {
                    return Err(NexError::Unsupported(
                        "D3D9 texture stage op: only DISABLE/MODULATE are supported on stage 0 (SELECTARG/MODULATE2X/... have no CPU equivalent)",
                    ));
                }
                if state == texture_stage_state::COLOROP {
                    slot.color_op = value;
                } else {
                    slot.alpha_op = value;
                }
                current != value
            }
            texture_stage_state::COLORARG1 => {
                // 1 = DIFFUSE, 2 = TEXTURE (D3DTA values).
                if value != 2 {
                    return Err(NexError::Unsupported(
                        "D3D9 COLORARG1: only TEXTURE (2) is supported in this layer",
                    ));
                }
                let old = slot.color_arg1;
                slot.color_arg1 = value;
                old != value
            }
            texture_stage_state::COLORARG2 => {
                if value != 1 {
                    return Err(NexError::Unsupported(
                        "D3D9 COLORARG2: only DIFFUSE (1) is supported in this layer",
                    ));
                }
                let old = slot.color_arg2;
                slot.color_arg2 = value;
                old != value
            }
            texture_stage_state::ALPHAARG1
            | texture_stage_state::ALPHAARG2
            | texture_stage_state::ALPHAARG3
            | texture_stage_state::COLORARG3 => Err(NexError::Unsupported(
                "D3D9 texture stage: ARG3 and explicit alpha arguments are outside the supported subset",
            ))?,
            texture_stage_state::ADDRESSU => {
                if !matches!(value, 1 | 3) {
                    return Err(NexError::Unsupported(
                        "D3D9 texture stage ADDRESSU: only clamp (1) / repeat (3) addressing exists in the CPU sampler",
                    ));
                }
                let old = slot.address_u;
                slot.address_u = value;
                old != value
            }
            texture_stage_state::ADDRESSV => {
                if !matches!(value, 1 | 3) {
                    return Err(NexError::Unsupported(
                        "D3D9 texture stage ADDRESSV: only clamp (1) / repeat (3) addressing exists in the CPU sampler",
                    ));
                }
                let old = slot.address_v;
                slot.address_v = value;
                old != value
            }
            texture_stage_state::MAGFILTER
            | texture_stage_state::MINFILTER
            | texture_stage_state::MIPFILTER => {
                if value != 2 {
                    return Err(NexError::Unsupported(
                        "D3D9 texture stage filter: only LINEAR (2) matches the CPU bilinear/trilinear sampler",
                    ));
                }
                let slot_ref = slot;
                let old = match state {
                    texture_stage_state::MAGFILTER => {
                        let old = slot_ref.mag_filter;
                        slot_ref.mag_filter = value;
                        old
                    }
                    texture_stage_state::MINFILTER => {
                        let old = slot_ref.min_filter;
                        slot_ref.min_filter = value;
                        old
                    }
                    _ => {
                        let old = slot_ref.mip_filter;
                        slot_ref.mip_filter = value;
                        old
                    }
                };
                old != value
            }
            _ => {
                return Err(NexError::Unsupported(
                    "D3D9 texture stage state: id is outside the supported subset",
                ));
            }
        };
        Ok(changed)
    }

    /// Bind a texture to a stage. Returns whether the binding changed.
    pub fn set_stage_texture(&mut self, stage: u32, texture: Option<u64>) -> Result<bool> {
        let slot = self
            .stages
            .get_mut(stage as usize)
            .ok_or(NexError::InvalidConfig(
                "D3D9 texture stage: stage index out of range (0..8)",
            ))?;
        let changed = slot.texture != texture;
        slot.texture = texture;
        Ok(changed)
    }

    /// Set a transform slot (WORLD / VIEW / PROJECTION / TEXTURE0).
    pub fn set_transform(&mut self, which: u32, matrix: Mat4) -> Result<bool> {
        let slot = match which {
            transform_kind::WORLD => &mut self.world,
            transform_kind::VIEW => &mut self.view,
            transform_kind::PROJECTION => &mut self.projection,
            transform_kind::TEXTURE0 => &mut self.texture0,
            _ => {
                return Err(NexError::Unsupported(
                    "D3D9 transform: only WORLD, VIEW, PROJECTION and TEXTURE0 are tracked (TEXTURE1+ have no sampling stage here)",
                ));
            }
        };
        let changed = *slot != matrix;
        *slot = matrix;
        Ok(changed)
    }

    /// Set the material. Only the default white diffuse with transparent
    /// emissive is honourable: the CPU lit shaders take their base colour
    /// from vertices, so a custom diffuse would be silently ignored —
    /// hence an explicit diagnostic instead.
    pub fn set_material(&mut self, diffuse: Rgba8, emissive: Rgba8) -> Result<bool> {
        if diffuse != Rgba8::WHITE || emissive.a != 0 {
            return Err(NexError::Unsupported(
                "D3D9 material: only the default white diffuse / transparent emissive material is supported; bake colour into vertices instead",
            ));
        }
        let changed = self.material_diffuse != diffuse || self.material_emissive != emissive;
        self.material_diffuse = diffuse;
        self.material_emissive = emissive;
        Ok(changed)
    }

    /// Bake the WORLD matrix into vertex positions (and the upper 3x3 into
    /// normals). A no-op for the identity world matrix.
    pub fn apply_world(&self, vertices: &mut [Vertex]) {
        if self.world == Mat4::IDENTITY {
            return;
        }
        for vertex in vertices {
            vertex.position = self.world.transform_point(vertex.position);
            let n = self.world.transform_vec4(Vec4::new(
                vertex.normal.x,
                vertex.normal.y,
                vertex.normal.z,
                0.0,
            ));
            let len = (n.x * n.x + n.y * n.y + n.z * n.z).sqrt();
            if len > 1e-8 {
                vertex.normal = Vec3::new(n.x / len, n.y / len, n.z / len);
            }
        }
    }

    /// Bake the TEXTURE0 matrix into UV coordinates (identity = no-op).
    pub fn apply_texture_transform(&self, vertices: &mut [Vertex]) {
        if self.texture0 == Mat4::IDENTITY {
            return;
        }
        for vertex in vertices {
            let p = self
                .texture0
                .transform_point(Vec3::new(vertex.uv.x, vertex.uv.y, 0.0));
            vertex.uv = gfx_core::Vec2::new(p.x, p.y);
        }
    }

    /// Field names that differ from `other`, in fixed order.
    #[must_use]
    pub fn snapshot_diff(&self, other: &Self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.render_states != other.render_states {
            names.push("render_states");
        }
        if self.stages != other.stages {
            names.push("texture_stages");
        }
        if self.world != other.world {
            names.push("world");
        }
        if self.view != other.view {
            names.push("view");
        }
        if self.projection != other.projection {
            names.push("projection");
        }
        if self.texture0 != other.texture0 {
            names.push("texture0");
        }
        if self.material_diffuse != other.material_diffuse
            || self.material_emissive != other.material_emissive
        {
            names.push("material");
        }
        names
    }
}

/// Validate one render-state assignment against a fresh default state
/// (the stateless free-translator rule).
pub fn validate_render_state(state: u32, value: u32) -> Result<()> {
    D3d9State::new().validate_render_state_value(state, value)
}

fn matrix_from_words(args: &[u32], start: usize) -> Result<Mat4> {
    let mut cols = [Vec4::ZERO; 4];
    for (c, col) in cols.iter_mut().enumerate() {
        let mut values = [0.0f32; 4];
        for (i, slot) in values.iter_mut().enumerate() {
            let bits = *args.get(start + c * 4 + i).ok_or(NexError::InvalidConfig(
                "D3D9 transform: matrix must carry 16 finite words",
            ))?;
            let value = f32::from_bits(bits);
            if !value.is_finite() {
                return Err(NexError::InvalidConfig(
                    "D3D9 transform: matrix words must be finite",
                ));
            }
            *slot = value;
        }
        *col = Vec4::new(values[0], values[1], values[2], values[3]);
    }
    Ok(Mat4::from_cols(cols[0], cols[1], cols[2], cols[3]))
}

/// Apply a stateful D3D9 draw's fixed-function baking: custom
/// VIEW/PROJECTION is a loud error, WORLD/TEXTURE0 are baked in, and a
/// stage-0 texture binding fills an absent draw texture.
fn prepare_d3d9_draw(
    state: &D3d9State,
    vertices: &mut Vec<Vertex>,
    texture: &mut Option<u64>,
) -> Result<()> {
    if state.has_custom_view_projection() {
        return Err(NexError::Unsupported(
            "D3D9 transform: non-identity VIEW/PROJECTION cannot be honoured by the CPU camera; use GraphicsDevice::set_camera for the view/projection instead",
        ));
    }
    if texture.is_none() {
        *texture = state.stage_texture(0);
    }
    state.apply_world(vertices);
    state.apply_texture_transform(vertices);
    Ok(())
}

/// Translate one D3D9 command token into an optional [`D3DCommand`].
/// Stateless: see the module docs for what that means per token.
pub fn translate(op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
    match op {
        OP_CLEAR => d3d_common::clear(args).map(Some),
        OP_DRAW_PRIMITIVE => d3d_common::draw(args, false).map(Some),
        OP_DRAW_INDEXED => d3d_common::draw(args, true).map(Some),
        OP_DRAW_TRANSFORMED => d3d_common::transformed_draw(args).map(Some),
        OP_DRAW_LIT => {
            let mut command = d3d_common::draw(args, true)?;
            let D3DCommand::DrawTriangles {
                material, texture, ..
            } = &mut command
            else {
                return Err(NexError::InvalidConfig(
                    "D3D9 lit draw: internal decode mismatch",
                ));
            };
            let textured = texture.is_some();
            *material = D3d9State::new().lit_material_key(textured);
            Ok(Some(command))
        }
        OP_PRESENT => Ok(Some(D3DCommand::Present)),
        OP_SET_RENDER_TARGET => d3d_common::state_render_target_command(args).map(Some),
        OP_SET_TEXTURE => d3d_common::state_texture_command(args).map(Some),
        OP_SET_VIEWPORT => d3d_common::state_viewport(args).map(Some),
        OP_SET_SCISSOR => d3d_common::state_scissor(args).map(Some),
        OP_SET_BLEND => d3d_common::state_blend(args).map(Some),
        OP_SET_DEPTH_STENCIL => d3d_common::state_depth_stencil(args).map(Some),
        OP_SET_RASTERIZER => d3d_common::state_rasterizer(args).map(Some),
        OP_SET_SAMPLER => d3d_common::state_sampler(args).map(Some),
        OP_SET_SHADER => d3d_common::state_shader(args).map(Some),
        OP_SET_VERTEX_BUFFER => d3d_common::state_vertex_buffer(args).map(Some),
        OP_SET_INDEX_BUFFER => d3d_common::state_index_buffer(args).map(Some),
        OP_CLEAR_DEPTH => d3d_common::clear_depth_command(args).map(Some),
        OP_SET_RENDER_STATE => {
            let state_id = d3d_common::word(args, 0, "D3D9 render state: missing state id")?;
            let value = d3d_common::word(args, 1, "D3D9 render state: missing value")?;
            let mut probe = D3d9State::new();
            let (_changed, folded) = probe.set_render_state(state_id, value)?;
            Ok(folded.map(D3DCommand::SetState))
        }
        OP_SET_TEXTURE_STAGE_STATE => {
            let stage = d3d_common::word(args, 0, "D3D9 texture stage state: missing stage")?;
            let state_id = d3d_common::word(args, 1, "D3D9 texture stage state: missing state id")?;
            let value = d3d_common::word(args, 2, "D3D9 texture stage state: missing value")?;
            D3d9State::new().set_texture_stage_state(stage, state_id, value)?;
            Ok(None)
        }
        OP_SET_TRANSFORM => {
            let which = d3d_common::word(args, 0, "D3D9 transform: missing transform slot")?;
            let matrix = matrix_from_words(args, 1)?;
            D3d9State::new().set_transform(which, matrix)?;
            Ok(None)
        }
        OP_SET_MATERIAL => {
            let diffuse = Rgba8::from_u32(d3d_common::word(
                args,
                0,
                "D3D9 material: missing diffuse word",
            )?);
            let emissive = Rgba8::from_u32(d3d_common::word(
                args,
                1,
                "D3D9 material: missing emissive word",
            )?);
            D3d9State::new().set_material(diffuse, emissive)?;
            Ok(None)
        }
        OP_SET_LIGHT => Err(NexError::Unsupported(
            "D3D9 lights (SetLight/LightEnable) are not supported: lit draws use the engine's single fixed directional light",
        )),
        OP_BEGIN_SCENE => Err(NexError::Unsupported(
            "D3D9 BeginScene has no effect in the CPU renderer",
        )),
        OP_STRETCH_RECT => Err(NexError::Unsupported(
            "D3D9 StretchRect blits are not supported by the CPU backend",
        )),
        _ => Err(NexError::Unsupported("D3D9: unknown command token")),
    }
}

/// Stateful D3D9 translator: owns a [`D3d9State`], bakes transforms into
/// draws, derives lit material keys, folds scalar render states into
/// WP3.1 `SetState` commands, and records a [`TraceEvent`] trail for the
/// events the device itself does not see (see module docs).
#[derive(Clone, Debug)]
pub struct D3d9Translator {
    state: D3d9State,
    trace: Vec<TraceEvent>,
}

impl Default for D3d9Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d9Translator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: D3d9State::new(),
            trace: Vec::new(),
        }
    }

    #[must_use]
    pub const fn state(&self) -> &D3d9State {
        &self.state
    }

    /// Translator-side trace events (state changes consumed here, lit
    /// material derivations). Import with `GraphicsDevice::record_external_trace`.
    #[must_use]
    pub fn trace(&self) -> &[TraceEvent] {
        &self.trace
    }

    pub fn clear_trace(&mut self) {
        self.trace.clear();
    }

    fn push_trace(&mut self, kind: TraceEventKind, detail: String) {
        let seq = self.trace.len() as u64;
        self.trace.push(TraceEvent {
            seq,
            frame: 0,
            kind,
            detail,
        });
    }

    fn baked_draw(&self, mut command: D3DCommand) -> Result<D3DCommand> {
        let D3DCommand::DrawTriangles {
            vertices, texture, ..
        } = &mut command
        else {
            return Ok(command);
        };
        prepare_d3d9_draw(&self.state, vertices, texture)?;
        Ok(command)
    }

    /// Translate one token against the current state.
    pub fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        match op {
            OP_CLEAR | OP_PRESENT => translate(op, args),
            OP_DRAW_PRIMITIVE | OP_DRAW_INDEXED => {
                let command = d3d_common::draw(args, op == OP_DRAW_INDEXED)?;
                Ok(Some(self.baked_draw(command)?))
            }
            OP_DRAW_LIT => {
                let command = d3d_common::draw(args, true)?;
                let mut command = self.baked_draw(command)?;
                let D3DCommand::DrawTriangles {
                    material, texture, ..
                } = &mut command
                else {
                    return Err(NexError::InvalidConfig(
                        "D3D9 lit draw: internal decode mismatch",
                    ));
                };
                let textured = texture.is_some();
                *material = self.state.lit_material_key(textured);
                let key = *material;
                self.push_trace(
                    TraceEventKind::Shader,
                    format!("d3d9 lit material {key:#010x} textured={textured}"),
                );
                Ok(Some(command))
            }
            OP_DRAW_TRANSFORMED => d3d_common::transformed_draw(args).map(Some),
            OP_SET_RENDER_TARGET => {
                let slot = d3d_common::word(args, 0, "D3D9 set-render-target: missing slot word")?;
                if slot != 0 {
                    return Err(NexError::Unsupported(
                        "D3D9 SetRenderTarget: only slot 0 (the default surface target) is supported; additional MRT slots have no CPU target",
                    ));
                }
                Ok(None)
            }
            OP_SET_TEXTURE => {
                d3d_common::state_texture(args)?;
                let raw = d3d_common::texture_words(args[0], args[1]);
                let changed = self.state.set_stage_texture(0, raw)?;
                if changed {
                    self.push_trace(
                        TraceEventKind::StateChange,
                        format!("d3d9 stage0 texture {raw:?}"),
                    );
                }
                Ok(Some(D3DCommand::SetState(StateUpdate::Texture {
                    slot: 0,
                    texture: raw,
                })))
            }
            OP_SET_RENDER_STATE => {
                let state_id = d3d_common::word(args, 0, "D3D9 render state: missing state id")?;
                let value = d3d_common::word(args, 1, "D3D9 render state: missing value")?;
                let (changed, folded) = self.state.set_render_state(state_id, value)?;
                if changed && folded.is_none() {
                    self.push_trace(
                        TraceEventKind::StateChange,
                        format!("d3d9 render state {state_id}={value}"),
                    );
                }
                Ok(folded.map(D3DCommand::SetState))
            }
            OP_SET_TEXTURE_STAGE_STATE => {
                let stage = d3d_common::word(args, 0, "D3D9 texture stage state: missing stage")?;
                let state_id =
                    d3d_common::word(args, 1, "D3D9 texture stage state: missing state id")?;
                let value = d3d_common::word(args, 2, "D3D9 texture stage state: missing value")?;
                if self.state.set_texture_stage_state(stage, state_id, value)? {
                    self.push_trace(
                        TraceEventKind::StateChange,
                        format!("d3d9 stage {stage} state {state_id}={value}"),
                    );
                }
                Ok(None)
            }
            OP_SET_TRANSFORM => {
                let which = d3d_common::word(args, 0, "D3D9 transform: missing transform slot")?;
                let matrix = matrix_from_words(args, 1)?;
                if self.state.set_transform(which, matrix)? {
                    self.push_trace(
                        TraceEventKind::StateChange,
                        format!("d3d9 transform {which} changed"),
                    );
                }
                Ok(None)
            }
            OP_SET_MATERIAL => {
                let diffuse = Rgba8::from_u32(d3d_common::word(
                    args,
                    0,
                    "D3D9 material: missing diffuse word",
                )?);
                let emissive = Rgba8::from_u32(d3d_common::word(
                    args,
                    1,
                    "D3D9 material: missing emissive word",
                )?);
                if self.state.set_material(diffuse, emissive)? {
                    self.push_trace(
                        TraceEventKind::Shader,
                        format!("d3d9 material diffuse={diffuse:?} emissive={emissive:?}"),
                    );
                }
                Ok(None)
            }
            _ => translate(op, args),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_core::Rgba8;
    use gfx_shade::Variant;

    fn draw_args(indexed: bool) -> Vec<u32> {
        let mut args = vec![3u32, 0, 0, 0];
        if indexed {
            args.push(3);
        }
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        if indexed {
            args.extend([0, 1, 2]);
        }
        args
    }

    #[test]
    fn clear_and_present() {
        assert_eq!(
            translate(OP_CLEAR, &[Rgba8::rgb(1, 2, 3).to_u32()]).unwrap(),
            Some(D3DCommand::Clear {
                color: Rgba8::rgb(1, 2, 3)
            })
        );
        assert_eq!(
            translate(OP_PRESENT, &[]).unwrap(),
            Some(D3DCommand::Present)
        );
    }

    #[test]
    fn state_tokens_decode_into_set_state() {
        use crate::device_state::{Scissor, StateUpdate, Viewport};
        use gfx_core::Rect;

        assert!(matches!(
            translate(OP_SET_RENDER_TARGET, &[0]).unwrap(),
            Some(D3DCommand::SetState(StateUpdate::RenderTargets(_)))
        ));
        assert!(matches!(
            translate(OP_SET_TEXTURE, &[3, 0]).unwrap(),
            Some(D3DCommand::SetState(StateUpdate::Texture {
                slot: 0,
                texture: Some(3)
            }))
        ));
        assert!(translate(OP_SET_TEXTURE, &[3]).is_err());
        assert!(translate(OP_SET_RENDER_TARGET, &[]).is_err());

        let viewport = translate(
            OP_SET_VIEWPORT,
            &[0, 0, 32, 24, 0.0f32.to_bits(), 1.0f32.to_bits()],
        )
        .unwrap();
        assert!(matches!(
            viewport,
            Some(D3DCommand::SetState(StateUpdate::Viewports(ref v)))
                if v.as_slice() == [Viewport::new(Rect::new(0, 0, 32, 24), 0.0, 1.0)]
        ));
        assert!(matches!(
            translate(OP_SET_SCISSOR, &[1, 4, 4, 8, 8]).unwrap(),
            Some(D3DCommand::SetState(StateUpdate::Scissors(ref s)))
                if s.as_slice() == [Scissor::new(true, Rect::new(4, 4, 8, 8))]
        ));
        assert!(matches!(
            translate(OP_CLEAR_DEPTH, &[0.5f32.to_bits(), 0, 1]).unwrap(),
            Some(D3DCommand::ClearDepth { depth }) if depth == 0.5
        ));
        assert!(matches!(
            translate(OP_CLEAR_DEPTH, &[0.5f32.to_bits(), 0, 2]),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn draw_tokens_produce_geometry() {
        let mut args = vec![3u32, 0, 0, 0];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        assert!(matches!(
            translate(OP_DRAW_PRIMITIVE, &args).unwrap(),
            Some(D3DCommand::DrawTriangles { .. })
        ));
        args.insert(4, 3);
        args.extend([0, 1, 2]);
        assert!(matches!(
            translate(OP_DRAW_INDEXED, &args).unwrap(),
            Some(D3DCommand::DrawTriangles { .. })
        ));
    }

    #[test]
    fn unsupported_tokens_fail_loudly() {
        assert!(matches!(
            translate(OP_BEGIN_SCENE, &[]),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            translate(OP_STRETCH_RECT, &[]),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            translate(0xDEAD_BEEF, &[]),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn render_state_defaults_match_d3d9() {
        let state = D3d9State::new();
        assert_eq!(state.get_render_state(render_state::ZENABLE), 1);
        assert_eq!(state.get_render_state(render_state::ZWRITEENABLE), 1);
        assert_eq!(state.get_render_state(render_state::FILLMODE), 3);
        assert_eq!(state.get_render_state(render_state::SHADEMODE), 2);
        assert_eq!(state.get_render_state(render_state::CULLMODE), 3);
        assert_eq!(state.get_render_state(render_state::SRCBLEND), 2);
        assert_eq!(state.get_render_state(render_state::DESTBLEND), 1);
        assert_eq!(state.get_render_state(render_state::LIGHTING), 1);
        assert_eq!(state.get_render_state(render_state::ALPHABLENDENABLE), 0);
        assert!(state.lighting_enabled());
        assert_eq!(state.vertex_path(false), VertexPath::UntransformedLit);
        assert_eq!(state.vertex_path(true), VertexPath::Transformed);
    }

    #[test]
    fn render_state_validation_rejects_unhonourable_values() {
        let mut state = D3d9State::new();
        // Depth off / wrong func / wireframe / flat / fog / alphatest.
        for (id, value) in [
            (render_state::ZENABLE, 0),
            (render_state::ZENABLE, 2),
            (render_state::ZWRITEENABLE, 0),
            (render_state::ZFUNC, 5),
            (render_state::FILLMODE, 2),
            (render_state::SHADEMODE, 1),
            (render_state::FOGENABLE, 1),
            (render_state::ALPHATESTENABLE, 1),
            (render_state::SCISSORTESTENABLE, 1),
            (render_state::STENCILENABLE, 1),
            (9999, 1),
        ] {
            assert!(
                matches!(
                    state.set_render_state(id, value),
                    Err(NexError::Unsupported(_))
                ),
                "state {id}={value} must be rejected"
            );
            assert_eq!(
                state.get_render_state(id),
                D3d9State::default_render_state(id),
                "rejected state {id} must not be recorded"
            );
        }
        // Blend enable requires SrcAlpha/InvSrcAlpha (5/6).
        assert!(
            state
                .set_render_state(render_state::ALPHABLENDENABLE, 1)
                .is_err()
        );
        state.set_render_state(render_state::SRCBLEND, 5).unwrap();
        state.set_render_state(render_state::DESTBLEND, 6).unwrap();
        let (changed, folded) = state
            .set_render_state(render_state::ALPHABLENDENABLE, 1)
            .unwrap();
        assert!(changed);
        assert!(matches!(folded, Some(StateUpdate::Blend(_))));
        // Lighting off is record-only.
        let (changed, folded) = state.set_render_state(render_state::LIGHTING, 0).unwrap();
        assert!(changed && folded.is_none());
        assert!(!state.lighting_enabled());
    }

    #[test]
    fn cull_state_folds_into_rasterizer_update() {
        let mut translator = D3d9Translator::new();
        let cmd = translator
            .translate(OP_SET_RENDER_STATE, &[render_state::CULLMODE, 2])
            .unwrap()
            .expect("cull folds to a rasterizer update");
        let D3DCommand::SetState(StateUpdate::Rasterizer(raster)) = cmd else {
            panic!("expected rasterizer update, got {cmd:?}");
        };
        assert_eq!(raster.cull_mode, CullMode::Front);
    }

    #[test]
    fn texture_stage_rules() {
        let mut state = D3d9State::new();
        assert_eq!(state.stage_state(0).unwrap().color_op, texture_op::MODULATE);
        assert!(
            state
                .set_texture_stage_state(0, texture_stage_state::COLOROP, texture_op::MODULATE)
                .unwrap_or(false)
                == false
        );
        assert!(
            state
                .set_texture_stage_state(0, texture_stage_state::COLOROP, texture_op::DISABLE)
                .unwrap()
        );
        assert!(matches!(
            state.set_texture_stage_state(0, texture_stage_state::COLOROP, 5),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            state.set_texture_stage_state(1, texture_stage_state::COLOROP, texture_op::MODULATE),
            Err(NexError::Unsupported(_))
        ));
        assert!(
            state
                .set_texture_stage_state(2, texture_stage_state::COLOROP, texture_op::DISABLE)
                .is_ok()
        );
        assert!(
            state
                .set_texture_stage_state(0, texture_stage_state::ADDRESSU, 5)
                .is_err()
        );
        assert!(
            state
                .set_texture_stage_state(0, texture_stage_state::MAGFILTER, 1)
                .is_err()
        );
    }

    #[test]
    fn lit_material_key_follows_lighting_and_specular() {
        let mut state = D3d9State::new();
        assert_eq!(
            MaterialKey(state.lit_material_key(false)).variant(),
            Variant::Lit1
        );
        assert_eq!(
            MaterialKey(state.lit_material_key(true)).variant(),
            Variant::Lit1Tex
        );
        state
            .set_render_state(render_state::SPECULARENABLE, 1)
            .unwrap();
        assert_eq!(
            MaterialKey(state.lit_material_key(true)).variant(),
            Variant::Lit1SpecTex
        );
        state.set_render_state(render_state::LIGHTING, 0).unwrap();
        assert_eq!(
            MaterialKey(state.lit_material_key(true)).variant(),
            Variant::UnlitTex
        );
        // Free lit draw uses the default (lit) state.
        let Some(D3DCommand::DrawTriangles { material, .. }) =
            translate(OP_DRAW_LIT, &draw_args(true)).unwrap()
        else {
            panic!("expected lit draw");
        };
        assert_eq!(MaterialKey(material).variant(), Variant::Lit1);
    }

    #[test]
    fn world_transform_bakes_into_stateful_draws() {
        let mut translator = D3d9Translator::new();
        // WORLD = translation(+1, 0, 0): column-major translation matrix.
        let mut words = vec![transform_kind::WORLD];
        let matrix = Mat4::translation(Vec3::new(1.0, 0.0, 0.0));
        for col in matrix.cols {
            words.extend([
                col.x.to_bits(),
                col.y.to_bits(),
                col.z.to_bits(),
                col.w.to_bits(),
            ]);
        }
        translator.translate(OP_SET_TRANSFORM, &words).unwrap();
        let cmd = translator
            .translate(OP_DRAW_PRIMITIVE, &draw_args(false))
            .unwrap()
            .expect("draw");
        let D3DCommand::DrawTriangles { vertices, .. } = cmd else {
            panic!("expected triangles");
        };
        assert_eq!(vertices[0].position.x, 1.0);

        // Custom VIEW is rejected at draw time.
        let mut view_words = vec![transform_kind::VIEW];
        let view = Mat4::translation(Vec3::new(0.0, 5.0, 0.0));
        for col in view.cols {
            view_words.extend([
                col.x.to_bits(),
                col.y.to_bits(),
                col.z.to_bits(),
                col.w.to_bits(),
            ]);
        }
        translator.translate(OP_SET_TRANSFORM, &view_words).unwrap();
        assert!(matches!(
            translator.translate(OP_DRAW_PRIMITIVE, &draw_args(false)),
            Err(NexError::Unsupported(_))
        ));
    }

    #[test]
    fn transformed_and_material_tokens() {
        let mut args = vec![3u32, 0, 0, 0];
        for _ in 0..3 {
            args.extend([
                4.0f32.to_bits(),
                4.0f32.to_bits(),
                1.0f32.to_bits(),
                0.0f32.to_bits(),
                0.0f32.to_bits(),
                Rgba8::WHITE.to_u32(),
            ]);
        }
        assert!(matches!(
            translate(OP_DRAW_TRANSFORMED, &args).unwrap(),
            Some(D3DCommand::DrawTransformed { .. })
        ));
        assert!(matches!(
            translate(OP_SET_LIGHT, &[0]),
            Err(NexError::Unsupported(_))
        ));
        assert!(
            translate(OP_SET_MATERIAL, &[Rgba8::WHITE.to_u32(), 0])
                .unwrap()
                .is_none()
        );
        assert!(translate(OP_SET_MATERIAL, &[Rgba8::RED.to_u32(), 0]).is_err());
        let mut tr = D3d9Translator::new();
        assert!(
            tr.translate(OP_SET_RENDER_TARGET, &[1])
                .unwrap_err()
                .to_string()
                .contains("slot 0")
        );
        // Record-only state change lands in the translator trace.
        tr.translate(OP_SET_RENDER_STATE, &[render_state::LIGHTING, 0])
            .unwrap();
        assert_eq!(tr.trace().len(), 1);
        assert_eq!(tr.trace()[0].kind, TraceEventKind::StateChange);
    }
}
