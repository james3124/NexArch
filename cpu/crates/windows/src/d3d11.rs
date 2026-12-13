//! D3D11 / DXGI COM surface.
//!
//! COM objects live in guest memory: the object is a pointer to a vtable, and
//! every vtable slot holds the address of a registered native export thunk
//! (a guest pointer of the guest's width - 4 bytes on x86, 8 on x64).
//! Implemented methods dispatch to Rust; the rest share one `E_NOTIMPL`
//! stub so that a guest call to any interface slot returns an error instead
//! of jumping into unmapped memory.
//!
//! The surface models the `ID3D11Device` / `ID3D11DeviceContext` pipeline of
//! the reference Unity title:
//!
//! * resources (`ID3D11Buffer`, `ID3D11Texture2D`) are guest-backed memory;
//! * views, shaders, input layouts and state objects are COM children that
//!   carry the metadata the context needs;
//! * the context records every binding and queues the D3D11 command tokens
//!   (`nexarch_graphics::d3d11` vocabulary) a draw needs, including inline
//!   vertex data decoded through the bound input layout. `Present` drains the
//!   queue in the session and feeds it to the graphics translator.
//!
//! Viewport and scissor rects are recorded on the context but not forwarded
//! as tokens: the CPU renderer only projects 3D draws into the full-surface
//! viewport, so forwarding a game viewport would reject every draw. They are
//! still available for future 2D/clear routing.
//!
//! The COM entry points accept both guest ABIs: arguments arrive in `args`
//! with `this` first (`RCX` on x64, the first stack word on x86 stdcall).

use std::collections::BTreeMap;

use gfx_core::Rgba8;
use nexarch_common::{GuestMemory, Protect};
use nexarch_graphics::d3d11::{
    OP_CLEAR, OP_DRAW_INDEXED, OP_DRAW_PRIMITIVE, OP_SET_BLEND_STATE, OP_SET_DEPTH_STENCIL_STATE,
    OP_SET_INPUT_LAYOUT, OP_SET_INDEX_BUFFER, OP_SET_PIXEL_SHADER, OP_SET_RASTERIZER_STATE,
    OP_SET_RENDER_TARGETS, OP_SET_SAMPLER_STATE, OP_SET_SCISSOR, OP_SET_SHADER_RESOURCE,
    OP_SET_TOPOLOGY, OP_SET_VERTEX_BUFFER, OP_SET_VERTEX_SHADER, OP_SET_VIEWPORT,
};

use nexarch_graphics::shaders::{Operand, OperandType};

use crate::api::{NativeThunk, Win32};
use crate::{read_guest_bytes, read_guest_cstring, read_guest_pointers};

/// D3D11 module name.
pub const D3D11_MODULE: &str = "d3d11.dll";
/// DXGI module name.
pub const DXGI_MODULE: &str = "dxgi.dll";

const S_OK: u64 = 0;
const E_FAIL: u64 = 0x8000_4005;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_INVALIDARG: u64 = 0x8007_0057;
const REGDB_E_CLASSNOTREG: u64 = 0x8004_0154;
const DXGI_ERROR_NOT_FOUND: u64 = 0x887A_0002;
/// `DXGI_ERROR_UNSUPPORTED`.
const DXGI_ERROR_UNSUPPORTED: u64 = 0x887A_0004;

/// `D3D_FEATURE_LEVEL_11_0`.
const D3D_FEATURE_LEVEL_11_0: u32 = 0xB000;

/// Upper bound on queued command tokens per context (each present drains).
const MAX_QUEUED_TOKENS: usize = 8192;
/// Upper bound on inline vertices per draw (the translator's own cap).
const MAX_VERTICES: u32 = 4096;
/// Upper bound on a single guest buffer/texture allocation.
const MAX_RESOURCE_BYTES: u64 = 256 * 1024 * 1024;

/// Class id for the `ID3D11Device` COM class.
const CLSID_D3D11_DEVICE: [u8; 16] = *b"NEX-D3D11-DEV\0\0\0";
/// Class id for the `ID3D11DeviceContext` COM class.
const CLSID_D3D11_CONTEXT: [u8; 16] = *b"NEX-D3D11-CTX\0\0\0";

/// `IUnknown` IID.
const IID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
/// `IDXGIDevice` IID ({54ec77fa-1377-44e6-8c32-88fd5f44c84c}).
const IID_IDXGI_DEVICE: [u8; 16] = [
    0xFA, 0x77, 0xEC, 0x54, 0x77, 0x13, 0xE6, 0x44, 0x8C, 0x32, 0x88, 0xFD, 0x5F, 0x44, 0xC8, 0x4C,
];
/// `IDXGIResource` IID ({039f3a8e-4f69-42c6-baef-9368d8f95ba9}).
const IID_IDXGI_RESOURCE: [u8; 16] = [
    0x8E, 0x3A, 0x9F, 0x03, 0x69, 0x4F, 0xC6, 0x42, 0xBA, 0xEF, 0x93, 0x68, 0xD8, 0xF9, 0x5B, 0xA9,
];

/// Interface kind of a COM object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ComKind {
    /// `ID3D11Device`.
    Device,
    /// `ID3D11DeviceContext`.
    Context,
    /// `IDXGIFactory` / `IDXGIFactory1` / `IDXGIFactory2`.
    Factory,
    /// `IDXGIAdapter`.
    Adapter,
    /// `IDXGIDevice`.
    DxgiDevice,
    /// `IDXGISwapChain`.
    SwapChain,
    /// `ID3D11Buffer`.
    Buffer,
    /// `ID3D11Texture2D`.
    Texture2D,
    /// `ID3D11Texture1D`.
    Texture1D,
    /// `ID3D11Texture3D`.
    Texture3D,
    /// `ID3D11VertexShader`.
    VertexShader,
    /// `ID3D11PixelShader`.
    PixelShader,
    /// `ID3D11GeometryShader`.
    GeometryShader,
    /// `ID3D11HullShader`.
    HullShader,
    /// `ID3D11DomainShader`.
    DomainShader,
    /// `ID3D11ComputeShader`.
    ComputeShader,
    /// `ID3D11InputLayout`.
    InputLayout,
    /// `ID3D11SamplerState`.
    SamplerState,
    /// `ID3D11RasterizerState`.
    RasterizerState,
    /// `ID3D11BlendState`.
    BlendState,
    /// `ID3D11DepthStencilState`.
    DepthStencilState,
    /// `ID3D11Query`.
    Query,
    /// `ID3D11RenderTargetView`.
    RenderTargetView,
    /// `ID3D11ShaderResourceView`.
    ShaderResourceView,
    /// `ID3D11DepthStencilView`.
    DepthStencilView,
    /// `ID3D11UnorderedAccessView`.
    UnorderedAccessView,
    /// `ID3D11CommandList`.
    CommandList,
    /// `IDXGIResource` wrapper over a buffer/texture (shared handles).
    DxgiResource,
}

/// Everything known about one guest COM object.
#[derive(Clone, Debug)]
struct ComObject {
    kind: ComKind,
    refs: u32,
    /// Paired object: device <-> immediate context, child -> device,
    /// swapchain -> creating device.
    peer: u64,
    /// Container object: adapter/swapchain -> factory, DXGI device -> device.
    parent: u64,
    /// Guest address of the resource data (buffers/textures), or the
    /// underlying resource for a view.
    data: u64,
    desc: ResourceDesc,
    /// Content generation: bumped when guest writes change the resource
    /// (Unmap, UpdateSubresource, CopyResource destination).
    version: u32,
}

/// Compact resource description shared by buffers and 2D textures.
#[derive(Clone, Copy, Debug, Default)]
struct ResourceDesc {
    /// True for textures, false for buffers.
    texture: bool,
    /// Texture dimension: 0 = legacy 2D, 1 = 1D, 2 = 2D, 3 = 3D.
    dimension: u32,
    /// Depth (3D textures); 0 is treated as 1 by the size math.
    depth: u32,
    width: u32,
    height: u32,
    mips: u32,
    array: u32,
    format: u32,
    /// Texels per pixel for the guest-side row math (4 for RGBA8).
    bytes_per_pixel: u32,
    /// Buffer byte width.
    byte_width: u64,
    usage: u32,
    bind_flags: u32,
    cpu_flags: u32,
    misc_flags: u32,
    structure_stride: u32,
}

impl ResourceDesc {
    fn mip_size(&self, level: u32) -> u64 {
        let shift = level.min(31);
        let w = u64::from(self.width.checked_shr(shift).unwrap_or(0).max(1));
        let h = u64::from(self.height.checked_shr(shift).unwrap_or(0).max(1));
        let d = u64::from(self.depth.max(1).checked_shr(shift).unwrap_or(0).max(1));
        w * h * d * u64::from(self.bytes_per_pixel.max(1))
    }

    fn array_slice_bytes(&self) -> u64 {
        (0..self.mips.max(1)).map(|level| self.mip_size(level)).sum()
    }

    fn total_bytes(&self) -> u64 {
        if self.texture {
            self.array_slice_bytes() * u64::from(self.array.max(1))
        } else {
            self.byte_width
        }
    }

    fn subresource_offset(&self, subresource: u32) -> u64 {
        if !self.texture {
            return 0;
        }
        let mips = self.mips.max(1);
        let array_index = u64::from(subresource) / u64::from(mips);
        let level = subresource % mips;
        array_index * self.array_slice_bytes()
            + (0..level).map(|l| self.mip_size(l)).sum::<u64>()
    }

    fn subresource_dims(&self, subresource: u32) -> (u32, u32) {
        if !self.texture {
            return (self.byte_width as u32, 1);
        }
        let level = subresource % self.mips.max(1);
        let shift = level.min(31);
        (
            self.width.checked_shr(shift).unwrap_or(0).max(1),
            self.height.checked_shr(shift).unwrap_or(0).max(1),
        )
    }
}

/// One vertex-buffer binding recorded by `IASetVertexBuffers`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct VertexBufferBinding {
    buffer: u64,
    stride: u32,
    offset: u32,
}

/// One input-layout element copied from the guest descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayoutElement {
    /// NexArch semantic code (POSITION = 0, TEXCOORD = 2, ...).
    semantic: u32,
    index: u32,
    format: u32,
    slot: u32,
    offset: u32,
    classification: u32,
    step_rate: u32,
}

/// Swap-chain description captured from `DXGI_SWAP_CHAIN_DESC`.
#[derive(Clone, Copy, Debug, Default)]
struct SwapChainDesc {
    width: u32,
    height: u32,
    refresh_num: u32,
    refresh_den: u32,
    format: u32,
    scanline: u32,
    scaling: u32,
    sample_count: u32,
    sample_quality: u32,
    usage: u32,
    buffer_count: u32,
    window: u64,
    windowed: u32,
    swap_effect: u32,
    flags: u32,
}

/// One recorded draw call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawCall {
    /// `DrawIndexed` (true) or `Draw` (false).
    pub indexed: bool,
    /// Vertex or index count.
    pub count: u32,
    /// First vertex or index.
    pub start: u32,
    /// Base vertex (indexed only).
    pub base: i32,
}

/// One queued command token: operation plus its `u32` word payload.
pub type CommandToken = (u32, Vec<u32>);

/// A guest texture whose contents can be mirrored into the engine texture
/// arena. `version` advances on every guest write; consumers upload only when
/// it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureUpload {
    /// `ID3D11Texture2D` COM object address.
    pub object: u64,
    /// Guest address of the base-level texels.
    pub data: u64,
    pub width: u32,
    pub height: u32,
    /// DXGI format code.
    pub format: u32,
    pub version: u32,
}

/// A constant buffer bound to a pipeline stage, with its current contents
/// location and version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstantBufferUpload {
    /// 0 = vertex, 1 = pixel, 2 = geometry.
    pub stage: u32,
    pub slot: u32,
    /// Guest address of the buffer contents.
    pub data: u64,
    /// Buffer byte width.
    pub size: u32,
    pub version: u32,
}

/// Recorded `ID3D11DeviceContext` pipeline state.
#[derive(Clone, Debug, Default)]
struct ContextState {
    vertex_shader: u64,
    pixel_shader: u64,
    geometry_shader: u64,
    hull_shader: u64,
    domain_shader: u64,
    compute_shader: u64,
    cs_uavs: Vec<u64>,
    cs_constant_buffers: Vec<u64>,
    so_targets: Vec<u64>,
    /// Per-stream SO write cursors (byte offsets), reset by SOSetTargets.
    so_cursors: BTreeMap<u32, u64>,
    predicate: u64,
    predicate_value: bool,
    vs_constant_buffers: Vec<u64>,
    ps_constant_buffers: Vec<u64>,
    gs_constant_buffers: Vec<u64>,
    vs_shader_resources: Vec<u64>,
    ps_shader_resources: Vec<u64>,
    gs_shader_resources: Vec<u64>,
    vs_samplers: Vec<u64>,
    ps_samplers: Vec<u64>,
    gs_samplers: Vec<u64>,
    render_targets: Vec<u64>,
    depth_stencil: u64,
    blend_state: u64,
    depth_stencil_state: u64,
    rasterizer_state: u64,
    viewports: Vec<[u32; 6]>,
    scissors: Vec<[u32; 4]>,
    input_layout: u64,
    topology: u32,
    vertex_buffers: Vec<VertexBufferBinding>,
    index_buffer: u64,
    index_format: u32,
    index_offset: u32,
    /// Query object between `Begin` and `End`.
    active_query: u64,
    draws: Vec<DrawCall>,
    tokens: Vec<CommandToken>,
    depth_clears: u32,
}

/// COM object table and the guest vtable addresses.
#[derive(Debug, Default)]
pub struct Com {
    objects: BTreeMap<u64, ComObject>,
    contexts: BTreeMap<u64, ContextState>,
    /// Recorded token streams by `ID3D11CommandList` object address.
    command_lists: BTreeMap<u64, Vec<CommandToken>>,
    /// Parsed DXBC by shader object address (for VS/CS execution paths).
    parsed_shaders: BTreeMap<u64, nexarch_graphics::shaders::TranslatedShader>,
    /// Stream-output declarations by geometry-shader object address.
    stream_outputs: BTreeMap<u64, Vec<SoDecl>>,
    /// Shared-resource handles by handle value (the object address itself
    /// is the minted handle): handle -> COM object.
    shared_handles: BTreeMap<u64, u64>,
    /// Input layouts by COM object address (element array copied at create).
    layouts: BTreeMap<u64, Vec<LayoutElement>>,
    /// State-object token words by COM object address (blend/depth/raster/
    /// sampler payloads, sampler without its slot word).
    states: BTreeMap<u64, Vec<u32>>,
    /// Swap-chain descriptions by COM object address.
    swapchains: BTreeMap<u64, SwapChainDesc>,
    /// Back-buffer COM textures by (swapchain, buffer index).
    swapchain_buffers: BTreeMap<(u64, u32), u64>,
    classes: BTreeMap<[u8; 16], ComKind>,
    /// Guest vtable arrays by (kind, guest pointer size in bytes).
    vtables: BTreeMap<(ComKind, u8), u64>,
    /// Mapped subresources: resource -> (subresource, byte offset).
    mapped: BTreeMap<u64, (u32, u64)>,
}

impl Com {
    /// Create empty COM state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of live COM objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Register a COM class id so `create_instance` can instantiate it.
    pub fn register_class(&mut self, clsid: [u8; 16], kind: ComKind) {
        self.classes.insert(clsid, kind);
    }

    /// Create an instance of a registered class, writing the object pointer to
    /// `*out_ptr`. Returns `REGDB_E_CLASSNOTREG` for an unknown class id.
    pub fn create_instance(&mut self, win32: &mut Win32, clsid_ptr: u64, out_ptr: u64) -> u64 {
        if clsid_ptr == 0 || out_ptr == 0 {
            return E_POINTER;
        }
        let mut clsid = [0u8; 16];
        if win32.memory.read(clsid_ptr, &mut clsid).is_err() {
            write_ptr(win32, out_ptr, 0);
            return REGDB_E_CLASSNOTREG;
        }
        match self.classes.get(&clsid).copied() {
            Some(kind) => {
                let object = create_object(win32, kind);
                if object == 0 {
                    write_ptr(win32, out_ptr, 0);
                    return E_FAIL;
                }
                write_ptr(win32, out_ptr, object);
                S_OK
            }
            None => {
                write_ptr(win32, out_ptr, 0);
                REGDB_E_CLASSNOTREG
            }
        }
    }

    /// Whether any bound pixel shader reads constant buffer 0.
    #[must_use]
    pub fn any_pixel_shader_reads_cb0(&self) -> bool {
        self.contexts.values().any(|state| {
            self.shader_reads_cb0(state.pixel_shader)
        })
    }

    /// Whether `shader`'s parsed DXBC reads constant buffer 0.
    #[must_use]
    pub fn shader_reads_cb0(&self, shader: u64) -> bool {
        self.parsed_shaders
            .get(&shader)
            .map_or(false, |parsed| parsed.reads_cb0)
    }

    /// Sorted distinct CB0 vec4 indices read by any bound pixel shader.
    #[must_use]
    pub fn pixel_shader_cb0_indices(&self) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        for state in self.contexts.values() {
            if let Some(parsed) = self.parsed_shaders.get(&state.pixel_shader) {
                for index in &parsed.cb0_read_indices {
                    if !out.contains(index) {
                        out.push(*index);
                    }
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// Recorded draw calls for a context (`indexed` selects `DrawIndexed`).
    #[must_use]
    pub fn context_draws(&self, context: u64, indexed: bool) -> u64 {
        self.contexts.get(&context).map_or(0, |c| {
            c.draws.iter().filter(|d| d.indexed == indexed).count() as u64
        })
    }

    /// Drain every recorded draw call (for the command-translator bridge).
    pub fn take_draw_calls(&mut self) -> Vec<DrawCall> {
        let mut calls = Vec::new();
        for state in self.contexts.values_mut() {
            calls.append(&mut state.draws);
        }
        calls
    }

    /// Drain the queued D3D11 command tokens in recording order.
    pub fn take_tokens(&mut self) -> Vec<CommandToken> {
        let mut tokens = Vec::new();
        for state in self.contexts.values_mut() {
            tokens.append(&mut state.tokens);
        }
        tokens
    }

    /// Resolve a render-target view to its texture: returns
    /// `(resource object, guest data, width, height, format)`.
    #[must_use]
    pub fn render_target_texture(&self, rtv: u64) -> Option<(u64, u64, u32, u32, u32)> {
        let view = self.objects.get(&rtv)?;
        let resource = self.objects.get(&view.data)?;
        if !resource.desc.texture {
            return None;
        }
        Some((
            view.data,
            resource.data,
            resource.desc.width,
            resource.desc.height,
            resource.desc.format,
        ))
    }

    /// Bump a resource's content version and return the new value.
    pub fn bump_resource_version(&mut self, resource: u64) -> u32 {
        match self.objects.get_mut(&resource) {
            Some(entry) => {
                entry.version = entry.version.saturating_add(1);
                entry.version
            }
            None => 0,
        }
    }

    /// Drain the pipeline state the command-translator bridge consumes:
    /// the last pixel shader and the number of recorded draw calls.
    pub fn take_context_summary(&mut self) -> (u64, u64) {
        let mut shader = 0;
        let mut draws = 0;
        for state in self.contexts.values_mut() {
            if state.pixel_shader != 0 {
                shader = state.pixel_shader;
            }
            draws += state.draws.len() as u64;
            state.draws.clear();
        }
        (shader, draws)
    }

    /// Recorded vertex buffer for a context slot.
    #[must_use]
    pub fn context_vertex_buffer(&self, context: u64, slot: usize) -> u64 {
        self.contexts
            .get(&context)
            .and_then(|c| c.vertex_buffers.get(slot).copied())
            .unwrap_or_default()
            .buffer
    }

    /// Recorded pixel shader for a context.
    #[must_use]
    pub fn context_pixel_shader(&self, context: u64) -> u64 {
        self.contexts.get(&context).map_or(0, |c| c.pixel_shader)
    }

    /// Number of queued command tokens for a context.
    #[must_use]
    pub fn context_token_count(&self, context: u64) -> usize {
        self.contexts.get(&context).map_or(0, |c| c.tokens.len())
    }

    /// Every guest 2D texture with its content version (see [`TextureUpload`]).
    #[must_use]
    pub fn texture_uploads(&self) -> Vec<TextureUpload> {
        self.objects
            .iter()
            .filter(|(_, object)| object.kind == ComKind::Texture2D)
            .map(|(&object, entry)| TextureUpload {
                object,
                data: entry.data,
                width: entry.desc.width,
                height: entry.desc.height,
                format: entry.desc.format,
                version: entry.version,
            })
            .collect()
    }

    /// Resolve a view (or resource) handle to the `ID3D11Texture2D` object
    /// behind it; `None` for buffers and unknown handles.
    #[must_use]
    pub fn texture_object_for(&self, handle: u64) -> Option<u64> {
        let object = self.objects.get(&handle)?;
        match object.kind {
            ComKind::Texture2D => Some(handle),
            ComKind::ShaderResourceView
            | ComKind::RenderTargetView
            | ComKind::DepthStencilView => {
                let resource = object.data;
                self.objects
                    .get(&resource)
                    .filter(|entry| entry.kind == ComKind::Texture2D)
                    .map(|_| resource)
            }
            _ => None,
        }
    }

    /// Constant buffers bound to the VS/PS/GS stages (see
    /// [`ConstantBufferUpload`]).
    #[must_use]
    pub fn constant_buffer_uploads(&self) -> Vec<ConstantBufferUpload> {
        let mut out = Vec::new();
        for state in self.contexts.values() {
            for (stage, buffers) in [
                (0u32, &state.vs_constant_buffers),
                (1, &state.ps_constant_buffers),
                (2, &state.gs_constant_buffers),
            ] {
                for (slot, buffer) in buffers.iter().enumerate() {
                    let Some(object) = self.objects.get(buffer) else {
                        continue;
                    };
                    if object.desc.texture || object.data == 0 {
                        continue;
                    }
                    out.push(ConstantBufferUpload {
                        stage,
                        slot: slot as u32,
                        data: object.data,
                        size: object.desc.byte_width.min(u64::from(u32::MAX)) as u32,
                        version: object.version,
                    });
                }
            }
        }
        out
    }

    /// Vtable address of an object (read from guest memory).
    #[must_use]
    pub fn vtable_of(&self, win32: &Win32, object: u64) -> u64 {
        let _ = &self.objects;
        read_ptr(win32, object)
    }
}

// ----- guest pointer helpers ----------------------------------------------

fn ptr_size(win32: &Win32) -> u32 {
    u32::from(win32.arch().bytes())
}

fn read_ptr(win32: &Win32, at: u64) -> u64 {
    if ptr_size(win32) == 8 {
        win32.memory.read_u64(at).unwrap_or(0)
    } else {
        u64::from(win32.memory.read_u32(at).unwrap_or(0))
    }
}

#[allow(clippy::cast_possible_truncation)]
fn write_ptr(win32: &mut Win32, at: u64, value: u64) {
    if at == 0 {
        return;
    }
    if ptr_size(win32) == 8 {
        let _ = win32.memory.write_u64(at, value);
    } else {
        let _ = win32.memory.write_u32(at, value as u32);
    }
}

fn read_u32(win32: &Win32, at: u64) -> u32 {
    win32.memory.read_u32(at).unwrap_or(0)
}

fn read_f32(win32: &Win32, at: u64) -> f32 {
    f32::from_bits(read_u32(win32, at))
}

fn read_pointer_array(win32: &Win32, address: u64, count: usize) -> Vec<u64> {
    if address == 0 || count == 0 {
        return Vec::new();
    }
    read_guest_pointers(&win32.memory, "d3d11", address, count, ptr_size(win32)).unwrap_or_default()
}

fn arg(args: &[u64], index: usize) -> u64 {
    args.get(index).copied().unwrap_or(0)
}

/// Upper bound for guest-supplied bind slot indices (HIGH-1): real
/// D3D11 stages bind at most 128 shader-resource views; anything at
/// or beyond this cap is dropped instead of resizing host vectors to
/// guest-controlled sizes (e.g. `VSSetConstantBuffers(0xFFFFFFFF)`).
const MAX_BIND_SLOT: usize = 256;

fn set_slot<T: Clone + Default>(slots: &mut Vec<T>, index: usize, value: T) {
    if index >= MAX_BIND_SLOT {
        return;
    }
    if slots.len() <= index {
        slots.resize(index + 1, T::default());
    }
    slots[index] = value;
}

fn push_tokens(state: &mut ContextState, tokens: Vec<CommandToken>) {
    if state.tokens.len() >= MAX_QUEUED_TOKENS {
        return;
    }
    let room = MAX_QUEUED_TOKENS - state.tokens.len();
    state.tokens.extend(tokens.into_iter().take(room));
}

// ----- object creation ----------------------------------------------------

fn create_object(win32: &mut Win32, kind: ComKind) -> u64 {
    create_object_with(win32, kind, 0, ResourceDesc::default())
}

fn create_object_with(
    win32: &mut Win32,
    kind: ComKind,
    data: u64,
    desc: ResourceDesc,
) -> u64 {
    let vtable = vtable_for(win32, kind);
    if vtable == 0 {
        return 0;
    }
    let object = win32
        .memory
        .allocate(0x20, Protect::ReadWrite)
        .unwrap_or(0);
    if object == 0 {
        return 0;
    }
    write_ptr(win32, object, vtable);
    win32.com.objects.insert(
        object,
        ComObject {
            kind,
            refs: 1,
            peer: 0,
            parent: 0,
            data,
            desc,
            version: 0,
        },
    );
    if kind == ComKind::Context {
        win32.com.contexts.insert(object, ContextState::default());
    }
    object
}

fn create_child(
    win32: &mut Win32,
    kind: ComKind,
    device: u64,
    data: u64,
    desc: ResourceDesc,
) -> u64 {
    let object = create_object_with(win32, kind, data, desc);
    if object != 0 {
        if let Some(entry) = win32.com.objects.get_mut(&object) {
            entry.peer = device;
        }
        if matches!(
            kind,
            ComKind::Buffer | ComKind::Texture1D | ComKind::Texture2D | ComKind::Texture3D
        ) && desc.misc_flags & 0x2 != 0
        {
            // D3D11_RESOURCE_MISC_SHARED: the object address doubles as
            // its shared handle (see OpenSharedResource/GetSharedHandle).
            win32.com.shared_handles.insert(object, object);
        }
    }
    object
}

fn shader_key(win32: &Win32, shader: u64) -> u32 {
    // State objects carry a packed `gfx_shade::MaterialKey`; 0 (Unlit with no
    // feature flags) is the safe default for shaders the CPU translator does
    // not understand.
    win32.com.objects.get(&shader).map_or(0, |o| o.desc.format)
}

// ----- ID3D11Device -------------------------------------------------------

fn device_create_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let initial = arg(args, 2);
    let out = arg(args, 3);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let byte_width = u64::from(read_u32(win32, desc)).max(4);
    if byte_width > MAX_RESOURCE_BYTES {
        return E_INVALIDARG;
    }
    let resource = ResourceDesc {
        width: byte_width as u32,
        byte_width,
        usage: read_u32(win32, desc + 4),
        bind_flags: read_u32(win32, desc + 8),
        cpu_flags: read_u32(win32, desc + 12),
        misc_flags: read_u32(win32, desc + 16),
        structure_stride: read_u32(win32, desc + 20),
        ..ResourceDesc::default()
    };
    let data = win32
        .memory
        .allocate(byte_width, Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return E_FAIL;
    }
    if initial != 0 {
        // D3D11_SUBRESOURCE_DATA { pSysMem, SysMemPitch, SysMemSlicePitch }.
        let source = read_ptr(win32, initial);
        if source != 0 {
            let mut bytes = vec![0u8; byte_width as usize];
            if win32.memory.read(source, &mut bytes).is_ok() {
                let _ = win32.memory.write(data, &bytes);
            }
        }
    }
    let object = create_child(win32, ComKind::Buffer, this, data, resource);
    if initial != 0 {
        if let Some(entry) = win32.com.objects.get_mut(&object) {
            entry.version = 1;
        }
    }
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_texture2d(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let initial = arg(args, 2);
    let out = arg(args, 3);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let format = read_u32(win32, desc + 16);
    let resource = ResourceDesc {
        texture: true,
        width: read_u32(win32, desc).clamp(1, 16384),
        height: read_u32(win32, desc + 4).clamp(1, 16384),
        mips: read_u32(win32, desc + 8).clamp(1, 32),
        array: read_u32(win32, desc + 12).clamp(1, 64),
        format,
        bytes_per_pixel: texel_size(format),
        usage: read_u32(win32, desc + 28),
        bind_flags: read_u32(win32, desc + 32),
        cpu_flags: read_u32(win32, desc + 36),
        misc_flags: read_u32(win32, desc + 40),
        ..ResourceDesc::default()
    };
    let total = resource.total_bytes();
    if total > MAX_RESOURCE_BYTES {
        return E_INVALIDARG;
    }
    let data = win32.memory.allocate(total, Protect::ReadWrite).unwrap_or(0);
    if data == 0 {
        return E_FAIL;
    }
    if initial != 0 {
        let entry = u64::from(ptr_size(win32)) + 8;
        let subresources = resource.mips * resource.array;
        for subresource in 0..subresources {
            let at = initial + u64::from(subresource) * entry;
            let source = read_ptr(win32, at);
            if source == 0 {
                continue;
            }
            let pitch = read_u32(win32, at + u64::from(ptr_size(win32)));
            copy_subresource(win32, &resource, data, subresource, source, pitch);
        }
    }
    let object = create_child(win32, ComKind::Texture2D, this, data, resource);
    if initial != 0 {
        if let Some(entry) = win32.com.objects.get_mut(&object) {
            entry.version = 1;
        }
    }
    write_ptr(win32, out, object);
    S_OK
}

/// `ID3D11Device::CreateTexture1D`: guest-backed 1D texture (height and
/// depth are 1; initial data is copied per subresource like 2D).
fn device_create_texture1d(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let initial = arg(args, 2);
    let out = arg(args, 3);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let format = read_u32(win32, desc + 12);
    let resource = ResourceDesc {
        texture: true,
        dimension: 1,
        width: read_u32(win32, desc).clamp(1, 16384),
        height: 1,
        mips: read_u32(win32, desc + 4).clamp(1, 32),
        array: read_u32(win32, desc + 8).clamp(1, 64),
        format,
        bytes_per_pixel: texel_size(format),
        usage: read_u32(win32, desc + 24),
        bind_flags: read_u32(win32, desc + 28),
        cpu_flags: read_u32(win32, desc + 32),
        misc_flags: read_u32(win32, desc + 36),
        ..ResourceDesc::default()
    };
    let total = resource.total_bytes();
    if total > MAX_RESOURCE_BYTES {
        return E_INVALIDARG;
    }
    let data = win32.memory.allocate(total, Protect::ReadWrite).unwrap_or(0);
    if data == 0 {
        return E_FAIL;
    }
    if initial != 0 {
        let entry = u64::from(ptr_size(win32)) + 8;
        for subresource in 0..resource.mips * resource.array {
            let at = initial + u64::from(subresource) * entry;
            let source = read_ptr(win32, at);
            if source != 0 {
                let pitch = read_u32(win32, at + u64::from(ptr_size(win32)));
                copy_subresource(win32, &resource, data, subresource, source, pitch);
            }
        }
    }
    let object = create_child(win32, ComKind::Texture1D, this, data, resource);
    write_ptr(win32, out, object);
    S_OK
}

/// `ID3D11Device::CreateTexture3D`: guest-backed 3D texture (initial
/// data is not copied; the storage is zero-filled).
fn device_create_texture3d(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 3);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let format = read_u32(win32, desc + 20);
    let resource = ResourceDesc {
        texture: true,
        dimension: 3,
        width: read_u32(win32, desc).clamp(1, 16384),
        height: read_u32(win32, desc + 4).clamp(1, 16384),
        depth: read_u32(win32, desc + 8).clamp(1, 2048),
        mips: read_u32(win32, desc + 12).clamp(1, 32),
        array: read_u32(win32, desc + 16).clamp(1, 64),
        format,
        bytes_per_pixel: texel_size(format),
        usage: read_u32(win32, desc + 32),
        bind_flags: read_u32(win32, desc + 36),
        cpu_flags: read_u32(win32, desc + 40),
        misc_flags: read_u32(win32, desc + 44),
        ..ResourceDesc::default()
    };
    let total = resource.total_bytes();
    if total > MAX_RESOURCE_BYTES {
        return E_INVALIDARG;
    }
    let data = win32.memory.allocate(total, Protect::ReadWrite).unwrap_or(0);
    if data == 0 {
        return E_FAIL;
    }
    let object = create_child(win32, ComKind::Texture3D, this, data, resource);
    write_ptr(win32, out, object);
    S_OK
}

/// `ID3D11Device::CreatePredicate`: an occlusion-predicate query object
/// (its data always reads back false; see `GetData`).
fn device_create_predicate(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let resource = ResourceDesc {
        format: 5, // D3D11_QUERY_OCCLUSION_PREDICATE
        ..ResourceDesc::default()
    };
    let object = create_child(win32, ComKind::Query, this, 0, resource);
    write_ptr(win32, out, object);
    S_OK
}

/// `ID3D11Device::CreateCounter`: a counter query object (values read
/// back as zero; see `GetData`).
fn device_create_counter(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let resource = ResourceDesc {
        format: read_u32(win32, desc),
        ..ResourceDesc::default()
    };
    let object = create_child(win32, ComKind::Query, this, 0, resource);
    write_ptr(win32, out, object);
    S_OK
}

/// `IDXGIResource::GetSharedHandle`: the wrapper's parent resource
/// address is its shared handle when it was created SHARED.
fn resource_get_shared_handle(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let parent = win32
        .com
        .objects
        .get(&arg(args, 0))
        .map_or(0, |o| o.parent);
    let handle = win32
        .com
        .shared_handles
        .iter()
        .find_map(|(handle, object)| (*object == parent).then_some(*handle));
    match handle {
        Some(handle) => {
            write_ptr(win32, out, handle);
            S_OK
        }
        None => DXGI_ERROR_NOT_FOUND,
    }
}

/// `ID3D11Device::OpenSharedResource`: reopen a shared resource by the
/// handle minted at creation (the same COM object, reference counted).
fn device_open_shared_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.com.shared_handles.get(&arg(args, 1)).copied() else {
        return E_INVALIDARG;
    };
    if let Some(entry) = win32.com.objects.get_mut(&object) {
        entry.refs = entry.refs.saturating_add(1);
    }
    write_ptr(win32, out, object);
    S_OK
}

/// `ID3D11Device::CheckCounterInfo`: no counters are detectable.
fn device_check_counter_info(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let _ = win32.memory.write(out, &[0u8; 12]);
    S_OK
}

/// `ID3D11Device::CheckCounter`: only the device-dependent counter is
/// accepted (and reported back unchanged); all values read as zero.
fn device_check_counter(win32: &mut Win32, args: &[u64]) -> u64 {
    let desc = arg(args, 1);
    if desc == 0 {
        return E_POINTER;
    }
    let counter = read_u32(win32, desc);
    if counter != 0x4000_0000 {
        return E_INVALIDARG;
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u32(arg(args, 2), counter);
        let _ = win32.memory.write_u32(arg(args, 2) + 4, read_u32(win32, desc + 4));
    }
    S_OK
}

fn copy_subresource(
    win32: &mut Win32,
    desc: &ResourceDesc,
    data: u64,
    subresource: u32,
    source: u64,
    source_pitch: u32,
) {
    let (width, height) = desc.subresource_dims(subresource);
    let row = u64::from(width) * u64::from(desc.bytes_per_pixel.max(1));
    if row == 0 || row > 1 << 20 {
        return;
    }
    let pitch = if source_pitch == 0 {
        row as u32
    } else {
        source_pitch
    };
    let offset = desc.subresource_offset(subresource);
    let mut row_bytes = vec![0u8; row as usize];
    for y in 0..u64::from(height) {
        if win32
            .memory
            .read(source + y * u64::from(pitch), &mut row_bytes)
            .is_err()
        {
            break;
        }
        if win32
            .memory
            .write(data + offset + y * row, &row_bytes)
            .is_err()
        {
            break;
        }
    }
}

fn device_create_shader(win32: &mut Win32, args: &[u64], kind: ComKind) -> u64 {
    let this = arg(args, 0);
    let bytecode = arg(args, 1);
    let length = arg(args, 2);
    // (this, bytecode, length, pClassLinkage, ppShaderOut): out is
    // arg 4 — arg 5 made every shader creation return E_POINTER.
    let out = arg(args, 4);
    if out == 0 {
        return E_POINTER;
    }
    // Packed `gfx_shade::MaterialKey` for the shader state tokens. The CPU
    // translator understands a subset of DXBC; unsupported shaders keep the
    // valid default key 0 (Unlit, no feature flags) instead of arbitrary bits.
    let mut material_key = 0u32;
    let mut parsed_shader = None;
    if bytecode != 0 && length != 0 {
        let capped = (length as usize).min(1 << 20);
        if let Ok(bytes) =
            read_guest_bytes(&win32.memory, "CreateShader", bytecode, capped, 1 << 20)
        {
            if let Ok(parsed) =
                nexarch_graphics::shaders::ShaderTranslator.translate_dxbc_detailed(&bytes)
            {
                material_key = parsed.material_key;
                parsed_shader = Some(parsed);
            }
        }
    }
    let desc = ResourceDesc {
        format: material_key,
        byte_width: length.min(1 << 20),
        ..ResourceDesc::default()
    };
    let object = create_child(win32, kind, this, bytecode, desc);
    if let Some(parsed) = parsed_shader {
        win32.com.parsed_shaders.insert(object, parsed);
    }
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_vertex_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::VertexShader)
}

