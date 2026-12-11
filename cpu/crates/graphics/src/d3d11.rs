//! D3D11 command-token translation (WP3.4).
//!
//! Mirrors [`crate::d3d10`] (same state model, same token word formats,
//! D3D11 token numbers) with the D3D11-specific surface:
//!
//! * `ClearDepthStencil` and `SetUnorderedAccessViews` are recognised
//!   tokens that return explicit [`NexError::Unsupported`] diagnostics
//!   (no depth buffer / no UAV path on the CPU backend);
//! * `CopyResource` is likewise an explicit unsupported diagnostic —
//!   texel payloads move through `GraphicsDevice::update_texture`;
//! * independent blend is available in the device model but the token
//!   format binds one uniform blend descriptor to every target.
//!
//! The stateless [`translate`] and the stateful [`D3d11Translator`] follow
//! the same contract as D3D10 (see its module docs). See
//! [`crate::coverage`] (D3D11 table) for the full supported list.

use nexarch_common::{NexError, Result};

use crate::D3DCommand;
use crate::GraphicsApi;
use crate::d3d_common::{self, ResourceDesc, Topology};
use crate::d3d10::{ModernTranslatorCore, decode_index_buffer_words, decode_vertex_buffer_words};
use crate::device_state::{DeviceState, Scissor, ShaderState, StateUpdate};
use crate::trace::TraceEvent;

pub const OP_CLEAR: u32 = 0x0B01;
pub const OP_CLEAR_DEPTH_STENCIL: u32 = 0x0B02;
pub const OP_DRAW_PRIMITIVE: u32 = 0x0B03;
pub const OP_DRAW_INDEXED: u32 = 0x0B04;
pub const OP_PRESENT: u32 = 0x0B05;
pub const OP_SET_RENDER_TARGET: u32 = 0x0B06;
pub const OP_SET_TEXTURE: u32 = 0x0B07;
/// Recognised but unsupported: UAV writes have no CPU framebuffer equivalent.
pub const OP_SET_UAV: u32 = 0x0B08;
/// Recognised but unsupported: instanced draws are not mapped (see d3d10 notes).
pub const OP_DRAW_INSTANCED: u32 = 0x0B09;
/// `SetInputLayout` (word format: see `d3d10::OP_SET_INPUT_LAYOUT`).
pub const OP_SET_INPUT_LAYOUT: u32 = 0x0B0A;
/// `IASetPrimitiveTopology`.
pub const OP_SET_TOPOLOGY: u32 = 0x0B0B;
/// `IASetVertexBuffers`.
pub const OP_SET_VERTEX_BUFFER: u32 = 0x0B0C;
/// `IASetIndexBuffer`.
pub const OP_SET_INDEX_BUFFER: u32 = 0x0B0D;
/// `RSSetViewports`.
pub const OP_SET_VIEWPORT: u32 = 0x0B0E;
/// `RSSetScissorRects`.
pub const OP_SET_SCISSOR: u32 = 0x0B0F;
/// `RSSetScissorRects` with the scissor test disabled.
pub const OP_SET_SCISSOR_OFF: u32 = 0x0B1A;
/// `OMSetBlendState`.
pub const OP_SET_BLEND_STATE: u32 = 0x0B10;
/// `OMSetDepthStencilState`.
pub const OP_SET_DEPTH_STENCIL_STATE: u32 = 0x0B11;
/// `RSSetState`.
pub const OP_SET_RASTERIZER_STATE: u32 = 0x0B12;
/// Sampler bind.
pub const OP_SET_SAMPLER_STATE: u32 = 0x0B13;
/// `PSSetShaderResources`.
pub const OP_SET_SHADER_RESOURCE: u32 = 0x0B14;
/// `PSSetShader`.
pub const OP_SET_PIXEL_SHADER: u32 = 0x0B15;
/// `VSSetShader`.
pub const OP_SET_VERTEX_SHADER: u32 = 0x0B16;
/// `UpdateSubresource` metadata (word format: see `d3d10::OP_UPDATE_RESOURCE`).
pub const OP_UPDATE_SUBRESOURCE: u32 = 0x0B17;
/// `OMSetRenderTargets`.
pub const OP_SET_RENDER_TARGETS: u32 = 0x0B18;
/// Recognised but unsupported: payload copies go through update_texture.
pub const OP_COPY_RESOURCE: u32 = 0x0B19;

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
pub const UPDATE_SUBRESOURCE: u32 = OP_UPDATE_SUBRESOURCE;

