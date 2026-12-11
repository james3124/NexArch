//! Separate D3D9 / D3D10-11 / D3D12 conformance suites and minimal scenes
//! (WP3.4 + WP3.5).
//!
//! A *token stream* is a `Vec<(opcode, words)>` in the per-API NexArch wire
//! format. [`submit_token_stream`] runs one through the stateful translator
//! for the device's API (importing translator trace events into the device
//! trace in submission order) and executes the resulting commands;
//! [`check_minimal_scene`] then presents and verifies the centre pixel is
//! the drawn quad (the scenes below clear to black and draw a white quad
//! covering the centre).
//!
//! The suites are exercised from this module's tests (D3D9, D3D10/11 and
//! D3D12 are separate test functions) and are reusable from the
//! `gfx-tools` golden/bench binaries. Determinism is checked by hashing
//! the rendered framebuffer ([`crate::golden::hash_pixels`]) across two
//! fresh devices per API.

use gfx_core::{Rgba8, Surface};
use nexarch_common::{NexError, Result};

use crate::d3d_common::{self, dxgi_code, semantic_code};
use crate::trace::{FrameTrace, PerfSummary, TraceEvent};
use crate::{D3DCommand, GraphicsApi, GraphicsDevice, d3d9, d3d10, d3d11, d3d12, framebuffer};

/// One token-stream element: `(opcode, argument words)`.
pub type Token = (u32, Vec<u32>);

/// Encode one inline vertex (`x, y, z, u, v, color`) in the shared draw
/// word format (see `d3d_common` module docs).
#[must_use]
pub fn encode_vertex(x: f32, y: f32, z: f32, u: f32, v: f32, color: Rgba8) -> [u32; 6] {
    [
        x.to_bits(),
        y.to_bits(),
        z.to_bits(),
        u.to_bits(),
        v.to_bits(),
        color.to_u32(),
    ]
}

/// Encode an inline draw in the shared word format.
#[must_use]
pub fn encode_draw(
    vertices: &[(f32, f32, f32, f32, f32, Rgba8)],
    indices: &[u32],
    material: u32,
    texture: Option<u64>,
    indexed: bool,
) -> Vec<u32> {
    let (tex_lo, tex_hi) = match texture {
        Some(raw) => (raw as u32, (raw >> 32) as u32),
        None => (0, 0),
    };
    let mut args = vec![vertices.len() as u32, material, tex_lo, tex_hi];
    if indexed {
        args.push(indices.len() as u32);
    }
    for &(x, y, z, u, v, color) in vertices {
        args.extend(encode_vertex(x, y, z, u, v, color));
    }
    if indexed {
        args.extend_from_slice(indices);
    }
    args
}

/// Quad vertices in clip-ish space covering the frame centre through the
/// default camera (the same shape the lib tests draw).
#[must_use]
pub fn quad_vertices() -> Vec<(f32, f32, f32, f32, f32, Rgba8)> {
    vec![
        (-0.5, -0.5, 0.0, 0.0, 0.0, Rgba8::WHITE),
        (0.5, -0.5, 0.0, 1.0, 0.0, Rgba8::WHITE),
        (0.5, 0.5, 0.0, 1.0, 1.0, Rgba8::WHITE),
        (-0.5, 0.5, 0.0, 0.0, 1.0, Rgba8::WHITE),
    ]
}

/// Quad indices (two triangles).
#[must_use]
pub const fn quad_indices() -> [u32; 6] {
    [0, 1, 2, 0, 2, 3]
}

fn canonical_layout_words() -> Vec<u32> {
    // POSITION float3, NORMAL float3, TEXCOORD float2 (append),
    // COLOR rgba8 (append): slot-0 stride 36, matching the inline draw
    // vertex size (12 + 12 + 8 + 4).
    vec![
        4,
        semantic_code::POSITION,
        0,
        dxgi_code::R32G32B32_FLOAT,
        0,
        0,
        0,
        semantic_code::NORMAL,
        0,
        dxgi_code::R32G32B32_FLOAT,
        0,
        d3d_common::APPEND_ALIGNED_ELEMENT,
        0,
        semantic_code::TEXCOORD,
        0,
        dxgi_code::R32G32_FLOAT,
        0,
        d3d_common::APPEND_ALIGNED_ELEMENT,
        0,
        semantic_code::COLOR,
        0,
        dxgi_code::R8G8B8A8_UNORM,
        0,
        d3d_common::APPEND_ALIGNED_ELEMENT,
        0,
    ]
}

