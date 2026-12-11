//! D3D10 command-token translation (WP3.4).
//!
//! Two layers share the token numbers below:
//!
//! * [`translate`] — the stateless legacy function. Existing tokens keep
//!   their historical behaviour (`Ok(None)` for validated state tokens).
//!   The WP3.4 state tokens return `Ok(Some(D3DCommand::SetState(..)))`
//!   for the parts that map onto the WP3.1 [`crate::device_state`] model
//!   (blend / depth-stencil / rasterizer / sampler / viewport / scissor /
//!   input layout / shader / shader-resource), and `Ok(None)` for
//!   translator-local metadata (topology, vertex/index buffer bindings,
//!   render-target slots, resource-update validation).
//! * [`D3d10Translator`] — the stateful translator. It owns a
//!   [`DeviceState`], applies every state token to it (redundant binds are
//!   no-ops and emit nothing), records buffer/topology/resource metadata,
//!   validates draws against the bound layout and buffers, and records a
//!   [`crate::trace`] trail.
//!
//! Input layouts decode semantics + DXGI formats with `APPEND` resolution
//! into [`crate::d3d_common::InputLayout`] and bridge to the interleaved
//! [`crate::buffers::VertexLayout`] decoder. Resource updates validate
//! subresource/box/pitch/source-size against descriptors registered with
//! [`D3d10Translator::register_resource`]; texel payloads are submitted
//! through `GraphicsDevice::update_texture` (guest pointers do not exist
//! in the token stream).
//!
//! Unsupported, always explicitly: instanced draws, stream output,
//! compute, UAVs (D3D11+), and every non-triangle-list topology. See
//! [`crate::coverage`] (D3D10 table) for the full list.

use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::buffers::IndexFormat;
use crate::d3d_common::{ResourceDesc, Topology};
use crate::device_state::{DeviceState, Scissor, ShaderState, StateUpdate};
use crate::trace::{TraceEvent, TraceEventKind};
use crate::{GraphicsApi, d3d_common};

pub const OP_CLEAR: u32 = 0x0A01;
pub const OP_DRAW_PRIMITIVE: u32 = 0x0A02;
pub const OP_DRAW_INDEXED: u32 = 0x0A03;
pub const OP_PRESENT: u32 = 0x0A04;
pub const OP_SET_RENDER_TARGET: u32 = 0x0A05;
pub const OP_SET_TEXTURE: u32 = 0x0A06;
/// Recognised but unsupported: instancing needs per-instance data we do not map.
pub const OP_DRAW_INSTANCED: u32 = 0x0A07;
/// Recognised but unsupported: stream output writes back to guest buffers.
pub const OP_SET_STREAM_OUTPUT: u32 = 0x0A08;
/// `SetInputLayout`: `[count, (semantic, index, format, slot, offset, class|step<<8) * count]`.
pub const OP_SET_INPUT_LAYOUT: u32 = 0x0A09;
/// `IASetPrimitiveTopology`: `[topology_code]` (4 = triangle list).
pub const OP_SET_TOPOLOGY: u32 = 0x0A0A;
/// `IASetVertexBuffers`: `[slot, raw_lo, raw_hi, stride, offset]`.
pub const OP_SET_VERTEX_BUFFER: u32 = 0x0A0B;
/// `IASetIndexBuffer`: `[raw_lo, raw_hi, format(0=u16, 1=u32), offset]`.
pub const OP_SET_INDEX_BUFFER: u32 = 0x0A0C;
/// `RSSetViewports`: `[x, y, w, h, min_depth_bits, max_depth_bits]`.
pub const OP_SET_VIEWPORT: u32 = 0x0A0D;
/// `RSSetScissorRects`: `[x, y, w, h]`.
pub const OP_SET_SCISSOR: u32 = 0x0A0E;
/// `OMSetBlendState`: 9 words (see `d3d_common::decode_blend_words`).
pub const OP_SET_BLEND_STATE: u32 = 0x0A0F;
/// `OMSetDepthStencilState`: 14 words (see `d3d_common::decode_depth_words`).
pub const OP_SET_DEPTH_STENCIL_STATE: u32 = 0x0A10;
/// `RSSetState`: 10 words (see `d3d_common::decode_raster_words`).
pub const OP_SET_RASTERIZER_STATE: u32 = 0x0A11;
/// VS/PS sampler bind: 10 words (see `d3d_common::decode_sampler_words`).
pub const OP_SET_SAMPLER_STATE: u32 = 0x0A12;
/// `PSSetShaderResources`: `[slot, raw_lo, raw_hi]`.
pub const OP_SET_SHADER_RESOURCE: u32 = 0x0A13;
/// `PSSetShader`: `[material_key]`.
pub const OP_SET_PIXEL_SHADER: u32 = 0x0A14;
/// `VSSetShader`: `[material_key]`.
pub const OP_SET_VERTEX_SHADER: u32 = 0x0A15;
/// `UpdateSubresource` metadata: 12 words (see `d3d_common::ResourceUpdate`).
pub const OP_UPDATE_RESOURCE: u32 = 0x0A16;
/// `OMSetRenderTargets`: `[rt_lo, rt_hi, ds_lo, ds_hi]` (0 pair = unbound).
pub const OP_SET_RENDER_TARGETS: u32 = 0x0A17;