fn raw_words(args: &[u32], lo_index: usize, what: &'static str) -> Result<Option<u64>> {
    let lo = d3d_common::word(args, lo_index, what)?;
    let hi = d3d_common::word(args, lo_index + 1, what)?;
    Ok(d3d_common::texture_words(lo, hi))
}

/// Translate one D3D11 command token into an optional [`D3DCommand`]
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
        OP_SET_SCISSOR_OFF => Ok(Some(D3DCommand::SetState(StateUpdate::Scissors(vec![
            Scissor::new(false, gfx_core::Rect::EMPTY),
        ])))),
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
        OP_UPDATE_SUBRESOURCE => {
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
        OP_CLEAR_DEPTH_STENCIL => Err(NexError::Unsupported(
            "D3D11 depth/stencil clear is not supported by the CPU renderer",
        )),
        OP_SET_UAV => Err(NexError::Unsupported(
            "D3D11 unordered-access views are not supported by the CPU renderer",
        )),
        OP_DRAW_INSTANCED => Err(NexError::Unsupported(
            "D3D11 instanced draws are not supported by the CPU renderer",
        )),
        OP_COPY_RESOURCE => Err(NexError::Unsupported(
            "D3D11 CopyResource is not supported by the CPU renderer; move texels with GraphicsDevice::update_texture",
        )),
        _ => Err(NexError::Unsupported("D3D11: unknown command token")),
    }
}

/// Stateful D3D11 translator (see module docs).
#[derive(Clone, Debug)]
pub struct D3d11Translator {
    core: ModernTranslatorCore,
}

impl Default for D3d11Translator {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d11Translator {
    /// Translator for an 800x600 surface; prefer
    /// [`Self::with_surface_size`] when the target size is known.
    #[must_use]
    pub fn new() -> Self {
        Self::with_surface_size(800, 600)
    }

    #[must_use]
    pub fn with_surface_size(width: u32, height: u32) -> Self {
        Self {
            core: ModernTranslatorCore::new(GraphicsApi::D3D11, width, height),
        }
    }

    #[must_use]
    pub const fn state(&self) -> &DeviceState {
        &self.core.state
    }

    /// Translator-side trace events.
    #[must_use]
    pub fn trace(&self) -> &[TraceEvent] {
        &self.core.trace
    }

    pub fn clear_trace(&mut self) {
        self.core.trace.clear();
    }