fn device_create_pixel_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::PixelShader)
}

fn device_create_geometry_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::GeometryShader)
}

fn device_create_hull_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::HullShader)
}

fn device_create_domain_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::DomainShader)
}

fn device_create_compute_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_shader(win32, args, ComKind::ComputeShader)
}

/// One guest stream-output declaration entry (`D3D11_SO_DECLARATION_ENTRY`).
#[derive(Clone, Debug, Default)]
struct SoDecl {
    stream: u32,
    semantic: String,
    index: u32,
    start_component: u8,
    component_count: u8,
    output_slot: u8,
}

/// `CreateGeometryShaderWithStreamOutput`: create the geometry shader and
/// record its stream-output declarations. When the bytecode parses as a
/// geometry shader with `emit_stream`, the declarations drive capture at
/// draw time (see `execute_geometry_shader`); declaration strides are
/// honoured at creation time.
fn device_create_geometry_shader_with_stream_output(
    win32: &mut Win32,
    args: &[u64],
) -> u64 {
    let this = arg(args, 0);
    let bytecode = arg(args, 1);
    let length = arg(args, 2);
    let decls_ptr = arg(args, 3);
    let count = (arg(args, 4) as usize).min(64);
    let strides_out = arg(args, 5);
    // (this, bytecode, length, decls, count, strides,
    //  rasterizedStream, ppGeometryShader): out is arg 7.
    let out = arg(args, 7);
    if out == 0 {
        return E_POINTER;
    }
    let pointer = u64::from(ptr_size(win32));
    let stride = if pointer == 8 { 24 } else { 16 };
    let mut decls = Vec::with_capacity(count);
    for index in 0..count {
        let base = decls_ptr + index as u64 * stride;
        let name_ptr = read_ptr(win32, base + pointer);
        let semantic = read_guest_cstring(
            &win32.memory,
            "CreateGeometryShaderWithStreamOutput",
            name_ptr,
            64,
        )
        .unwrap_or_default();
        decls.push(SoDecl {
            stream: read_u32(win32, base),
            semantic,
            index: read_u32(win32, base + 2 * pointer),
            start_component: win32
                .memory
                .read_u8(base + 2 * pointer + 4)
                .unwrap_or(0),
            component_count: win32
                .memory
                .read_u8(base + 2 * pointer + 5)
                .unwrap_or(0),
            output_slot: win32
                .memory
                .read_u8(base + 2 * pointer + 6)
                .unwrap_or(0),
        });
    }
    // Per-stream strides back to the guest (4 bytes per component).
    if strides_out != 0 {
        for stream in 0..4u64 {
            let bytes: u32 = decls
                .iter()
                .filter(|decl| u64::from(decl.stream) == stream)
                .map(|decl| u32::from(decl.component_count) * 4)
                .sum();
            let _ = win32.memory.write_u32(strides_out + stream * 4, bytes);
        }
    }
    let mut material_key = 0u32;
    let mut parsed_shader = None;
    if bytecode != 0 && length != 0 {
        let capped = (length as usize).min(1 << 20);
        if let Ok(bytes) =
            read_guest_bytes(&win32.memory, "CreateGeometryShader", bytecode, capped, 1 << 20)
        {
            if let Ok(parsed) =
                nexarch_graphics::shaders::ShaderTranslator.translate_dxbc_detailed(&bytes)
            {
                material_key = parsed.material_key;
                parsed_shader = Some(parsed);
            }
        }
    }
    let desc = ResourceDesc {
        format: material_key,
        byte_width: length.min(1 << 20),
        ..ResourceDesc::default()
    };
    let object = create_child(win32, ComKind::GeometryShader, this, bytecode, desc);
    if let Some(parsed) = parsed_shader {
        win32.com.parsed_shaders.insert(object, parsed);
    }
    win32.com.stream_outputs.insert(object, decls);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_input_layout(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let elements_ptr = arg(args, 1);
    let count = (arg(args, 2) as usize).min(32);
    let out = arg(args, 5);
    if out == 0 {
        return E_POINTER;
    }
    // D3D11_INPUT_ELEMENT_DESC: pointer + 6 u32 fields, 32 bytes on x64
    // (8-byte alignment) and 28 bytes on x86.
    let pointer = u64::from(ptr_size(win32));
    let stride = if pointer == 8 { 32 } else { 28 };
    let mut elements = Vec::with_capacity(count);
    for i in 0..count {
        let base = elements_ptr + i as u64 * stride;
        let name_ptr = read_ptr(win32, base);
        let name = read_guest_cstring(&win32.memory, "CreateInputLayout", name_ptr, 256)
            .unwrap_or_default();
        let field = |index: u64| read_u32(win32, base + pointer + index * 4);
        elements.push(LayoutElement {
            semantic: semantic_code(&name),
            index: field(0),
            format: field(1),
            slot: field(2),
            offset: field(3),
            classification: field(4),
            step_rate: field(5),
        });
    }
    let object = create_child(win32, ComKind::InputLayout, this, 0, ResourceDesc::default());
    win32.com.layouts.insert(object, elements);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_sampler_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    // D3D11_SAMPLER_DESC: Filter, AddressU/V/W, MipLODBias, MaxAnisotropy,
    // ComparisonFunc, BorderColor[4], MinLOD, MaxLOD.
    let filter = sampler_filter_token(read_u32(win32, desc));
    let words = vec![
        filter,
        read_u32(win32, desc + 4),
        read_u32(win32, desc + 8),
        read_u32(win32, desc + 12),
        read_u32(win32, desc + 16),
        read_u32(win32, desc + 20),
        read_u32(win32, desc + 24),
        read_u32(win32, desc + 44),
        read_u32(win32, desc + 48),
    ];
    let object = create_child(win32, ComKind::SamplerState, this, 0, ResourceDesc::default());
    win32.com.states.insert(object, words);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_rasterizer_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let cull = read_u32(win32, desc + 4);
    let words = vec![
        read_u32(win32, desc),
        if cull == 0 { 0 } else { cull - 1 },
        read_u32(win32, desc + 8),
        read_u32(win32, desc + 12),
        read_u32(win32, desc + 16),
        read_u32(win32, desc + 20),
        read_u32(win32, desc + 24),
        read_u32(win32, desc + 28),
        read_u32(win32, desc + 32),
        read_u32(win32, desc + 36),
    ];
    let object = create_child(
        win32,
        ComKind::RasterizerState,
        this,
        0,
        ResourceDesc::default(),
    );
    win32.com.states.insert(object, words);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_blend_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    // D3D11_BLEND_DESC: AlphaToCoverageEnable, IndependentBlendEnable,
    // RenderTarget[8] (32 bytes each on every ABI: 7 enums + a u8 mask).
    let target = desc + 8;
    let words = vec![
        u32::from(read_u32(win32, target) != 0),
        read_u32(win32, target + 4),
        read_u32(win32, target + 8),
        read_u32(win32, target + 12),
        read_u32(win32, target + 16),
        read_u32(win32, target + 20),
        read_u32(win32, target + 24),
        read_u32(win32, target + 28) & 0xFF,
        read_u32(win32, desc),
    ];
    let object = create_child(win32, ComKind::BlendState, this, 0, ResourceDesc::default());
    win32.com.states.insert(object, words);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_depth_stencil_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    let words = vec![
        read_u32(win32, desc),
        read_u32(win32, desc + 4).min(1),
        read_u32(win32, desc + 8),
        read_u32(win32, desc + 12),
        read_u32(win32, desc + 16) & 0xFF,
        read_u32(win32, desc + 17) & 0xFF,
        read_u32(win32, desc + 20),
        read_u32(win32, desc + 24),
        read_u32(win32, desc + 28),
        read_u32(win32, desc + 32),
        read_u32(win32, desc + 36),
        read_u32(win32, desc + 40),
        read_u32(win32, desc + 44),
        read_u32(win32, desc + 48),
    ];
    let object = create_child(
        win32,
        ComKind::DepthStencilState,
        this,
        0,
        ResourceDesc::default(),
    );
    win32.com.states.insert(object, words);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_query(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let desc = arg(args, 1);
    let out = arg(args, 2);
    if desc == 0 || out == 0 {
        return E_POINTER;
    }
    // D3D11_QUERY_DESC { Query, MiscFlags }.
    let resource = ResourceDesc {
        format: read_u32(win32, desc),
        ..ResourceDesc::default()
    };
    let object = create_child(win32, ComKind::Query, this, 0, resource);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_view(win32: &mut Win32, args: &[u64], kind: ComKind) -> u64 {
    let this = arg(args, 0);
    let resource = arg(args, 1);
    let desc_ptr = arg(args, 2);
    let out = arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    let mut desc = ResourceDesc::default();
    if desc_ptr != 0 {
        desc.format = read_u32(win32, desc_ptr);
    }
    if let Some(entry) = win32.com.objects.get(&resource) {
        desc.width = entry.desc.width;
        desc.height = entry.desc.height;
        desc.bytes_per_pixel = entry.desc.bytes_per_pixel;
        desc.texture = entry.desc.texture;
    }
    let object = create_child(win32, kind, this, resource, desc);
    write_ptr(win32, out, object);
    S_OK
}

fn device_create_render_target_view(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_view(win32, args, ComKind::RenderTargetView)
}

fn device_create_shader_resource_view(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_view(win32, args, ComKind::ShaderResourceView)
}

fn device_create_depth_stencil_view(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_view(win32, args, ComKind::DepthStencilView)
}

fn device_create_unordered_access_view(win32: &mut Win32, args: &[u64]) -> u64 {
    device_create_view(win32, args, ComKind::UnorderedAccessView)
}

fn device_check_format_support(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    // Buffer/vertex/index/constant/sample/render-target/blend/mip/2D texture.
    let support = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x80 | 0x200 | 0x400 | 0x80000;
    let _ = win32.memory.write_u32(out, support);
    S_OK
}

fn device_get_feature_level(_win32: &mut Win32, _args: &[u64]) -> u64 {
    u64::from(D3D_FEATURE_LEVEL_11_0)
}

/// `GetCreationFlags` / `GetDeviceRemovedReason`: no flags and a healthy
/// device (0 == S_OK == D3D11_DEVICE_REMOVED_REASON_NONE).
fn device_get_zero(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

fn device_set_exception_mode(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn device_get_exception_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        let _ = win32.memory.write_u32(out, 0);
    }
    0
}

// ----- ID3D11DeviceContext ------------------------------------------------

fn context_vs_set_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let buffers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, buffer) in buffers.into_iter().enumerate() {
            set_slot(&mut state.vs_constant_buffers, start + i, buffer);
        }
    }
    0
}

fn context_ps_set_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let buffers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, buffer) in buffers.into_iter().enumerate() {
            set_slot(&mut state.ps_constant_buffers, start + i, buffer);
        }
    }
    0
}

fn context_gs_set_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let buffers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, buffer) in buffers.into_iter().enumerate() {
            set_slot(&mut state.gs_constant_buffers, start + i, buffer);
        }
    }
    0
}

fn context_gs_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let shader = arg(args, 1);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.geometry_shader = shader;
    }
    0
}

fn context_vs_set_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(128);
    let views = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, view) in views.into_iter().enumerate() {
            set_slot(&mut state.vs_shader_resources, start + i, view);
        }
    }
    0
}

fn context_gs_set_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(128);
    let views = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, view) in views.into_iter().enumerate() {
            set_slot(&mut state.gs_shader_resources, start + i, view);
        }
    }
    0
}

fn context_vs_set_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let samplers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, sampler) in samplers.into_iter().enumerate() {
            set_slot(&mut state.vs_samplers, start + i, sampler);
        }
    }
    0
}

fn context_gs_set_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let samplers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, sampler) in samplers.into_iter().enumerate() {
            set_slot(&mut state.gs_samplers, start + i, sampler);
        }
    }
    0
}

fn context_ps_set_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(128);
    let views = read_pointer_array(win32, arg(args, 3), count);
    let mut tokens = Vec::with_capacity(views.len());
    for (i, view) in views.iter().enumerate() {
        tokens.push((
            OP_SET_SHADER_RESOURCE,
            vec![
                (start + i) as u32,
                *view as u32,
                (*view >> 32) as u32,
            ],
        ));
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, view) in views.into_iter().enumerate() {
            set_slot(&mut state.ps_shader_resources, start + i, view);
        }
        push_tokens(state, tokens);
    }
    0
}

fn context_ps_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let shader = arg(args, 1);
    let key = shader_key(win32, shader);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.pixel_shader = shader;
        push_tokens(state, vec![(OP_SET_PIXEL_SHADER, vec![key])]);
    }
    0
}

fn context_vs_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let shader = arg(args, 1);
    let key = shader_key(win32, shader);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.vertex_shader = shader;
        push_tokens(state, vec![(OP_SET_VERTEX_SHADER, vec![key])]);
    }
    0
}

fn context_ps_set_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let samplers = read_pointer_array(win32, arg(args, 3), count);
    let mut tokens = Vec::new();
    for (i, sampler) in samplers.iter().enumerate() {
        if let Some(words) = win32.com.states.get(sampler) {
            let mut token = vec![(start + i) as u32];
            token.extend_from_slice(words);
            tokens.push((OP_SET_SAMPLER_STATE, token));
        }
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, sampler) in samplers.into_iter().enumerate() {
            set_slot(&mut state.ps_samplers, start + i, sampler);
        }
        push_tokens(state, tokens);
    }
    0
}

fn context_ia_set_input_layout(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let layout = arg(args, 1);
    let words = win32.com.layouts.get(&layout).map(|elements| layout_words(elements));
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.input_layout = layout;
        if let Some(words) = words {
            push_tokens(state, vec![(OP_SET_INPUT_LAYOUT, words)]);
        }
    }
    0
}

fn context_ia_set_vertex_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let buffers = read_pointer_array(win32, arg(args, 3), count);
    let strides = arg(args, 4);
    let offsets = arg(args, 5);
    let mut bindings = Vec::with_capacity(buffers.len());
    let mut tokens = Vec::with_capacity(buffers.len());
    for (i, buffer) in buffers.iter().enumerate() {
        let stride = if strides != 0 {
            read_u32(win32, strides + i as u64 * 4)
        } else {
            0
        };
        let offset = if offsets != 0 {
            read_u32(win32, offsets + i as u64 * 4)
        } else {
            0
        };
        bindings.push((
            start + i,
            VertexBufferBinding {
                buffer: *buffer,
                stride,
                offset,
            },
        ));
        tokens.push((
            OP_SET_VERTEX_BUFFER,
            vec![
                (start + i) as u32,
                *buffer as u32,
                (*buffer >> 32) as u32,
                stride,
                offset,
            ],
        ));
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (slot, binding) in bindings {
            set_slot(&mut state.vertex_buffers, slot, binding);
        }
        push_tokens(state, tokens);
    }
    0
}

fn context_ia_set_index_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let buffer = arg(args, 1);
    let format = arg(args, 2) as u32;
    let offset = arg(args, 3) as u32;
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.index_buffer = buffer;
        state.index_format = format;
        state.index_offset = offset;
        push_tokens(
            state,
            vec![(
                OP_SET_INDEX_BUFFER,
                vec![
                    buffer as u32,
                    (buffer >> 32) as u32,
                    u32::from(format == 1),
                    offset,
                ],
            )],
        );
    }
    0
}

fn context_ia_set_primitive_topology(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let topology = arg(args, 1) as u32;
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.topology = topology;
        push_tokens(state, vec![(OP_SET_TOPOLOGY, vec![topology])]);
    }
    0
}

fn context_om_set_render_targets(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let count = (arg(args, 1) as usize).min(8);
    let targets = read_pointer_array(win32, arg(args, 2), count);
    let depth = arg(args, 3);
    let first = targets.first().copied().unwrap_or(0);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.render_targets = targets;
        state.depth_stencil = depth;
        push_tokens(
            state,
            vec![(
                OP_SET_RENDER_TARGETS,
                vec![
                    first as u32,
                    (first >> 32) as u32,
                    depth as u32,
                    (depth >> 32) as u32,
                ],
            )],
        );
    }
    0
}

/// `OMSetRenderTargetsAndUnorderedAccessViews`: the render-target and
/// depth-stencil part is forwarded like `OMSetRenderTargets`; UAV bindings
/// have no CPU renderer equivalent.
fn context_om_set_render_targets_and_uavs(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let count = (arg(args, 1) as usize).min(8);
    let targets = read_pointer_array(win32, arg(args, 2), count);
    let depth = arg(args, 3);
    let first = targets.first().copied().unwrap_or(0);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.render_targets = targets;
        state.depth_stencil = depth;
        push_tokens(
            state,
            vec![(
                OP_SET_RENDER_TARGETS,
                vec![
                    first as u32,
                    (first >> 32) as u32,
                    depth as u32,
                    (depth >> 32) as u32,
                ],
            )],
        );
    }
    0
}

fn context_om_set_blend_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let object = arg(args, 1);
    let words = win32.com.states.get(&object).cloned();
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.blend_state = object;
        if let Some(words) = words {
            push_tokens(state, vec![(OP_SET_BLEND_STATE, words)]);
        }
    }
    0
}

fn context_om_set_depth_stencil_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let object = arg(args, 1);
    let words = win32.com.states.get(&object).cloned();
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.depth_stencil_state = object;
        if let Some(words) = words {
            push_tokens(state, vec![(OP_SET_DEPTH_STENCIL_STATE, words)]);
        }
    }
    0
}

fn context_rs_set_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let object = arg(args, 1);
    let words = win32.com.states.get(&object).cloned();
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.rasterizer_state = object;
        if let Some(words) = words {
            push_tokens(state, vec![(OP_SET_RASTERIZER_STATE, words)]);
        }
    }
    0
}

fn context_rs_set_viewports(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let count = (arg(args, 1) as usize).min(16);
    let pointer = arg(args, 2);
    let mut viewports = Vec::with_capacity(count);
    for i in 0..count {
        let at = pointer + i as u64 * 24;
        viewports.push([
            read_u32(win32, at),
            read_u32(win32, at + 4),
            read_u32(win32, at + 8),
            read_u32(win32, at + 12),
            read_u32(win32, at + 16),
            read_u32(win32, at + 20),
        ]);
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        // Guest `D3D11_VIEWPORT` fields are floats; the token stream carries
        // x/y/width/height as i32 words and the depths as float bits. The
        // stored state keeps the raw guest words.
        let tokens = viewports
            .iter()
            .map(|viewport| {
                let mut words = viewport.to_vec();
                for word in words.iter_mut().take(4) {
                    *word = f32::from_bits(*word) as i32 as u32;
                }
                (OP_SET_VIEWPORT, words)
            })
            .collect();
        state.viewports = viewports;
        push_tokens(state, tokens);
    }
    0
}

fn context_rs_set_scissor_rects(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let count = (arg(args, 1) as usize).min(16);
    let pointer = arg(args, 2);
    let mut rects = Vec::with_capacity(count);
    for i in 0..count {
        let at = pointer + i as u64 * 16;
        let left = read_u32(win32, at);
        let top = read_u32(win32, at + 4);
        let right = read_u32(win32, at + 8);
        let bottom = read_u32(win32, at + 12);
        rects.push([
            left,
            top,
            right.wrapping_sub(left),
            bottom.wrapping_sub(top),
        ]);
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        let tokens = rects
            .iter()
            .map(|rect| (OP_SET_SCISSOR, rect.to_vec()))
            .collect();
        state.scissors = rects;
        push_tokens(state, tokens);
    }
    0
}

fn context_map(win32: &mut Win32, args: &[u64]) -> u64 {
    let resource = arg(args, 1);
    let subresource = arg(args, 2) as u32;
    let out = arg(args, 5);
    let Some(object) = win32.com.objects.get(&resource) else {
        return E_INVALIDARG;
    };
    let (data, row_pitch, depth_pitch) = mapped_location(object, subresource);
    if out != 0 {
        // D3D11_MAPPED_SUBRESOURCE { pData, RowPitch, DepthPitch }.
        write_ptr(win32, out, data);
        let _ = win32.memory.write_u32(out + u64::from(ptr_size(win32)), row_pitch);
        let _ = win32
            .memory
            .write_u32(out + u64::from(ptr_size(win32)) + 4, depth_pitch);
    }
    win32.com.mapped.insert(resource, (subresource, data));
    S_OK
}

fn mapped_location(object: &ComObject, subresource: u32) -> (u64, u32, u32) {
    if object.desc.texture {
        let (width, height) = object.desc.subresource_dims(subresource);
        let offset = object.desc.subresource_offset(subresource);
        let row = width.saturating_mul(object.desc.bytes_per_pixel.max(1));
        (object.data + offset, row, row.saturating_mul(height))
    } else {
        let width = object.desc.byte_width as u32;
        (object.data, width, width)
    }
}

fn context_unmap(win32: &mut Win32, args: &[u64]) -> u64 {
    let resource = arg(args, 1);
    win32.com.mapped.remove(&resource);
    if let Some(object) = win32.com.objects.get_mut(&resource) {
        object.version = object.version.wrapping_add(1);
    }
    S_OK
}

fn context_update_subresource(win32: &mut Win32, args: &[u64]) -> u64 {
    let resource = arg(args, 1);
    let subresource = arg(args, 2) as u32;
    let box_ptr = arg(args, 3);
    let source = arg(args, 4);
    let source_row_pitch = arg(args, 5) as u32;
    let source_depth_pitch = arg(args, 6) as u32;
    let Some(object) = win32.com.objects.get(&resource) else {
        return E_INVALIDARG;
    };
    if source == 0 {
        return E_INVALIDARG;
    }
    let desc = object.desc;
    let data = object.data;
    if data == 0 {
        return E_FAIL;
    }
    if let Some(entry) = win32.com.objects.get_mut(&resource) {
        entry.version = entry.version.wrapping_add(1);
    }
    if !desc.texture {
        // D3D11_BOX { left, top, front, right, bottom, back }.
        let (left, right) = if box_ptr != 0 {
            (read_u32(win32, box_ptr), read_u32(win32, box_ptr + 12))
        } else {
            (0, desc.byte_width as u32)
        };
        let length = right.saturating_sub(left).min(desc.byte_width as u32);
        if length == 0 {
            return S_OK;
        }
        let mut bytes = vec![0u8; length as usize];
        if win32.memory.read(source, &mut bytes).is_err() {
            return E_FAIL;
        }
        let _ = win32.memory.write(data + u64::from(left), &bytes);
        return S_OK;
    }
    let (mip_width, mip_height) = desc.subresource_dims(subresource);
    let bpp = desc.bytes_per_pixel.max(1);
    let row_bytes = mip_width.saturating_mul(bpp);
    let (left, top, front, right, bottom, back) = if box_ptr != 0 {
        (
            read_u32(win32, box_ptr),
            read_u32(win32, box_ptr + 4),
            read_u32(win32, box_ptr + 8),
            read_u32(win32, box_ptr + 12),
            read_u32(win32, box_ptr + 16),
            read_u32(win32, box_ptr + 20),
        )
    } else {
        (0, 0, 0, mip_width, mip_height, 1)
    };
    let copy_width = right.saturating_sub(left).min(mip_width.saturating_sub(left));
    let copy_height = bottom.saturating_sub(top).min(mip_height.saturating_sub(top));
    if copy_width == 0 || copy_height == 0 {
        return S_OK;
    }
    let row = u64::from(copy_width) * u64::from(bpp);
    let src_pitch = if source_row_pitch == 0 {
        row as u32
    } else {
        source_row_pitch
    };
    let src_slice = if source_depth_pitch == 0 {
        u64::from(src_pitch) * u64::from(mip_height)
    } else {
        u64::from(source_depth_pitch)
    };
    let offset = desc.subresource_offset(subresource);
    let mut bytes = vec![0u8; row as usize];
    for z in 0..back.saturating_sub(front).max(1) {
        for y in 0..copy_height {
            let from = source
                + u64::from(z) * src_slice
                + u64::from(y) * u64::from(src_pitch)
                + u64::from(left) * u64::from(bpp);
            if win32.memory.read(from, &mut bytes).is_err() {
                return E_FAIL;
            }
            let to = data
                + offset
                + (u64::from(front + z) * u64::from(mip_height) + u64::from(top + y))
                    * u64::from(row_bytes)
                + u64::from(left) * u64::from(bpp);
            if win32.memory.write(to, &bytes).is_err() {
                return E_FAIL;
            }
        }
    }
    S_OK
}

fn context_copy_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    let destination = arg(args, 1);
    let source = arg(args, 2);
    let (Some(dst), Some(src)) = (
        win32.com.objects.get(&destination),
        win32.com.objects.get(&source),
    ) else {
        return E_INVALIDARG;
    };
    let length = dst.desc.total_bytes().min(src.desc.total_bytes());
    if length == 0 || length > MAX_RESOURCE_BYTES {
        return S_OK;
    }
    let (dst_data, src_data) = (dst.data, src.data);
    if dst_data == 0 || src_data == 0 {
        return E_FAIL;
    }
    let mut bytes = vec![0u8; length as usize];
    if win32.memory.read(src_data, &mut bytes).is_err() {
        return E_FAIL;
    }
    let _ = win32.memory.write(dst_data, &bytes);
    if let Some(entry) = win32.com.objects.get_mut(&destination) {
        entry.version = entry.version.wrapping_add(1);
    }
    S_OK
}

fn context_clear_render_target_view(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let color = arg(args, 2);
    let packed = Rgba8::from_f32(
        read_f32(win32, color),
        read_f32(win32, color + 4),
        read_f32(win32, color + 8),
        read_f32(win32, color + 12),
    )
    .to_u32();
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        push_tokens(state, vec![(OP_CLEAR, vec![packed])]);
    }
    0
}

fn context_clear_depth_stencil_view(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        // Accepted and counted; the CPU renderer has no depth buffer.
        state.depth_clears = state.depth_clears.saturating_add(1);
    }
    0
}

fn context_flush(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

/// `ID3D11DeviceContext::Begin`: start collecting into a query object.
fn context_begin(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let query = arg(args, 1);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.active_query = query;
    }
    0
}

/// `ID3D11DeviceContext::End`: mark the active query complete. The CPU
/// backend executes synchronously, so the result is available immediately.
fn context_end(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let query = match win32.com.contexts.get_mut(&this) {
        Some(state) => std::mem::take(&mut state.active_query),
        None => 0,
    };
    if let Some(object) = win32.com.objects.get_mut(&query) {
        // Query objects reuse `misc_flags` as the "result ready" flag.
        object.desc.misc_flags = 1;
    }
    0
}