pub const CLEAR: u32 = OP_CLEAR;
pub const DRAW_PRIMITIVE: u32 = OP_DRAW_PRIMITIVE;
pub const DRAW_INDEXED: u32 = OP_DRAW_INDEXED;
pub const PRESENT: u32 = OP_PRESENT;
pub const SET_RENDER_TARGET: u32 = OP_SET_RENDER_TARGET;
pub const SET_TEXTURE: u32 = OP_SET_TEXTURE;
pub const SET_INPUT_LAYOUT: u32 = OP_SET_INPUT_LAYOUT;
pub const SET_TOPOLOGY: u32 = OP_SET_TOPOLOGY;
pub const SET_VERTEX_BUFFER: u32 = OP_SET_VERTEX_BUFFER;
pub const SET_INDEX_BUFFER: u32 = OP_SET_INDEX_BUFFER;
pub const SET_VIEWPORT: u32 = OP_SET_VIEWPORT;
pub const SET_SCISSOR: u32 = OP_SET_SCISSOR;
pub const UPDATE_RESOURCE: u32 = OP_UPDATE_RESOURCE;

fn raw_words(args: &[u32], lo_index: usize, what: &'static str) -> Result<Option<u64>> {
    let lo = d3d_common::word(args, lo_index, what)?;
    let hi = d3d_common::word(args, lo_index + 1, what)?;
    Ok(d3d_common::texture_words(lo, hi))
}

/// Decode a vertex-buffer token into `(slot, raw, stride, offset)`.
pub(crate) fn decode_vertex_buffer_words(args: &[u32]) -> Result<(u32, Option<u64>, u32, u32)> {
    let slot = d3d_common::word(args, 0, "vertex buffer: missing slot")?;
    let raw = raw_words(args, 1, "vertex buffer: missing handle words")?;
    let stride = d3d_common::word(args, 3, "vertex buffer: missing stride")?;
    let offset = d3d_common::word(args, 4, "vertex buffer: missing offset")?;
    if raw.is_some() && stride == 0 {
        return Err(NexError::InvalidConfig(
            "vertex buffer: a bound buffer needs a non-zero stride",
        ));
    }
    Ok((slot, raw, stride, offset))
}

/// Decode an index-buffer token into `(raw, format, offset)`.
pub(crate) fn decode_index_buffer_words(args: &[u32]) -> Result<(Option<u64>, IndexFormat, u32)> {
    let raw = raw_words(args, 0, "index buffer: missing handle words")?;
    let format_token = d3d_common::word(args, 2, "index buffer: missing format")?;
    let format = IndexFormat::from_token(format_token).ok_or(NexError::InvalidConfig(
        "index buffer: format must be 0 (16-bit) or 1 (32-bit)",
    ))?;
    let offset = d3d_common::word(args, 3, "index buffer: missing offset")?;
    Ok((raw, format, offset))
}