    /// Register a resource descriptor for `OP_UPDATE_SUBRESOURCE` validation.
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
                        "D3D11 draw: internal decode mismatch",
                    ));
                };
                self.core.validate_draw(false, vertices.len() as u32)?;
                Ok(Some(command))
            }
            OP_DRAW_INDEXED => {
                let command = d3d_common::draw(args, true)?;
                let D3DCommand::DrawTriangles { indices, .. } = &command else {
                    return Err(NexError::InvalidConfig(
                        "D3D11 draw: internal decode mismatch",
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
            OP_SET_SCISSOR_OFF => self.core.apply_update(
                StateUpdate::Scissors(vec![Scissor::new(false, gfx_core::Rect::EMPTY)]),
                "scissor-off",
            ),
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
            OP_UPDATE_SUBRESOURCE => self.core.handle_update_resource(args),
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
                        "D3D11 SetRenderTarget (legacy slot form): only slot 0 is supported; use OP_SET_RENDER_TARGETS for the full binding",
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

    fn draw_words() -> Vec<u32> {
        let mut args = vec![3u32, 12, 0, 0, 3];
        for _ in 0..3 {
            args.extend([0f32.to_bits(), 0f32.to_bits(), 0f32.to_bits(), 0, 0, 0]);
        }
        args.extend([0, 1, 2]);
        args
    }

    #[test]
    fn clear_indexed_draw_and_state() {
        assert_eq!(
            translate(OP_CLEAR, &[Rgba8::BLUE.to_u32()]).unwrap(),
            Some(D3DCommand::Clear { color: Rgba8::BLUE })
        );
        assert_eq!(translate(OP_SET_RENDER_TARGET, &[0]).unwrap(), None);
        let Some(D3DCommand::DrawTriangles {
            material, indices, ..
        }) = translate(OP_DRAW_INDEXED, &draw_words()).unwrap()
        else {
            panic!("expected indexed draw");
        };
        assert_eq!(material, 12);
        assert_eq!(indices, vec![0, 1, 2]);
    }

    #[test]
    fn unsupported_tokens_are_explicit() {
        for op in [
            OP_CLEAR_DEPTH_STENCIL,
            OP_SET_UAV,
            OP_DRAW_INSTANCED,
            OP_COPY_RESOURCE,
            0xDEAD,
        ] {
            assert!(
                matches!(translate(op, &[]), Err(NexError::Unsupported(_))),
                "op {op:#x}"
            );
        }
    }

    #[test]
    fn stateful_minimal_sequence() {
        let mut tr = D3d11Translator::with_surface_size(64, 64);
        assert!(tr.translate(OP_DRAW_INDEXED, &draw_words()).is_err());
        tr.translate(OP_SET_INPUT_LAYOUT, &layout_words()).unwrap();
        tr.translate(OP_SET_VERTEX_BUFFER, &[0, 42, 0, 20, 0])
            .unwrap();
        tr.translate(OP_SET_INDEX_BUFFER, &[43, 0, 1, 0]).unwrap();
        // A non-default viewport is an effective change and emits SetState
        // (a full-surface bind would be redundant and emit nothing).
        let vp = [0u32, 0, 32, 32, 0.0f32.to_bits(), 1.0f32.to_bits()];
        assert!(matches!(
            tr.translate(OP_SET_VIEWPORT, &vp).unwrap(),
            Some(D3DCommand::SetState(_))
        ));
        let depth = [1u32, 1, 4, 0, 0xFF, 0xFF, 1, 1, 1, 8, 1, 1, 1, 8];
        assert!(tr.translate(OP_SET_DEPTH_STENCIL_STATE, &depth).is_ok());
        let cmd = tr.translate(OP_DRAW_INDEXED, &draw_words()).unwrap();
        assert!(matches!(cmd, Some(D3DCommand::DrawTriangles { .. })));
        // Anisotropic sampler token decodes but device validation rejects it.
        let aniso = [
            0u32,
            6,
            3,
            3,
            3,
            0.0f32.to_bits(),
            4,
            8,
            0.0f32.to_bits(),
            f32::MAX.to_bits(),
        ];
        assert!(tr.translate(OP_SET_SAMPLER_STATE, &aniso).is_err());
    }

    #[test]
    fn update_subresource_validates_box() {
        let mut tr = D3d11Translator::with_surface_size(64, 64);
        let mut desc = ResourceDesc::texture_2d(7, 8, 8, dxgi_code::R8G8B8A8_UNORM);
        desc.mip_levels = 2;
        tr.register_resource(desc);
        let words = [7u32, 0, 0, 0, 0, 0, 8, 8, 1, 32, 0, 256];
        assert!(
            tr.translate(OP_UPDATE_SUBRESOURCE, &words)
                .unwrap()
                .is_none()
        );
        let bad_pitch = [7u32, 0, 0, 0, 0, 0, 8, 8, 1, 16, 0, 256];
        assert!(tr.translate(OP_UPDATE_SUBRESOURCE, &bad_pitch).is_err());
    }

    #[test]
    fn scissor_off_disables_the_scissor_test() {
        let mut tr = D3d11Translator::with_surface_size(64, 64);
        assert!(!tr.state().any_scissor_enabled());
        let cmd = tr.translate(OP_SET_SCISSOR, &[0, 0, 32, 32]).unwrap();
        assert!(matches!(cmd, Some(D3DCommand::SetState(_))));
        assert!(tr.state().any_scissor_enabled());
        let cmd = tr.translate(OP_SET_SCISSOR_OFF, &[]).unwrap();
        assert!(matches!(cmd, Some(D3DCommand::SetState(_))));
        assert!(!tr.state().any_scissor_enabled());
        // Nothing to disable any more: a redundant update emits nothing.
        assert!(tr.translate(OP_SET_SCISSOR_OFF, &[]).unwrap().is_none());
    }
}