/// `ID3D11DeviceContext::GetData`: copy a query result into guest memory.
/// Returns `S_FALSE` while the query has not completed.
fn context_get_data(win32: &mut Win32, args: &[u64]) -> u64 {
    const S_FALSE: u64 = 1;
    let query = arg(args, 1);
    let out = arg(args, 2);
    let size = arg(args, 3) as u32;
    let Some(object) = win32.com.objects.get(&query) else {
        return E_INVALIDARG;
    };
    let query_type = object.desc.format;
    let finished = object.desc.misc_flags != 0;
    if out == 0 || size == 0 {
        return E_INVALIDARG;
    }
    let write_u64 = |win32: &mut Win32, value: u64| {
        if size >= 8 {
            let _ = win32.memory.write_u64(out, value);
        } else if size >= 4 {
            let _ = win32.memory.write_u32(out, value as u32);
        }
    };
    match query_type {
        // D3D11_QUERY_EVENT
        0 => {
            if !finished {
                return S_FALSE;
            }
            if size >= 4 {
                let _ = win32.memory.write_u32(out, 1);
            }
        }
        // D3D11_QUERY_OCCLUSION / OCCLUSION_PREDICATE / BINARY_OCCLUSION
        1 | 2 => {
            if !finished {
                return S_FALSE;
            }
            write_u64(win32, 1);
        }
        // D3D11_QUERY_TIMESTAMP
        3 => write_u64(win32, win32.tick_count_ms()),
        // D3D11_QUERY_TIMESTAMP_DISJOINT { BOOL Disjoint; UINT64 Frequency }
        4 => {
            if size >= 4 {
                let _ = win32.memory.write_u32(out, 0);
            }
            if size >= 12 {
                let _ = win32.memory.write_u64(out + 4, 1_000);
            }
        }
        // D3D11_QUERY_PIPELINESTAT: eight UINT64 counters.
        6 => {
            if size >= 64 {
                let zeros = [0u8; 64];
                let _ = win32.memory.write(out, &zeros);
            }
        }
        // D3D11_QUERY_SO_STATISTICS: { UINT64 NumPrimitivesWritten; UINT64
        // PrimitivesStorageNeeded }.
        8 => {
            if size >= 16 {
                let zeros = [0u8; 16];
                let _ = win32.memory.write(out, &zeros);
            }
        }
        // PIPELINESTAT_STREAM and the SO stream counters are zero.
        _ => write_u64(win32, 0),
    }
    S_OK
}

fn context_draw(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 1) as u32;
    let start = arg(args, 2) as u32;
    draw_common(win32, arg(args, 0), false, count, start, 0)
}

fn context_draw_indexed(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 1) as u32;
    let start = arg(args, 2) as u32;
    let base = arg(args, 3) as i32;
    draw_common(win32, arg(args, 0), true, count, start, base)
}

/// `DrawInstanced`: the CPU backend has no per-instance vertex fetch, so
/// each instance is emitted as a repeated draw of the same vertices
/// (per-instance attributes are not distinguished).
fn context_draw_instanced(win32: &mut Win32, args: &[u64]) -> u64 {
    let per_instance = arg(args, 1) as u32;
    let instances = arg(args, 2) as u32;
    let start = arg(args, 3) as u32;
    for _ in 0..instances.min(1024) {
        draw_common(win32, arg(args, 0), false, per_instance, start, 0);
    }
    0
}

/// `DrawIndexedInstanced`: see [`context_draw_instanced`].
fn context_draw_indexed_instanced(win32: &mut Win32, args: &[u64]) -> u64 {
    let per_instance = arg(args, 1) as u32;
    let instances = arg(args, 2) as u32;
    let start = arg(args, 3) as u32;
    let base = arg(args, 4) as i32;
    for _ in 0..instances.min(1024) {
        draw_common(win32, arg(args, 0), true, per_instance, start, base);
    }
    0
}

/// `DrawAuto`: draw the index buffer from the current offset to its end.
fn context_draw_auto(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let (count, start) = {
        let Some(state) = win32.com.contexts.get(&this) else {
            return 0;
        };
        if state.index_buffer == 0 {
            return E_INVALIDARG;
        }
        let element = if state.index_format == 1 { 2 } else { 4 };
        let byte_width = win32
            .com
            .objects
            .get(&state.index_buffer)
            .map_or(0, |object| object.desc.byte_width);
        let start = state.index_offset / element;
        ((byte_width as u32 / element).saturating_sub(start), start)
    };
    draw_common(win32, this, true, count, start, 0)
}

/// `DrawIndexedInstancedIndirect`: read per-instance args from the buffer.
fn context_draw_indexed_instanced_indirect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(data) = win32.com.objects.get(&arg(args, 1)).map(|o| o.data) else {
        return 0;
    };
    if data == 0 {
        return 0;
    }
    let offset = arg(args, 2);
    let mut values = [0u32; 5];
    for (index, value) in values.iter_mut().enumerate() {
        *value = read_u32(win32, data + offset + 4 * index as u64);
    }
    for _ in 0..values[1].min(1024) {
        draw_common(win32, this, true, values[0], values[2], values[3] as i32);
    }
    0
}

/// `DrawInstancedIndirect`: read per-instance args from the buffer.
fn context_draw_instanced_indirect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let Some(data) = win32.com.objects.get(&arg(args, 1)).map(|o| o.data) else {
        return 0;
    };
    if data == 0 {
        return 0;
    }
    let offset = arg(args, 2);
    let mut values = [0u32; 4];
    for (index, value) in values.iter_mut().enumerate() {
        *value = read_u32(win32, data + offset + 4 * index as u64);
    }
    for _ in 0..values[1].min(1024) {
        draw_common(win32, this, false, values[0], values[2], 0);
    }
    0
}

/// Read one DXBC operand as a vec4 (shared by the compute and geometry
/// shader interpreters below). `inputs[r]` is input register r.
fn read_operand(
    win32: &Win32,
    operand: &Operand,
    temps: &[[u32; 4]],
    inputs: &[[u32; 4]],
    outputs: &[[u32; 4]],
    cb_addrs: &[u64],
    float_mode: bool,
) -> [u32; 4] {
    let index = operand.register_index().unwrap_or(0);
    let mut raw: [u32; 4] = match operand.operand_type {
        OperandType::Temp => temps.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Input => inputs.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Output => outputs.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Immediate32 => {
            let mut values = [0u32; 4];
            for (slot, value) in values.iter_mut().enumerate() {
                *value = operand.indices.get(slot).copied().unwrap_or(0);
            }
            values
        }
        OperandType::ConstantBuffer => {
            let cb = operand.indices.first().copied().unwrap_or(0) as usize;
            let vec4 = operand.indices.get(1).copied().unwrap_or(0);
            let base = cb_addrs.get(cb).copied().unwrap_or(0);
            if base == 0 {
                [0; 4]
            } else {
                let mut values = [0u32; 4];
                for (slot, value) in values.iter_mut().enumerate() {
                    *value = read_u32(win32, base + u64::from(vec4) * 16 + slot as u64 * 4);
                }
                values
            }
        }
        _ => [0; 4],
    };
    if operand.operand_type != OperandType::Immediate32 {
        let mut swizzled = [0u32; 4];
        for component in 0..usize::from(operand.components.max(1)) {
            let pick = ((operand.swizzle >> (2 * component)) & 0x3) as usize;
            swizzled[component] = raw[pick.min(3)];
        }
        raw = swizzled;
    }
    for value in &mut raw {
        *value = match operand.src_modifier {
            1 if float_mode => f32::from_bits(*value).abs().to_bits(),
            1 => (*value as i32).unsigned_abs(),
            2 if float_mode => *value ^ 0x8000_0000,
            2 => (*value).wrapping_neg(),
            3 if float_mode => f32::from_bits(*value).abs().to_bits() ^ 0x8000_0000,
            3 => (*value as i32).unsigned_abs().wrapping_neg(),
            _ => *value,
        };
    }
    raw
}

fn write_operand(
    operand: &Operand,
    temps: &mut [[u32; 4]],
    outputs: &mut [[u32; 4]],
    value: [u32; 4],
) {
    let index = operand.register_index().unwrap_or(0) as usize;
    let register = match operand.operand_type {
        OperandType::Temp => temps.get_mut(index),
        OperandType::Output => outputs.get_mut(index),
        _ => None,
    };
    if let Some(register) = register {
        for component in 0..4 {
            if operand.write_mask & (1 << component) != 0 {
                register[component] = value[component];
            }
        }
    }
}


/// `Dispatch`: execute the bound compute shader on the CPU over guest
/// UAV buffers. Supported subset: mov/add/iadd/mul/imul/and/or/xor/not/
/// movc/ld_raw/store_raw/ret plus declarations; anything else aborts
/// the dispatch before any thread runs.
fn context_dispatch(win32: &mut Win32, args: &[u64]) -> u64 {
    use nexarch_graphics::shaders::{Operand, OperandType, ShaderStage, TranslatedShader};

    let this = arg(args, 0);
    let groups = [
        arg(args, 1) as u32,
        arg(args, 2) as u32,
        arg(args, 3) as u32,
    ];
    if groups.iter().any(|&count| count == 0) {
        return 0;
    }
    let (cs, cb_objects, uav_views) = {
        let Some(state) = win32.com.contexts.get(&this) else {
            return 0;
        };
        (
            state.compute_shader,
            state.cs_constant_buffers.clone(),
            state.cs_uavs.clone(),
        )
    };
    if cs == 0 {
        return 0;
    }
    let Some(cs_object) = win32.com.objects.get(&cs).cloned() else {
        return 0;
    };
    let bytecode_ptr = cs_object.data;
    let length = cs_object.desc.byte_width as usize;
    if bytecode_ptr == 0 || length == 0 {
        return 0;
    }
    let Ok(bytes) = read_guest_bytes(
        &win32.memory,
        "Dispatch",
        bytecode_ptr,
        length.min(1 << 20),
        1 << 20,
    ) else {
        return 0;
    };
    let Ok(translated) = nexarch_graphics::shaders::ShaderTranslator
        .translate_dxbc_detailed(&bytes)
    else {
        return 0;
    };
    if translated.stage != ShaderStage::Compute {
        return 0;
    }
    // Thread-group size from dcl_thread_group (trailer xyz), default 1.
    let mut group_size = [1u32; 3];
    for instruction in &translated.instructions {
        if instruction.mnemonic == "dcl_thread_group" && instruction.trailer.len() >= 3 {
            group_size = [
                instruction.trailer[0].max(1),
                instruction.trailer[1].max(1),
                instruction.trailer[2].max(1),
            ];
        }
    }
    // Pre-scan: bail out before any thread runs on unsupported opcodes.
    for instruction in &translated.instructions {
        let mnemonic = instruction.mnemonic;
        let supported = matches!(
            mnemonic,
            "mov" | "add" | "iadd" | "mul" | "imul" | "and" | "or" | "xor" | "not" | "movc"
                | "ld_raw" | "store_raw" | "ld_uav_typed" | "store_uav_typed" | "atomic_and"
                | "atomic_or" | "atomic_xor" | "atomic_iadd" | "atomic_imax" | "atomic_imin"
                | "atomic_umax" | "atomic_umin" | "atomic_cmp_store" | "ret" | "nop" | "discard"
        ) || (mnemonic.starts_with("dcl_") && !mnemonic.contains("shared"));
        if !supported {
            return 0;
        }
    }
    let group_count =
        u64::from(groups[0]) * u64::from(groups[1]) * u64::from(groups[2]);
    let threads_per_group =
        u64::from(group_size[0]) * u64::from(group_size[1]) * u64::from(group_size[2]);
    if group_count.saturating_mul(threads_per_group) > (1 << 20) {
        return 0;
    }
    let cb_addrs: Vec<u64> = cb_objects
        .iter()
        .map(|b| win32.com.objects.get(b).map_or(0, |o| o.data))
        .collect();
    let uav_addrs: Vec<(u64, u64, u32, u32, u32)> = uav_views
        .iter()
        .map(|view| {
            let Some(view_object) = win32.com.objects.get(view) else {
                return (0, 0, 0, 0, 0);
            };
            let resource = view_object.data;
            let format = view_object.desc.format;
            win32
                .com
                .objects
                .get(&resource)
                .map_or((0, 0, 0, 0, 0), |o| {
                    (o.data, o.desc.byte_width, format, o.desc.width, o.desc.height)
                })
        })
        .collect();
    let temp_count = translated.temps.unwrap_or(64).clamp(1, 1024) as usize;

    for gz in 0..groups[2] {
        for gy in 0..groups[1] {
            for gx in 0..groups[0] {
                for tz in 0..group_size[2] {
                    for ty in 0..group_size[1] {
                        for tx in 0..group_size[0] {
                            let dispatch_id = [
                                gx * group_size[0] + tx,
                                gy * group_size[1] + ty,
                                gz * group_size[2] + tz,
                            ];
                            let inputs: [[u32; 4]; 3] = [
                                [dispatch_id[0], dispatch_id[1], dispatch_id[2], 1],
                                [tx, ty, tz, 1],
                                [gx, gy, gz, 1],
                            ];
                            let mut temps = vec![[0u32; 4]; temp_count];
                            let mut outputs = vec![[0u32; 4]; 8];
                            'thread: for instruction in &translated.instructions {
                                let ops = &instruction.operands;
                                match instruction.mnemonic {
                                    "ret" => break 'thread,
                                    "nop" | "discard" => {}
                                    m if m.starts_with("dcl_") => {}
                                    "mov" => {
                                        let value = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "add" | "iadd" | "mul" | "imul" | "and" | "or" | "xor" => {
                                        let float_mode = matches!(instruction.mnemonic, "add" | "mul");
                                        let lhs = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            float_mode,
                                        );
                                        let rhs = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            float_mode,
                                        );
                                        let mut value = [0u32; 4];
                                        for component in 0..4 {
                                            value[component] = match instruction.mnemonic {
                                                "add" => {
                                                    (f32::from_bits(lhs[component])
                                                        + f32::from_bits(rhs[component]))
                                                    .to_bits()
                                                }
                                                "mul" => {
                                                    (f32::from_bits(lhs[component])
                                                        * f32::from_bits(rhs[component]))
                                                    .to_bits()
                                                }
                                                "iadd" => {
                                                    lhs[component].wrapping_add(rhs[component])
                                                }
                                                "imul" => {
                                                    lhs[component].wrapping_mul(rhs[component])
                                                }
                                                "and" => lhs[component] & rhs[component],
                                                "or" => lhs[component] | rhs[component],
                                                _ => lhs[component] ^ rhs[component],
                                            };
                                        }
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "not" => {
                                        let src = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let value = src.map(|v| !v);
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "movc" => {
                                        let mask = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let when_true = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let when_false = read_operand(
                                            win32,
                                            &ops[3],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let mut value = [0u32; 4];
                                        for component in 0..4 {
                                            value[component] = if mask[component] != 0 {
                                                when_true[component]
                                            } else {
                                                when_false[component]
                                            };
                                        }
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "ld_raw" => {
                                        let index = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        )[0] as u64;
                                        let (data, size, _, _, _) = uav_addrs
                                            .get(ops[1].register_index().unwrap_or(0) as usize)
                                            .copied()
                                            .unwrap_or((0, 0, 0, 0, 0));
                                        let mut value = [0u32; 4];
                                        if data != 0 && index + 16 <= size {
                                            for (slot, word) in value.iter_mut().enumerate() {
                                                *word = read_u32(
                                                    win32,
                                                    data + index + slot as u64 * 4,
                                                );
                                            }
                                        }
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "store_raw" => {
                                        let index = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        )[0] as u64;
                                        let value = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let (data, size, _, _, _) = uav_addrs
                                            .get(ops[0].register_index().unwrap_or(0) as usize)
                                            .copied()
                                            .unwrap_or((0, 0, 0, 0, 0));
                                        if data != 0 && index + 16 <= size {
                                            for (slot, word) in value.iter().enumerate() {
                                                let _ = win32.memory.write_u32(
                                                    data + index + slot as u64 * 4,
                                                    *word,
                                                );
                                            }
                                        }
                                    }
                                    "ld_uav_typed" => {
                                        let coord = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let (data, size, format, width, height) = uav_addrs
                                            .get(ops[1].register_index().unwrap_or(0) as usize)
                                            .copied()
                                            .unwrap_or((0, 0, 0, 0, 0));
                                        let elem = u64::from(texel_size(format).max(1));
                                        let index = u64::from(coord[0])
                                            + u64::from(coord[1]) * u64::from(width.max(1))
                                            + u64::from(coord[2])
                                                * u64::from(width.max(1))
                                                * u64::from(height.max(1));
                                        let mut value = [0u32; 4];
                                        if data != 0 && index * elem + elem <= size {
                                            let count = (elem / 4).min(4) as usize;
                                            for slot in 0..count {
                                                value[slot] = read_u32(
                                                    win32,
                                                    data + index * elem + slot as u64 * 4,
                                                );
                                            }
                                        }
                                        write_operand(&ops[0], &mut temps, &mut outputs, value);
                                    }
                                    "store_uav_typed" => {
                                        let coord = read_operand(
                                            win32,
                                            &ops[1],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let value = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        );
                                        let (data, size, format, width, height) = uav_addrs
                                            .get(ops[0].register_index().unwrap_or(0) as usize)
                                            .copied()
                                            .unwrap_or((0, 0, 0, 0, 0));
                                        let elem = u64::from(texel_size(format).max(1));
                                        let index = u64::from(coord[0])
                                            + u64::from(coord[1]) * u64::from(width.max(1))
                                            + u64::from(coord[2])
                                                * u64::from(width.max(1))
                                                * u64::from(height.max(1));
                                        if data != 0 && index * elem + elem <= size {
                                            let count = (elem / 4).min(4) as usize;
                                            for slot in 0..count {
                                                let _ = win32.memory.write_u32(
                                                    data + index * elem + slot as u64 * 4,
                                                    value[slot],
                                                );
                                            }
                                        }
                                    }
                                    "atomic_and" | "atomic_or" | "atomic_xor" | "atomic_iadd"
                                    | "atomic_imax" | "atomic_imin" | "atomic_umax"
                                    | "atomic_umin" | "atomic_cmp_store" => {
                                        let addr = read_operand(
                                            win32,
                                            &ops[2],
                                            &temps,
                                            &inputs,
                                            &outputs,
                                            &cb_addrs,
                                            false,
                                        )[0] as u64;
                                        let (data, size, _, _, _) = uav_addrs
                                            .get(ops[0].register_index().unwrap_or(0) as usize)
                                            .copied()
                                            .unwrap_or((0, 0, 0, 0, 0));
                                        if data != 0 && addr + 4 <= size {
                                            let old = read_u32(win32, data + addr);
                                            let src = read_operand(
                                                win32,
                                                &ops[3],
                                                &temps,
                                                &inputs,
                                                &outputs,
                                                &cb_addrs,
                                                false,
                                            )[0];
                                            let new = match instruction.mnemonic {
                                                "atomic_and" => old & src,
                                                "atomic_or" => old | src,
                                                "atomic_xor" => old ^ src,
                                                "atomic_iadd" => old.wrapping_add(src),
                                                "atomic_imax" => {
                                                    (old as i32).max(src as i32) as u32
                                                }
                                                "atomic_imin" => {
                                                    (old as i32).min(src as i32) as u32
                                                }
                                                "atomic_umax" => old.max(src),
                                                "atomic_umin" => old.min(src),
                                                _ => {
                                                    // atomic_cmp_store: ops[3]=compare, ops[4]=source.
                                                    let replacement = read_operand(
                                                        win32,
                                                        &ops[4],
                                                        &temps,
                                                        &inputs,
                                                        &outputs,
                                                        &cb_addrs,
                                                        false,
                                                    )[0];
                                                    if old == src { replacement } else { old }
                                                }
                                            };
                                            let _ =
                                                win32.memory.write_u32(data + addr, new);
                                            if ops[1].operand_type != OperandType::Null {
                                                write_operand(
                                                    &ops[1],
                                                    &mut temps,
                                                    &mut outputs,
                                                    [old, 0, 0, 0],
                                                );
                                            }
                                        }
                                    }
                                    _ => break 'thread,
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    0
}

/// `DispatchIndirect`: see [`context_dispatch`].
fn context_dispatch_indirect(_win32: &mut Win32, _args: &[u64]) -> u64 {
    0
}

/// `CopySubresourceRegion` for 2D textures (subresource 0 semantics via
/// the desc helpers): copies the source box rows into the destination.
fn context_copy_subresource_region(win32: &mut Win32, args: &[u64]) -> u64 {
    let dst_res = arg(args, 1);
    let dst_sub = arg(args, 2) as u32;
    let dst_x = arg(args, 3) as u32;
    let dst_y = arg(args, 4) as u32;
    let src_res = arg(args, 6);
    let src_sub = arg(args, 7) as u32;
    let box_ptr = arg(args, 8);
    let (Some(dst), Some(src)) = (
        win32.com.objects.get(&dst_res).cloned(),
        win32.com.objects.get(&src_res).cloned(),
    ) else {
        return 0;
    };
    if dst.data == 0 || src.data == 0 {
        return 0;
    }
    let (src_w, src_h) = src.desc.subresource_dims(src_sub);
    let (dst_w, _dst_h) = dst.desc.subresource_dims(dst_sub);
    let (left, top, right, bottom) = if box_ptr == 0 {
        (0, 0, src_w, src_h)
    } else {
        (
            read_u32(win32, box_ptr),
            read_u32(win32, box_ptr + 4),
            read_u32(win32, box_ptr + 12).min(src_w),
            read_u32(win32, box_ptr + 16).min(src_h),
        )
    };
    if right <= left || bottom <= top || dst_x >= dst_w {
        return 0;
    }
    let width = (right - left).min(dst_w - dst_x);
    let height = bottom - top;
    let bpp = u64::from(dst.desc.bytes_per_pixel.max(1));
    let mut row = vec![0u8; (u64::from(width) * bpp) as usize];
    for y in 0..height {
        let src_off = src.desc.subresource_offset(src_sub)
            + (u64::from(top + y) * u64::from(src_w) + u64::from(left)) * bpp;
        let dst_off = dst.desc.subresource_offset(dst_sub)
            + (u64::from(dst_y + y) * u64::from(dst_w) + u64::from(dst_x)) * bpp;
        if win32.memory.read(src.data + src_off, &mut row).is_err() {
            break;
        }
        let _ = win32.memory.write(dst.data + dst_off, &row);
    }
    if let Some(object) = win32.com.objects.get_mut(&dst_res) {
        object.version = object.version.saturating_add(1);
    }
    0
}

/// `ResolveSubresource`: copy one subresource slice to the other (2D).
fn context_resolve_subresource(win32: &mut Win32, args: &[u64]) -> u64 {
    let dst_res = arg(args, 1);
    let dst_sub = arg(args, 2) as u32;
    let src_res = arg(args, 3);
    let src_sub = arg(args, 4) as u32;
    let (Some(dst), Some(src)) = (
        win32.com.objects.get(&dst_res).cloned(),
        win32.com.objects.get(&src_res).cloned(),
    ) else {
        return 0;
    };
    if dst.data == 0 || src.data == 0 {
        return 0;
    }
    let (src_w, src_h) = src.desc.subresource_dims(src_sub);
    let (dst_w, dst_h) = dst.desc.subresource_dims(dst_sub);
    let width = src_w.min(dst_w);
    let height = src_h.min(dst_h);
    let bpp = u64::from(dst.desc.bytes_per_pixel.max(1));
    let mut row = vec![0u8; (u64::from(width) * bpp) as usize];
    for y in 0..height {
        let src_off =
            src.desc.subresource_offset(src_sub) + u64::from(y) * u64::from(src_w) * bpp;
        let dst_off =
            dst.desc.subresource_offset(dst_sub) + u64::from(y) * u64::from(dst_w) * bpp;
        if win32.memory.read(src.data + src_off, &mut row).is_err() {
            break;
        }
        let _ = win32.memory.write(dst.data + dst_off, &row);
    }
    if let Some(object) = win32.com.objects.get_mut(&dst_res) {
        object.version = object.version.saturating_add(1);
    }
    0
}

/// `GenerateMips`: regenerate the mip chain of an RGBA8 texture by 2x2
/// box filtering from the previous level.
fn context_generate_mips(win32: &mut Win32, args: &[u64]) -> u64 {
    let view = arg(args, 1);
    let Some(resource_addr) = win32.com.objects.get(&view).map(|o| o.data) else {
        return 0;
    };
    let Some(resource) = win32.com.objects.get(&resource_addr).cloned() else {
        return 0;
    };
    let desc = resource.desc;
    if resource.data == 0 || desc.bytes_per_pixel != 4 {
        return 0;
    }
    for slice in 0..desc.array {
        for mip in 1..desc.mips {
            let prev_sub = (mip - 1) + slice * desc.mips;
            let sub = mip + slice * desc.mips;
            let (prev_w, prev_h) = desc.subresource_dims(prev_sub);
            let (width, height) = desc.subresource_dims(sub);
            if prev_w == 0 || prev_h == 0 || width == 0 || height == 0 {
                continue;
            }
            let mut previous = vec![0u8; (u64::from(prev_w * prev_h) * 4) as usize];
            if win32
                .memory
                .read(resource.data + desc.subresource_offset(prev_sub), &mut previous)
                .is_err()
            {
                continue;
            }
            let mut current = vec![0u8; (u64::from(width * height) * 4) as usize];
            for y in 0..height {
                for x in 0..width {
                    let mut sums = [0u32; 4];
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let sx = (x * 2 + dx).min(prev_w - 1) as usize;
                            let sy = (y * 2 + dy).min(prev_h - 1) as usize;
                            let off = (sy * prev_w as usize + sx) * 4;
                            for channel in 0..4 {
                                sums[channel] += u32::from(previous[off + channel]);
                            }
                        }
                    }
                    let doff = ((y * width + x) * 4) as usize;
                    for channel in 0..4 {
                        current[doff + channel] = (sums[channel] / 4) as u8;
                    }
                }
            }
            let _ = win32.memory.write(resource.data + desc.subresource_offset(sub), &current);
        }
    }
    if let Some(object) = win32.com.objects.get_mut(&resource_addr) {
        object.version = object.version.saturating_add(1);
    }
    0
}

/// `ClearUnorderedAccessViewUint/Float`: fill the view's resource with
/// the four supplied values repeated.
fn context_clear_uav(win32: &mut Win32, args: &[u64]) -> u64 {
    let view = arg(args, 1);
    let values_ptr = arg(args, 2);
    let Some(resource_addr) = win32.com.objects.get(&view).map(|o| o.data) else {
        return 0;
    };
    let Some(resource) = win32.com.objects.get(&resource_addr).cloned() else {
        return 0;
    };
    if resource.data == 0 {
        return 0;
    }
    let size = if resource.desc.texture {
        resource.desc.total_bytes()
    } else {
        resource.desc.byte_width
    };
    if size == 0 {
        return 0;
    }
    let mut pattern = [0u8; 16];
    if values_ptr != 0 {
        let _ = win32.memory.read(values_ptr, &mut pattern);
    }
    let mut chunk = vec![0u8; 4096];
    for (index, byte) in chunk.iter_mut().enumerate() {
        *byte = pattern[index % 16];
    }
    let mut written = 0u64;
    while written < size {
        let count = ((size - written).min(chunk.len() as u64)) as usize;
        if win32
            .memory
            .write(resource.data + written, &chunk[..count])
            .is_err()
        {
            break;
        }
        written += count as u64;
    }
    if let Some(object) = win32.com.objects.get_mut(&resource_addr) {
        object.version = object.version.saturating_add(1);
    }
    0
}

/// `CopyStructureCount`: append counters are never tracked, so the count
/// written to the destination buffer is zero.
fn context_copy_structure_count(win32: &mut Win32, args: &[u64]) -> u64 {
    if let Some(data) = win32.com.objects.get(&arg(args, 1)).map(|o| o.data) {
        if data != 0 {
            let _ = win32.memory.write_u32(data + arg(args, 2), 0);
        }
    }
    0
}

/// `HSSetShader`: recorded only (hull shaders are not executed).
fn context_hs_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.hull_shader = arg(args, 1);
    }
    0
}

/// `DSSetShader`: recorded only (domain shaders are not executed).
fn context_ds_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.domain_shader = arg(args, 1);
    }
    0
}

/// `CSSetShader`: recorded only (compute shaders are not executed).
fn context_cs_set_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.compute_shader = arg(args, 1);
    }
    0
}

/// `CSSetUnorderedAccessViews`: records the bound UAV views.
/// `CSSetConstantBuffers`: record bound compute constant buffers.
fn context_cs_set_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let start = arg(args, 1) as usize;
    let count = (arg(args, 2) as usize).min(16);
    let buffers = read_pointer_array(win32, arg(args, 3), count);
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        for (i, buffer) in buffers.into_iter().enumerate() {
            set_slot(&mut state.cs_constant_buffers, start + i, buffer);
        }
    }
    0
}

/// `CSGetConstantBuffers`: recorded compute constant buffers.
fn context_cs_get_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.cs_constant_buffers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_cs_set_uavs(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 2).min(64);
    let array = arg(args, 3);
    let step = u64::from(ptr_size(win32));
    let mut views = Vec::new();
    if array != 0 {
        for index in 0..count {
            views.push(read_ptr(win32, array + index * step));
        }
    }
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.cs_uavs = views;
    }
    0
}

/// `SOSetTargets`: record stream-output targets (capture not modelled).
fn context_so_set_targets(win32: &mut Win32, args: &[u64]) -> u64 {
    let count = arg(args, 1).min(64);
    let targets = read_pointer_array(win32, arg(args, 2), count as usize);
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.so_targets = targets;
        state.so_cursors.clear();
    }
    0
}

/// `SetPredication`: record the predicate query and expected value
/// (draws are not gated on it; predicate queries report no result).
fn context_set_predication(win32: &mut Win32, args: &[u64]) -> u64 {
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        state.predicate = arg(args, 1);
        state.predicate_value = arg(args, 2) != 0;
    }
    0
}

/// Shared shader getter: write the shader pointer, a null class-instance
/// array and a zero instance count.
fn write_shader_getter(win32: &mut Win32, args: &[u64], shader: u64) {
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), shader);
    }
    if arg(args, 2) != 0 {
        write_ptr(win32, arg(args, 2), 0);
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), 0);
    }
}

/// Write `values` (null-padded to `count`) into a guest pointer array.
fn write_object_array(win32: &mut Win32, out: u64, values: &[u64], count: usize) {
    if out == 0 {
        return;
    }
    let step = u64::from(ptr_size(win32));
    for index in 0..count {
        let value = values.get(index).copied().unwrap_or(0);
        write_ptr(win32, out + index as u64 * step, value);
    }
}

/// Segment getter for the recorded per-stage pointer arrays: args are
/// `(this, start_slot, num, out_array)`.
fn array_getter(win32: &mut Win32, args: &[u64], values: &[u64]) {
    let start = arg(args, 1) as usize;
    let count = arg(args, 2) as usize;
    let segment: Vec<u64> = (0..count)
        .map(|i| values.get(start + i).copied().unwrap_or(0))
        .collect();
    write_object_array(win32, arg(args, 3), &segment, count);
}

fn context_vs_get_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.vs_constant_buffers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_ps_get_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.ps_shader_resources.clone());
    array_getter(win32, args, &values);
    0
}

fn context_ps_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.pixel_shader);
    write_shader_getter(win32, args, shader);
    0
}

fn context_ps_get_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.ps_samplers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_vs_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.vertex_shader);
    write_shader_getter(win32, args, shader);
    0
}

fn context_ps_get_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.ps_constant_buffers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_ia_get_input_layout(win32: &mut Win32, args: &[u64]) -> u64 {
    let layout = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.input_layout);
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), layout);
    }
    0
}

fn context_ia_get_vertex_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let start = arg(args, 1) as usize;
    let count = arg(args, 2) as usize;
    let buffers = arg(args, 3);
    let strides = arg(args, 4);
    let offsets = arg(args, 5);
    let bindings = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.vertex_buffers.clone());
    let step = u64::from(ptr_size(win32));
    for index in 0..count {
        let binding = bindings.get(start + index);
        if buffers != 0 {
            write_ptr(
                win32,
                buffers + index as u64 * step,
                binding.map_or(0, |b| b.buffer),
            );
        }
        if strides != 0 {
            let _ = win32.memory.write_u32(
                strides + index as u64 * 4,
                binding.map_or(0, |b| b.stride),
            );
        }
        if offsets != 0 {
            let _ = win32.memory.write_u32(
                offsets + index as u64 * 4,
                binding.map_or(0, |b| b.offset),
            );
        }
    }
    0
}