/// Translate one D3D10 command token into an optional [`D3DCommand`]
/// (stateless; see module docs).
pub fn translate(op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
    match op {
        OP_CLEAR => d3d_common::clear(args).map(Some),
        OP_DRAW_PRIMITIVE => d3d_common::draw(args, false).map(Some),
        OP_DRAW_INDEXED => d3d_common::draw(args, true).map(Some),
        OP_PRESENT => Ok(Some(D3DCommand::Present)),
        OP_SET_RENDER_TARGET => d3d_common::state_render_target(args).map(|()| None),
        OP_SET_TEXTURE => d3d_common::state_texture(args).map(|()| None),
        OP_SET_INPUT_LAYOUT => {
            let layout = d3d_common::decode_input_layout_words(args)?;
            let vertex_layout = layout.to_vertex_layout(0)?;
            Ok(Some(D3DCommand::SetState(StateUpdate::VertexLayout(Some(
                vertex_layout,
            )))))
        }
        OP_SET_TOPOLOGY => {
            Topology::from_token(d3d_common::word(args, 0, "topology: missing code")?)?;
            Ok(None)
        }
        OP_SET_VERTEX_BUFFER => {
            decode_vertex_buffer_words(args)?;
            Ok(None)
        }
        OP_SET_INDEX_BUFFER => {
            decode_index_buffer_words(args)?;
            Ok(None)
        }
        OP_SET_VIEWPORT => {
            let viewport = d3d_common::decode_viewport_words(args, "viewport: truncated words")?;
            Ok(Some(D3DCommand::SetState(StateUpdate::Viewports(vec![
                viewport,
            ]))))
        }
        OP_SET_SCISSOR => {
            let rect = d3d_common::decode_scissor_words(args)?;
            Ok(Some(D3DCommand::SetState(StateUpdate::Scissors(vec![
                Scissor::new(true, rect),
            ]))))
        }
        OP_SET_BLEND_STATE => Ok(Some(D3DCommand::SetState(StateUpdate::Blend(
            d3d_common::decode_blend_words(args)?,
        )))),
        OP_SET_DEPTH_STENCIL_STATE => Ok(Some(D3DCommand::SetState(StateUpdate::DepthStencil(
            d3d_common::decode_depth_words(args)?,
        )))),
        OP_SET_RASTERIZER_STATE => Ok(Some(D3DCommand::SetState(StateUpdate::Rasterizer(
            d3d_common::decode_raster_words(args)?,
        )))),
        OP_SET_SAMPLER_STATE => {
            let (slot, sampler) = d3d_common::decode_sampler_words(args)?;
            Ok(Some(D3DCommand::SetState(StateUpdate::Sampler {
                slot,
                state: sampler,
            })))
        }
        OP_SET_SHADER_RESOURCE => {
            let slot = d3d_common::word(args, 0, "shader resource: missing slot")?;
            let raw = raw_words(args, 1, "shader resource: missing handle words")?;
            Ok(Some(D3DCommand::SetState(StateUpdate::Texture {
                slot,
                texture: raw,
            })))
        }
        OP_SET_PIXEL_SHADER | OP_SET_VERTEX_SHADER => {
            let key = d3d_common::word(args, 0, "shader: missing material key")? as u64;
            let shaders = if op == OP_SET_PIXEL_SHADER {
                ShaderState {
                    vertex_shader: None,
                    pixel_shader: Some(key),
                }
            } else {
                ShaderState {
                    vertex_shader: Some(key),
                    pixel_shader: None,
                }
            };
            Ok(Some(D3DCommand::SetState(StateUpdate::Shaders(shaders))))
        }
        OP_UPDATE_RESOURCE => {
            let update = d3d_common::decode_resource_update_words(args)?;
            if update.box_width == 0 || update.box_height == 0 || update.box_depth == 0 {
                return Err(NexError::InvalidConfig(
                    "resource update: box dimensions must be non-zero",
                ));
            }
            if update.src_row_pitch == 0 {
                return Err(NexError::InvalidConfig(
                    "resource update: row pitch is missing",
                ));
            }
            Ok(None)
        }
        OP_SET_RENDER_TARGETS => {
            raw_words(args, 0, "render targets: missing color handle words")?;
            raw_words(args, 2, "render targets: missing depth handle words")?;
            Ok(None)
        }
        OP_DRAW_INSTANCED => Err(NexError::Unsupported(
            "D3D10 instanced draws are not supported by the CPU renderer",
        )),
        OP_SET_STREAM_OUTPUT => Err(NexError::Unsupported(
            "D3D10 stream-output targets are not supported by the CPU renderer",
        )),
        _ => Err(NexError::Unsupported("D3D10: unknown command token")),
    }
}