/// Minimal D3D9 scene: clear black, lighting off, stage-0 modulate,
/// indexed white quad, present.
#[must_use]
pub fn d3d9_minimal_scene() -> Vec<Token> {
    vec![
        (d3d9::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
        (
            d3d9::OP_SET_RENDER_STATE,
            vec![d3d9::render_state::LIGHTING, 0],
        ),
        (
            d3d9::OP_SET_TEXTURE_STAGE_STATE,
            vec![
                0,
                d3d9::texture_stage_state::COLOROP,
                d3d9::texture_op::MODULATE,
            ],
        ),
        (d3d9::OP_SET_TEXTURE, vec![0, 0]),
        (
            d3d9::OP_DRAW_INDEXED,
            encode_draw(&quad_vertices(), &quad_indices(), 0, None, true),
        ),
        (d3d9::OP_PRESENT, vec![]),
    ]
}

/// Minimal D3D10 scene: clear, input layout, topology, vertex/index
/// bindings, indexed quad, present.
#[must_use]
pub fn d3d10_minimal_scene() -> Vec<Token> {
    vec![
        (d3d10::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
        (d3d10::OP_SET_INPUT_LAYOUT, canonical_layout_words()),
        (d3d10::OP_SET_TOPOLOGY, vec![4]),
        (d3d10::OP_SET_VERTEX_BUFFER, vec![0, 42, 0, 36, 0]),
        (d3d10::OP_SET_INDEX_BUFFER, vec![43, 0, 1, 0]),
        (
            d3d10::OP_DRAW_INDEXED,
            encode_draw(&quad_vertices(), &quad_indices(), 0, None, true),
        ),
        (d3d10::OP_PRESENT, vec![]),
    ]
}

/// Minimal D3D11 scene (for a 64x64 surface): the D3D10 bindings plus a
/// full-surface viewport, uniform blend/depth/rasterizer/sampler state and
/// a validated resource-update token (descriptor pre-registered by
/// [`submit_token_stream`]).
#[must_use]
pub fn d3d11_minimal_scene() -> Vec<Token> {
    vec![
        (d3d11::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
        (d3d11::OP_SET_INPUT_LAYOUT, canonical_layout_words()),
        (d3d11::OP_SET_TOPOLOGY, vec![4]),
        (d3d11::OP_SET_VERTEX_BUFFER, vec![0, 42, 0, 36, 0]),
        (d3d11::OP_SET_INDEX_BUFFER, vec![43, 0, 1, 0]),
        (
            d3d11::OP_SET_VIEWPORT,
            vec![0, 0, 64, 64, 0.0f32.to_bits(), 1.0f32.to_bits()],
        ),
        // Blend disabled, One/Zero, Add, mask 0xF.
        (
            d3d11::OP_SET_BLEND_STATE,
            vec![0, 2, 1, 1, 2, 1, 1, 0x0F, 0],
        ),
        // Depth enabled, write all, LessEqual, stencil off, Keep/Always faces.
        (
            d3d11::OP_SET_DEPTH_STENCIL_STATE,
            vec![1, 1, 4, 0, 0xFF, 0xFF, 1, 1, 1, 8, 1, 1, 1, 8],
        ),
        // Rasterizer solid / back cull.
        (
            d3d11::OP_SET_RASTERIZER_STATE,
            vec![3, 2, 0, 0, 0.0f32.to_bits(), 0.0f32.to_bits(), 1, 0, 0, 0],
        ),
        // Sampler slot 0: trilinear filter, clamp addressing (code 1).
        (
            d3d11::OP_SET_SAMPLER_STATE,
            vec![
                0,
                5,
                1,
                1,
                1,
                0.0f32.to_bits(),
                1,
                8,
                0.0f32.to_bits(),
                f32::MAX.to_bits(),
            ],
        ),
        // UpdateSubresource metadata for pre-registered raw 7 (8x8 RGBA, mip 0).
        (
            d3d11::OP_UPDATE_SUBRESOURCE,
            vec![7, 0, 0, 0, 0, 0, 8, 8, 1, 32, 0, 256],
        ),
        (
            d3d11::OP_DRAW_INDEXED,
            encode_draw(&quad_vertices(), &quad_indices(), 0, None, true),
        ),
        (d3d11::OP_PRESENT, vec![]),
    ]
}

/// Minimal D3D12 scene: clear, pipeline state, Common→RenderTarget
/// barrier, descriptor table, indexed draw, →Present barrier, close,
/// execute, present. Resource 9 and descriptor (CBV_SRV_UAV, 0) are
/// pre-registered by [`submit_token_stream`].
#[must_use]
pub fn d3d12_minimal_scene() -> Vec<Token> {
    let barrier = |before: d3d12::ResourceState, after: d3d12::ResourceState| {
        vec![
            9,
            0,
            before.to_bits(),
            after.to_bits(),
            d3d12::ALL_SUBRESOURCES,
            0,
        ]
    };
    vec![
        (d3d12::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
        (d3d12::OP_SET_PIPELINE_STATE, vec![0]),
        (
            d3d12::OP_BARRIER,
            barrier(
                d3d12::ResourceState::Common,
                d3d12::ResourceState::RenderTarget,
            ),
        ),
        (d3d12::OP_SET_DESCRIPTOR_TABLE, vec![0, 0, 0, 1]),
        (
            d3d12::OP_DRAW_INDEXED,
            encode_draw(&quad_vertices(), &quad_indices(), 0, None, true),
        ),
        (
            d3d12::OP_BARRIER,
            barrier(
                d3d12::ResourceState::RenderTarget,
                d3d12::ResourceState::Present,
            ),
        ),
        (d3d12::OP_CLOSE_LIST, vec![]),
        (d3d12::OP_EXECUTE_LIST, vec![1]),
        (d3d12::OP_PRESENT, vec![]),
    ]
}

/// The minimal scene for `api`.
#[must_use]
pub fn minimal_scene(api: GraphicsApi) -> Vec<Token> {
    match api {
        GraphicsApi::D3D9 => d3d9_minimal_scene(),
        GraphicsApi::D3D10 => d3d10_minimal_scene(),
        GraphicsApi::D3D11 => d3d11_minimal_scene(),
        GraphicsApi::D3D12 => d3d12_minimal_scene(),
    }
}

/// Common translator interface used by [`submit_token_stream`].
trait TokenTranslator {
    fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>>;
    fn trace(&self) -> &[TraceEvent];
}

impl TokenTranslator for d3d9::D3d9Translator {
    fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        d3d9::D3d9Translator::translate(self, op, args)
    }
    fn trace(&self) -> &[TraceEvent] {
        d3d9::D3d9Translator::trace(self)
    }
}

impl TokenTranslator for d3d10::D3d10Translator {
    fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        d3d10::D3d10Translator::translate(self, op, args)
    }
    fn trace(&self) -> &[TraceEvent] {
        d3d10::D3d10Translator::trace(self)
    }
}

impl TokenTranslator for d3d11::D3d11Translator {
    fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        d3d11::D3d11Translator::translate(self, op, args)
    }
    fn trace(&self) -> &[TraceEvent] {
        d3d11::D3d11Translator::trace(self)
    }
}

impl TokenTranslator for d3d12::D3d12Translator {
    fn translate(&mut self, op: u32, args: &[u32]) -> Result<Option<D3DCommand>> {
        d3d12::D3d12Translator::translate(self, op, args)
    }
    fn trace(&self) -> &[TraceEvent] {
        d3d12::D3d12Translator::trace(self)
    }
}

fn submit_with<S: Surface, T: TokenTranslator>(
    device: &mut GraphicsDevice<S>,
    translator: &mut T,
    tokens: &[Token],
) -> Result<()> {
    let mut consumed = 0usize;
    for (op, args) in tokens {
        let command = translator.translate(*op, args)?;
        let events = translator.trace();
        if events.len() > consumed {
            device.record_external_trace(&events[consumed..]);
            consumed = events.len();
        }
        if let Some(command) = command {
            device.execute(command)?;
        }
    }
    Ok(())
}

/// Run a token stream through the stateful translator for `api` and execute
/// the resulting commands on `device` (no present). D3D12 streams get
/// resource 9 (Common) and descriptor (CBV_SRV_UAV, 0 → raw 3)
/// pre-registered; D3D10/11 streams get the raw-7 texture descriptor used
/// by the minimal scenes' update tokens.
pub fn submit_token_stream<S: Surface>(
    device: &mut GraphicsDevice<S>,
    api: GraphicsApi,
    tokens: &[Token],
) -> Result<()> {
    let (width, height) = device.engine().surface().size();
    match api {
        GraphicsApi::D3D9 => {
            let mut translator = d3d9::D3d9Translator::new();
            submit_with(device, &mut translator, tokens)
        }
        GraphicsApi::D3D10 => {
            let mut translator = d3d10::D3d10Translator::with_surface_size(width, height);
            let mut desc = d3d_common::ResourceDesc::texture_2d(7, 8, 8, dxgi_code::R8G8B8A8_UNORM);
            desc.mip_levels = 2;
            translator.register_resource(desc);
            submit_with(device, &mut translator, tokens)
        }
        GraphicsApi::D3D11 => {
            let mut translator = d3d11::D3d11Translator::with_surface_size(width, height);
            let mut desc = d3d_common::ResourceDesc::texture_2d(7, 8, 8, dxgi_code::R8G8B8A8_UNORM);
            desc.mip_levels = 2;
            translator.register_resource(desc);
            submit_with(device, &mut translator, tokens)
        }
        GraphicsApi::D3D12 => {
            let mut translator = d3d12::D3d12Translator::new();
            translator.register_resource(9, d3d12::ResourceState::Common);
            translator.descriptor_alloc(d3d12::DescriptorHeapType::CbvSrvUav, 3)?;
            device.register_d3d12_resource(9, d3d12::ResourceState::Common);
            submit_with(device, &mut translator, tokens)
        }
    }
}

/// Submit the minimal scene for `api`, present it, and return the frame trace.
pub fn run_minimal_scene<S: Surface>(
    device: &mut GraphicsDevice<S>,
    api: GraphicsApi,
) -> Result<FrameTrace> {
    submit_token_stream(device, api, &minimal_scene(api))?;
    device.present()?;
    Ok(device.last_frame_trace().clone())
}

/// Run the minimal scene and verify the drawn quad landed (centre pixel
/// near-white, at least one draw recorded in the trace).
pub fn check_minimal_scene<S: Surface>(
    device: &mut GraphicsDevice<S>,
    api: GraphicsApi,
) -> Result<FrameTrace> {
    let trace = run_minimal_scene(device, api)?;
    let (width, height) = device.engine().surface().size();
    let pixels = framebuffer::read_rgba(device.engine_mut().surface_mut())?;
    let cx = (width / 2) as usize;
    let cy = (height / 2) as usize;
    let center = Rgba8::from_u32(pixels[cy * width as usize + cx]);
    if center.r < 200 || center.g < 200 || center.b < 200 {
        return Err(NexError::Graphics(format!(
            "conformance {}: centre pixel {center:?} is not the drawn white quad",
            api.name()
        )));
    }
    if trace.count(crate::trace::TraceEventKind::Draw) == 0 {
        return Err(NexError::Graphics(format!(
            "conformance {}: frame trace recorded no draw events",
            api.name()
        )));
    }
    Ok(trace)
}

/// Benchmark helper (WP3.5): submit + present the minimal scene `frames`
/// times and return the device's aggregated separated costs. Note the
/// summary covers every present on this device; use a fresh device for a
/// clean window.
pub fn benchmark_minimal_scene<S: Surface>(
    device: &mut GraphicsDevice<S>,
    api: GraphicsApi,
    frames: u32,
) -> Result<PerfSummary> {
    for _ in 0..frames.max(1) {
        submit_token_stream(device, api, &minimal_scene(api))?;
        device.present()?;
    }
    Ok(device.perf_summary())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::golden;
    use gfx_core::{Config, SurfaceFormat, ThreadPolicy, Tier};
    use gfx_tools::HeapSurface;

    fn device(api: GraphicsApi) -> GraphicsDevice<HeapSurface> {
        // 64x64 matches the D3D11 minimal scene's viewport token.
        let surface = HeapSurface::new(64, 64, SurfaceFormat::Rgba8888);
        let mut config = Config::headless(64, 64);
        config.tier = Tier::Q3;
        config.threads = ThreadPolicy::Single;
        GraphicsDevice::new(surface, config, api).unwrap()
    }

    fn render_hash(api: GraphicsApi) -> u64 {
        let mut dev = device(api);
        check_minimal_scene(&mut dev, api).unwrap();
        let pixels = framebuffer::read_rgba(dev.engine_mut().surface_mut()).unwrap();
        golden::hash_pixels(&pixels)
    }

    #[test]
    fn d3d9_conformance_minimal_scene() {
        let mut dev = device(GraphicsApi::D3D9);
        let trace = check_minimal_scene(&mut dev, GraphicsApi::D3D9).unwrap();
        assert!(trace.presented());
        assert!(trace.triangles() > 0);
        assert!(trace.count(crate::trace::TraceEventKind::Batch) == 1);
    }

    #[test]
    fn d3d9_conformance_transformed_and_lit_paths() {
        // Transformed screen-space triangle around (32, 24).
        let mut dev = device(GraphicsApi::D3D9);
        let mut verts = Vec::new();
        for (x, y) in [(16.0f32, 16.0f32), (48.0, 16.0), (32.0, 48.0)] {
            verts.extend(encode_vertex(x, y, 1.0, 0.0, 0.0, Rgba8::WHITE));
        }
        let mut draw = vec![3u32, 0, 0, 0];
        draw.extend(verts);
        let tokens = vec![
            (d3d9::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
            (d3d9::OP_DRAW_TRANSFORMED, draw),
            (d3d9::OP_PRESENT, vec![]),
        ];
        submit_token_stream(&mut dev, GraphicsApi::D3D9, &tokens).unwrap();
        let stats = dev.present().unwrap();
        assert!(stats.tris > 0, "transformed triangle culled");
        let pixels = framebuffer::read_rgba(dev.engine_mut().surface_mut()).unwrap();
        let c = Rgba8::from_u32(pixels[24 * 64 + 32]);
        assert!(c.r > 200, "transformed centre {c:?}");

        // Lit draw (fixed-function material derivation) is visible.
        let mut dev = device(GraphicsApi::D3D9);
        let tokens = vec![
            (d3d9::OP_CLEAR, vec![Rgba8::BLACK.to_u32()]),
            (
                d3d9::OP_DRAW_LIT,
                encode_draw(&quad_vertices(), &quad_indices(), 0, None, true),
            ),
            (d3d9::OP_PRESENT, vec![]),
        ];
        submit_token_stream(&mut dev, GraphicsApi::D3D9, &tokens).unwrap();
        dev.present().unwrap();
        let pixels = framebuffer::read_rgba(dev.engine_mut().surface_mut()).unwrap();
        let c = Rgba8::from_u32(pixels[32 * 64 + 32]);
        assert_ne!(c, Rgba8::BLACK, "lit quad must shade visibly");
    }

    #[test]
    fn d3d10_conformance_minimal_scene() {
        let mut dev = device(GraphicsApi::D3D10);
        let trace = check_minimal_scene(&mut dev, GraphicsApi::D3D10).unwrap();
        assert!(trace.triangles() > 0);
        assert_eq!(dev.last_batch_stats().submitted_draws, 1);
    }

    #[test]
    fn d3d11_conformance_minimal_scene() {
        let mut dev = device(GraphicsApi::D3D11);
        let trace = check_minimal_scene(&mut dev, GraphicsApi::D3D11).unwrap();
        assert!(trace.triangles() > 0);
        // State + shader/resource events were traced alongside the draw.
        assert!(trace.count(crate::trace::TraceEventKind::StateChange) > 0);
        assert!(trace.count(crate::trace::TraceEventKind::Resource) > 0);
        let costs = dev.last_perf_costs().expect("perf costs recorded");
        assert!(costs.total_ms.is_finite() && costs.raster_ms.is_finite());
    }

    #[test]
    fn d3d12_conformance_minimal_scene() {
        let mut dev = device(GraphicsApi::D3D12);
        let trace = check_minimal_scene(&mut dev, GraphicsApi::D3D12).unwrap();
        assert!(trace.triangles() > 0);
        assert!(
            trace.count(crate::trace::TraceEventKind::Barrier) >= 2,
            "both barriers must be traced: {}",
            trace.to_text()
        );
        assert_eq!(
            dev.d3d12_resource_state(9, d3d12::ALL_SUBRESOURCES),
            Some(d3d12::ResourceState::Present)
        );
    }

    #[test]
    fn golden_determinism_across_apis() {
        for api in [
            GraphicsApi::D3D9,
            GraphicsApi::D3D10,
            GraphicsApi::D3D11,
            GraphicsApi::D3D12,
        ] {
            let first = render_hash(api);
            let second = render_hash(api);
            assert_eq!(
                first,
                second,
                "{} minimal scene is not deterministic",
                api.name()
            );
        }
    }

    #[test]
    fn perf_benchmark_reports_separated_costs() {
        let mut dev = device(GraphicsApi::D3D11);
        let summary = benchmark_minimal_scene(&mut dev, GraphicsApi::D3D11, 3).unwrap();
        assert_eq!(summary.frames, 3);
        assert!(summary.mean_total_ms.is_finite());
        assert!(summary.p95_total_ms.is_finite());
        assert!(summary.mean_raster_ms.is_finite());
        assert!(summary.mean_translation_ms.is_finite());
    }
}