fn context_ia_get_index_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let (buffer, format, offset) = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or((0, 0, 0), |s| (s.index_buffer, s.index_format, s.index_offset));
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), buffer);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u32(arg(args, 2), format);
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), offset);
    }
    0
}

fn context_gs_get_constant_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.gs_constant_buffers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_gs_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.geometry_shader);
    write_shader_getter(win32, args, shader);
    0
}

fn context_ia_get_primitive_topology(win32: &mut Win32, args: &[u64]) -> u64 {
    let topology = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.topology);
    if arg(args, 1) != 0 {
        let _ = win32.memory.write_u32(arg(args, 1), topology);
    }
    0
}

fn context_vs_get_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.vs_shader_resources.clone());
    array_getter(win32, args, &values);
    0
}

fn context_vs_get_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.vs_samplers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_get_predication(win32: &mut Win32, args: &[u64]) -> u64 {
    let (predicate, value) = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or((0, false), |s| (s.predicate, s.predicate_value));
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), predicate);
    }
    if arg(args, 2) != 0 {
        let _ = win32
            .memory
            .write_u32(arg(args, 2), u32::from(value));
    }
    0
}

fn context_gs_get_shader_resources(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.gs_shader_resources.clone());
    array_getter(win32, args, &values);
    0
}

fn context_gs_get_samplers(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.gs_samplers.clone());
    array_getter(win32, args, &values);
    0
}

fn context_om_get_render_targets(win32: &mut Win32, args: &[u64]) -> u64 {
    let (targets, depth_stencil) = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(
            || (Vec::new(), 0),
            |s| (s.render_targets.clone(), s.depth_stencil),
        );
    write_object_array(win32, arg(args, 2), &targets, arg(args, 1) as usize);
    if arg(args, 3) != 0 {
        write_ptr(win32, arg(args, 3), depth_stencil);
    }
    0
}

fn context_om_get_render_targets_and_uavs(win32: &mut Win32, args: &[u64]) -> u64 {
    let (targets, depth_stencil) = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(
            || (Vec::new(), 0),
            |s| (s.render_targets.clone(), s.depth_stencil),
        );
    write_object_array(win32, arg(args, 2), &targets, arg(args, 1) as usize);
    if arg(args, 3) != 0 {
        write_ptr(win32, arg(args, 3), depth_stencil);
    }
    // Unordered-access views bound through OM are not tracked; report
    // nulls and zero initial counts.
    write_object_array(win32, arg(args, 6), &[], arg(args, 5) as usize);
    if arg(args, 7) != 0 {
        for index in 0..arg(args, 5).min(64) {
            let _ = win32.memory.write_u32(arg(args, 7) + index * 4, 0);
        }
    }
    0
}

fn context_om_get_blend_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let blend = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.blend_state);
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), blend);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write(arg(args, 2), &[0u8; 16]);
    }
    if arg(args, 3) != 0 {
        let _ = win32.memory.write_u32(arg(args, 3), u32::MAX);
    }
    0
}

fn context_om_get_depth_stencil_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let state = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.depth_stencil_state);
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), state);
    }
    if arg(args, 2) != 0 {
        let _ = win32.memory.write_u32(arg(args, 2), 0);
    }
    0
}

fn context_so_get_targets(win32: &mut Win32, args: &[u64]) -> u64 {
    let targets = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.so_targets.clone());
    write_object_array(win32, arg(args, 2), &targets, arg(args, 1) as usize);
    if arg(args, 3) != 0 {
        for index in 0..arg(args, 1).min(64) {
            let _ = win32.memory.write_u32(arg(args, 3) + index * 4, 0);
        }
    }
    0
}

fn context_rs_get_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let rasterizer = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.rasterizer_state);
    if arg(args, 1) != 0 {
        write_ptr(win32, arg(args, 1), rasterizer);
    }
    0
}

fn context_rs_get_viewports(win32: &mut Win32, args: &[u64]) -> u64 {
    let count_ptr = arg(args, 1);
    let out = arg(args, 2);
    if count_ptr == 0 {
        return 0;
    }
    let capacity = read_u32(win32, count_ptr) as usize;
    let viewports = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.viewports.clone());
    let written = capacity.min(viewports.len());
    if out != 0 {
        for (index, viewport) in viewports.iter().take(written).enumerate() {
            for (word_index, word) in viewport.iter().enumerate() {
                let _ = win32
                    .memory
                    .write_u32(out + (index * 6 + word_index) as u64 * 4, *word);
            }
        }
    }
    let _ = win32.memory.write_u32(count_ptr, written as u32);
    0
}

fn context_rs_get_scissor_rects(win32: &mut Win32, args: &[u64]) -> u64 {
    let count_ptr = arg(args, 1);
    let out = arg(args, 2);
    if count_ptr == 0 {
        return 0;
    }
    let capacity = read_u32(win32, count_ptr) as usize;
    let scissors = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.scissors.clone());
    let written = capacity.min(scissors.len());
    if out != 0 {
        for (index, rect) in scissors.iter().take(written).enumerate() {
            for (word_index, word) in rect.iter().enumerate() {
                let _ = win32
                    .memory
                    .write_u32(out + (index * 4 + word_index) as u64 * 4, *word);
            }
        }
    }
    let _ = win32.memory.write_u32(count_ptr, written as u32);
    0
}

/// Getter for a stage array that is not tracked: report nulls.
fn context_null_array_getter(win32: &mut Win32, args: &[u64]) -> u64 {
    write_object_array(win32, arg(args, 3), &[], arg(args, 2) as usize);
    0
}

fn context_hs_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.hull_shader);
    write_shader_getter(win32, args, shader);
    0
}

fn context_ds_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.domain_shader);
    write_shader_getter(win32, args, shader);
    0
}

fn context_cs_get_uavs(win32: &mut Win32, args: &[u64]) -> u64 {
    let values = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or_else(Vec::new, |s| s.cs_uavs.clone());
    array_getter(win32, args, &values);
    0
}

fn context_cs_get_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let shader = win32
        .com
        .contexts
        .get(&arg(args, 0))
        .map_or(0, |s| s.compute_shader);
    write_shader_getter(win32, args, shader);
    0
}

/// `ID3D11Device::CreateDeferredContext`: a fresh context whose draws
/// are captured into a command list instead of executing immediately.
fn device_create_deferred_context(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let object = create_object(win32, ComKind::Context);
    if object == 0 {
        return E_FAIL;
    }
    let device = arg(args, 0);
    if let Some(entry) = win32.com.objects.get_mut(&object) {
        entry.parent = device;
    }
    write_ptr(win32, out, object);
    S_OK
}

/// `FinishCommandList`: capture the deferred context's queued tokens.
fn context_finish_command_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let tokens = match win32.com.contexts.get_mut(&arg(args, 0)) {
        Some(state) => std::mem::take(&mut state.tokens),
        None => Vec::new(),
    };
    let list = create_object(win32, ComKind::CommandList);
    if list == 0 {
        return E_FAIL;
    }
    win32.com.command_lists.insert(list, tokens);
    write_ptr(win32, out, list);
    S_OK
}

/// `ExecuteCommandList`: replay a captured command list on this context.
fn context_execute_command_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let tokens = win32
        .com
        .command_lists
        .get(&arg(args, 1))
        .cloned()
        .unwrap_or_default();
    if let Some(state) = win32.com.contexts.get_mut(&arg(args, 0)) {
        push_tokens(state, tokens);
    }
    0
}

fn draw_common(
    win32: &mut Win32,
    this: u64,
    indexed: bool,
    count: u32,
    start: u32,
    base: i32,
) -> u64 {
    let mut tokens = Vec::new();
    if let Some(state) = win32.com.contexts.get(&this) {
        tokens = state_snapshot_tokens(win32, state, indexed);
        if let Some(token) = draw_token(win32, state, indexed, count, start, base) {
            tokens.push(token);
        }
    }
    if let Some(state) = win32.com.contexts.get_mut(&this) {
        state.draws.push(DrawCall {
            indexed,
            count,
            start,
            base,
        });
        push_tokens(state, tokens);
    }
    capture_stream_output(win32, this, indexed, count, start, base);
    0
}

/// Group a draw's vertex order into primitives for geometry-shader input.
/// Topology codes follow `D3D11_PRIMITIVE_TOPOLOGY`; unknown codes (and the
/// unset default 0) yield one-vertex primitives, matching the legacy
/// per-vertex capture behaviour.
fn primitive_groups(order: &[u32], topology: u32) -> Vec<Vec<u32>> {
    let (size, slide): (usize, bool) = match topology {
        1 => (1, false),     // point list
        2 => (2, false),     // line list
        3 => (2, true),      // line strip
        4 => (3, false),     // triangle list
        5 => (3, true),      // triangle strip
        10 => (4, false),    // line list with adjacency
        11 => (4, true),     // line strip with adjacency
        12 => (6, false),    // triangle list with adjacency
        13 => (6, true),     // triangle strip with adjacency
        _ => (1, false),
    };
    if order.is_empty() {
        return Vec::new();
    }
    if slide {
        order.windows(size).map(<[u32]>::to_vec).collect()
    } else {
        order
            .chunks(size)
            .filter(|chunk| chunk.len() == size)
            .map(<[u32]>::to_vec)
            .collect()
    }
}

/// Semantic name without a leading `SV_` system-value prefix.
fn strip_sv_prefix(name: &str) -> &str {
    if name.len() >= 3 && name[..3].eq_ignore_ascii_case("SV_") {
        &name[3..]
    } else {
        name
    }
}

/// Execute the bound geometry shader over one draw for stream output.
/// Returns `true` when the GS ran (captured through its `emit_stream`
/// flow); `false` leaves the caller on the attribute-passthrough path
/// (no parsed GS, no `emit_stream`, or an opcode outside the supported
/// mov/arithmetic subset — pre-scanned so nothing is emitted partially).
///
/// Per primitive (grouped by topology) the input register file is
/// harvested from the input layout: through the GS `ISGN` signature when
/// present (register -> semantic), otherwise in layout-element order.
/// Input operands may address the replicated register space
/// (`v<vertex*regs+reg>`) or the two-index `[vertex, register]` form.
#[allow(clippy::too_many_arguments)]
fn execute_geometry_shader(
    win32: &mut Win32,
    this: u64,
    order: &[u32],
    decls: &[SoDecl],
    layout: &[LayoutElement],
    bindings: &[VertexBufferBinding],
    targets: &[u64],
    topology: u32,
    gs_cbs: &[u64],
    parsed_gs: Option<&nexarch_graphics::shaders::TranslatedShader>,
) -> bool {
    use nexarch_graphics::shaders::ShaderStage;

    let Some(parsed) = parsed_gs else {
        return false;
    };
    if parsed.stage != ShaderStage::Geometry {
        return false;
    }
    if !parsed
        .instructions
        .iter()
        .any(|instruction| instruction.mnemonic == "emit_stream")
    {
        return false;
    }
    for instruction in &parsed.instructions {
        let mnemonic = instruction.mnemonic;
        let supported = matches!(
            mnemonic,
            "mov" | "add" | "sub" | "mul" | "div" | "mad" | "min" | "max" | "dp2" | "dp3"
                | "dp4" | "iadd" | "imul" | "and" | "or" | "xor" | "not" | "movc"
                | "emit_stream" | "cut_stream" | "ret" | "nop" | "discard"
        ) || (mnemonic.starts_with("dcl_") && !mnemonic.contains("shared"));
        if !supported {
            return false;
        }
    }

    let read_attr = |win32: &Win32, element: &LayoutElement, vertex: u32| -> [u32; 4] {
        let mut value = [0u32; 4];
        let Some(binding) = bindings.get(element.slot as usize) else {
            return value;
        };
        if binding.buffer == 0 {
            return value;
        }
        let Some(buffer) = win32.com.objects.get(&binding.buffer) else {
            return value;
        };
        if buffer.data == 0 {
            return value;
        }
        let stride = if binding.stride != 0 {
            binding.stride
        } else {
            layout_stride(layout, element.slot)
        };
        let src = buffer.data
            + u64::from(binding.offset)
            + u64::from(stride) * u64::from(vertex)
            + u64::from(element.offset);
        for (slot, word) in value.iter_mut().enumerate() {
            *word = read_u32(win32, src + slot as u64 * 4);
        }
        value
    };

    // Distinct input-signature registers, ascending; empty means the
    // layout-order fallback register space.
    let mut sig_regs: Vec<u32> = parsed.inputs.iter().map(|e| e.register).collect();
    sig_regs.sort_unstable();
    sig_regs.dedup();
    let use_sig = !sig_regs.is_empty();
    let reg_space: usize = if use_sig {
        (sig_regs.iter().max().copied().unwrap_or(0) as usize + 1).min(1024)
    } else {
        layout.len().max(1)
    };
    let harvest = |win32: &Win32, vertex: u32| -> Vec<[u32; 4]> {
        let mut file = vec![[0u32; 4]; reg_space];
        if use_sig {
            for reg in &sig_regs {
                let Some(sig) = parsed.inputs.iter().find(|e| e.register == *reg) else {
                    continue;
                };
                let element = layout.iter().find(|e| {
                    e.semantic == semantic_code(strip_sv_prefix(&sig.name))
                        && e.index == sig.semantic_index
                });
                if let Some(element) = element {
                    file[*reg as usize] = read_attr(win32, element, vertex);
                }
            }
        } else {
            for (slot, element) in layout.iter().enumerate() {
                file[slot] = read_attr(win32, element, vertex);
            }
        }
        file
    };

    fn gs_input_value(
        operand: &Operand,
        prim_inputs: &[Vec<[u32; 4]>],
        reg_space: usize,
    ) -> [u32; 4] {
        let pick = |vertex: usize, reg: usize| {
            prim_inputs
                .get(vertex)
                .and_then(|file| file.get(reg))
                .copied()
                .unwrap_or([0; 4])
        };
        if operand.indices.len() >= 2 {
            let (a, b) = (
                operand.indices[0] as usize,
                operand.indices[1] as usize,
            );
            // [vertex, register] first, then [register, vertex].
            if a < prim_inputs.len() && b < reg_space {
                return pick(a, b);
            }
            if b < prim_inputs.len() && a < reg_space {
                return pick(b, a);
            }
            return [0; 4];
        }
        let index = operand.indices.first().copied().unwrap_or(0) as usize;
        let rs = reg_space.max(1);
        pick(index / rs, index % rs)
    }

    fn read_gs_operand(
        win32: &Win32,
        operand: &Operand,
        temps: &[[u32; 4]],
        prim_inputs: &[Vec<[u32; 4]>],
        reg_space: usize,
        outputs: &[[u32; 4]],
        cb_addrs: &[u64],
        float_mode: bool,
    ) -> [u32; 4] {
        let index = operand.register_index().unwrap_or(0);
        let mut raw: [u32; 4] = match operand.operand_type {
            OperandType::Temp => temps.get(index as usize).copied().unwrap_or([0; 4]),
            OperandType::Input => gs_input_value(operand, prim_inputs, reg_space),
            OperandType::Output => outputs.get(index as usize).copied().unwrap_or([0; 4]),
            OperandType::Immediate32 => {
                let mut values = [0u32; 4];
                for (slot, value) in values.iter_mut().enumerate() {
                    *value = operand.indices.get(slot).copied().unwrap_or(0);
                }
                values
            }
            OperandType::ConstantBuffer => {
                let cb = operand.indices.first().copied().unwrap_or(0) as usize;
                let vec4 = operand.indices.get(1).copied().unwrap_or(0);
                let base = cb_addrs.get(cb).copied().unwrap_or(0);
                if base == 0 {
                    [0; 4]
                } else {
                    let mut values = [0u32; 4];
                    for (slot, value) in values.iter_mut().enumerate() {
                        *value = read_u32(win32, base + u64::from(vec4) * 16 + slot as u64 * 4);
                    }
                    values
                }
            }
            _ => [0; 4],
        };
        if operand.operand_type != OperandType::Immediate32 {
            let mut swizzled = [0u32; 4];
            for component in 0..usize::from(operand.components.max(1)) {
                let pick = ((operand.swizzle >> (2 * component)) & 0x3) as usize;
                swizzled[component] = raw[pick.min(3)];
            }
            raw = swizzled;
        }
        for value in &mut raw {
            *value = match operand.src_modifier {
                1 if float_mode => f32::from_bits(*value).abs().to_bits(),
                1 => (*value as i32).unsigned_abs(),
                2 if float_mode => *value ^ 0x8000_0000,
                2 => (*value).wrapping_neg(),
                3 if float_mode => f32::from_bits(*value).abs().to_bits() ^ 0x8000_0000,
                3 => (*value as i32).unsigned_abs().wrapping_neg(),
                _ => *value,
            };
        }
        raw
    }

    let cb_addrs: Vec<u64> = gs_cbs
        .iter()
        .map(|b| win32.com.objects.get(b).map_or(0, |o| o.data))
        .collect();
    let temp_count = parsed.temps.unwrap_or(64).clamp(64, 1024) as usize;
    let out_count = parsed
        .outputs
        .iter()
        .map(|e| e.register as usize + 1)
        .max()
        .unwrap_or(0)
        .max(8)
        .min(256);

    for group in primitive_groups(order, topology) {
        let prim_inputs: Vec<Vec<[u32; 4]>> =
            group.iter().map(|&vertex| harvest(win32, vertex)).collect();
        let mut temps = vec![[0u32; 4]; temp_count];
        let mut outputs = vec![[0u32; 4]; out_count];
        'gs: for instruction in &parsed.instructions {
            let ops = &instruction.operands;
            match instruction.mnemonic {
                "ret" => break 'gs,
                "nop" | "discard" | "cut_stream" => {}
                m if m.starts_with("dcl_") => {}
                "emit_stream" => {
                    let stream = ops
                        .first()
                        .and_then(|op| op.indices.first())
                        .copied()
                        .unwrap_or(0);
                    let mut stream_pos = 0usize;
                    for decl in decls.iter().filter(|decl| decl.stream == stream) {
                        let fallback = stream_pos;
                        stream_pos += 1;
                        let reg = parsed
                            .outputs
                            .iter()
                            .find(|e| {
                                semantic_code(strip_sv_prefix(&e.name))
                                    == semantic_code(strip_sv_prefix(&decl.semantic))
                                    && e.semantic_index == decl.index
                            })
                            .map_or(fallback, |e| e.register as usize);
                        let value = outputs.get(reg).copied().unwrap_or([0; 4]);
                        let count = decl.component_count as usize;
                        let start = decl.start_component as usize;
                        if count == 0 {
                            continue;
                        }
                        let Some(dst) = targets.get(decl.output_slot as usize).copied() else {
                            continue;
                        };
                        let Some(dst_object) = win32.com.objects.get(&dst) else {
                            continue;
                        };
                        if dst_object.data == 0 {
                            continue;
                        }
                        let byte_len = count as u64 * 4;
                        let cursor = win32
                            .com
                            .contexts
                            .get(&this)
                            .and_then(|state| state.so_cursors.get(&stream))
                            .copied()
                            .unwrap_or(0);
                        if cursor + byte_len > dst_object.desc.byte_width {
                            continue;
                        }
                        let mut bytes = Vec::with_capacity(byte_len as usize);
                        for component in 0..count {
                            bytes.extend_from_slice(&value[(start + component).min(3)].to_le_bytes());
                        }
                        if win32
                            .memory
                            .write(dst_object.data + cursor, &bytes)
                            .is_err()
                        {
                            continue;
                        }
                        if let Some(state) = win32.com.contexts.get_mut(&this) {
                            *state.so_cursors.entry(stream).or_insert(0) += byte_len;
                        }
                    }
                }
                "mov" => {
                    let value = read_gs_operand(
                        win32,
                        &ops[1],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        false,
                    );
                    write_operand(&ops[0], &mut temps, &mut outputs, value);
                }
                "add" | "sub" | "mul" | "div" | "min" | "max" | "iadd" | "imul" | "and" | "or"
                | "xor" => {
                    let float_mode = matches!(
                        instruction.mnemonic,
                        "add" | "sub" | "mul" | "div" | "min" | "max"
                    );
                    let lhs = read_gs_operand(
                        win32,
                        &ops[1],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        float_mode,
                    );
                    let rhs = read_gs_operand(
                        win32,
                        &ops[2],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        float_mode,
                    );
                    let mut value = [0u32; 4];
                    for component in 0..4 {
                        let (a, b) = (lhs[component], rhs[component]);
                        value[component] = match instruction.mnemonic {
                            "add" => (f32::from_bits(a) + f32::from_bits(b)).to_bits(),
                            "sub" => (f32::from_bits(a) - f32::from_bits(b)).to_bits(),
                            "mul" => (f32::from_bits(a) * f32::from_bits(b)).to_bits(),
                            "div" => (f32::from_bits(a) / f32::from_bits(b)).to_bits(),
                            "min" => f32::from_bits(a).min(f32::from_bits(b)).to_bits(),
                            "max" => f32::from_bits(a).max(f32::from_bits(b)).to_bits(),
                            "iadd" => a.wrapping_add(b),
                            "imul" => a.wrapping_mul(b),
                            "and" => a & b,
                            "or" => a | b,
                            _ => a ^ b,
                        };
                    }
                    write_operand(&ops[0], &mut temps, &mut outputs, value);
                }
                "mad" => {
                    let read = |operand: &Operand| {
                        read_gs_operand(
                            win32,
                            operand,
                            &temps,
                            &prim_inputs,
                            reg_space,
                            &outputs,
                            &cb_addrs,
                            true,
                        )
                    };
                    let (a, b, c) = (read(&ops[1]), read(&ops[2]), read(&ops[3]));
                    let mut value = [0u32; 4];
                    for component in 0..4 {
                        value[component] = (f32::from_bits(a[component])
                            * f32::from_bits(b[component])
                            + f32::from_bits(c[component]))
                        .to_bits();
                    }
                    write_operand(&ops[0], &mut temps, &mut outputs, value);
                }
                "dp2" | "dp3" | "dp4" => {
                    let count = match instruction.mnemonic {
                        "dp2" => 2,
                        "dp3" => 3,
                        _ => 4,
                    };
                    let lhs = read_gs_operand(
                        win32,
                        &ops[1],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        true,
                    );
                    let rhs = read_gs_operand(
                        win32,
                        &ops[2],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        true,
                    );
                    let mut dot = 0.0f32;
                    for component in 0..count {
                        dot += f32::from_bits(lhs[component]) * f32::from_bits(rhs[component]);
                    }
                    write_operand(&ops[0], &mut temps, &mut outputs, [dot.to_bits(), 0, 0, 0]);
                }
                "not" => {
                    let src = read_gs_operand(
                        win32,
                        &ops[1],
                        &temps,
                        &prim_inputs,
                        reg_space,
                        &outputs,
                        &cb_addrs,
                        false,
                    );
                    write_operand(&ops[0], &mut temps, &mut outputs, src.map(|v| !v));
                }
                "movc" => {
                    let read = |operand: &Operand| {
                        read_gs_operand(
                            win32,
                            operand,
                            &temps,
                            &prim_inputs,
                            reg_space,
                            &outputs,
                            &cb_addrs,
                            false,
                        )
                    };
                    let (mask, when_true, when_false) =
                        (read(&ops[1]), read(&ops[2]), read(&ops[3]));
                    let mut value = [0u32; 4];
                    for component in 0..4 {
                        value[component] = if mask[component] != 0 {
                            when_true[component]
                        } else {
                            when_false[component]
                        };
                    }
                    write_operand(&ops[0], &mut temps, &mut outputs, value);
                }
                _ => break 'gs,
            }
        }
    }
    true
}

/// Stream-output capture for one draw. When the bound geometry shader
/// parses and contains `emit_stream`, it is executed per primitive (see
/// [`execute_geometry_shader`]) and capture flows through its emits;
/// otherwise each declared output copies the matching input-layout
/// attribute components from every submitted vertex (in submission
/// order) into the bound SO buffer — the engine's VS-passthrough model.
fn capture_stream_output(
    win32: &mut Win32,
    this: u64,
    indexed: bool,
    count: u32,
    start: u32,
    base: i32,
) {
    let (decls, layout, bindings, targets, topology, gs_cbs, parsed_gs) = {
        let Some(state) = win32.com.contexts.get(&this) else {
            return;
        };
        if state.so_targets.is_empty() || state.geometry_shader == 0 {
            return;
        }
        let Some(decls) = win32
            .com
            .stream_outputs
            .get(&state.geometry_shader)
            .cloned()
        else {
            return;
        };
        if decls.is_empty() {
            return;
        }
        let layout = win32
            .com
            .layouts
            .get(&state.input_layout)
            .cloned()
            .unwrap_or_default();
        let parsed_gs = win32
            .com
            .parsed_shaders
            .get(&state.geometry_shader)
            .cloned();
        (
            decls,
            layout,
            state.vertex_buffers.clone(),
            state.so_targets.clone(),
            state.topology,
            state.gs_constant_buffers.clone(),
            parsed_gs,
        )
    };
    let order: Vec<u32> = if indexed {
        let Some(state) = win32.com.contexts.get(&this) else {
            return;
        };
        let index_buffer = state.index_buffer;
        let stride = if state.index_format == 1 { 4 } else { 2 };
        let offset = state.index_offset;
        let Some(object) = win32.com.objects.get(&index_buffer) else {
            return;
        };
        if object.data == 0 {
            return;
        }
        let data = object.data;
        let mut order = Vec::new();
        for i in 0..count {
            let at = data + u64::from(offset) + u64::from(start.saturating_add(i)) * stride;
            let raw = if stride == 4 {
                u64::from(win32.memory.read_u32(at).unwrap_or(0))
            } else {
                u64::from(win32.memory.read_u16(at).unwrap_or(0))
            };
            let vertex = raw as i64 + i64::from(base);
            if vertex >= 0 {
                order.push(vertex as u32);
            }
        }
        order
    } else {
        (start..start.saturating_add(count)).collect()
    };
    // Geometry-shader execution: when the bound GS parsed and contains
    // emit_stream instructions, run it per primitive and capture through
    // its `emit_stream` flow instead of the attribute passthrough below.
    if execute_geometry_shader(
        win32,
        this,
        &order,
        &decls,
        &layout,
        &bindings,
        &targets,
        topology,
        &gs_cbs,
        parsed_gs.as_ref(),
    ) {
        return;
    }
    for vertex in order {
        for decl in &decls {
            let code = {
                let bytes = decl.semantic.as_bytes();
                let stripped = if bytes.len() >= 3 && bytes[..3].eq_ignore_ascii_case(b"SV_") {
                    &decl.semantic[3..]
                } else {
                    &decl.semantic
                };
                semantic_code(stripped)
            };
            let Some(element) = layout
                .iter()
                .find(|e| e.semantic == code && e.index == decl.index)
            else {
                continue;
            };
            let Some(binding) = bindings.get(element.slot as usize).copied() else {
                continue;
            };
            if binding.buffer == 0 {
                continue;
            }
            let Some(buffer) = win32.com.objects.get(&binding.buffer) else {
                continue;
            };
            if buffer.data == 0 {
                continue;
            }
            let stride = if binding.stride != 0 {
                binding.stride
            } else {
                layout_stride(&layout, element.slot)
            };
            let src = buffer.data
                + u64::from(binding.offset)
                + u64::from(stride) * u64::from(vertex)
                + u64::from(element.offset)
                + u64::from(decl.start_component) * 4;
            let Some(dst) = targets.get(decl.output_slot as usize).copied() else {
                continue;
            };
            let Some(dst_object) = win32.com.objects.get(&dst) else {
                continue;
            };
            if dst_object.data == 0 {
                continue;
            }
            let byte_len = u64::from(decl.component_count) * 4;
            if byte_len == 0 {
                continue;
            }
            let cursor = win32
                .com
                .contexts
                .get(&this)
                .and_then(|s| s.so_cursors.get(&decl.stream))
                .copied()
                .unwrap_or(0);
            if cursor + byte_len > dst_object.desc.byte_width {
                continue;
            }
            let mut bytes = vec![0u8; byte_len as usize];
            if win32.memory.read(src, &mut bytes).is_err() {
                continue;
            }
            if win32
                .memory
                .write(dst_object.data + cursor, &bytes)
                .is_err()
            {
                continue;
            }
            if let Some(state) = win32.com.contexts.get_mut(&this) {
                *state.so_cursors.entry(decl.stream).or_insert(0) += byte_len;
            }
        }
    }
}

/// Tokens that bind the context state a draw needs. The full snapshot is
/// emitted per draw so a drain never depends on tokens from a previous frame.
fn state_snapshot_tokens(win32: &Win32, state: &ContextState, indexed: bool) -> Vec<CommandToken> {
    let mut tokens = Vec::new();
    let target = state.render_targets.first().copied().unwrap_or(0);
    tokens.push((
        OP_SET_RENDER_TARGETS,
        vec![
            target as u32,
            (target >> 32) as u32,
            state.depth_stencil as u32,
            (state.depth_stencil >> 32) as u32,
        ],
    ));
    if let Some(elements) = win32.com.layouts.get(&state.input_layout) {
        tokens.push((OP_SET_INPUT_LAYOUT, layout_words(elements)));
    }
    for (slot, binding) in state.vertex_buffers.iter().enumerate() {
        tokens.push((
            OP_SET_VERTEX_BUFFER,
            vec![
                slot as u32,
                binding.buffer as u32,
                (binding.buffer >> 32) as u32,
                binding.stride,
                binding.offset,
            ],
        ));
    }
    if indexed && state.index_buffer != 0 {
        tokens.push((
            OP_SET_INDEX_BUFFER,
            vec![
                state.index_buffer as u32,
                (state.index_buffer >> 32) as u32,
                u32::from(state.index_format == 1),
                state.index_offset,
            ],
        ));
    }
    tokens.push((OP_SET_TOPOLOGY, vec![state.topology]));
    if let Some(words) = win32.com.states.get(&state.blend_state) {
        tokens.push((OP_SET_BLEND_STATE, words.clone()));
    }
    if let Some(words) = win32.com.states.get(&state.depth_stencil_state) {
        tokens.push((OP_SET_DEPTH_STENCIL_STATE, words.clone()));
    }
    if let Some(words) = win32.com.states.get(&state.rasterizer_state) {
        tokens.push((OP_SET_RASTERIZER_STATE, words.clone()));
    }
    for (slot, sampler) in state.ps_samplers.iter().enumerate() {
        if let Some(words) = win32.com.states.get(sampler) {
            let mut token = vec![slot as u32];
            token.extend_from_slice(words);
            tokens.push((OP_SET_SAMPLER_STATE, token));
        }
    }
    for (slot, view) in state.ps_shader_resources.iter().enumerate() {
        tokens.push((
            OP_SET_SHADER_RESOURCE,
            vec![slot as u32, *view as u32, (*view >> 32) as u32],
        ));
    }
    tokens.push((OP_SET_PIXEL_SHADER, vec![shader_key(win32, state.pixel_shader)]));
    tokens.push((OP_SET_VERTEX_SHADER, vec![shader_key(win32, state.vertex_shader)]));
    tokens
}