/// Shared stateful-modern state held by both the D3D10 and D3D11
/// translators. Buffer bindings are translator-local metadata (see module
/// docs); everything else lives in the WP3.1 [`DeviceState`].
#[derive(Clone, Debug)]
pub(crate) struct ModernTranslatorCore {
    pub state: DeviceState,
    pub topology: Topology,
    pub input_layout: Option<d3d_common::InputLayout>,
    vertex_buffers: Vec<Option<(u64, u32, u32)>>,
    index_buffer: Option<(u64, IndexFormat, u32)>,
    resources: Vec<ResourceDesc>,
    render_targets: (Option<u64>, Option<u64>),
    pub trace: Vec<TraceEvent>,
}

impl ModernTranslatorCore {
    pub(crate) fn new(api: GraphicsApi, width: u32, height: u32) -> Self {
        Self {
            state: DeviceState::new(api, width, height),
            topology: Topology::TriangleList,
            input_layout: None,
            vertex_buffers: Vec::new(),
            index_buffer: None,
            resources: Vec::new(),
            render_targets: (None, None),
            trace: Vec::new(),
        }
    }

    pub(crate) fn push_trace(&mut self, kind: TraceEventKind, detail: String) {
        let seq = self.trace.len() as u64;
        self.trace.push(TraceEvent {
            seq,
            frame: 0,
            kind,
            detail,
        });
    }

    /// Apply an update to the owned `DeviceState`; on an effective change,
    /// trace it and return the device command to submit. Redundant binds
    /// emit nothing (WP3.5: no re-emission of unchanged state).
    pub(crate) fn apply_update(
        &mut self,
        update: StateUpdate,
        label: &str,
    ) -> Result<Option<D3DCommand>> {
        let is_shader = matches!(update, StateUpdate::Shaders(_));
        let flags = self.state.apply(update.clone())?;
        if flags.is_empty() {
            return Ok(None);
        }
        let kind = if is_shader {
            TraceEventKind::Shader
        } else {
            TraceEventKind::StateChange
        };
        self.push_trace(kind, format!("{label} dirty={}", flags.names().join(",")));
        Ok(Some(D3DCommand::SetState(update)))
    }

    pub(crate) fn register_resource(&mut self, desc: ResourceDesc) {
        if let Some(slot) = self.resources.iter_mut().find(|d| d.raw == desc.raw) {
            *slot = desc;
        } else {
            self.resources.push(desc);
        }
    }

    pub(crate) fn vertex_buffer(&self, slot: usize) -> Option<(u64, u32, u32)> {
        self.vertex_buffers.get(slot).copied().flatten()
    }

    pub(crate) fn set_vertex_buffer(
        &mut self,
        slot: u32,
        raw: Option<u64>,
        stride: u32,
        offset: u32,
    ) -> Result<bool> {
        let slot = slot as usize;
        if slot >= 16 {
            return Err(NexError::InvalidConfig(
                "vertex buffer: slot out of range (max 16 slots tracked)",
            ));
        }
        if self.vertex_buffers.len() <= slot {
            self.vertex_buffers.resize(slot + 1, None);
        }
        let value = raw.map(|raw| (raw, stride, offset));
        let changed = self.vertex_buffers[slot] != value;
        if changed {
            self.push_trace(
                TraceEventKind::Resource,
                format!("vertex-buffer slot {slot} raw={raw:?} stride={stride} offset={offset}"),
            );
            self.vertex_buffers[slot] = value;
        }
        Ok(changed)
    }