fn vs_read_operand(
    win32: &Win32,
    operand: &nexarch_graphics::shaders::Operand,
    temps: &[[u32; 4]],
    inputs: &[[u32; 4]],
    outputs: &[[u32; 4]],
    cb_addrs: &[u64],
    float_mode: bool,
) -> [u32; 4] {
    use nexarch_graphics::shaders::OperandType;
    let index = operand.register_index().unwrap_or(0);
    let mut raw: [u32; 4] = match operand.operand_type {
        OperandType::Temp => temps.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Input => inputs.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Output => outputs.get(index as usize).copied().unwrap_or([0; 4]),
        OperandType::Immediate32 => {
            let mut values = [0u32; 4];
            for (slot, value) in values.iter_mut().enumerate() {
                *value = operand.indices.get(slot).copied().unwrap_or(0);
            }
            values
        }
        OperandType::ConstantBuffer => {
            let cb = operand.indices.first().copied().unwrap_or(0) as usize;
            let vec4 = operand.indices.get(1).copied().unwrap_or(0);
            let base = cb_addrs.get(cb).copied().unwrap_or(0);
            if base == 0 {
                [0; 4]
            } else {
                let mut values = [0u32; 4];
                for (slot, value) in values.iter_mut().enumerate() {
                    *value = read_u32(win32, base + u64::from(vec4) * 16 + slot as u64 * 4);
                }
                values
            }
        }
        _ => [0; 4],
    };
    if operand.operand_type != OperandType::Immediate32 {
        let mut swizzled = [0u32; 4];
        for component in 0..usize::from(operand.components.max(1)) {
            let pick = ((operand.swizzle >> (2 * component)) & 0x3) as usize;
            swizzled[component] = raw[pick.min(3)];
        }
        raw = swizzled;
    }
    for value in &mut raw {
        *value = match operand.src_modifier {
            1 if float_mode => f32::from_bits(*value).abs().to_bits(),
            1 => (*value as i32).unsigned_abs(),
            2 if float_mode => *value ^ 0x8000_0000,
            2 => (*value).wrapping_neg(),
            3 if float_mode => f32::from_bits(*value).abs().to_bits() ^ 0x8000_0000,
            3 => (*value as i32).unsigned_abs().wrapping_neg(),
            _ => *value,
        };
    }
    raw
}

fn vs_write_operand(
    operand: &nexarch_graphics::shaders::Operand,
    temps: &mut [[u32; 4]],
    outputs: &mut [[u32; 4]],
    value: [u32; 4],
) -> bool {
    use nexarch_graphics::shaders::OperandType;
    let index = operand.register_index().unwrap_or(0) as usize;
    let (register, is_output) = match operand.operand_type {
        OperandType::Temp => (temps.get_mut(index), false),
        OperandType::Output => (outputs.get_mut(index), true),
        _ => (None, false),
    };
    if let Some(register) = register {
        for component in 0..4 {
            if operand.write_mask & (1 << component) != 0 {
                register[component] = value[component];
            }
        }
        is_output
    } else {
        false
    }
}

/// Execute a vertex shader (supported subset) for one vertex, returning
/// the SV_Position output register. Inputs/CBs are read from guest
/// memory; unsupported instructions yield `None` (caller falls back to
/// the raw POSITION attribute).
fn execute_vs_vertex(
    win32: &Win32,
    shader: &nexarch_graphics::shaders::TranslatedShader,
    inputs: &[[u32; 4]],
    cb_addrs: &[u64],
) -> Option<[u32; 4]> {
    let temp_count = shader.temps.unwrap_or(64).clamp(1, 1024) as usize;
    let mut temps = vec![[0u32; 4]; temp_count];
    let mut outputs = vec![[0u32; 4]; 16];
    let mut wrote_output = false;
    for instruction in &shader.instructions {
        let ops = &instruction.operands;
        match instruction.mnemonic {
            "ret" => break,
            "nop" | "discard" => {}
            m if m.starts_with("dcl_") => {}
            "mov" => {
                let value = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, false);
                wrote_output |= vs_write_operand(&ops[0], &mut temps, &mut outputs, value);
            }
            "add" | "iadd" | "mul" | "imul" | "and" | "or" | "xor" => {
                let float_mode = matches!(instruction.mnemonic, "add" | "mul");
                let lhs = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, float_mode);
                let rhs = vs_read_operand(win32, &ops[2], &temps, inputs, &outputs, cb_addrs, float_mode);
                let mut value = [0u32; 4];
                for component in 0..4 {
                    value[component] = match instruction.mnemonic {
                        "add" => (f32::from_bits(lhs[component]) + f32::from_bits(rhs[component])).to_bits(),
                        "mul" => (f32::from_bits(lhs[component]) * f32::from_bits(rhs[component])).to_bits(),
                        "iadd" => lhs[component].wrapping_add(rhs[component]),
                        "imul" => lhs[component].wrapping_mul(rhs[component]),
                        "and" => lhs[component] & rhs[component],
                        "or" => lhs[component] | rhs[component],
                        _ => lhs[component] ^ rhs[component],
                    };
                }
                wrote_output |= vs_write_operand(&ops[0], &mut temps, &mut outputs, value);
            }
            "mad" => {
                let a = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, true);
                let b = vs_read_operand(win32, &ops[2], &temps, inputs, &outputs, cb_addrs, true);
                let c = vs_read_operand(win32, &ops[3], &temps, inputs, &outputs, cb_addrs, true);
                let mut value = [0u32; 4];
                for component in 0..4 {
                    value[component] = (f32::from_bits(a[component]) * f32::from_bits(b[component])
                        + f32::from_bits(c[component]))
                    .to_bits();
                }
                wrote_output |= vs_write_operand(&ops[0], &mut temps, &mut outputs, value);
            }
            "dp2" | "dp3" | "dp4" => {
                let lanes = match instruction.mnemonic {
                    "dp2" => 2,
                    "dp3" => 3,
                    _ => 4,
                };
                let lhs = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, true);
                let rhs = vs_read_operand(win32, &ops[2], &temps, inputs, &outputs, cb_addrs, true);
                let mut sum = 0.0f32;
                for component in 0..lanes {
                    sum += f32::from_bits(lhs[component]) * f32::from_bits(rhs[component]);
                }
                wrote_output |=
                    vs_write_operand(&ops[0], &mut temps, &mut outputs, [sum.to_bits(), 0, 0, 0]);
            }
            "not" => {
                let src = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, false);
                wrote_output |=
                    vs_write_operand(&ops[0], &mut temps, &mut outputs, src.map(|v| !v));
            }
            "movc" => {
                let mask = vs_read_operand(win32, &ops[1], &temps, inputs, &outputs, cb_addrs, false);
                let when_true = vs_read_operand(win32, &ops[2], &temps, inputs, &outputs, cb_addrs, false);
                let when_false = vs_read_operand(win32, &ops[3], &temps, inputs, &outputs, cb_addrs, false);
                let mut value = [0u32; 4];
                for component in 0..4 {
                    value[component] = if mask[component] != 0 {
                        when_true[component]
                    } else {
                        when_false[component]
                    };
                }
                wrote_output |= vs_write_operand(&ops[0], &mut temps, &mut outputs, value);
            }
            _ => return None,
        }
    }
    if wrote_output {
        Some(outputs[0])
    } else {
        None
    }
}

/// Transformed positions for `vertices` via the bound vertex shader, or
/// `None` to fall back to raw POSITION attributes.
fn vs_transformed_positions(
    win32: &Win32,
    layout: &[LayoutElement],
    state: &ContextState,
    vertices: &[u32],
) -> Option<Vec<[u32; 4]>> {
    use nexarch_graphics::shaders::ShaderStage;
    let shader = win32.com.parsed_shaders.get(&state.vertex_shader)?;
    if shader.stage != ShaderStage::Vertex {
        return None;
    }
    for instruction in &shader.instructions {
        let mnemonic = instruction.mnemonic;
        let supported = matches!(
            mnemonic,
            "mov" | "add" | "iadd" | "mul" | "imul" | "and" | "or" | "xor" | "not" | "movc"
                | "mad" | "dp2" | "dp3" | "dp4" | "ret" | "nop" | "discard"
        ) || (mnemonic.starts_with("dcl_") && !mnemonic.contains("shared"));
        if !supported {
            return None;
        }
    }
    let cb_addrs: Vec<u64> = state
        .vs_constant_buffers
        .iter()
        .map(|b| win32.com.objects.get(b).map_or(0, |o| o.data))
        .collect();
    let mut positions = Vec::with_capacity(vertices.len());
    for &vertex in vertices {
        // Build input registers from the layout (signature order when
        // available, layout order otherwise), reading raw attribute words.
        let mut inputs: Vec<[u32; 4]> = Vec::new();
        let mut put_input = |index: usize, value: [u32; 4]| {
            if inputs.len() <= index {
                inputs.resize(index + 1, [0; 4]);
            }
            inputs[index] = value;
        };
        let read_element = |element: &LayoutElement| -> [u32; 4] {
            let binding = state
                .vertex_buffers
                .get(element.slot as usize)
                .copied()
                .unwrap_or_default();
            if binding.buffer == 0 {
                return [0; 4];
            }
            let Some(buffer) = win32.com.objects.get(&binding.buffer) else {
                return [0; 4];
            };
            if buffer.data == 0 {
                return [0; 4];
            }
            let stride = if binding.stride != 0 {
                binding.stride
            } else {
                layout_stride(layout, element.slot)
            };
            let at = buffer.data
                + u64::from(binding.offset)
                + u64::from(stride) * u64::from(vertex)
                + u64::from(element.offset);
            [
                read_u32(win32, at),
                read_u32(win32, at + 4),
                read_u32(win32, at + 8),
                read_u32(win32, at + 12),
            ]
        };
        if shader.inputs.is_empty() {
            for (index, element) in layout.iter().enumerate() {
                put_input(index, read_element(element));
            }
        } else {
            for signature in &shader.inputs {
                let bytes = signature.name.as_bytes();
                let stripped = if bytes.len() >= 3 && bytes[..3].eq_ignore_ascii_case(b"SV_") {
                    &signature.name[3..]
                } else {
                    &signature.name
                };
                let code = semantic_code(stripped);
                let Some(element) = layout
                    .iter()
                    .find(|e| e.semantic == code && e.index == signature.semantic_index)
                else {
                    return None;
                };
                put_input(signature.register as usize, read_element(element));
            }
        }
        positions.push(execute_vs_vertex(win32, shader, &inputs, &cb_addrs)?);
    }
    Some(positions)
}

fn draw_token(
    win32: &Win32,
    state: &ContextState,
    indexed: bool,
    count: u32,
    start: u32,
    base: i32,
) -> Option<CommandToken> {
    // Only triangle lists reach the CPU rasterizer (topology code 4).
    if state.topology != 4 {
        return None;
    }
    let layout = win32.com.layouts.get(&state.input_layout)?;
    if layout.is_empty() {
        return None;
    }
    let material = shader_key(win32, state.pixel_shader);
    let texture = state.ps_shader_resources.first().copied().unwrap_or(0);
    if indexed {
        let object = win32.com.objects.get(&state.index_buffer)?;
        if object.data == 0 {
            return None;
        }
        let stride = if state.index_format == 1 { 4 } else { 2 };
        let mut indices = Vec::new();
        for i in 0..count {
            let at = object.data
                + u64::from(state.index_offset)
                + u64::from(start.saturating_add(i)) * stride;
            let raw = if stride == 4 {
                u64::from(win32.memory.read_u32(at).ok()?)
            } else {
                u64::from(win32.memory.read_u16(at).ok()?)
            };
            let vertex = raw as i64 + i64::from(base);
            if (0..i64::from(MAX_VERTICES)).contains(&vertex) {
                indices.push(vertex as u32);
            }
        }
        let index_count = indices.len() / 3 * 3;
        indices.truncate(index_count);
        if index_count == 0 {
            return None;
        }
        let vertex_count = indices.iter().copied().max()? + 1;
        let mut words = vec![
            vertex_count,
            material,
            texture as u32,
            (texture >> 32) as u32,
            index_count as u32,
        ];
        let vs_positions =
            vs_transformed_positions(win32, layout, state, &(0..vertex_count).collect::<Vec<_>>());
        for vertex in 0..vertex_count {
            let mut decoded = read_vertex(win32, layout, state, vertex);
            if let Some(positions) = &vs_positions {
                decoded[0] = positions[vertex as usize][0];
                decoded[1] = positions[vertex as usize][1];
                decoded[2] = positions[vertex as usize][2];
            }
            words.extend(decoded);
        }
        words.extend(indices);
        Some((OP_DRAW_INDEXED, words))
    } else {
        let vertex_count = (count / 3 * 3).min(MAX_VERTICES);
        if vertex_count == 0 {
            return None;
        }
        let mut words = vec![
            vertex_count,
            material,
            texture as u32,
            (texture >> 32) as u32,
        ];
        let vs_vertices: Vec<u32> = (start..start.saturating_add(vertex_count)).collect();
        let vs_positions = vs_transformed_positions(win32, layout, state, &vs_vertices);
        for (index, vertex) in vs_vertices.iter().enumerate() {
            let mut decoded = read_vertex(win32, layout, state, *vertex);
            if let Some(positions) = &vs_positions {
                decoded[0] = positions[index][0];
                decoded[1] = positions[index][1];
                decoded[2] = positions[index][2];
            }
            words.extend(decoded);
        }
        Some((OP_DRAW_PRIMITIVE, words))
    }
}

/// Decode one vertex through the bound layout and vertex buffers into the
/// translator's inline vertex words: position xyz, texcoord uv, packed color.
fn read_vertex(
    win32: &Win32,
    layout: &[LayoutElement],
    state: &ContextState,
    vertex: u32,
) -> [u32; 6] {
    let mut position = [0.0f32; 3];
    let mut texcoord = [0.0f32; 2];
    let mut color = u32::MAX;
    for element in layout {
        let binding = state
            .vertex_buffers
            .get(element.slot as usize)
            .copied()
            .unwrap_or_default();
        if binding.buffer == 0 {
            continue;
        }
        let Some(buffer) = win32.com.objects.get(&binding.buffer) else {
            continue;
        };
        if buffer.data == 0 {
            continue;
        }
        let stride = if binding.stride != 0 {
            binding.stride
        } else {
            layout_stride(layout, element.slot)
        };
        let at = buffer.data
            + u64::from(binding.offset)
            + u64::from(stride) * u64::from(vertex)
            + u64::from(element.offset);
        match element.semantic {
            0 => {
                // POSITION
                match element.format {
                    2 | 3 => {
                        position = [
                            read_f32(win32, at),
                            read_f32(win32, at + 4),
                            read_f32(win32, at + 8),
                        ];
                    }
                    6 => {
                        position = [
                            read_f32(win32, at),
                            read_f32(win32, at + 4),
                            read_f32(win32, at + 8),
                        ];
                    }
                    15 => {
                        position = [read_f32(win32, at), read_f32(win32, at + 4), 0.0];
                    }
                    41 => position = [read_f32(win32, at), 0.0, 0.0],
                    13 => {
                        position = [
                            half_to_f32(win32.memory.read_u16(at).unwrap_or(0)),
                            half_to_f32(win32.memory.read_u16(at + 2).unwrap_or(0)),
                            half_to_f32(win32.memory.read_u16(at + 4).unwrap_or(0)),
                        ];
                    }
                    10 => {
                        let scale = 1.0 / 65535.0;
                        position = [
                            f32::from(win32.memory.read_u16(at).unwrap_or(0)) * scale,
                            f32::from(win32.memory.read_u16(at + 2).unwrap_or(0)) * scale,
                            f32::from(win32.memory.read_u16(at + 4).unwrap_or(0)) * scale,
                        ];
                    }
                    _ => {
                        position = [
                            read_f32(win32, at),
                            read_f32(win32, at + 4),
                            read_f32(win32, at + 8),
                        ];
                    }
                }
            }
            2 => {
                // TEXCOORD
                match element.format {
                    15 | 2 | 3 => {
                        texcoord = [read_f32(win32, at), read_f32(win32, at + 4)];
                    }
                    41 => texcoord = [read_f32(win32, at), 0.0],
                    13 => {
                        texcoord = [
                            half_to_f32(win32.memory.read_u16(at).unwrap_or(0)),
                            half_to_f32(win32.memory.read_u16(at + 2).unwrap_or(0)),
                        ];
                    }
                    _ => {
                        texcoord = [read_f32(win32, at), read_f32(win32, at + 4)];
                    }
                }
            }
            3 => {
                // COLOR
                let raw = win32.memory.read_u32(at).unwrap_or(u32::MAX);
                color = match element.format {
                    87 | 91 => {
                        (raw & 0xFF00_FF00) | ((raw & 0xFF) << 16) | ((raw >> 16) & 0xFF)
                    }
                    _ => raw,
                };
            }
            _ => {}
        }
    }
    [
        position[0].to_bits(),
        position[1].to_bits(),
        position[2].to_bits(),
        texcoord[0].to_bits(),
        texcoord[1].to_bits(),
        color,
    ]
}

fn layout_stride(layout: &[LayoutElement], slot: u32) -> u32 {
    layout
        .iter()
        .filter(|e| e.slot == slot)
        .map(|e| e.offset.saturating_add(format_size(e.format)))
        .max()
        .unwrap_or(0)
}

fn layout_words(elements: &[LayoutElement]) -> Vec<u32> {
    let mut words = Vec::with_capacity(1 + elements.len() * 6);
    words.push(elements.len() as u32);
    for element in elements {
        words.push(element.semantic);
        words.push(element.index);
        words.push(element.format);
        words.push(element.slot);
        words.push(element.offset);
        words.push(element.classification | (element.step_rate << 8));
    }
    words
}

/// Semantic code used by the input-layout token vocabulary.
fn semantic_code(name: &str) -> u32 {
    match name.to_ascii_uppercase().as_str() {
        "POSITION" => 0,
        "NORMAL" => 1,
        "TEXCOORD" => 2,
        "COLOR" => 3,
        "TANGENT" => 4,
        "BINORMAL" => 5,
        "BLENDINDICES" => 6,
        "BLENDWEIGHT" => 7,
        _ => 0xFF,
    }
}

fn texel_size(format: u32) -> u32 {
    match format {
        2 | 3 => 16,
        6 => 12,
        10 | 13 | 15 => 8,
        28 | 29 | 41 | 87 | 91 => 4,
        54 => 2,
        _ => 4,
    }
}

fn format_size(format: u32) -> u32 {
    texel_size(format)
}

fn sampler_filter_token(filter: u32) -> u32 {
    let comparison = filter & 0x80 != 0;
    let mut base = if filter & 0x40 != 0 {
        6
    } else if filter & 0x4 != 0 {
        4
    } else if filter & 0x1 != 0 {
        2
    } else if filter & 0x2 != 0 {
        2
    } else {
        0
    };
    if comparison {
        base |= 0x40;
    }
    base
}

fn half_to_f32(bits: u16) -> f32 {
    let sign = f32::from((bits >> 15) & 1);
    let exponent = i32::from((bits >> 10) & 0x1F);
    let fraction = f32::from(bits & 0x3FF);
    let value = match exponent {
        0 => fraction * 2f32.powi(-24),
        31 => {
            if fraction == 0.0 {
                f32::INFINITY
            } else {
                f32::NAN
            }
        }
        _ => (1.0 + fraction / 1024.0) * 2f32.powi(exponent - 15),
    };
    if sign == 0.0 { value } else { -value }
}

// ----- DXGI ---------------------------------------------------------------

fn factory_enum_adapters(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let index = arg(args, 1) as u32;
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    if index != 0 {
        write_ptr(win32, out, 0);
        return DXGI_ERROR_NOT_FOUND;
    }
    let adapter = create_object(win32, ComKind::Adapter);
    if adapter == 0 {
        return E_FAIL;
    }
    if let Some(object) = win32.com.objects.get_mut(&adapter) {
        object.parent = this;
    }
    write_ptr(win32, out, adapter);
    S_OK
}

fn factory_make_window_association(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn factory_get_window_association(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        write_ptr(win32, out, 0);
    }
    S_OK
}

fn factory_create_swap_chain(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let device = arg(args, 1);
    let desc_ptr = arg(args, 2);
    let out = arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    let mut desc = SwapChainDesc {
        width: 1,
        height: 1,
        buffer_count: 1,
        windowed: 1,
        ..SwapChainDesc::default()
    };
    if desc_ptr != 0 {
        desc.width = read_u32(win32, desc_ptr).max(1);
        desc.height = read_u32(win32, desc_ptr + 4).max(1);
        desc.refresh_num = read_u32(win32, desc_ptr + 8);
        desc.refresh_den = read_u32(win32, desc_ptr + 12);
        desc.format = read_u32(win32, desc_ptr + 16);
        desc.scanline = read_u32(win32, desc_ptr + 20);
        desc.scaling = read_u32(win32, desc_ptr + 24);
        desc.sample_count = read_u32(win32, desc_ptr + 28);
        desc.sample_quality = read_u32(win32, desc_ptr + 32);
        desc.usage = read_u32(win32, desc_ptr + 36);
        desc.buffer_count = read_u32(win32, desc_ptr + 40).max(1);
        let (hwnd, windowed, swap_effect, flags) = swap_desc_offsets(win32);
        desc.window = read_ptr(win32, desc_ptr + hwnd);
        desc.windowed = read_u32(win32, desc_ptr + windowed);
        desc.swap_effect = read_u32(win32, desc_ptr + swap_effect);
        desc.flags = read_u32(win32, desc_ptr + flags);
    }
    let swapchain = create_object(win32, ComKind::SwapChain);
    if swapchain == 0 {
        return E_FAIL;
    }
    if let Some(object) = win32.com.objects.get_mut(&swapchain) {
        object.peer = device;
        object.parent = this;
    }
    win32.com.swapchains.insert(swapchain, desc);
    write_ptr(win32, out, swapchain);
    S_OK
}

fn swap_desc_offsets(win32: &Win32) -> (u64, u64, u64, u64) {
    let hwnd = if ptr_size(win32) == 8 { 48 } else { 44 };
    let pointer = u64::from(ptr_size(win32));
    (hwnd, hwnd + pointer, hwnd + pointer + 4, hwnd + pointer + 8)
}

fn adapter_enum_outputs(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out != 0 {
        write_ptr(win32, out, 0);
    }
    DXGI_ERROR_NOT_FOUND
}

fn adapter_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let mut name = [0u8; 256];
    for (i, unit) in "NexArch D3D11 Adapter"
        .encode_utf16()
        .take(127)
        .enumerate()
    {
        name[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    let _ = win32.memory.write(out, &name);
    let _ = win32.memory.write_u32(out + 256, 0x1414);
    let _ = win32.memory.write_u32(out + 260, 0x008C);
    let _ = win32.memory.write_u32(out + 264, 0);
    let _ = win32.memory.write_u32(out + 268, 0);
    let pointer = u64::from(ptr_size(win32));
    let video = out + 272;
    if pointer == 8 {
        let _ = win32.memory.write_u64(video, 256 * 1024 * 1024);
        let _ = win32.memory.write_u64(video + 8, 0);
        let _ = win32.memory.write_u64(video + 16, 512 * 1024 * 1024);
        // AdapterLuid: zeroed (LowPart, HighPart).
        let _ = win32.memory.write_u64(video + 24, 0);
    } else {
        let _ = win32.memory.write_u32(video, 256 * 1024 * 1024);
        let _ = win32.memory.write_u32(video + 4, 0);
        let _ = win32.memory.write_u32(video + 8, 512 * 1024 * 1024);
        let _ = win32.memory.write_u64(video + 12, 0);
    }
    S_OK
}

fn adapter_check_interface_support(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out != 0 {
        let _ = win32.memory.write_u64(out, 0);
    }
    S_OK
}

fn dxgi_device_get_adapter(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let parent = win32.com.objects.get(&this).map_or(0, |o| o.parent);
    let adapter = if parent != 0 {
        parent
    } else {
        let adapter = create_object(win32, ComKind::Adapter);
        if let Some(object) = win32.com.objects.get_mut(&adapter) {
            object.parent = this;
        }
        adapter
    };
    write_ptr(win32, out, adapter);
    S_OK
}

fn dxgi_device_create_surface(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // Shared surfaces are not modelled; report the documented failure
    // instead of the generic stub.
    DXGI_ERROR_UNSUPPORTED
}

fn dxgi_device_query_resource_residency(win32: &mut Win32, args: &[u64]) -> u64 {
    let status = arg(args, 2);
    let count = arg(args, 3) as usize;
    for i in 0..count.min(64) {
        // DXGI_RESIDENCY_FULLY_RESIDENT
        let _ = win32.memory.write_u32(status + i as u64 * 4, 1);
    }
    S_OK
}

fn dxgi_device_set_gpu_thread_priority(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn dxgi_device_get_gpu_thread_priority(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        let _ = win32.memory.write_u32(out, 0);
    }
    S_OK
}

/// `IDXGIFactory::CreateSoftwareAdapter` — no software rasterizer
/// adapter exists in this backend.
fn factory_create_software_adapter(_win32: &mut Win32, _args: &[u64]) -> u64 {
    DXGI_ERROR_UNSUPPORTED
}

/// `IDXGISwapChain::SetFullscreenState` — the surface is always
/// windowed; accept and ignore so windowed-mode guests proceed.
fn swapchain_set_fullscreen_state(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

/// `IDXGISwapChain::GetFullscreenState(pFullscreen, ppTarget)`.
fn swapchain_get_fullscreen_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let fullscreen_out = arg(args, 1);
    let target_out = arg(args, 2);
    if fullscreen_out != 0 {
        let _ = win32.memory.write_u32(fullscreen_out, 0);
    }
    if target_out != 0 {
        write_ptr(win32, target_out, 0);
    }
    S_OK
}

/// `IDXGIResource::GetUsage` — no usage telemetry in this backend.
fn dxgi_resource_get_usage(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

/// `IDXGIResource::SetEvictionPriority` — accepted as a no-op hint.
fn dxgi_resource_set_eviction_priority(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

/// `IDXGIResource::GetEvictionPriority`.
fn dxgi_resource_get_eviction_priority(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

#[allow(dead_code)]
fn swapchain_get_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let device = win32.com.objects.get(&this).map_or(0, |o| o.peer);
    write_ptr(win32, out, device);
    if device != 0 { S_OK } else { E_FAIL }
}

fn swapchain_present(_win32: &mut Win32, _args: &[u64]) -> u64 {
    // The session intercepts Present by name and flushes the frame.
    S_OK
}

fn swapchain_get_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let index = arg(args, 1) as u32;
    let out = arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    let desc = win32.com.swapchains.get(&this).copied().unwrap_or_default();
    let key = (this, index);
    let texture = if let Some(&texture) = win32.com.swapchain_buffers.get(&key) {
        texture
    } else {
        let width = desc.width.max(1);
        let height = desc.height.max(1);
        let size = u64::from(width) * u64::from(height) * 4;
        let data = win32.memory.allocate(size, Protect::ReadWrite).unwrap_or(0);
        if data == 0 {
            return E_FAIL;
        }
        let resource = ResourceDesc {
            texture: true,
            width,
            height,
            mips: 1,
            array: 1,
            format: desc.format,
            bytes_per_pixel: 4,
            ..ResourceDesc::default()
        };
        let device = win32.com.objects.get(&this).map_or(0, |o| o.peer);
        let texture = create_child(win32, ComKind::Texture2D, device, data, resource);
        win32.com.swapchain_buffers.insert(key, texture);
        texture
    };
    // The cache keeps the creation reference; the caller gets its own.
    if let Some(entry) = win32.com.objects.get_mut(&texture) {
        entry.refs = entry.refs.saturating_add(1);
    }
    write_ptr(win32, out, texture);
    S_OK
}

fn swapchain_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let desc = win32.com.swapchains.get(&this).copied().unwrap_or_default();
    let _ = win32.memory.write_u32(out, desc.width);
    let _ = win32.memory.write_u32(out + 4, desc.height);
    let _ = win32.memory.write_u32(out + 8, desc.refresh_num);
    let _ = win32.memory.write_u32(out + 12, desc.refresh_den);
    let _ = win32.memory.write_u32(out + 16, desc.format);
    let _ = win32.memory.write_u32(out + 20, desc.scanline);
    let _ = win32.memory.write_u32(out + 24, desc.scaling);
    let _ = win32.memory.write_u32(out + 28, desc.sample_count);
    let _ = win32.memory.write_u32(out + 32, desc.sample_quality);
    let _ = win32.memory.write_u32(out + 36, desc.usage);
    let _ = win32.memory.write_u32(out + 40, desc.buffer_count);
    let (hwnd, windowed, swap_effect, flags) = swap_desc_offsets(win32);
    write_ptr(win32, out + hwnd, desc.window);
    let _ = win32.memory.write_u32(out + windowed, desc.windowed);
    let _ = win32.memory.write_u32(out + swap_effect, desc.swap_effect);
    let _ = win32.memory.write_u32(out + flags, desc.flags);
    S_OK
}

fn swapchain_resize_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let count = arg(args, 1) as u32;
    let width = arg(args, 2) as u32;
    let height = arg(args, 3) as u32;
    let format = arg(args, 4) as u32;
    if let Some(desc) = win32.com.swapchains.get_mut(&this) {
        if count != 0 {
            desc.buffer_count = count;
        }
        if width != 0 {
            desc.width = width;
        }
        if height != 0 {
            desc.height = height;
        }
        if format != 0 {
            desc.format = format;
        }
    }
    let stale: Vec<(u64, u32)> = win32
        .com
        .swapchain_buffers
        .keys()
        .filter(|(swapchain, _)| *swapchain == this)
        .copied()
        .collect();
    for key in stale {
        if let Some(texture) = win32.com.swapchain_buffers.remove(&key) {
            let mut remove = false;
            if let Some(entry) = win32.com.objects.get_mut(&texture) {
                entry.refs = entry.refs.saturating_sub(1);
                remove = entry.refs == 0;
            }
            if remove {
                win32.com.objects.remove(&texture);
            }
        }
    }
    S_OK
}

fn swapchain_resize_target(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn swapchain_get_containing_output(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        write_ptr(win32, out, 0);
    }
    // The emulated surface has no containing output monitor.
    DXGI_ERROR_NOT_FOUND
}

fn swapchain_get_frame_statistics(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        // DXGI_FRAME_STATISTICS is 40 bytes: zero it.
        let zeros = [0u8; 40];
        let _ = win32.memory.write(out, &zeros);
    }
    S_OK
}

fn swapchain_get_last_present_count(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        let _ = win32.memory.write_u32(out, 0);
    }
    S_OK
}

// ----- shared COM thunks --------------------------------------------------

fn com_query_interface(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let iid = arg(args, 1);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.com.objects.get(&this).cloned() else {
        write_ptr(win32, out, 0);
        return E_INVALIDARG;
    };
    let mut id = [0u8; 16];
    if iid == 0 || win32.memory.read(iid, &mut id).is_err() {
        write_ptr(win32, out, 0);
        return E_NOINTERFACE;
    }
    if id == IID_IUNKNOWN {
        if let Some(entry) = win32.com.objects.get_mut(&this) {
            entry.refs = entry.refs.saturating_add(1);
        }
        write_ptr(win32, out, this);
        return S_OK;
    }
    if id == IID_IDXGI_DEVICE && object.kind == ComKind::Device {
        let dxgi_device = create_object(win32, ComKind::DxgiDevice);
        if dxgi_device == 0 {
            return E_FAIL;
        }
        if let Some(entry) = win32.com.objects.get_mut(&dxgi_device) {
            entry.parent = this;
        }
        write_ptr(win32, out, dxgi_device);
        return S_OK;
    }
    if id == IID_IDXGI_RESOURCE
        && matches!(
            object.kind,
            ComKind::Buffer | ComKind::Texture1D | ComKind::Texture2D | ComKind::Texture3D
        )
    {
        let wrapper = create_object(win32, ComKind::DxgiResource);
        if wrapper == 0 {
            return E_FAIL;
        }
        if let Some(entry) = win32.com.objects.get_mut(&wrapper) {
            entry.parent = this;
        }
        write_ptr(win32, out, wrapper);
        return S_OK;
    }
    write_ptr(win32, out, 0);
    E_NOINTERFACE
}

fn com_add_ref(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    match win32.com.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_add(1);
            u64::from(object.refs)
        }
        None => 0,
    }
}

fn com_release(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let mut remove = false;
    let refs = match win32.com.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_sub(1);
            if object.refs == 0 {
                remove = true;
            }
            object.refs
        }
        None => 0,
    };
    if remove {
        // Free guest payload + object shell (HIGH-4). `data` is an
        // owned allocation only for buffers/textures; for views it is
        // the underlying resource object and for shaders the caller's
        // bytecode — freeing either would corrupt live objects.
        let removed = win32.com.objects.remove(&this);
        if let Some(object) = &removed {
            if matches!(
                object.kind,
                ComKind::Buffer | ComKind::Texture1D | ComKind::Texture2D | ComKind::Texture3D
            ) && object.data != 0
            {
                let _ = win32.memory.free(object.data);
            }
        }
        if this != 0 {
            let _ = win32.memory.free(this);
        }
        win32.com.contexts.remove(&this);
        win32.com.layouts.remove(&this);
        win32.com.states.remove(&this);
        win32.com.swapchains.remove(&this);
        win32.com.mapped.remove(&this);
        win32.com.parsed_shaders.remove(&this);
        win32.com.shared_handles.remove(&this);
        win32.com.stream_outputs.remove(&this);
        win32
            .com
            .swapchain_buffers
            .retain(|_, texture| *texture != this);
    }
    u64::from(refs)
}

fn com_get_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let device = win32.com.objects.get(&this).map_or(0, |o| o.peer);
    write_ptr(win32, out, device);
    if device != 0 { S_OK } else { E_FAIL }
}

fn com_get_parent(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let parent = win32.com.objects.get(&this).map_or(0, |o| o.parent);
    write_ptr(win32, out, parent);
    if parent != 0 { S_OK } else { E_NOINTERFACE }
}

fn com_get_private_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let size = arg(args, 2);
    if size != 0 {
        let _ = win32.memory.write_u32(size, 0);
    }
    DXGI_ERROR_NOT_FOUND
}

fn com_set_private_data(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn com_set_name(_win32: &mut Win32, _args: &[u64]) -> u64 {
    S_OK
}

fn com_get_resource(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let resource = win32.com.objects.get(&this).map_or(0, |o| o.data);
    write_ptr(win32, out, resource);
    S_OK
}

fn resource_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.com.objects.get(&this) else {
        return E_INVALIDARG;
    };
    let desc = object.desc;
    if desc.texture && desc.dimension == 1 {
        // D3D11_TEXTURE1D_DESC (40 bytes).
        let _ = win32.memory.write_u32(out, desc.width);
        let _ = win32.memory.write_u32(out + 4, desc.mips);
        let _ = win32.memory.write_u32(out + 8, desc.array);
        let _ = win32.memory.write_u32(out + 12, desc.format);
        let _ = win32.memory.write_u32(out + 16, 1); // SampleDesc.Count
        let _ = win32.memory.write_u32(out + 20, 0); // SampleDesc.Quality
        let _ = win32.memory.write_u32(out + 24, desc.usage);
        let _ = win32.memory.write_u32(out + 28, desc.bind_flags);
        let _ = win32.memory.write_u32(out + 32, desc.cpu_flags);
        let _ = win32.memory.write_u32(out + 36, desc.misc_flags);
    } else if desc.texture && desc.dimension == 3 {
        // D3D11_TEXTURE3D_DESC (48 bytes).
        let _ = win32.memory.write_u32(out, desc.width);
        let _ = win32.memory.write_u32(out + 4, desc.height);
        let _ = win32.memory.write_u32(out + 8, desc.depth.max(1));
        let _ = win32.memory.write_u32(out + 12, desc.mips);
        let _ = win32.memory.write_u32(out + 16, desc.array);
        let _ = win32.memory.write_u32(out + 20, desc.format);
        let _ = win32.memory.write_u32(out + 24, 1); // SampleDesc.Count
        let _ = win32.memory.write_u32(out + 28, 0); // SampleDesc.Quality
        let _ = win32.memory.write_u32(out + 32, desc.usage);
        let _ = win32.memory.write_u32(out + 36, desc.bind_flags);
        let _ = win32.memory.write_u32(out + 40, desc.cpu_flags);
        let _ = win32.memory.write_u32(out + 44, desc.misc_flags);
    } else if desc.texture {
        let _ = win32.memory.write_u32(out, desc.width);
        let _ = win32.memory.write_u32(out + 4, desc.height);
        let _ = win32.memory.write_u32(out + 8, desc.mips);
        let _ = win32.memory.write_u32(out + 12, desc.array);
        let _ = win32.memory.write_u32(out + 16, desc.format);
        let _ = win32.memory.write_u32(out + 20, 1); // SampleDesc.Count
        let _ = win32.memory.write_u32(out + 24, 0); // SampleDesc.Quality
        let _ = win32.memory.write_u32(out + 28, desc.usage);
        let _ = win32.memory.write_u32(out + 32, desc.bind_flags);
        let _ = win32.memory.write_u32(out + 36, desc.cpu_flags);
        let _ = win32.memory.write_u32(out + 40, desc.misc_flags);
    } else {
        let _ = win32.memory.write_u32(out, desc.byte_width as u32);
        let _ = win32.memory.write_u32(out + 4, desc.usage);
        let _ = win32.memory.write_u32(out + 8, desc.bind_flags);
        let _ = win32.memory.write_u32(out + 12, desc.cpu_flags);
        let _ = win32.memory.write_u32(out + 16, desc.misc_flags);
        let _ = win32.memory.write_u32(out + 20, desc.structure_stride);
    }
    S_OK
}

fn com_stub(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

fn device_get_immediate_context(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = arg(args, 0);
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let peer = win32.com.objects.get(&this).map_or(0, |o| o.peer);
    write_ptr(win32, out, peer);
    S_OK
}

// ----- module entry points ------------------------------------------------

fn create_device_pair(win32: &mut Win32) -> (u64, u64) {
    let device = create_object(win32, ComKind::Device);
    let context = create_object(win32, ComKind::Context);
    if device == 0 || context == 0 {
        return (device, context);
    }
    if let Some(object) = win32.com.objects.get_mut(&device) {
        object.peer = context;
    }
    if let Some(object) = win32.com.objects.get_mut(&context) {
        object.peer = device;
    }
    (device, context)
}

fn d3d11_create_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let adapter = arg(args, 0);
    let device_out = arg(args, 7);
    let feature_level_out = arg(args, 8);
    let context_out = arg(args, 9);
    if device_out == 0 || context_out == 0 {
        return E_POINTER;
    }
    let (device, context) = create_device_pair(win32);
    if device == 0 || context == 0 {
        return E_FAIL;
    }
    if let Some(object) = win32.com.objects.get_mut(&device) {
        object.parent = adapter;
    }
    write_ptr(win32, device_out, device);
    write_ptr(win32, context_out, context);
    if feature_level_out != 0 {
        let _ = win32.memory.write_u32(feature_level_out, D3D_FEATURE_LEVEL_11_0);
    }
    S_OK
}

/// `D3D11On12CreateDevice(pDevice, Flags, pFeatureLevels, FeatureLevels,
/// ppCommandQueues, NumQueues, NodeMask, ppDevice, ppImmediateContext,
/// pChosenFeatureLevel)`.
///
/// The D3D12 command queues are not modelled, so this creates the same guest
/// D3D11 device/immediate-context pair `D3D11CreateDevice` does and reports
/// the chosen feature level through the real tenth argument.
fn d3d11_on12_create_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let device_out = arg(args, 7);
    let context_out = arg(args, 8);
    let chosen_out = arg(args, 9);
    if device_out == 0 || context_out == 0 {
        return E_POINTER;
    }
    let (device, context) = create_device_pair(win32);
    if device == 0 || context == 0 {
        return E_FAIL;
    }
    write_ptr(win32, device_out, device);
    write_ptr(win32, context_out, context);
    if chosen_out != 0 {
        let _ = win32.memory.write_u32(chosen_out, D3D_FEATURE_LEVEL_11_0);
    }
    S_OK
}

fn create_dxgi_factory(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let factory = create_object(win32, ComKind::Factory);
    write_ptr(win32, out, factory);
    S_OK
}

fn create_dxgi_factory2(win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let factory = create_object(win32, ComKind::Factory);
    write_ptr(win32, out, factory);
    S_OK
}

/// `DXGIGetDebugInterface1`: no debug layer is modelled; fail honestly
/// with `E_NOINTERFACE` and a null out pointer.
fn dxgi_get_debug_interface(_win32: &mut Win32, args: &[u64]) -> u64 {
    let out = arg(args, 1);
    if out != 0 {
        write_ptr(_win32, out, 0);
    }
    // E_NOINTERFACE
    0x8000_4002
}

// ----- vtable construction ------------------------------------------------

/// One exported COM method: vtable slot, owning module, export name, thunk.
#[derive(Clone, Copy)]
struct Method {
    slot: usize,
    module: &'static str,
    name: &'static str,
    thunk: NativeThunk,
}

const fn method(slot: usize, module: &'static str, name: &'static str, thunk: NativeThunk) -> Method {
    Method {
        slot,
        module,
        name,
        thunk,
    }
}

const COMMON_UNKNOWN: &[Method] = &[
    method(0, D3D11_MODULE, "IUnknown::QueryInterface", com_query_interface),
    method(1, D3D11_MODULE, "IUnknown::AddRef", com_add_ref),
    method(2, D3D11_MODULE, "IUnknown::Release", com_release),
];

const COMMON_CHILD: &[Method] = &[
    method(3, D3D11_MODULE, "ID3D11DeviceChild::GetDevice", com_get_device),
    method(4, D3D11_MODULE, "ID3D11DeviceChild::GetPrivateData", com_get_private_data),
    method(5, D3D11_MODULE, "ID3D11DeviceChild::SetPrivateData", com_set_private_data),
    method(6, D3D11_MODULE, "ID3D11DeviceChild::SetPrivateDataInterface", com_set_private_data),
    method(7, D3D11_MODULE, "ID3D11DeviceChild::SetName", com_set_name),
];

const COMMON_DXGI: &[Method] = &[
    method(3, DXGI_MODULE, "IDXGIObject::SetPrivateData", com_set_private_data),
    method(4, DXGI_MODULE, "IDXGIObject::SetPrivateDataInterface", com_set_private_data),
    method(5, DXGI_MODULE, "IDXGIObject::GetPrivateData", com_get_private_data),
    method(6, DXGI_MODULE, "IDXGIObject::GetParent", com_get_parent),
];

const DEVICE_METHODS: &[Method] = &[
    method(3, D3D11_MODULE, "ID3D11Device::CreateBuffer", device_create_buffer),
    method(4, D3D11_MODULE, "ID3D11Device::CreateTexture1D", device_create_texture1d),
    method(5, D3D11_MODULE, "ID3D11Device::CreateTexture2D", device_create_texture2d),
    method(6, D3D11_MODULE, "ID3D11Device::CreateTexture3D", device_create_texture3d),
    method(7, D3D11_MODULE, "ID3D11Device::CreateShaderResourceView", device_create_shader_resource_view),
    method(8, D3D11_MODULE, "ID3D11Device::CreateUnorderedAccessView", device_create_unordered_access_view),
    method(9, D3D11_MODULE, "ID3D11Device::CreateRenderTargetView", device_create_render_target_view),
    method(10, D3D11_MODULE, "ID3D11Device::CreateDepthStencilView", device_create_depth_stencil_view),
    method(11, D3D11_MODULE, "ID3D11Device::CreateInputLayout", device_create_input_layout),
    method(12, D3D11_MODULE, "ID3D11Device::CreateVertexShader", device_create_vertex_shader),
    method(13, D3D11_MODULE, "ID3D11Device::CreateGeometryShader", device_create_geometry_shader),
    method(14, D3D11_MODULE, "ID3D11Device::CreateGeometryShaderWithStreamOutput", device_create_geometry_shader_with_stream_output),
    method(15, D3D11_MODULE, "ID3D11Device::CreatePixelShader", device_create_pixel_shader),
    method(16, D3D11_MODULE, "ID3D11Device::CreateHullShader", device_create_hull_shader),
    method(17, D3D11_MODULE, "ID3D11Device::CreateDomainShader", device_create_domain_shader),
    method(18, D3D11_MODULE, "ID3D11Device::CreateComputeShader", device_create_compute_shader),
    method(20, D3D11_MODULE, "ID3D11Device::CreateBlendState", device_create_blend_state),
    method(21, D3D11_MODULE, "ID3D11Device::CreateDepthStencilState", device_create_depth_stencil_state),
    method(22, D3D11_MODULE, "ID3D11Device::CreateRasterizerState", device_create_rasterizer_state),
    method(23, D3D11_MODULE, "ID3D11Device::CreateSamplerState", device_create_sampler_state),
    method(24, D3D11_MODULE, "ID3D11Device::CreateQuery", device_create_query),
    method(25, D3D11_MODULE, "ID3D11Device::CreatePredicate", device_create_predicate),
    method(26, D3D11_MODULE, "ID3D11Device::CreateCounter", device_create_counter),
    method(27, D3D11_MODULE, "ID3D11Device::CreateDeferredContext", device_create_deferred_context),
    method(28, D3D11_MODULE, "ID3D11Device::OpenSharedResource", device_open_shared_resource),
    method(31, D3D11_MODULE, "ID3D11Device::CheckCounterInfo", device_check_counter_info),
    method(32, D3D11_MODULE, "ID3D11Device::CheckCounter", device_check_counter),
    method(29, D3D11_MODULE, "ID3D11Device::CheckFormatSupport", device_check_format_support),
    method(38, D3D11_MODULE, "ID3D11Device::GetFeatureLevel", device_get_feature_level),
    method(39, D3D11_MODULE, "ID3D11Device::GetCreationFlags", device_get_zero),
    method(40, D3D11_MODULE, "ID3D11Device::GetDeviceRemovedReason", device_get_zero),
    method(41, D3D11_MODULE, "ID3D11Device::GetImmediateContext", device_get_immediate_context),
    method(42, D3D11_MODULE, "ID3D11Device::SetExceptionMode", device_set_exception_mode),
    method(43, D3D11_MODULE, "ID3D11Device::GetExceptionMode", device_get_exception_mode),
];

const CONTEXT_METHODS: &[Method] = &[
    method(8, D3D11_MODULE, "ID3D11DeviceContext::VSSetConstantBuffers", context_vs_set_constant_buffers),
    method(9, D3D11_MODULE, "ID3D11DeviceContext::PSSetShaderResources", context_ps_set_shader_resources),
    method(10, D3D11_MODULE, "ID3D11DeviceContext::PSSetShader", context_ps_set_shader),
    method(11, D3D11_MODULE, "ID3D11DeviceContext::PSSetSamplers", context_ps_set_samplers),
    method(12, D3D11_MODULE, "ID3D11DeviceContext::VSSetShader", context_vs_set_shader),
    method(13, D3D11_MODULE, "ID3D11DeviceContext::DrawIndexed", context_draw_indexed),
    method(14, D3D11_MODULE, "ID3D11DeviceContext::Draw", context_draw),
    method(15, D3D11_MODULE, "ID3D11DeviceContext::Map", context_map),
    method(16, D3D11_MODULE, "ID3D11DeviceContext::Unmap", context_unmap),
    method(17, D3D11_MODULE, "ID3D11DeviceContext::PSSetConstantBuffers", context_ps_set_constant_buffers),
    method(18, D3D11_MODULE, "ID3D11DeviceContext::IASetInputLayout", context_ia_set_input_layout),
    method(19, D3D11_MODULE, "ID3D11DeviceContext::IASetVertexBuffers", context_ia_set_vertex_buffers),
    method(20, D3D11_MODULE, "ID3D11DeviceContext::IASetIndexBuffer", context_ia_set_index_buffer),
    method(23, D3D11_MODULE, "ID3D11DeviceContext::GSSetConstantBuffers", context_gs_set_constant_buffers),
    method(24, D3D11_MODULE, "ID3D11DeviceContext::GSSetShader", context_gs_set_shader),
    method(25, D3D11_MODULE, "ID3D11DeviceContext::IASetPrimitiveTopology", context_ia_set_primitive_topology),
    method(26, D3D11_MODULE, "ID3D11DeviceContext::VSSetShaderResources", context_vs_set_shader_resources),
    method(27, D3D11_MODULE, "ID3D11DeviceContext::VSSetSamplers", context_vs_set_samplers),
    method(28, D3D11_MODULE, "ID3D11DeviceContext::Begin", context_begin),
    method(29, D3D11_MODULE, "ID3D11DeviceContext::End", context_end),
    method(30, D3D11_MODULE, "ID3D11DeviceContext::GetData", context_get_data),
    method(32, D3D11_MODULE, "ID3D11DeviceContext::GSSetShaderResources", context_gs_set_shader_resources),
    method(33, D3D11_MODULE, "ID3D11DeviceContext::GSSetSamplers", context_gs_set_samplers),
    method(34, D3D11_MODULE, "ID3D11DeviceContext::OMSetRenderTargets", context_om_set_render_targets),
    method(35, D3D11_MODULE, "ID3D11DeviceContext::OMSetRenderTargetsAndUnorderedAccessViews", context_om_set_render_targets_and_uavs),
    method(36, D3D11_MODULE, "ID3D11DeviceContext::OMSetBlendState", context_om_set_blend_state),
    method(37, D3D11_MODULE, "ID3D11DeviceContext::OMSetDepthStencilState", context_om_set_depth_stencil_state),
    method(39, D3D11_MODULE, "ID3D11DeviceContext::DrawAuto", context_draw_auto),
    method(40, D3D11_MODULE, "ID3D11DeviceContext::DrawIndexedInstancedIndirect", context_draw_indexed_instanced_indirect),
    method(41, D3D11_MODULE, "ID3D11DeviceContext::DrawInstancedIndirect", context_draw_instanced_indirect),
    method(42, D3D11_MODULE, "ID3D11DeviceContext::Dispatch", context_dispatch),
    method(43, D3D11_MODULE, "ID3D11DeviceContext::DispatchIndirect", context_dispatch_indirect),
    method(21, D3D11_MODULE, "ID3D11DeviceContext::DrawIndexedInstanced", context_draw_indexed_instanced),
    method(22, D3D11_MODULE, "ID3D11DeviceContext::DrawInstanced", context_draw_instanced),
    method(44, D3D11_MODULE, "ID3D11DeviceContext::RSSetState", context_rs_set_state),
    method(45, D3D11_MODULE, "ID3D11DeviceContext::RSSetViewports", context_rs_set_viewports),
    method(46, D3D11_MODULE, "ID3D11DeviceContext::RSSetScissorRects", context_rs_set_scissor_rects),
    method(48, D3D11_MODULE, "ID3D11DeviceContext::CopyResource", context_copy_resource),
    method(47, D3D11_MODULE, "ID3D11DeviceContext::CopySubresourceRegion", context_copy_subresource_region),
    method(50, D3D11_MODULE, "ID3D11DeviceContext::CopyStructureCount", context_copy_structure_count),
    method(52, D3D11_MODULE, "ID3D11DeviceContext::ClearUnorderedAccessViewUint", context_clear_uav),
    method(53, D3D11_MODULE, "ID3D11DeviceContext::ClearUnorderedAccessViewFloat", context_clear_uav),
    method(55, D3D11_MODULE, "ID3D11DeviceContext::GenerateMips", context_generate_mips),
    method(58, D3D11_MODULE, "ID3D11DeviceContext::ResolveSubresource", context_resolve_subresource),
    method(59, D3D11_MODULE, "ID3D11DeviceContext::ExecuteCommandList", context_execute_command_list),
    method(61, D3D11_MODULE, "ID3D11DeviceContext::HSSetShader", context_hs_set_shader),
    method(65, D3D11_MODULE, "ID3D11DeviceContext::DSSetShader", context_ds_set_shader),
    method(69, D3D11_MODULE, "ID3D11DeviceContext::CSSetUnorderedAccessViews", context_cs_set_uavs),
    method(70, D3D11_MODULE, "ID3D11DeviceContext::CSSetShader", context_cs_set_shader),
    method(113, D3D11_MODULE, "ID3D11DeviceContext::FinishCommandList", context_finish_command_list),
    method(49, D3D11_MODULE, "ID3D11DeviceContext::UpdateSubresource", context_update_subresource),
    method(51, D3D11_MODULE, "ID3D11DeviceContext::ClearRenderTargetView", context_clear_render_target_view),
    method(54, D3D11_MODULE, "ID3D11DeviceContext::ClearDepthStencilView", context_clear_depth_stencil_view),
    method(31, D3D11_MODULE, "ID3D11DeviceContext::SetPredication", context_set_predication),
    method(38, D3D11_MODULE, "ID3D11DeviceContext::SOSetTargets", context_so_set_targets),
    method(73, D3D11_MODULE, "ID3D11DeviceContext::VSGetConstantBuffers", context_vs_get_constant_buffers),
    method(74, D3D11_MODULE, "ID3D11DeviceContext::PSGetShaderResources", context_ps_get_shader_resources),
    method(75, D3D11_MODULE, "ID3D11DeviceContext::PSGetShader", context_ps_get_shader),
    method(76, D3D11_MODULE, "ID3D11DeviceContext::PSGetSamplers", context_ps_get_samplers),
    method(77, D3D11_MODULE, "ID3D11DeviceContext::VSGetShader", context_vs_get_shader),
    method(78, D3D11_MODULE, "ID3D11DeviceContext::PSGetConstantBuffers", context_ps_get_constant_buffers),
    method(79, D3D11_MODULE, "ID3D11DeviceContext::IAGetInputLayout", context_ia_get_input_layout),
    method(80, D3D11_MODULE, "ID3D11DeviceContext::IAGetVertexBuffers", context_ia_get_vertex_buffers),
    method(81, D3D11_MODULE, "ID3D11DeviceContext::IAGetIndexBuffer", context_ia_get_index_buffer),
    method(82, D3D11_MODULE, "ID3D11DeviceContext::GSGetConstantBuffers", context_gs_get_constant_buffers),
    method(83, D3D11_MODULE, "ID3D11DeviceContext::GSGetShader", context_gs_get_shader),
    method(84, D3D11_MODULE, "ID3D11DeviceContext::IAGetPrimitiveTopology", context_ia_get_primitive_topology),
    method(85, D3D11_MODULE, "ID3D11DeviceContext::VSGetShaderResources", context_vs_get_shader_resources),
    method(86, D3D11_MODULE, "ID3D11DeviceContext::VSGetSamplers", context_vs_get_samplers),
    method(87, D3D11_MODULE, "ID3D11DeviceContext::GetPredication", context_get_predication),
    method(88, D3D11_MODULE, "ID3D11DeviceContext::GSGetShaderResources", context_gs_get_shader_resources),
    method(89, D3D11_MODULE, "ID3D11DeviceContext::GSGetSamplers", context_gs_get_samplers),
    method(90, D3D11_MODULE, "ID3D11DeviceContext::OMGetRenderTargets", context_om_get_render_targets),
    method(91, D3D11_MODULE, "ID3D11DeviceContext::OMGetRenderTargetsAndUnorderedAccessViews", context_om_get_render_targets_and_uavs),
    method(92, D3D11_MODULE, "ID3D11DeviceContext::OMGetBlendState", context_om_get_blend_state),
    method(93, D3D11_MODULE, "ID3D11DeviceContext::OMGetDepthStencilState", context_om_get_depth_stencil_state),
    method(94, D3D11_MODULE, "ID3D11DeviceContext::SOGetTargets", context_so_get_targets),
    method(95, D3D11_MODULE, "ID3D11DeviceContext::RSGetState", context_rs_get_state),
    method(96, D3D11_MODULE, "ID3D11DeviceContext::RSGetViewports", context_rs_get_viewports),
    method(97, D3D11_MODULE, "ID3D11DeviceContext::RSGetScissorRects", context_rs_get_scissor_rects),
    method(98, D3D11_MODULE, "ID3D11DeviceContext::HSGetShaderResources", context_null_array_getter),
    method(99, D3D11_MODULE, "ID3D11DeviceContext::HSGetShader", context_hs_get_shader),
    method(100, D3D11_MODULE, "ID3D11DeviceContext::HSGetSamplers", context_null_array_getter),
    method(101, D3D11_MODULE, "ID3D11DeviceContext::HSGetConstantBuffers", context_null_array_getter),
    method(102, D3D11_MODULE, "ID3D11DeviceContext::DSGetShaderResources", context_null_array_getter),
    method(103, D3D11_MODULE, "ID3D11DeviceContext::DSGetShader", context_ds_get_shader),
    method(104, D3D11_MODULE, "ID3D11DeviceContext::DSGetSamplers", context_null_array_getter),
    method(105, D3D11_MODULE, "ID3D11DeviceContext::DSGetConstantBuffers", context_null_array_getter),
    method(106, D3D11_MODULE, "ID3D11DeviceContext::CSGetShaderResources", context_null_array_getter),
    method(107, D3D11_MODULE, "ID3D11DeviceContext::CSGetUnorderedAccessViews", context_cs_get_uavs),
    method(108, D3D11_MODULE, "ID3D11DeviceContext::CSGetShader", context_cs_get_shader),
    method(109, D3D11_MODULE, "ID3D11DeviceContext::CSGetSamplers", context_null_array_getter),
    method(72, D3D11_MODULE, "ID3D11DeviceContext::CSSetConstantBuffers", context_cs_set_constant_buffers),
    method(110, D3D11_MODULE, "ID3D11DeviceContext::CSGetConstantBuffers", context_cs_get_constant_buffers),
    method(112, D3D11_MODULE, "ID3D11DeviceContext::Flush", context_flush),
];

const FACTORY_METHODS: &[Method] = &[
    method(7, DXGI_MODULE, "IDXGIFactory::EnumAdapters", factory_enum_adapters),
    method(8, DXGI_MODULE, "IDXGIFactory::MakeWindowAssociation", factory_make_window_association),
    method(9, DXGI_MODULE, "IDXGIFactory::GetWindowAssociation", factory_get_window_association),
    method(10, DXGI_MODULE, "IDXGIFactory::CreateSwapChain", factory_create_swap_chain),
    method(11, DXGI_MODULE, "IDXGIFactory::CreateSoftwareAdapter", factory_create_software_adapter),
    method(12, DXGI_MODULE, "IDXGIFactory1::EnumAdapters1", factory_enum_adapters),
];

const ADAPTER_METHODS: &[Method] = &[
    method(7, DXGI_MODULE, "IDXGIAdapter::EnumOutputs", adapter_enum_outputs),
    method(8, DXGI_MODULE, "IDXGIAdapter::GetDesc", adapter_get_desc),
    method(9, DXGI_MODULE, "IDXGIAdapter::CheckInterfaceSupport", adapter_check_interface_support),
];

const DXGI_DEVICE_METHODS: &[Method] = &[
    method(7, DXGI_MODULE, "IDXGIDevice::GetAdapter", dxgi_device_get_adapter),
    method(8, DXGI_MODULE, "IDXGIDevice::CreateSurface", dxgi_device_create_surface),
    method(9, DXGI_MODULE, "IDXGIDevice::QueryResourceResidency", dxgi_device_query_resource_residency),
    method(10, DXGI_MODULE, "IDXGIDevice::SetGPUThreadPriority", dxgi_device_set_gpu_thread_priority),
    method(11, DXGI_MODULE, "IDXGIDevice::GetGPUThreadPriority", dxgi_device_get_gpu_thread_priority),
];

// Header order after IDXGIObject (slots 3..6): Present(7), GetBuffer(8),
// SetFullscreenState(9), GetFullscreenState(10), GetDesc(11),
// ResizeBuffers(12), ResizeTarget(13), GetContainingOutput(14),
// GetFrameStatistics(15), GetLastPresentCount(16). The old table
// invented GetDevice at 7 (shifting Present) and omitted the
// fullscreen pair (shifting GetDesc onward) — a guest Present landed
// in GetBuffer and vice versa (HIGH-8).
const SWAPCHAIN_METHODS: &[Method] = &[
    method(7, DXGI_MODULE, "IDXGISwapChain::Present", swapchain_present),
    method(8, DXGI_MODULE, "IDXGISwapChain::GetBuffer", swapchain_get_buffer),
    method(9, DXGI_MODULE, "IDXGISwapChain::SetFullscreenState", swapchain_set_fullscreen_state),
    method(10, DXGI_MODULE, "IDXGISwapChain::GetFullscreenState", swapchain_get_fullscreen_state),
    method(11, DXGI_MODULE, "IDXGISwapChain::GetDesc", swapchain_get_desc),
    method(12, DXGI_MODULE, "IDXGISwapChain::ResizeBuffers", swapchain_resize_buffers),
    method(13, DXGI_MODULE, "IDXGISwapChain::ResizeTarget", swapchain_resize_target),
    method(14, DXGI_MODULE, "IDXGISwapChain::GetContainingOutput", swapchain_get_containing_output),
    method(15, DXGI_MODULE, "IDXGISwapChain::GetFrameStatistics", swapchain_get_frame_statistics),
    method(16, DXGI_MODULE, "IDXGISwapChain::GetLastPresentCount", swapchain_get_last_present_count),
];

const RESOURCE_METHODS: &[Method] = &[method(8, D3D11_MODULE, "ID3D11Resource::GetDesc", resource_get_desc)];
// Texture1D/2D/3D each hide Resource::GetDesc with their own slot 9
// (HIGH-8): the previous 9-slot allocation left slot 9 reading zero
// slack — a guest call to address 0.
const TEXTURE1D_METHODS: &[Method] = &[
    method(8, D3D11_MODULE, "ID3D11Resource::GetDesc", resource_get_desc),
    method(9, D3D11_MODULE, "ID3D11Texture1D::GetDesc", resource_get_desc),
];
const TEXTURE2D_METHODS: &[Method] = &[
    method(8, D3D11_MODULE, "ID3D11Resource::GetDesc", resource_get_desc),
    method(9, D3D11_MODULE, "ID3D11Texture2D::GetDesc", resource_get_desc),
];
const TEXTURE3D_METHODS: &[Method] = &[
    method(8, D3D11_MODULE, "ID3D11Resource::GetDesc", resource_get_desc),
    method(9, D3D11_MODULE, "ID3D11Texture3D::GetDesc", resource_get_desc),
];
const DXGI_RESOURCE_METHODS: &[Method] = &[
    method(7, DXGI_MODULE, "IDXGIResource::GetSharedHandle", resource_get_shared_handle),
    method(8, DXGI_MODULE, "IDXGIResource::GetUsage", dxgi_resource_get_usage),
    method(9, DXGI_MODULE, "IDXGIResource::SetEvictionPriority", dxgi_resource_set_eviction_priority),
    method(10, DXGI_MODULE, "IDXGIResource::GetEvictionPriority", dxgi_resource_get_eviction_priority),
];
const VIEW_METHODS: &[Method] = &[method(8, D3D11_MODULE, "ID3D11View::GetResource", com_get_resource)];

fn common_methods(kind: ComKind) -> &'static [Method] {
    match kind {
        ComKind::Device => &[],
        ComKind::Factory
        | ComKind::Adapter
        | ComKind::DxgiDevice
        | ComKind::SwapChain | ComKind::DxgiResource => COMMON_DXGI,
        _ => COMMON_CHILD,
    }
}

fn specific_methods(kind: ComKind) -> &'static [Method] {
    match kind {
        ComKind::Device => DEVICE_METHODS,
        ComKind::Context => CONTEXT_METHODS,
        ComKind::Factory => FACTORY_METHODS,
        ComKind::Adapter => ADAPTER_METHODS,
        ComKind::DxgiDevice => DXGI_DEVICE_METHODS,
        ComKind::SwapChain => SWAPCHAIN_METHODS,
        ComKind::Buffer => RESOURCE_METHODS,
        ComKind::Texture1D => TEXTURE1D_METHODS,
        ComKind::Texture2D => TEXTURE2D_METHODS,
        ComKind::Texture3D => TEXTURE3D_METHODS,
        ComKind::DxgiResource => DXGI_RESOURCE_METHODS,
        ComKind::RenderTargetView
        | ComKind::ShaderResourceView
        | ComKind::DepthStencilView
        | ComKind::UnorderedAccessView => VIEW_METHODS,
        _ => &[],
    }
}

fn slot_count(kind: ComKind) -> usize {
    match kind {
        ComKind::Device => 44,
        ComKind::Context => 120,
        ComKind::Factory => 25,
        ComKind::Adapter => 10,
        ComKind::DxgiDevice => 12,
        ComKind::SwapChain => 17,
        ComKind::DxgiResource => 11,
        ComKind::Buffer => 9,
        ComKind::Texture1D | ComKind::Texture2D | ComKind::Texture3D => 10,
        ComKind::VertexShader
        | ComKind::PixelShader
        | ComKind::InputLayout => 8,
        ComKind::RenderTargetView
        | ComKind::ShaderResourceView
        | ComKind::DepthStencilView
        | ComKind::UnorderedAccessView => 10,
        _ => 9,
    }
}