    #[allow(dead_code)]
    pub(crate) fn index_buffer(&self) -> Option<(u64, IndexFormat, u32)> {
        self.index_buffer
    }

    pub(crate) fn set_index_buffer(
        &mut self,
        raw: Option<u64>,
        format: IndexFormat,
        offset: u32,
    ) -> bool {
        let value = raw.map(|raw| (raw, format, offset));
        let changed = self.index_buffer != value;
        if changed {
            self.push_trace(
                TraceEventKind::Resource,
                format!("index-buffer raw={raw:?} format={format:?} offset={offset}"),
            );
            self.index_buffer = value;
        }
        changed
    }

    pub(crate) fn set_topology(&mut self, topology: Topology) -> bool {
        let changed = self.topology != topology;
        if changed {
            self.topology = topology;
            self.push_trace(
                TraceEventKind::StateChange,
                format!("topology {topology:?}"),
            );
        }
        changed
    }

    #[allow(dead_code)]
    pub(crate) fn render_targets(&self) -> (Option<u64>, Option<u64>) {
        self.render_targets
    }

    pub(crate) fn set_render_targets(&mut self, rt: Option<u64>, ds: Option<u64>) -> bool {
        let changed = self.render_targets != (rt, ds);
        if changed {
            self.render_targets = (rt, ds);
            self.push_trace(
                TraceEventKind::Resource,
                format!("render-targets rt={rt:?} ds={ds:?} (translator-recorded; device render targets are managed handles)"),
            );
        }
        changed
    }

    /// Validate a draw against the bound layout and local buffer bindings
    /// (including the slot-0 stride agreement the device model checks).
    pub(crate) fn validate_draw(&self, indexed: bool, count: u32) -> Result<d3d_common::DrawCall> {
        if let Some(layout) = &self.input_layout {
            if let Some((_, stride, _)) = self.vertex_buffer(0) {
                let expected = layout.stride(0);
                if expected != 0 && stride != expected {
                    return Err(NexError::InvalidConfig(
                        "draw: vertex-buffer slot 0 stride does not match the input layout stride",
                    ));
                }
            }
        }
        d3d_common::require_draw_bindings(
            self.state.vertex_layout.is_some(),
            self.index_buffer.is_some(),
            indexed,
            count,
            self.topology,
            0,
            0,
        )
    }

    /// Handle an update-resource token (metadata validation only).
    pub(crate) fn handle_update_resource(&mut self, args: &[u32]) -> Result<Option<D3DCommand>> {
        let update = d3d_common::decode_resource_update_words(args)?;
        let desc = self
            .resources
            .iter()
            .find(|d| d.raw == update.raw)
            .ok_or(NexError::InvalidConfig(
                "resource update: no descriptor registered for this handle (call register_resource first); payload upload goes through GraphicsDevice::update_texture",
            ))?;
        d3d_common::validate_resource_update(desc, &update)?;
        self.push_trace(
            TraceEventKind::Resource,
            format!(
                "update-resource raw={} subresource={} box={}x{}x{} at ({},{},{}) pitch={} src_bytes={}",
                update.raw,
                update.subresource,
                update.box_width,
                update.box_height,
                update.box_depth,
                update.dest_x,
                update.dest_y,
                update.dest_z,
                update.src_row_pitch,
                update.src_bytes
            ),
        );
        Ok(None)
    }

    /// Handle a set-input-layout token.
    pub(crate) fn handle_input_layout(&mut self, args: &[u32]) -> Result<Option<D3DCommand>> {
        let layout = d3d_common::decode_input_layout_words(args)?;
        let vertex_layout = layout.to_vertex_layout(0)?;
        self.input_layout = Some(layout);
        self.apply_update(
            StateUpdate::VertexLayout(Some(vertex_layout)),
            "input-layout",
        )
    }
}

/// Stateful D3D10 translator (see module docs).
#[derive(Clone, Debug)]
pub struct D3d10Translator {
    core: ModernTranslatorCore,
}