const ALL_KINDS: &[ComKind] = &[
    ComKind::Device,
    ComKind::Context,
    ComKind::Factory,
    ComKind::Adapter,
    ComKind::DxgiDevice,
    ComKind::SwapChain,
    ComKind::Buffer,
    ComKind::Texture2D,
    ComKind::Texture1D,
    ComKind::Texture3D,
    ComKind::CommandList,
    ComKind::DxgiResource,
    ComKind::VertexShader,
    ComKind::PixelShader,
    ComKind::InputLayout,
    ComKind::SamplerState,
    ComKind::RasterizerState,
    ComKind::BlendState,
    ComKind::DepthStencilState,
    ComKind::Query,
    ComKind::RenderTargetView,
    ComKind::ShaderResourceView,
    ComKind::DepthStencilView,
];

/// All methods of every interface, for one-time export registration.
fn all_methods() -> Vec<Method> {
    let mut methods = Vec::new();
    methods.extend_from_slice(COMMON_UNKNOWN);
    methods.extend_from_slice(COMMON_CHILD);
    methods.extend_from_slice(COMMON_DXGI);
    for kind in ALL_KINDS {
        methods.extend_from_slice(specific_methods(*kind));
    }
    methods
}

/// Every registered COM vtable thunk as `(address, module, name)`, so a
/// session can route guest calls through interface vtables.
#[must_use]
pub fn com_thunk_addresses(win32: &Win32) -> Vec<(u64, String, String)> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for entry in all_methods() {
        if !seen.insert((entry.module, entry.name)) {
            continue;
        }
        if let Some(address) = win32.proc_address(entry.module, entry.name) {
            out.push((
                address,
                entry.module.to_owned(),
                entry.name.to_owned(),
            ));
        }
    }
    out
}

/// Build (or reuse) the guest vtable for an interface kind at the current
/// guest pointer width.
fn vtable_for(win32: &mut Win32, kind: ComKind) -> u64 {
    let stride = u64::from(win32.arch().bytes());
    let key = (kind, win32.arch().bytes());
    if let Some(&vtable) = win32.com.vtables.get(&key) {
        return vtable;
    }
    let slots = slot_count(kind);
    let memory = win32
        .memory
        .allocate(slots as u64 * stride, Protect::ReadWrite)
        .unwrap_or(0);
    if memory == 0 {
        return 0;
    }
    let stub = win32.proc_address(D3D11_MODULE, "ComStub").unwrap_or(0);
    for slot in 0..slots {
        write_ptr(win32, memory + slot as u64 * stride, stub);
    }
    for entry in COMMON_UNKNOWN
        .iter()
        .chain(common_methods(kind).iter())
        .chain(specific_methods(kind).iter())
    {
        if let Some(address) = win32.proc_address(entry.module, entry.name) {
            write_ptr(win32, memory + entry.slot as u64 * stride, address);
        }
    }
    win32.com.vtables.insert(key, memory);
    memory
}