impl Default for D3d10Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d10Translator {
    /// Translator for an 800x600 surface; prefer
    /// [`Self::with_surface_size`] when the target size is known.
    #[must_use]
    pub fn new() -> Self {
        Self::with_surface_size(800, 600)
    }

    #[must_use]
    pub fn with_surface_size(width: u32, height: u32) -> Self {
        Self {
            core: ModernTranslatorCore::new(GraphicsApi::D3D10, width, height),
        }
    }

    #[must_use]
    pub const fn state(&self) -> &DeviceState {
        &self.core.state
    }

    /// Translator-side trace events (see [`ModernTranslatorCore`]).
    #[must_use]
    pub fn trace(&self) -> &[TraceEvent] {
        &self.core.trace
    }

    pub fn clear_trace(&mut self) {
        self.core.trace.clear();
    }

    /// Register a resource descriptor for `OP_UPDATE_RESOURCE` validation.
    pub fn register_resource(&mut self, desc: ResourceDesc) {
        self.core.register_resource(desc);
    }

    /// The input layout currently bound, if any.
    #[must_use]
    pub fn input_layout(&self) -> Option<&d3d_common::InputLayout> {
        self.core.input_layout.as_ref()
    }

    /// Translate one token against the current state.
    pub fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        match op {
            OP_CLEAR | OP_PRESENT => translate(op, args),
            OP_DRAW_PRIMITIVE => {
                let command = d3d_common::draw(args, false)?;
                let D3DCommand::DrawTriangles { vertices, .. } = &command else {
                    return Err(NexError::InvalidConfig(
                        "D3D10 draw: internal decode mismatch",
                    ));
                };
                self.core.validate_draw(false, vertices.len() as u32)?;
                Ok(Some(command))
            }
            OP_DRAW_INDEXED => {
                let command = d3d_common::draw(args, true)?;
                let D3DCommand::DrawTriangles { indices, .. } = &command else {
                    return Err(NexError::InvalidConfig(
                        "D3D10 draw: internal decode mismatch",
                    ));
                };
                self.core.validate_draw(true, indices.len() as u32)?;
                Ok(Some(command))
            }
            OP_SET_INPUT_LAYOUT => self.core.handle_input_layout(args),
            OP_SET_TOPOLOGY => {
                let topology =
                    Topology::from_token(d3d_common::word(args, 0, "topology: missing code")?)?;
                self.core.set_topology(topology);
                Ok(None)
            }
            OP_SET_VERTEX_BUFFER => {
                let (slot, raw, stride, offset) = decode_vertex_buffer_words(args)?;
                self.core.set_vertex_buffer(slot, raw, stride, offset)?;
                Ok(None)
            }
            OP_SET_INDEX_BUFFER => {
                let (raw, format, offset) = decode_index_buffer_words(args)?;
                self.core.set_index_buffer(raw, format, offset);
                Ok(None)
            }
            OP_SET_VIEWPORT => {
                let viewport =
                    d3d_common::decode_viewport_words(args, "viewport: truncated words")?;
                self.core
                    .apply_update(StateUpdate::Viewports(vec![viewport]), "viewport")
            }
            OP_SET_SCISSOR => {
                let rect = d3d_common::decode_scissor_words(args)?;
                self.core.apply_update(
                    StateUpdate::Scissors(vec![Scissor::new(true, rect)]),
                    "scissor",
                )
            }
            OP_SET_BLEND_STATE => self.core.apply_update(
                StateUpdate::Blend(d3d_common::decode_blend_words(args)?),
                "blend-state",
            ),
            OP_SET_DEPTH_STENCIL_STATE => self.core.apply_update(
                StateUpdate::DepthStencil(d3d_common::decode_depth_words(args)?),
                "depth-stencil-state",
            ),
            OP_SET_RASTERIZER_STATE => self.core.apply_update(
                StateUpdate::Rasterizer(d3d_common::decode_raster_words(args)?),
                "rasterizer-state",
            ),
            OP_SET_SAMPLER_STATE => {
                let (slot, sampler) = d3d_common::decode_sampler_words(args)?;
                self.core.apply_update(
                    StateUpdate::Sampler {
                        slot,
                        state: sampler,
                    },
                    "sampler-state",
                )
            }
            OP_SET_SHADER_RESOURCE | OP_SET_TEXTURE => {
                let (slot, raw) = if op == OP_SET_TEXTURE {
                    d3d_common::state_texture(args)?;
                    (0, d3d_common::texture_words(args[0], args[1]))
                } else {
                    let slot = d3d_common::word(args, 0, "shader resource: missing slot")?;
                    (
                        slot,
                        raw_words(args, 1, "shader resource: missing handle words")?,
                    )
                };
                self.core.apply_update(
                    StateUpdate::Texture { slot, texture: raw },
                    "shader-resource",
                )
            }
            OP_SET_PIXEL_SHADER | OP_SET_VERTEX_SHADER => {
                let key = d3d_common::word(args, 0, "shader: missing material key")? as u64;
                let mut shaders = self.core.state.shaders;
                if op == OP_SET_PIXEL_SHADER {
                    shaders.pixel_shader = Some(key);
                } else {
                    shaders.vertex_shader = Some(key);
                }
                self.core
                    .apply_update(StateUpdate::Shaders(shaders), "shader")
            }
            OP_UPDATE_RESOURCE => self.core.handle_update_resource(args),
            OP_SET_RENDER_TARGETS => {
                let rt = raw_words(args, 0, "render targets: missing color handle words")?;
                let ds = raw_words(args, 2, "render targets: missing depth handle words")?;
                self.core.set_render_targets(rt, ds);
                Ok(None)
            }
            OP_SET_RENDER_TARGET => {
                let slot = d3d_common::word(args, 0, "set-render-target: missing slot word")?;
                if slot != 0 {
                    return Err(NexError::Unsupported(
                        "D3D10 SetRenderTarget (legacy slot form): only slot 0 is supported; use OP_SET_RENDER_TARGETS for the full binding",
                    ));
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
    use crate::d3d_common::dxgi_code;
    use gfx_core::Rgba8;

    fn layout_words() -> Vec<u32> {
        vec![
            2,
            d3d_common::semantic_code::POSITION,
            0,
            dxgi_code::R32G32B32_FLOAT,
            0,
            0,
            0,
            d3d_common::semantic_code::TEXCOORD,
            0,
            dxgi_code::R32G32_FLOAT,
            0,
            d3d_common::APPEND_ALIGNED_ELEMENT,
            0,
        ]
    }

    fn bound_translator() -> D3d10Translator {
        let mut tr = D3d10Translator::with_surface_size(64, 64);
        tr.translate(OP_SET_INPUT_LAYOUT, &layout_words()).unwrap();
        // stride: POSITION float3 (12) + TEXCOORD float2 append (8) = 20.
        tr.translate(OP_SET_VERTEX_BUFFER, &[0, 42, 0, 20, 0])
            .unwrap();
        tr.translate(OP_SET_INDEX_BUFFER, &[43, 0, 1, 0]).unwrap();
        tr
    }

    fn draw_words() -> Vec<u32> {
        let mut args = vec![3u32, 0, 0, 0, 3];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        args.extend([0, 1, 2]);
        args
    }

    #[test]
    fn supports_clear_draws_and_state() {
        assert_eq!(
            translate(OP_CLEAR, &[Rgba8::WHITE.to_u32()]).unwrap(),
            Some(D3DCommand::Clear {
                color: Rgba8::WHITE
            })
        );
        assert_eq!(
            translate(OP_PRESENT, &[]).unwrap(),
            Some(D3DCommand::Present)
        );
        assert_eq!(translate(OP_SET_TEXTURE, &[1, 0]).unwrap(), None);
        let mut args = vec![3u32, 0, 0, 0];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        assert!(matches!(
            translate(OP_DRAW_PRIMITIVE, &args).unwrap(),
            Some(D3DCommand::DrawTriangles { .. })
        ));
    }

    #[test]
    fn rejects_unsupported_and_malformed_tokens() {
        assert!(matches!(
            translate(OP_DRAW_INSTANCED, &[]),
            Err(NexError::Unsupported(_))
        ));
        assert!(matches!(
            translate(0xABCD, &[]),
            Err(NexError::Unsupported(_))
        ));
        assert!(translate(OP_CLEAR, &[]).is_err());
    }

    #[test]
    fn stateful_draw_requires_layout_and_buffers() {
        let mut tr = D3d10Translator::with_surface_size(64, 64);
        assert!(
            tr.translate(OP_DRAW_INDEXED, &draw_words()).is_err(),
            "draw without layout must fail"
        );
        let mut tr = bound_translator();
        let cmd = tr.translate(OP_DRAW_INDEXED, &draw_words()).unwrap();
        assert!(matches!(cmd, Some(D3DCommand::DrawTriangles { .. })));
        // Stride mismatch is caught at draw time.
        tr.translate(OP_SET_VERTEX_BUFFER, &[0, 42, 0, 24, 0])
            .unwrap();
        assert!(tr.translate(OP_DRAW_INDEXED, &draw_words()).is_err());
    }

    #[test]
    fn state_changes_trace_and_redundant_binds_are_noops() {
        let mut tr = D3d10Translator::with_surface_size(64, 64);
        let blend = [0u32, 2, 1, 1, 2, 1, 1, 0x0F, 0];
        let first = tr.translate(OP_SET_BLEND_STATE, &blend).unwrap();
        assert!(matches!(first, Some(D3DCommand::SetState(_))));
        assert_eq!(tr.trace().len(), 1);
        let second = tr.translate(OP_SET_BLEND_STATE, &blend).unwrap();
        assert!(second.is_none(), "redundant bind emits nothing");
        assert_eq!(tr.trace().len(), 1);
        // Wireframe rasterizer is rejected by device-state validation.
        let wire = [2u32, 2, 0, 0, 0, 0, 1, 0, 0, 0];
        assert!(tr.translate(OP_SET_RASTERIZER_STATE, &wire).is_err());
        // Non-triangle topology is rejected.
        assert!(matches!(
            tr.translate(OP_SET_TOPOLOGY, &[2]),
            Err(NexError::Unsupported(_))
        ));
        let topo = tr.translate(OP_SET_TOPOLOGY, &[4]).unwrap();
        assert!(topo.is_none());
    }

    #[test]
    fn resource_update_validates_against_registered_descriptor() {
        let mut tr = D3d10Translator::with_surface_size(64, 64);
        let mut desc = ResourceDesc::texture_2d(7, 8, 8, dxgi_code::R8G8B8A8_UNORM);
        desc.mip_levels = 2;
        tr.register_resource(desc);
        // raw=7, sub=1 (4x4 mip), box 4x4x1, pitch 16, src 64 bytes.
        let words = [7u32, 0, 1, 0, 0, 0, 4, 4, 1, 16, 0, 64];
        assert!(tr.translate(OP_UPDATE_RESOURCE, &words).unwrap().is_none());
        assert_eq!(tr.trace()[0].kind, TraceEventKind::Resource);
        let too_wide = [7u32, 0, 1, 0, 0, 0, 5, 4, 1, 20, 0, 80];
        assert!(tr.translate(OP_UPDATE_RESOURCE, &too_wide).is_err());
        let unknown = [9u32, 0, 0, 0, 0, 0, 4, 4, 1, 16, 0, 64];
        assert!(tr.translate(OP_UPDATE_RESOURCE, &unknown).is_err());
    }

    #[test]
    fn shader_binding_traces_shader_events() {
        let mut tr = D3d10Translator::with_surface_size(64, 64);
        let cmd = tr.translate(OP_SET_PIXEL_SHADER, &[0x102]).unwrap();
        assert!(matches!(cmd, Some(D3DCommand::SetState(_))));
        assert_eq!(tr.trace()[0].kind, TraceEventKind::Shader);
        assert_eq!(tr.state().shaders.pixel_shader, Some(0x102));
        // Redundant shader bind is a no-op.
        assert!(
            tr.translate(OP_SET_PIXEL_SHADER, &[0x102])
                .unwrap()
                .is_none()
        );
    }
}