/// Register the D3D11/DXGI COM surface (idempotent).
pub fn register_com_modules(win32: &mut Win32) {
    if win32.proc_address(D3D11_MODULE, "D3D11CreateDevice").is_some() {
        return;
    }
    let _ = win32.register_native_export(D3D11_MODULE, "ComStub", com_stub);
    let mut seen = std::collections::BTreeSet::new();
    for entry in all_methods() {
        if seen.insert((entry.module, entry.name)) {
            let _ = win32.register_native_export(entry.module, entry.name, entry.thunk);
        }
    }
    win32.com.register_class(CLSID_D3D11_DEVICE, ComKind::Device);
    win32.com.register_class(CLSID_D3D11_CONTEXT, ComKind::Context);
    let _ = win32.register_native_export(D3D11_MODULE, "D3D11CreateDevice", d3d11_create_device);
    let _ = win32.register_native_export(D3D11_MODULE, "D3D11On12CreateDevice", d3d11_on12_create_device);
    let _ = win32.register_native_export(DXGI_MODULE, "CreateDXGIFactory", create_dxgi_factory);
    let _ = win32.register_native_export(DXGI_MODULE, "CreateDXGIFactory1", create_dxgi_factory);
    let _ = win32.register_native_export(DXGI_MODULE, "CreateDXGIFactory2", create_dxgi_factory2);
    let _ = win32.register_native_export(DXGI_MODULE, "DXGIGetDebugInterface1", dxgi_get_debug_interface);
    let _ = win32.register_native_export(DXGI_MODULE, "DXGIGetDebugInterface", dxgi_get_debug_interface);
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexarch_common::GuestArch;

    fn create_device(w: &mut Win32) -> (u64, u64) {
        let device_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let context_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let level_out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let hr = w
            .dispatch(
                D3D11_MODULE,
                "D3D11CreateDevice",
                &[0, 0, 0, 0, 0, 0, 7, device_out, level_out, context_out],
            )
            .unwrap();
        assert_eq!(hr, S_OK);
        assert_eq!(w.memory.read_u32(level_out).unwrap(), D3D_FEATURE_LEVEL_11_0);
        (
            w.memory.read_u64(device_out).unwrap(),
            w.memory.read_u64(context_out).unwrap(),
        )
    }

    fn slot(w: &Win32, object: u64, index: usize) -> u64 {
        let vtable = w.com.vtable_of(w, object);
        w.memory.read_u64(vtable + index as u64 * 8).unwrap()
    }

    #[test]
    fn device_and_context_com_objects() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        assert_ne!(device, 0);
        assert_ne!(context, 0);
        assert_eq!(w.com.object_count(), 2);

        // The device vtable's GetImmediateContext slot is a callable thunk.
        let get_context = slot(&w, device, 41);
        let out2 = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call_address(get_context, &[device, out2]), Some(S_OK));
        assert_eq!(w.memory.read_u64(out2).unwrap(), context);

        // AddRef/Release through the vtable.
        let add_ref = slot(&w, device, 1);
        let release = slot(&w, device, 2);
        assert_eq!(w.call_address(add_ref, &[device]), Some(2));
        assert_eq!(w.call_address(release, &[device]), Some(1));

        // QueryInterface: IUnknown succeeds, an unknown IID does not.
        let qi = slot(&w, device, 0);
        let iid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(iid, &IID_IUNKNOWN).unwrap();
        let out3 = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(w.call_address(qi, &[device, iid, out3]), Some(S_OK));
        assert_eq!(w.memory.read_u64(out3).unwrap(), device);
        w.memory.write(iid, &[0x5Au8; 16]).unwrap();
        assert_eq!(
            w.call_address(qi, &[device, iid, out3]),
            Some(E_NOINTERFACE)
        );
        assert_eq!(w.memory.read_u64(out3).unwrap(), 0);

        // GetFeatureLevel returns the advertised level directly.
        let feature_level = slot(&w, device, 38);
        assert_eq!(
            w.call_address(feature_level, &[device]),
            Some(u64::from(D3D_FEATURE_LEVEL_11_0))
        );

        // CheckFormatSupport fills the support mask.
        let check = slot(&w, device, 29);
        let support = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(check, &[device, 28, support]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u32(support).unwrap(), 0);
    }

    #[test]
    fn device_creates_buffer_and_texture() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);

        // CreateBuffer: D3D11_BUFFER_DESC { ByteWidth = 64, ... }.
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 64).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        assert_eq!(
            w.call_address(create_buffer, &[device, desc, 0, buffer_out]),
            Some(S_OK)
        );
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        assert_ne!(buffer, 0);
        // The buffer object exposes its guest data through Map.
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        assert_eq!(
            w.call_address(map, &[context, buffer, 0, 1, 0, mapped]),
            Some(S_OK)
        );
        let mapped_ptr = w.memory.read_u64(mapped).unwrap();
        assert_ne!(mapped_ptr, 0);
        assert_eq!(w.memory.read_u32(mapped + 8).unwrap(), 64); // RowPitch
        w.memory.write_u32(mapped_ptr, 0xdead_beef).unwrap();
        assert_eq!(w.memory.read_u32(mapped_ptr).unwrap(), 0xdead_beef);
        let unmap = slot(&w, context, 16);
        assert_eq!(w.call_address(unmap, &[context, buffer, 0]), Some(S_OK));

        // GetDesc round-trips the byte width.
        let buffer_vtable = w.com.vtable_of(&w, buffer);
        let get_desc = w.memory.read_u64(buffer_vtable + 8 * 8).unwrap();
        let desc_out = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(get_desc, &[buffer, desc_out]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(desc_out).unwrap(), 64);

        // CreateTexture2D: D3D11_TEXTURE2D_DESC { Width = 8, Height = 4 }.
        let tex_desc = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
        w.memory.write_u32(tex_desc, 8).unwrap();
        w.memory.write_u32(tex_desc + 4, 4).unwrap();
        w.memory.write_u32(tex_desc + 8, 1).unwrap();
        w.memory.write_u32(tex_desc + 12, 1).unwrap();
        w.memory.write_u32(tex_desc + 16, 28).unwrap();
        let texture_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_texture = slot(&w, device, 5);
        assert_eq!(
            w.call_address(create_texture, &[device, tex_desc, 0, texture_out]),
            Some(S_OK)
        );
        let texture = w.memory.read_u64(texture_out).unwrap();
        assert_ne!(texture, 0);
        assert_eq!(w.com.object_count(), 4); // device, context, buffer, texture
        // Texture Map reports the mip row pitch: 8 px * 4 bytes.
        let tex_map = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(map, &[context, texture, 0, 1, 0, tex_map]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(tex_map + 8).unwrap(), 32);
        assert_eq!(w.memory.read_u32(tex_map + 12).unwrap(), 128);
        // Release the resources.
        let buffer_release = w.memory.read_u64(buffer_vtable + 2 * 8).unwrap();
        assert_eq!(w.call_address(buffer_release, &[buffer]), Some(0));
    }

    #[test]
    fn context_records_draw_state() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 32).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();

        let buffers = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(buffers, buffer).unwrap();
        let strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(strides, 12).unwrap();
        let offsets = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let set_vertex_buffers = slot(&w, context, 19);
        w.call_address(
            set_vertex_buffers,
            &[context, 0, 1, buffers, strides, offsets],
        );
        assert_eq!(w.com.context_vertex_buffer(context, 0), buffer);

        let draw = slot(&w, context, 14);
        w.call_address(draw, &[context, 3, 0]);
        w.call_address(draw, &[context, 3, 0]);
        assert_eq!(w.com.context_draws(context, false), 2);
        let draw_indexed = slot(&w, context, 13);
        w.call_address(draw_indexed, &[context, 3, 0, 0]);
        assert_eq!(w.com.context_draws(context, true), 1);

        let set_ps = slot(&w, context, 10);
        w.call_address(set_ps, &[context, 0x1234, 0, 0]);
        assert_eq!(w.com.context_pixel_shader(context), 0x1234);
    }

    #[test]
    fn instanced_draws_emit_per_instance_draws() {
        let mut w = Win32::new();
        let (_device, context) = create_device(&mut w);
        // DrawInstanced(3 vertices, 2 instances) — slot 22.
        let draw_instanced = slot(&w, context, 22);
        assert_eq!(
            w.call_address(draw_instanced, &[context, 3, 2, 0, 0]),
            Some(0)
        );
        assert_eq!(w.com.context_draws(context, false), 2);
        // DrawIndexedInstanced(6 indices, 3 instances) — slot 21.
        let draw_indexed_instanced = slot(&w, context, 21);
        assert_eq!(
            w.call_address(draw_indexed_instanced, &[context, 6, 3, 0, 0, 0]),
            Some(0)
        );
        assert_eq!(w.com.context_draws(context, true), 3);
        // DrawAuto without an index buffer is E_INVALIDARG.
        let draw_auto = slot(&w, context, 39);
        assert_eq!(w.call_address(draw_auto, &[context]), Some(E_INVALIDARG));
    }

    #[test]
    fn deferred_context_and_texture_copies() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        // Deferred context: draws capture tokens until FinishCommandList.
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_deferred = slot(&w, device, 27);
        assert_eq!(
            w.call_address(create_deferred, &[device, 0, out]),
            Some(S_OK)
        );
        let deferred = w.memory.read_u64(out).unwrap();
        assert_ne!(deferred, 0);
        let draw = slot(&w, deferred, 14);
        w.call_address(draw, &[deferred, 3, 0]);
        assert_eq!(w.com.context_draws(deferred, false), 1);
        let list_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let finish = slot(&w, deferred, 113);
        assert_eq!(
            w.call_address(finish, &[deferred, list_out]),
            Some(S_OK)
        );
        let list = w.memory.read_u64(list_out).unwrap();
        assert_ne!(list, 0);
        assert_eq!(
            w.com.contexts.get(&deferred).map_or(0, |s| s.tokens.len()),
            0,
            "FinishCommandList drains the deferred tokens"
        );
        let before = w.com.contexts.get(&context).map_or(0, |s| s.tokens.len());
        let execute = slot(&w, context, 59);
        w.call_address(execute, &[context, list]);
        assert!(
            w.com.contexts.get(&context).map_or(0, |s| s.tokens.len()) > before,
            "ExecuteCommandList replays the captured tokens"
        );

        // Texture copies: fill a 4x4 RGBA8 source, copy the region, resolve.
        let make_texture = |w: &mut Win32| -> u64 {
            let desc = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
            for (offset, value) in [
                (0u64, 4u32),
                (4, 4),
                (8, 1),
                (12, 1),
                (16, 28),
                (28, 0),
                (32, 0),
            ] {
                let _ = w.memory.write_u32(desc + offset, value);
            }
            let tex_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
            let create = slot(w, device, 5);
            w.call_address(create, &[device, desc, 0, tex_out]);
            w.memory.read_u64(tex_out).unwrap()
        };
        let src = make_texture(&mut w);
        let dst = make_texture(&mut w);
        let pattern: Vec<u8> = (0..64).collect();
        let src_data = w.com.objects.get(&src).unwrap().data;
        w.memory.write(src_data, &pattern).unwrap();
        let copy_region = slot(&w, context, 47);
        w.call_address(copy_region, &[context, dst, 0, 0, 0, 0, src, 0, 0]);
        let dst_data = w.com.objects.get(&dst).unwrap().data;
        let mut copied = vec![0u8; 64];
        w.memory.read(dst_data, &mut copied).unwrap();
        assert_eq!(copied, pattern);
        let resolved = make_texture(&mut w);
        let resolve = slot(&w, context, 58);
        w.call_address(resolve, &[context, resolved, 0, src, 0, 28]);
        let resolved_data = w.com.objects.get(&resolved).unwrap().data;
        let mut resolved_bytes = vec![0u8; 64];
        w.memory.read(resolved_data, &mut resolved_bytes).unwrap();
        assert_eq!(resolved_bytes, pattern);
    }

    #[test]
    fn context_getters_round_trip_recorded_state() {
        let mut w = Win32::new();
        let (_device, context) = create_device(&mut w);
        let out = w.memory.allocate(0x40, Protect::ReadWrite).unwrap();
        // VSSetShader / VSGetShader.
        let vs_set = slot(&w, context, 12);
        w.call_address(vs_set, &[context, 0x1111, 0, 0]);
        let vs_get = slot(&w, context, 77);
        w.call_address(vs_get, &[context, out, out + 8, out + 16]);
        assert_eq!(w.memory.read_u64(out).unwrap(), 0x1111);
        assert_eq!(w.memory.read_u64(out + 8).unwrap(), 0);
        assert_eq!(w.memory.read_u32(out + 16).unwrap(), 0);
        // Topology round trip.
        let topo_set = slot(&w, context, 25);
        w.call_address(topo_set, &[context, 3]);
        let topo_get = slot(&w, context, 84);
        w.call_address(topo_get, &[context, out]);
        assert_eq!(w.memory.read_u32(out).unwrap(), 3);
        // Viewport round trip (raw guest words preserved).
        let viewport = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        for (index, value) in [10.0f32, 20.0, 640.0, 480.0, 0.0, 1.0].iter().enumerate() {
            w.memory
                .write_u32(viewport + index as u64 * 4, value.to_bits())
                .unwrap();
        }
        let vp_set = slot(&w, context, 45);
        w.call_address(vp_set, &[context, 1, viewport]);
        let count_ptr = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(count_ptr, 1).unwrap();
        let vp_out = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        let vp_get = slot(&w, context, 96);
        w.call_address(vp_get, &[context, count_ptr, vp_out]);
        assert_eq!(w.memory.read_u32(count_ptr).unwrap(), 1);
        assert_eq!(w.memory.read_u32(vp_out + 8).unwrap(), 640.0f32.to_bits());
        // Render targets round trip.
        let rtvs = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(rtvs, 0x2222).unwrap();
        let om_set = slot(&w, context, 34);
        w.call_address(om_set, &[context, 1, rtvs, 0x3333]);
        let rt_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let dsv_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let om_get = slot(&w, context, 90);
        w.call_address(om_get, &[context, 1, rt_out, dsv_out]);
        assert_eq!(w.memory.read_u64(rt_out).unwrap(), 0x2222);
        assert_eq!(w.memory.read_u64(dsv_out).unwrap(), 0x3333);
        // Predication round trip.
        let set_pred = slot(&w, context, 31);
        w.call_address(set_pred, &[context, 0x4444, 1]);
        let pred_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let pred_val = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let get_pred = slot(&w, context, 87);
        w.call_address(get_pred, &[context, pred_out, pred_val]);
        assert_eq!(w.memory.read_u64(pred_out).unwrap(), 0x4444);
        assert_eq!(w.memory.read_u32(pred_val).unwrap(), 1);
        // Stream-output targets round trip.
        let so_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(so_arr, 0x5555).unwrap();
        let so_set = slot(&w, context, 38);
        w.call_address(so_set, &[context, 1, so_arr, 0]);
        let so_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let so_get = slot(&w, context, 94);
        w.call_address(so_get, &[context, 1, so_out, 0]);
        assert_eq!(w.memory.read_u64(so_out).unwrap(), 0x5555);
    }

    #[test]
    fn shared_resource_and_counter_info() {
        let mut w = Win32::new();
        let (device, _context) = create_device(&mut w);
        // CheckCounterInfo writes a zeroed D3D11_COUNTER_INFO.
        let info = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(info, &[0xffu8; 16]).unwrap();
        let check_info = slot(&w, device, 31);
        assert_eq!(w.call_address(check_info, &[device, info]), Some(S_OK));
        assert_eq!(w.memory.read_u8(info + 8).unwrap(), 0);
        // A SHARED texture can be reopened by handle through DXGI.
        let desc = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
        for (offset, value) in [(0u64, 4u32), (4, 4), (8, 1), (12, 1), (16, 28), (40, 2)] {
            w.memory.write_u32(desc + offset, value).unwrap();
        }
        let tex_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot(&w, device, 5);
        assert_eq!(
            w.call_address(create, &[device, desc, 0, tex_out]),
            Some(S_OK)
        );
        let tex = w.memory.read_u64(tex_out).unwrap();
        assert_ne!(tex, 0);
        // QI for IDXGIResource yields a wrapper over the texture.
        let iid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(iid, &IID_IDXGI_RESOURCE).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let qi = slot(&w, tex, 0);
        assert_eq!(w.call_address(qi, &[tex, iid, out]), Some(S_OK));
        let wrapper = w.memory.read_u64(out).unwrap();
        assert_ne!(wrapper, 0);
        assert_ne!(wrapper, tex);
        // GetSharedHandle returns the minted handle (the texture address).
        let get_shared = slot(&w, wrapper, 7);
        assert_eq!(
            w.call_address(get_shared, &[wrapper, out]),
            Some(S_OK)
        );
        let handle = w.memory.read_u64(out).unwrap();
        assert_eq!(handle, tex);
        // OpenSharedResource reopens the same object; unknown handles fail.
        let open_shared = slot(&w, device, 28);
        assert_eq!(
            w.call_address(open_shared, &[device, handle, 0, out]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u64(out).unwrap(), tex);
        assert_eq!(
            w.call_address(open_shared, &[device, 0x9999, 0, out]),
            Some(E_INVALIDARG)
        );
    }

    #[test]
    fn geometry_shader_stream_output_declarations_recorded() {
        let mut w = Win32::new();
        let (device, _context) = create_device(&mut w);
        let bytecode = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let name_pos = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name_pos, b"SV_Position\0").unwrap();
        let name_col = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name_col, b"COLOR\0").unwrap();
        // Two x64 SO entries (24 bytes each): stream/name/index/components.
        let decls = w.memory.allocate(48, Protect::ReadWrite).unwrap();
        for (index, name_ptr) in [name_pos, name_col].iter().enumerate() {
            let base = decls + index as u64 * 24;
            w.memory.write_u32(base, 0).unwrap();
            write_ptr(&mut w, base + 8, *name_ptr);
            w.memory.write_u32(base + 16, 0).unwrap();
            w.memory.write_u8(base + 20, 0).unwrap();
            w.memory.write_u8(base + 21, 4).unwrap();
            w.memory.write_u8(base + 22, index as u8).unwrap();
        }
        let strides = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot(&w, device, 14);
        assert_eq!(
            w.call_address(
                create,
                &[device, bytecode, 16, decls, 2, strides, 0xffff_ffff, out]
            ),
            Some(S_OK)
        );
        let gs = w.memory.read_u64(out).unwrap();
        assert_ne!(gs, 0);
        let recorded = w.com.stream_outputs.get(&gs).unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].semantic, "SV_Position");
        assert_eq!(recorded[1].semantic, "COLOR");
        assert_eq!(recorded[1].output_slot, 1);
        // Two float4 components on stream 0 = 32-byte stride.
        assert_eq!(w.memory.read_u32(strides).unwrap(), 32);
        // Plain GS / CS creation also succeeds.
        let create_gs = slot(&w, device, 13);
        assert_eq!(
            w.call_address(create_gs, &[device, bytecode, 16, 0, out]),
            Some(S_OK)
        );
        let create_cs = slot(&w, device, 18);
        assert_eq!(
            w.call_address(create_cs, &[device, bytecode, 16, 0, out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u64(out).unwrap(), 0);
    }

    #[test]
    fn stream_output_capture_writes_declared_attributes() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        // GS with one SO declaration: SV_Position.xyz -> output slot 0.
        let bytecode = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let name = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name, b"SV_Position\0").unwrap();
        let decls = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        w.memory.write_u32(decls, 0).unwrap();
        write_ptr(&mut w, decls + 8, name);
        w.memory.write_u32(decls + 16, 0).unwrap();
        w.memory.write_u8(decls + 21, 3).unwrap();
        let strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let gs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_gs = slot(&w, device, 14);
        assert_eq!(
            w.call_address(
                create_gs,
                &[device, bytecode, 16, decls, 1, strides, 0xffff_ffff, gs_out]
            ),
            Some(S_OK)
        );
        let gs = w.memory.read_u64(gs_out).unwrap();
        let gs_set = slot(&w, context, 24);
        w.call_address(gs_set, &[context, gs, 0, 0]);
        // Input layout: POSITION float3.
        let elements = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        write_layout_element(&mut w, elements, "POSITION", 0, 6, 0, 0);
        let layout_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_layout = slot(&w, device, 11);
        assert_eq!(
            w.call_address(
                create_layout,
                &[device, elements, 1, bytecode, 16, layout_out]
            ),
            Some(S_OK)
        );
        let layout = w.memory.read_u64(layout_out).unwrap();
        // Vertex buffer with three float3 positions, filled via Map.
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 36).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        w.call_address(map, &[context, buffer, 0, 1, 0, mapped]);
        let data = w.memory.read_u64(mapped).unwrap();
        let positions = [[0.5f32, 0.25, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let mut bytes = Vec::new();
        for vertex in positions {
            for component in vertex {
                bytes.extend_from_slice(&component.to_bits().to_le_bytes());
            }
        }
        w.memory.write(data, &bytes).unwrap();
        // Bind layout + vertex buffer + SO target, then draw.
        let ia_layout = slot(&w, context, 18);
        w.call_address(ia_layout, &[context, layout]);
        let buffers = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(buffers, buffer).unwrap();
        let vb_strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(vb_strides, 12).unwrap();
        let vb_offsets = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let ia_vb = slot(&w, context, 19);
        w.call_address(ia_vb, &[context, 0, 1, buffers, vb_strides, vb_offsets]);
        let so_desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(so_desc, 36).unwrap();
        let so_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call_address(create_buffer, &[device, so_desc, 0, so_out]);
        let so_buffer = w.memory.read_u64(so_out).unwrap();
        let so_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(so_arr, so_buffer).unwrap();
        let so_set = slot(&w, context, 38);
        w.call_address(so_set, &[context, 1, so_arr, 0]);
        let draw = slot(&w, context, 14);
        w.call_address(draw, &[context, 3, 0]);
        // Captured stream-output floats equal the submitted positions.
        let so_data = w.com.objects.get(&so_buffer).unwrap().data;
        for (index, vertex) in positions.iter().enumerate() {
            for (component, value) in vertex.iter().enumerate() {
                let at = so_data + ((index * 3 + component) * 4) as u64;
                assert_eq!(f32::from_bits(w.memory.read_u32(at).unwrap()), *value);
            }
        }
    }

    #[test]
    fn geometry_shader_execution_transforms_stream_output() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        // Hand-built SM5 geometry-shader blob:
        //   dcl_temps 2
        //   mov o0, v0; emit_stream 0
        //   add o0, v1, v2; emit_stream 0
        //   mul r0, v2, cb0[0]; mov o0, r0; emit_stream 0
        //   cut_stream 0; ret
        fn operand_token(ty: u32, dim: u32, comps: u32, mask: u32, swizzle: u32) -> u32 {
            (ty & 0x3f) << 24
                | ((comps - 1) & 0x3) << 16
                | (swizzle & 0xff) << 8
                | ((mask & 0xf) << 4)
                | dim
        }
        fn reg(ty: u32, index: u32) -> Vec<u32> {
            vec![operand_token(ty, 1, 4, 0xF, 0xE4), index]
        }
        fn imm4(value: u32) -> Vec<u32> {
            let mut out = vec![operand_token(4, 0, 4, 0xF, 0xE4)];
            out.extend([value; 4]);
            out
        }
        fn ins(op: u32, words: &[u32]) -> Vec<u8> {
            let mut out = (op | ((words.len() as u32) << 16)).to_le_bytes().to_vec();
            for word in words {
                out.extend_from_slice(&word.to_le_bytes());
            }
            out
        }
        fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(part);
            }
            out
        }
        let cb_zero = vec![operand_token(8, 2, 4, 0xF, 0xE4), 0, 0];
        let mut body = ((2u32 << 16) | (5u32 << 4)).to_le_bytes().to_vec();
        body.extend(ins(104, &[2]));
        body.extend(ins(54, &concat(&[reg(2, 0), reg(1, 0)])));
        body.extend(ins(117, &imm4(0)));
        body.extend(ins(0, &concat(&[reg(2, 0), reg(1, 1), reg(1, 2)])));
        body.extend(ins(117, &imm4(0)));
        body.extend(ins(56, &concat(&[reg(0, 0), reg(1, 2), cb_zero])));
        body.extend(ins(54, &concat(&[reg(2, 0), reg(0, 0)])));
        body.extend(ins(117, &imm4(0)));
        body.extend(ins(118, &imm4(0)));
        body.extend(ins(62, &[]));
        let mut chunk = b"SHDR".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&body);
        let total = 48 + chunk.len();
        let mut blob = b"DXBC".to_vec();
        blob.extend_from_slice(&[0xABu8; 16]);
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(total as u32).to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        for offset in [48u32, 0, 0, 0] {
            blob.extend_from_slice(&offset.to_le_bytes());
        }
        blob.extend_from_slice(&chunk);
        let bytecode = w.memory.allocate(blob.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(bytecode, &blob).unwrap();

        // GS with one SO declaration: SV_Position.xyz -> stream 0 slot 0.
        let name = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write(name, b"SV_Position\0").unwrap();
        let decls = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        w.memory.write_u32(decls, 0).unwrap();
        write_ptr(&mut w, decls + 8, name);
        w.memory.write_u32(decls + 16, 0).unwrap();
        w.memory.write_u8(decls + 21, 3).unwrap();
        let strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let gs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_gs = slot(&w, device, 14);
        assert_eq!(
            w.call_address(
                create_gs,
                &[device, bytecode, blob.len() as u64, decls, 1, strides, 0xffff_ffff, gs_out]
            ),
            Some(S_OK)
        );
        let gs = w.memory.read_u64(gs_out).unwrap();
        let gs_set = slot(&w, context, 24);
        w.call_address(gs_set, &[context, gs, 0, 0]);

        // Constant buffer 0 for the geometry shader: vec4(2,2,2,2).
        let cb_desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(cb_desc, 16).unwrap();
        let cb_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, cb_desc, 0, cb_out]);
        let cb = w.memory.read_u64(cb_out).unwrap();
        let cb_data = w.com.objects.get(&cb).unwrap().data;
        for component in 0..4u64 {
            w.memory
                .write_u32(cb_data + component * 4, 2.0f32.to_bits())
                .unwrap();
        }
        let cb_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(cb_arr, cb).unwrap();
        let gs_cbs = slot(&w, context, 23);
        w.call_address(gs_cbs, &[context, 0, 1, cb_arr, 0]);

        // Input layout: POSITION float3; vertex buffer with three positions.
        let elements = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        write_layout_element(&mut w, elements, "POSITION", 0, 6, 0, 0);
        let layout_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_layout = slot(&w, device, 11);
        assert_eq!(
            w.call_address(
                create_layout,
                &[device, elements, 1, bytecode, blob.len() as u64, layout_out]
            ),
            Some(S_OK)
        );
        let layout = w.memory.read_u64(layout_out).unwrap();
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 36).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call_address(create_buffer, &[device, desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        w.call_address(map, &[context, buffer, 0, 1, 0, mapped]);
        let data = w.memory.read_u64(mapped).unwrap();
        let positions = [[0.5f32, 0.25, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        let mut bytes = Vec::new();
        for vertex in positions {
            for component in vertex {
                bytes.extend_from_slice(&component.to_bits().to_le_bytes());
            }
        }
        w.memory.write(data, &bytes).unwrap();

        // Bind layout + vertex buffer + SO target, triangle-list topology.
        let ia_layout = slot(&w, context, 18);
        w.call_address(ia_layout, &[context, layout]);
        let buffers = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(buffers, buffer).unwrap();
        let vb_strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(vb_strides, 12).unwrap();
        let vb_offsets = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let ia_vb = slot(&w, context, 19);
        w.call_address(ia_vb, &[context, 0, 1, buffers, vb_strides, vb_offsets]);
        let so_desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(so_desc, 36).unwrap();
        let so_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call_address(create_buffer, &[device, so_desc, 0, so_out]);
        let so_buffer = w.memory.read_u64(so_out).unwrap();
        let so_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(so_arr, so_buffer).unwrap();
        let so_set = slot(&w, context, 38);
        w.call_address(so_set, &[context, 1, so_arr, 0]);
        let topo = slot(&w, context, 25);
        w.call_address(topo, &[context, 4]);
        let draw = slot(&w, context, 14);
        w.call_address(draw, &[context, 3, 0]);

        // GS emits: v0, v1+v2, v2*cb0 -> (0.5,0.25,0), (1,1,0), (0,2,0).
        let expected = [[0.5f32, 0.25, 0.0], [1.0, 1.0, 0.0], [0.0, 2.0, 0.0]];
        let so_data = w.com.objects.get(&so_buffer).unwrap().data;
        for (index, vertex) in expected.iter().enumerate() {
            for (component, value) in vertex.iter().enumerate() {
                let at = so_data + ((index * 3 + component) * 4) as u64;
                assert_eq!(f32::from_bits(w.memory.read_u32(at).unwrap()), *value);
            }
        }
    }

    #[test]
    fn compute_dispatch_executes_store_raw_kernel() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        // Hand-built SM5 compute blob (parser/test-builder token conventions):
        //   dcl_thread_group 4,1,1
        //   dcl_uav_raw u0
        //   dcl_temps 2
        //   imul r0, v0, 4        (byte offset = dispatchThreadID.x * 4)
        //   store_raw u0, r0, r0  (write vec4 at that offset)
        //   ret
        fn operand_token(ty: u32, dim: u32, comps: u32, mask: u32, swizzle: u32) -> u32 {
            (ty & 0x3f) << 24
                | ((comps - 1) & 0x3) << 16
                | (swizzle & 0xff) << 8
                | ((mask & 0xf) << 4)
                | dim
        }
        fn reg(ty: u32, index: u32) -> Vec<u32> {
            vec![operand_token(ty, 1, 4, 0xF, 0xE4), index]
        }
        fn imm4(value: u32) -> Vec<u32> {
            let mut out = vec![operand_token(4, 0, 4, 0xF, 0xE4)];
            out.extend([value; 4]);
            out
        }
        fn ins(op: u32, words: &[u32]) -> Vec<u8> {
            let mut out = (op | ((words.len() as u32) << 16)).to_le_bytes().to_vec();
            for word in words {
                out.extend_from_slice(&word.to_le_bytes());
            }
            out
        }
        fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(part);
            }
            out
        }
        let mut body = ((5u32 << 16) | (5u32 << 4)).to_le_bytes().to_vec();
        body.extend(ins(155, &[4, 1, 1]));
        body.extend(ins(157, &reg(7, 0)));
        body.extend(ins(104, &[2]));
        body.extend(ins(38, &concat(&[reg(0, 0), reg(1, 0), imm4(4)])));
        body.extend(ins(166, &concat(&[reg(7, 0), reg(0, 0), reg(0, 0)])));
        body.extend(ins(62, &[]));
        let mut chunk = b"SHDR".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&body);
        let total = 48 + chunk.len();
        let mut blob = b"DXBC".to_vec();
        blob.extend_from_slice(&[0xABu8; 16]);
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(total as u32).to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        for offset in [48u32, 0, 0, 0] {
            blob.extend_from_slice(&offset.to_le_bytes());
        }
        blob.extend_from_slice(&chunk);
        let bytecode = w.memory.allocate(blob.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(bytecode, &blob).unwrap();

        // UAV buffer (128 bytes) + view, bound at u0.
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 128).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let uav_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_uav = slot(&w, device, 8);
        assert_eq!(
            w.call_address(create_uav, &[device, buffer, 0, uav_out]),
            Some(S_OK)
        );
        let uav = w.memory.read_u64(uav_out).unwrap();
        // Compute shader + bindings.
        let cs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_cs = slot(&w, device, 18);
        assert_eq!(
            w.call_address(create_cs, &[device, bytecode, blob.len() as u64, 0, cs_out]),
            Some(S_OK)
        );
        let cs = w.memory.read_u64(cs_out).unwrap();
        let cs_set = slot(&w, context, 70);
        w.call_address(cs_set, &[context, cs, 0, 0]);
        let uav_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(uav_arr, uav).unwrap();
        let cs_uavs = slot(&w, context, 69);
        w.call_address(cs_uavs, &[context, 0, 1, uav_arr, 0]);
        // Dispatch(2,1,1) over 4-thread groups = 8 threads.
        let dispatch = slot(&w, context, 42);
        w.call_address(dispatch, &[context, 2, 1, 1]);
        let data = w.com.objects.get(&buffer).unwrap().data;
        for k in 0..8u64 {
            assert_eq!(
                w.memory.read_u32(data + k * 4).unwrap(),
                (k * 4) as u32,
                "u32[{k}]"
            );
        }
    }

    #[test]
    fn vertex_shader_constant_buffer_transforms_positions() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        // VS blob: mul r0, v0, cb0[0]; mov o0, r0; ret  (scale by CB).
        fn operand_token(ty: u32, dim: u32, comps: u32, mask: u32, swizzle: u32) -> u32 {
            (ty & 0x3f) << 24
                | ((comps - 1) & 0x3) << 16
                | (swizzle & 0xff) << 8
                | ((mask & 0xf) << 4)
                | dim
        }
        fn reg(ty: u32, index: u32) -> Vec<u32> {
            vec![operand_token(ty, 1, 4, 0xF, 0xE4), index]
        }
        fn ins(op: u32, words: &[u32]) -> Vec<u8> {
            let mut out = (op | ((words.len() as u32) << 16)).to_le_bytes().to_vec();
            for word in words {
                out.extend_from_slice(&word.to_le_bytes());
            }
            out
        }
        fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(part);
            }
            out
        }
        let cb_zero = vec![operand_token(8, 2, 4, 0xF, 0xE4), 0, 0];
        let mut body = ((5u32 << 4)).to_le_bytes().to_vec();
        body.extend(ins(104, &[2]));
        body.extend(ins(56, &concat(&[reg(0, 0), reg(1, 0), cb_zero])));
        body.extend(ins(54, &concat(&[reg(2, 0), reg(0, 0)])));
        body.extend(ins(62, &[]));
        let mut chunk = b"SHDR".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&body);
        let total = 48 + chunk.len();
        let mut blob = b"DXBC".to_vec();
        blob.extend_from_slice(&[0xABu8; 16]);
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(total as u32).to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        for offset in [48u32, 0, 0, 0] {
            blob.extend_from_slice(&offset.to_le_bytes());
        }
        blob.extend_from_slice(&chunk);
        let bytecode = w.memory.allocate(blob.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(bytecode, &blob).unwrap();
        let vs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_vs = slot(&w, device, 12);
        assert_eq!(
            w.call_address(create_vs, &[device, bytecode, blob.len() as u64, 0, vs_out]),
            Some(S_OK)
        );
        let vs = w.memory.read_u64(vs_out).unwrap();
        let vs_set = slot(&w, context, 12);
        w.call_address(vs_set, &[context, vs, 0, 0]);
        let topo = slot(&w, context, 25);
        w.call_address(topo, &[context, 4]);
        // Input layout: POSITION float3.
        let elements = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        write_layout_element(&mut w, elements, "POSITION", 0, 6, 0, 0);
        let layout_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_layout = slot(&w, device, 11);
        assert_eq!(
            w.call_address(
                create_layout,
                &[device, elements, 1, bytecode, 16, layout_out]
            ),
            Some(S_OK)
        );
        let layout = w.memory.read_u64(layout_out).unwrap();
        let ia_layout = slot(&w, context, 18);
        w.call_address(ia_layout, &[context, layout]);
        // Constant buffer holding scale 2.0.
        let cb_desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(cb_desc, 16).unwrap();
        let cb_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, cb_desc, 0, cb_out]);
        let cb = w.memory.read_u64(cb_out).unwrap();
        let cb_data = w.com.objects.get(&cb).unwrap().data;
        for i in 0..4u64 {
            w.memory.write_u32(cb_data + i * 4, 2.0f32.to_bits()).unwrap();
        }
        let cb_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(cb_arr, cb).unwrap();
        let vs_cb = slot(&w, context, 8);
        w.call_address(vs_cb, &[context, 0, 1, cb_arr, 0]);
        // Vertex buffer: (0.25, 0.5, 0.75), (0,0,0), (0,0,0).
        let vb_desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(vb_desc, 36).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call_address(create_buffer, &[device, vb_desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        w.call_address(map, &[context, buffer, 0, 1, 0, mapped]);
        let data = w.memory.read_u64(mapped).unwrap();
        let mut bytes = Vec::new();
        for component in [0.25f32, 0.5, 0.75] {
            bytes.extend_from_slice(&component.to_bits().to_le_bytes());
        }
        bytes.resize(36, 0);
        w.memory.write(data, &bytes).unwrap();
        let buffers = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(buffers, buffer).unwrap();
        let vb_strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(vb_strides, 12).unwrap();
        let vb_offsets = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let ia_vb = slot(&w, context, 19);
        w.call_address(ia_vb, &[context, 0, 1, buffers, vb_strides, vb_offsets]);
        let draw = slot(&w, context, 14);
        w.call_address(draw, &[context, 3, 0]);
        let tokens = w.com.take_tokens();
        let draw_token = tokens
            .iter()
            .find(|(op, _)| *op == OP_DRAW_PRIMITIVE)
            .expect("draw token emitted");
        // Token: [count, material, tex_lo, tex_hi, v0(x,y,z,u,v,color), ...]
        assert_eq!(draw_token.1[4], 0.5f32.to_bits());
        assert_eq!(draw_token.1[5], 1.0f32.to_bits());
        assert_eq!(draw_token.1[6], 1.5f32.to_bits());
    }

    #[test]
    fn compute_dispatch_typed_uav_and_atomic() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        fn operand_token(ty: u32, dim: u32, comps: u32, mask: u32, swizzle: u32) -> u32 {
            (ty & 0x3f) << 24
                | ((comps - 1) & 0x3) << 16
                | (swizzle & 0xff) << 8
                | ((mask & 0xf) << 4)
                | dim
        }
        fn reg(ty: u32, index: u32) -> Vec<u32> {
            vec![operand_token(ty, 1, 4, 0xF, 0xE4), index]
        }
        fn imm4(value: u32) -> Vec<u32> {
            let mut out = vec![operand_token(4, 0, 4, 0xF, 0xE4)];
            out.extend([value; 4]);
            out
        }
        fn ins(op: u32, words: &[u32]) -> Vec<u8> {
            let mut out = (op | ((words.len() as u32) << 16)).to_le_bytes().to_vec();
            for word in words {
                out.extend_from_slice(&word.to_le_bytes());
            }
            out
        }
        fn concat(parts: &[Vec<u32>]) -> Vec<u32> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(part);
            }
            out
        }
        // Kernel: mov r0,v0; store_uav_typed u0,r0,r0;
        // imul r2,r0,4; atomic_iadd r1,u0,r2,1; iadd r2,r2,16;
        // store_raw u0,r2,r1; ret
        let mut body = ((5u32 << 16) | (5u32 << 4)).to_le_bytes().to_vec();
        body.extend(ins(155, &[4, 1, 1]));
        body.extend(ins(156, &reg(7, 0)));
        body.extend(ins(104, &[3]));
        body.extend(ins(54, &concat(&[reg(0, 0), reg(1, 0)])));
        body.extend(ins(164, &concat(&[reg(7, 0), reg(0, 0), reg(0, 0)])));
        body.extend(ins(38, &concat(&[reg(0, 2), reg(0, 0), imm4(4)])));
        body.extend(ins(173, &concat(&[reg(7, 0), reg(0, 1), reg(0, 2), imm4(1)])));
        body.extend(ins(30, &concat(&[reg(0, 2), reg(0, 2), imm4(16)])));
        body.extend(ins(166, &concat(&[reg(7, 0), reg(0, 2), reg(0, 1)])));
        body.extend(ins(62, &[]));
        let mut chunk = b"SHDR".to_vec();
        chunk.extend_from_slice(&(body.len() as u32).to_le_bytes());
        chunk.extend_from_slice(&body);
        let total = 48 + chunk.len();
        let mut blob = b"DXBC".to_vec();
        blob.extend_from_slice(&[0xABu8; 16]);
        blob.extend_from_slice(&1u32.to_le_bytes());
        blob.extend_from_slice(&(total as u32).to_le_bytes());
        blob.extend_from_slice(&1u32.to_le_bytes());
        for offset in [48u32, 0, 0, 0] {
            blob.extend_from_slice(&offset.to_le_bytes());
        }
        blob.extend_from_slice(&chunk);
        let bytecode = w.memory.allocate(blob.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(bytecode, &blob).unwrap();
        // Buffer (256 bytes) + typed UAV (RGBA8 format in view desc).
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 256).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, desc, 0, buffer_out]);
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let uav_desc = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u32(uav_desc, 28).unwrap();
        let uav_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_uav = slot(&w, device, 8);
        assert_eq!(
            w.call_address(create_uav, &[device, buffer, uav_desc, uav_out]),
            Some(S_OK)
        );
        let uav = w.memory.read_u64(uav_out).unwrap();
        let cs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_cs = slot(&w, device, 18);
        assert_eq!(
            w.call_address(create_cs, &[device, bytecode, blob.len() as u64, 0, cs_out]),
            Some(S_OK)
        );
        let cs = w.memory.read_u64(cs_out).unwrap();
        let cs_set = slot(&w, context, 70);
        w.call_address(cs_set, &[context, cs, 0, 0]);
        let uav_arr = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(uav_arr, uav).unwrap();
        let cs_uavs = slot(&w, context, 69);
        w.call_address(cs_uavs, &[context, 0, 1, uav_arr, 0]);
        let dispatch = slot(&w, context, 42);
        w.call_address(dispatch, &[context, 2, 1, 1]);
        let data = w.com.objects.get(&buffer).unwrap().data;
        let word = |index: u64| w.memory.read_u32(data + index * 4).unwrap();
        // RGBA8 typed elements are 4 bytes: thread t stores [t,0,0,1]
        // truncated to one u32 at index t, then atomically adds 1 there.
        assert_eq!(word(0), 1, "atomic: elem0 incremented from typed 0");
        assert_eq!(word(1), 2, "atomic: elem1 incremented from typed 1");
        assert_eq!(word(4), 5, "atomic: elem4 incremented from typed 4");
        assert_eq!(word(7), 8, "atomic: elem7 incremented from typed 7");
    }

    #[test]
    fn texture1d_3d_and_predicate_counter_create() {
        let mut w = Win32::new();
        let (device, _context) = create_device(&mut w);
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        // CreateTexture1D: 16 wide, 2 mips, RGBA8.
        let desc = w.memory.allocate(0x28, Protect::ReadWrite).unwrap();
        for (offset, value) in [(0u64, 16u32), (4, 2), (8, 1), (12, 28)] {
            w.memory.write_u32(desc + offset, value).unwrap();
        }
        let create1d = slot(&w, device, 4);
        assert_eq!(
            w.call_address(create1d, &[device, desc, 0, out]),
            Some(S_OK)
        );
        let tex1d = w.memory.read_u64(out).unwrap();
        assert_ne!(tex1d, 0);
        let desc_out = w.memory.allocate(0x28, Protect::ReadWrite).unwrap();
        let get_desc = slot(&w, tex1d, 8);
        w.call_address(get_desc, &[tex1d, desc_out]);
        assert_eq!(w.memory.read_u32(desc_out).unwrap(), 16);
        assert_eq!(w.memory.read_u32(desc_out + 4).unwrap(), 2);
        assert_eq!(w.memory.read_u32(desc_out + 12).unwrap(), 28);
        // CreateTexture3D: 8x8x4, 1 mip, RGBA8.
        let desc3 = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
        for (offset, value) in [(0u64, 8u32), (4, 8), (8, 4), (12, 1), (16, 1), (20, 28)] {
            w.memory.write_u32(desc3 + offset, value).unwrap();
        }
        let create3d = slot(&w, device, 6);
        assert_eq!(
            w.call_address(create3d, &[device, desc3, 0, out]),
            Some(S_OK)
        );
        let tex3d = w.memory.read_u64(out).unwrap();
        assert_ne!(tex3d, 0);
        let get_desc3 = slot(&w, tex3d, 8);
        w.call_address(get_desc3, &[tex3d, desc_out]);
        assert_eq!(w.memory.read_u32(desc_out).unwrap(), 8);
        assert_eq!(w.memory.read_u32(desc_out + 8).unwrap(), 4);
        assert_eq!(w.memory.read_u32(desc_out + 20).unwrap(), 28);
        // CreatePredicate / CreateCounter return query objects.
        let pred_desc = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let create_predicate = slot(&w, device, 25);
        assert_eq!(
            w.call_address(create_predicate, &[device, pred_desc, out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u64(out).unwrap(), 0);
        let create_counter = slot(&w, device, 26);
        assert_eq!(
            w.call_address(create_counter, &[device, pred_desc, out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u64(out).unwrap(), 0);
    }

    /// Build a layout element descriptor at `at` for the current pointer width.
    fn write_layout_element(
        w: &mut Win32,
        at: u64,
        name: &str,
        index: u32,
        format: u32,
        slot: u32,
        offset: u32,
    ) {
        let name_bytes = format!("{name}\0");
        let name_ptr = w
            .memory
            .allocate(name_bytes.len() as u64, Protect::ReadWrite)
            .unwrap();
        w.memory.write(name_ptr, name_bytes.as_bytes()).unwrap();
        let pointer = u64::from(ptr_size(w));
        write_ptr(w, at, name_ptr);
        let _ = w.memory.write_u32(at + pointer, index);
        let _ = w.memory.write_u32(at + pointer + 4, format);
        let _ = w.memory.write_u32(at + pointer + 8, slot);
        let _ = w.memory.write_u32(at + pointer + 12, offset);
        let _ = w.memory.write_u32(at + pointer + 16, 0);
        let _ = w.memory.write_u32(at + pointer + 20, 0);
    }

    #[test]
    fn shader_layout_buffer_draw_emits_translatable_tokens() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);

        // Vertex + pixel shaders from a tiny DXBC-looking blob.
        let bytecode = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(bytecode, &[0x44, 0x58, 0x42, 0x43, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        let vs_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let ps_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_vs = slot(&w, device, 12);
        let create_ps = slot(&w, device, 15);
        assert_eq!(
            w.call_address(create_vs, &[device, bytecode, 16, 0, vs_out]),
            Some(S_OK)
        );
        assert_eq!(
            w.call_address(create_ps, &[device, bytecode, 16, 0, ps_out]),
            Some(S_OK)
        );
        let vs = w.memory.read_u64(vs_out).unwrap();
        let ps = w.memory.read_u64(ps_out).unwrap();

        // Input layout: POSITION float3 @0, TEXCOORD float2 @12.
        let elements = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        write_layout_element(&mut w, elements, "POSITION", 0, 6, 0, 0);
        write_layout_element(&mut w, elements + 32, "TEXCOORD", 0, 15, 0, 12);
        let layout_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_layout = slot(&w, device, 11);
        assert_eq!(
            w.call_address(
                create_layout,
                &[device, elements, 2, bytecode, 16, layout_out]
            ),
            Some(S_OK)
        );
        let layout = w.memory.read_u64(layout_out).unwrap();
        assert_ne!(layout, 0);

        // Vertex buffer: three 20-byte vertices.
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 60).unwrap();
        let buffer_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        assert_eq!(
            w.call_address(create_buffer, &[device, desc, 0, buffer_out]),
            Some(S_OK)
        );
        let buffer = w.memory.read_u64(buffer_out).unwrap();
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        assert_eq!(
            w.call_address(map, &[context, buffer, 0, 1, 0, mapped]),
            Some(S_OK)
        );
        let data = w.memory.read_u64(mapped).unwrap();
        let mut vertices = Vec::new();
        for vertex in [
            [0.0f32, 0.0, 0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 1.0, 0.0],
            [0.0, 1.0, 0.0, 0.0, 1.0],
        ] {
            for word in vertex {
                vertices.extend_from_slice(&word.to_bits().to_le_bytes());
            }
        }
        w.memory.write(data, &vertices).unwrap();

        // Bind state and draw one triangle.
        let buffers = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(buffers, buffer).unwrap();
        let strides = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        w.memory.write_u32(strides, 20).unwrap();
        let offsets = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(
                slot(&w, context, 19),
                &[context, 0, 1, buffers, strides, offsets]
            ),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 18), &[context, layout]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 25), &[context, 4]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 12), &[context, vs, 0, 0]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 10), &[context, ps, 0, 0]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 14), &[context, 3, 0]),
            Some(0)
        );

        // The queued token stream translates into a real triangle draw.
        let tokens = w.com.take_tokens();
        assert!(!tokens.is_empty());
        let mut translator = nexarch_graphics::d3d11::D3d11Translator::with_surface_size(64, 64);
        let mut draw = None;
        for (op, words) in tokens {
            match translator.translate(op, &words) {
                Ok(Some(nexarch_graphics::D3DCommand::DrawTriangles {
                    vertices,
                    indices,
                    ..
                })) => draw = Some((vertices.len(), indices.len())),
                Ok(_) => {}
                Err(error) => panic!("token {op:#x} rejected: {error}"),
            }
        }
        assert_eq!(draw, Some((3, 3)));
    }

    #[test]
    fn state_objects_emit_state_tokens() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);

        // Sampler state: point filter, wrap addressing, one anisotropy sample.
        let sampler = w.memory.allocate(52, Protect::ReadWrite).unwrap();
        w.memory.write_u32(sampler + 4, 1).unwrap();
        w.memory.write_u32(sampler + 8, 1).unwrap();
        w.memory.write_u32(sampler + 12, 1).unwrap();
        w.memory.write_u32(sampler + 20, 1).unwrap();
        w.memory.write_u32(sampler + 24, 1).unwrap();
        let sampler_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, device, 23), &[device, sampler, sampler_out]),
            Some(S_OK)
        );
        let sampler_object = w.memory.read_u64(sampler_out).unwrap();
        let sampler_array = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(sampler_array, sampler_object).unwrap();
        assert_eq!(
            w.call_address(
                slot(&w, context, 11),
                &[context, 0, 1, sampler_array]
            ),
            Some(0)
        );

        // Rasterizer state: solid fill, back-face culling, depth clip on.
        let raster = w.memory.allocate(40, Protect::ReadWrite).unwrap();
        w.memory.write_u32(raster, 3).unwrap();
        w.memory.write_u32(raster + 4, 3).unwrap();
        w.memory.write_u32(raster + 24, 1).unwrap();
        let raster_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, device, 22), &[device, raster, raster_out]),
            Some(S_OK)
        );
        assert_eq!(
            w.call_address(
                slot(&w, context, 44),
                &[context, w.memory.read_u64(raster_out).unwrap()]
            ),
            Some(0)
        );

        // Viewport: record four floats + depth range.
        let viewport = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        for (i, value) in [0.0f32, 0.0, 64.0, 64.0, 0.0, 1.0].iter().enumerate() {
            w.memory.write_u32(viewport + i as u64 * 4, value.to_bits()).unwrap();
        }
        assert_eq!(
            w.call_address(slot(&w, context, 45), &[context, 1, viewport]),
            Some(0)
        );

        let tokens = w.com.take_tokens();
        let mut ops = Vec::new();
        let mut translator = nexarch_graphics::d3d11::D3d11Translator::with_surface_size(64, 64);
        for (op, words) in tokens {
            ops.push(op);
            translator.translate(op, &words).unwrap();
        }
        assert!(ops.contains(&OP_SET_SAMPLER_STATE));
        assert!(ops.contains(&OP_SET_RASTERIZER_STATE));
    }

    #[test]
    fn x86_com_vtable_uses_32_bit_slots() {
        let mut w = Win32::new();
        w.set_arch(GuestArch::X86);
        let device_out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let context_out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let hr = w
            .dispatch(
                D3D11_MODULE,
                "D3D11CreateDevice",
                &[0, 0, 0, 0, 0, 0, 7, device_out, 0, context_out],
            )
            .unwrap();
        assert_eq!(hr, S_OK);
        let device = u64::from(w.memory.read_u32(device_out).unwrap());
        assert_ne!(device, 0);
        let vtable = w.com.vtable_of(&w, device);
        // Slot 41 (GetImmediateContext) is a 32-bit guest pointer.
        let get_context = u64::from(w.memory.read_u32(vtable + 41 * 4).unwrap());
        assert_ne!(get_context, 0);
        let out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(w.call_address(get_context, &[device, out]), Some(S_OK));
        assert_eq!(
            u64::from(w.memory.read_u32(out).unwrap()),
            u64::from(w.memory.read_u32(context_out).unwrap())
        );
    }

    #[test]
    fn update_subresource_and_copy_resource_move_bytes() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 16).unwrap();
        let first_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let second_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_buffer = slot(&w, device, 3);
        w.call_address(create_buffer, &[device, desc, 0, first_out]);
        w.call_address(create_buffer, &[device, desc, 0, second_out]);
        let first = w.memory.read_u64(first_out).unwrap();
        let second = w.memory.read_u64(second_out).unwrap();

        let source = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory
            .write(source, b"nexarch-d3d11!!!")
            .unwrap();
        assert_eq!(
            w.call_address(
                slot(&w, context, 49),
                &[context, first, 0, 0, source, 16, 0]
            ),
            Some(S_OK)
        );
        assert_eq!(
            w.call_address(
                slot(&w, context, 48),
                &[context, second, first]
            ),
            Some(S_OK)
        );
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        let map = slot(&w, context, 15);
        w.call_address(map, &[context, second, 0, 0, 0, mapped]);
        let data = w.memory.read_u64(mapped).unwrap();
        let mut bytes = [0u8; 16];
        w.memory.read(data, &mut bytes).unwrap();
        assert_eq!(&bytes, b"nexarch-d3d11!!!");
    }

    #[test]
    fn dxgi_factory_com_object() {
        let mut w = Win32::new();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let iid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(DXGI_MODULE, "CreateDXGIFactory", &[iid, out])
                .unwrap(),
            S_OK
        );
        let factory = w.memory.read_u64(out).unwrap();
        assert_ne!(factory, 0);
        let vtable = w.com.vtable_of(&w, factory);
        let release = w.memory.read_u64(vtable + 16).unwrap();
        assert_eq!(w.call_address(release, &[factory]), Some(0));
        assert_eq!(w.com.object_count(), 0);
    }

    #[test]
    fn factory_creates_adapter_and_swapchain() {
        let mut w = Win32::new();
        let factory_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.dispatch(DXGI_MODULE, "CreateDXGIFactory", &[0, factory_out])
            .unwrap();
        let factory = w.memory.read_u64(factory_out).unwrap();
        let adapter_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, factory, 7), &[factory, 0, adapter_out]),
            Some(S_OK)
        );
        let adapter = w.memory.read_u64(adapter_out).unwrap();
        assert_ne!(adapter, 0);
        assert_eq!(
            w.call_address(slot(&w, factory, 7), &[factory, 1, adapter_out]),
            Some(DXGI_ERROR_NOT_FOUND)
        );
        // Adapter GetDesc fills a DXGI_ADAPTER_DESC.
        let desc = w.memory.allocate(0x140, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, adapter, 8), &[adapter, desc]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(desc + 256).unwrap(), 0x1414);

        // CreateSwapChain -> GetDesc / GetBuffer / Present.
        let swap_desc = w.memory.allocate(0x50, Protect::ReadWrite).unwrap();
        w.memory.write_u32(swap_desc, 32).unwrap();
        w.memory.write_u32(swap_desc + 4, 16).unwrap();
        w.memory.write_u32(swap_desc + 40, 2).unwrap();
        let swapchain_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(
                slot(&w, factory, 10),
                &[factory, 0, swap_desc, swapchain_out]
            ),
            Some(S_OK)
        );
        let swapchain = w.memory.read_u64(swapchain_out).unwrap();
        let read_desc = w.memory.allocate(0x50, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, swapchain, 11), &[swapchain, read_desc]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(read_desc).unwrap(), 32);
        assert_eq!(w.memory.read_u32(read_desc + 4).unwrap(), 16);
        let surface_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, swapchain, 8), &[swapchain, 0, 0, surface_out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u64(surface_out).unwrap(), 0);
        assert_eq!(
            w.call_address(slot(&w, swapchain, 7), &[swapchain, 1, 0]),
            Some(S_OK)
        );
    }

    #[test]
    fn class_registry_creates_instances() {
        let mut w = Win32::new();
        // `Win32::new` calls `register_com_modules`, so the classes are known.
        assert!(w.com.classes.contains_key(&CLSID_D3D11_DEVICE));
        assert!(w.com.classes.contains_key(&CLSID_D3D11_CONTEXT));

        let mut com = Com::new();
        com.register_class(CLSID_D3D11_DEVICE, ComKind::Device);

        let clsid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(clsid, &CLSID_D3D11_DEVICE).unwrap();

        assert_eq!(com.create_instance(&mut w, clsid, out), S_OK);
        let object = w.memory.read_u64(out).unwrap();
        assert_ne!(object, 0);

        let unknown = [0x5Au8; 16];
        w.memory.write(clsid, &unknown).unwrap();
        assert_eq!(
            com.create_instance(&mut w, clsid, out),
            REGDB_E_CLASSNOTREG
        );
        assert_eq!(w.memory.read_u64(out).unwrap(), 0);
    }

    #[test]
    fn viewport_and_scissor_reach_the_token_stream() {
        let mut w = Win32::new();
        let (_device, context) = create_device(&mut w);
        let viewport = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        for (i, value) in [0.0f32, 0.0, 32.0, 16.0, 0.0, 1.0].iter().enumerate() {
            w.memory
                .write_u32(viewport + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        assert_eq!(
            w.call_address(slot(&w, context, 45), &[context, 1, viewport]),
            Some(0)
        );
        let rect = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        w.memory.write_u32(rect, 4).unwrap();
        w.memory.write_u32(rect + 4, 4).unwrap();
        w.memory.write_u32(rect + 8, 12).unwrap();
        w.memory.write_u32(rect + 12, 8).unwrap();
        assert_eq!(
            w.call_address(slot(&w, context, 46), &[context, 1, rect]),
            Some(0)
        );
        let tokens = w.com.take_tokens();
        // The token stream carries viewport x/y/width/height as integer words.
        assert!(
            tokens
                .iter()
                .any(|(op, words)| *op == OP_SET_VIEWPORT && words.get(2) == Some(&32)),
            "tokens: {tokens:?}"
        );
        assert!(
            tokens
                .iter()
                .any(|(op, words)| *op == OP_SET_SCISSOR && words == &[4, 4, 8, 4])
        );
    }

    #[test]
    fn query_begin_end_get_data() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        let desc = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, device, 24), &[device, desc, out]),
            Some(S_OK)
        );
        let query = w.memory.read_u64(out).unwrap();
        assert_ne!(query, 0);
        let data = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        // Not ended yet: S_FALSE.
        assert_eq!(
            w.call_address(slot(&w, context, 30), &[context, query, data, 8, 0]),
            Some(1)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 28), &[context, query]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 29), &[context, query]),
            Some(0)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 30), &[context, query, data, 8, 0]),
            Some(0)
        );
        // D3D11_QUERY_EVENT: BOOL TRUE.
        assert_eq!(w.memory.read_u32(data).unwrap(), 1);
    }

    #[test]
    fn texture_writes_bump_the_upload_version() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        let desc = w.memory.allocate(0x30, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 4).unwrap();
        w.memory.write_u32(desc + 4, 4).unwrap();
        w.memory.write_u32(desc + 8, 1).unwrap();
        w.memory.write_u32(desc + 12, 1).unwrap();
        w.memory.write_u32(desc + 16, 28).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, device, 5), &[device, desc, 0, out]),
            Some(S_OK)
        );
        let texture = w.memory.read_u64(out).unwrap();
        assert_eq!(w.com.texture_uploads()[0].version, 0);
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(slot(&w, context, 15), &[context, texture, 0, 1, 0, mapped]),
            Some(S_OK)
        );
        assert_eq!(
            w.call_address(slot(&w, context, 16), &[context, texture, 0]),
            Some(S_OK)
        );
        assert_eq!(w.com.texture_uploads()[0].version, 1);
    }

    #[test]
    fn constant_buffer_bindings_are_reported() {
        let mut w = Win32::new();
        let (device, context) = create_device(&mut w);
        let desc = w.memory.allocate(0x20, Protect::ReadWrite).unwrap();
        w.memory.write_u32(desc, 64).unwrap();
        w.memory.write_u32(desc + 8, 0x4).unwrap(); // D3D11_BIND_CONSTANT_BUFFER
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.call_address(slot(&w, device, 3), &[device, desc, 0, out]);
        let buffer = w.memory.read_u64(out).unwrap();
        // Write through Map/Unmap so the contents version advances.
        let mapped = w.memory.allocate(0x10, Protect::ReadWrite).unwrap();
        w.call_address(slot(&w, context, 15), &[context, buffer, 0, 1, 0, mapped]);
        w.call_address(slot(&w, context, 16), &[context, buffer, 0]);
        let array = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(array, buffer).unwrap();
        assert_eq!(
            w.call_address(slot(&w, context, 17), &[context, 0, 1, array]),
            Some(0)
        );
        let uploads = w.com.constant_buffer_uploads();
        assert_eq!(uploads.len(), 1);
        assert_eq!((uploads[0].stage, uploads[0].slot), (1, 0));
        assert_eq!(uploads[0].version, 1);
    }

    #[test]
    fn d3d11_on12_uses_its_own_argument_list() {
        let mut w = Win32::new();
        let device_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let context_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let chosen_out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                D3D11_MODULE,
                "D3D11On12CreateDevice",
                &[0, 0, 0, 0, 0, 0, 0, device_out, context_out, chosen_out],
            )
            .unwrap(),
            S_OK
        );
        assert_ne!(w.memory.read_u64(device_out).unwrap(), 0);
        assert_ne!(w.memory.read_u64(context_out).unwrap(), 0);
        assert_eq!(
            w.memory.read_u32(chosen_out).unwrap(),
            D3D_FEATURE_LEVEL_11_0
        );
    }
}
