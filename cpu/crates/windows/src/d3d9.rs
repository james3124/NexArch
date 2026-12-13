//! Guest-facing D3D9 device/COM surface.
//!
//! `d3d9.dll` exports [`DIRECT3D_CREATE9`] (`Direct3DCreate9`), which returns a
//! guest COM object for `IDirect3D9`; its `CreateDevice` returns an
//! `IDirect3DDevice9`. Both are guest pointers to guest vtables built from
//! registered native export thunks (the same pattern as
//! [`crate::d3d11`]): pointer-sized vtable entries follow the guest
//! architecture ([`GuestArch::X64`] 8-byte, [`GuestArch::X86`] 4-byte).
//!
//! # Implemented methods
//!
//! * `IDirect3D9`: `IUnknown`, `GetAdapterCount`, `GetAdapterIdentifier`,
//!   `GetAdapterModeCount`, `EnumAdapterModes`, `GetAdapterDisplayMode`,
//!   `CheckDeviceType`, `CheckDeviceFormat`, `CheckDeviceMultiSampleType`,
//!   `CheckDepthStencilMatch`, `GetDeviceCaps`, `GetAdapterMonitor`,
//!   `CreateDevice`.
//! * `IDirect3DDevice9`: `IUnknown`, `GetDirect3D`, `GetDeviceCaps`,
//!   `GetDisplayMode`, `GetCreationParameters`, `GetSwapChain`, `Reset`,
//!   `Present`, `GetBackBuffer`, `BeginScene`/`EndScene`, `Clear`,
//!   `Set/GetTransform`, `Set/GetViewport`, `Set/GetMaterial`,
//!   `Set/GetRenderState`, `Get/SetTexture`, `Get/SetTextureStageState`,
//!   `Get/SetSamplerState`, `Set/GetScissorRect`, `DrawPrimitive`,
//!   `DrawIndexedPrimitive`, `DrawPrimitiveUP`, `DrawIndexedPrimitiveUP`,
//!   `CreateVertexDeclaration`, `Set/GetVertexDeclaration`, `Set/GetFVF`,
//!   `Create/Set/Get/DeleteVertexShader`,
//!   `Create/Set/Get/DeletePixelShader`, `Set/GetStreamSource`,
//!   `Set/GetIndices`, `CreateTexture`, `CreateVertexBuffer`,
//!   `CreateIndexBuffer`, `SetRenderTarget`, `GetRenderTarget`.
//! * `IDirect3DTexture9` / `IDirect3DVertexBuffer9` /
//!   `IDirect3DIndexBuffer9` / `IDirect3DSurface9`: `IUnknown`, `GetDevice`,
//!   `GetType`, `LockRect`/`Lock`, `UnlockRect`/`Unlock`, `GetLevelDesc` /
//!   `GetDesc`; shader and vertex-declaration objects expose
//!   `GetFunction`/`GetDeclaration`.
//! * `IDirect3DSwapChain9`: `IUnknown`, `Present`, `GetBackBuffer`,
//!   `GetDevice`.
//!
//! Every other vtable slot shares one `E_NOTIMPL` stub, so a guest call
//! returns an error instead of jumping into unmapped memory.
//!
//! # Routing into the graphics translator
//!
//! Device calls are fed into [`nexarch_graphics::d3d9::D3d9Translator`]
//! (state, transforms, material, texture stages) and the translated
//! [`D3DCommand`]s are queued on the device. Draw calls decode the bound
//! vertex stream according to the FVF (`XYZ`, `XYZRHW`, `XYZB*`, `NORMAL`,
//! `DIFFUSE`, `SPECULAR`, `PSIZE`, `TEXn`) and submit the translator's inline
//! vertex-token format; indexed draws read the bound index buffer. The
//! session drains the queue on `Present` (`drain_d3d9_state`) and flushes the
//! frame to the surface.
//!
//! The translator's documented subset still bounds what can be honoured:
//! unsupported render states, texture stages beyond 0, custom
//! view/projection at draw time and textured `XYZRHW` draws fail loudly
//! (`D3DERR_INVALIDCALL`) and record a diagnostic on the device instead of
//! being silently dropped. `BeginScene`/`EndScene` are accepted as no-ops:
//! they have no rendering effect in D3D9 itself beyond validation.
//!
//! # Shader bytecode
//!
//! `CreateVertexShader`/`CreatePixelShader` accept a D3D9 SM2/SM3 token
//! stream (version token high word `0xFFFE`/`0xFFFF`) or a precompiled DXBC
//! container, which is validated through
//! [`nexarch_graphics::shaders::ShaderTranslator`] and carries its translated
//! material key into `SetVertexShader`/`SetPixelShader`. SM2/SM3 token
//! streams have no CPU translator (see `shaders.rs`), so their key is 0.
//!
//! # x86
//!
//! COM methods on x86 are `thiscall`: `this` arrives in `ECX`. The session
//! records `ECX` in [`D3d9::set_x86_com_this`] before dispatch, and every
//! method pops its stack arguments through
//! [`x86_stdcall_arg_bytes`] (the vtable method tables below are the single
//! source of both the vtable layout and the argument counts).

use std::collections::BTreeMap;

use nexarch_common::{GuestArch, GuestMemory, Protect};
use nexarch_graphics::D3DCommand;
use nexarch_graphics::d3d9::{self as gfx9, D3d9State, D3d9Translator};
use nexarch_graphics::shaders::ShaderTranslator;

use crate::api::{NativeThunk, Win32};
use crate::d3dcom;

/// D3D9 module name.
pub const D3D9_MODULE: &str = "d3d9.dll";
/// Export name of `Direct3DCreate9`.
pub const DIRECT3D_CREATE9: &str = "Direct3DCreate9";

/// `D3D_SDK_VERSION` (the value the reference SDK header defines).
pub const D3D_SDK_VERSION: u32 = 32;

const S_OK: u64 = d3dcom::S_OK;
const E_FAIL: u64 = d3dcom::E_FAIL;
const E_NOTIMPL: u64 = d3dcom::E_NOTIMPL;
const E_NOINTERFACE: u64 = d3dcom::E_NOINTERFACE;
const E_POINTER: u64 = d3dcom::E_POINTER;
const E_INVALIDARG: u64 = d3dcom::E_INVALIDARG;

/// `D3DERR_NOTAVAILABLE`.
const D3DERR_NOTAVAILABLE: u64 = 0x8876_086A;
/// `D3DERR_INVALIDCALL`.
const D3DERR_INVALIDCALL: u64 = 0x8876_086C;
/// `D3DERR_NOTFOUND`.
const D3DERR_NOTFOUND: u64 = 0x8876_086B;

/// `IID_IUnknown` in Windows GUID memory layout.
const IID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
/// `IID_IDirect3D9` (`{81BDCBCA-64D4-426d-AE8D-AD0147F4275C}`).
const IID_IDIRECT3D9: [u8; 16] = [
    0xCA, 0xCB, 0xBD, 0x81, 0xD4, 0x64, 0x6D, 0x42, 0xAE, 0x8D, 0xAD, 0x01, 0x47, 0xF4, 0x27, 0x5C,
];
/// `IID_IDirect3DDevice9` (`{D0223B96-BF7A-43fd-92BD-A43B0D82B9EB}`).
const IID_IDIRECT3DDEVICE9: [u8; 16] = [
    0x96, 0x3B, 0x22, 0xD0, 0x7A, 0xBF, 0xFD, 0x43, 0x92, 0xBD, 0xA4, 0x3B, 0x0D, 0x82, 0xB9, 0xEB,
];
/// `IID_IDirect3DTexture9` (`{85C31227-3DE5-4f00-9B3A-F11AC38C18B5}`).
const IID_IDIRECT3DTEXTURE9: [u8; 16] = [
    0x27, 0x12, 0xC3, 0x85, 0xE5, 0x3D, 0x00, 0x4F, 0x9B, 0x3A, 0xF1, 0x1A, 0xC3, 0x8C, 0x18, 0xB5,
];
/// `IID_IDirect3DVertexBuffer9` (`{B64BB1B5-FD70-4df6-BF91-19D0A1246128}`).
const IID_IDIRECT3DVERTEXBUFFER9: [u8; 16] = [
    0xB5, 0xB1, 0x4B, 0xB6, 0x70, 0xFD, 0xF6, 0x4D, 0xBF, 0x91, 0x19, 0xD0, 0xA1, 0x24, 0x61, 0x28,
];
/// `IID_IDirect3DIndexBuffer9` (`{7C9DD65E-D3F7-4529-ACEE-785830ACDE35}`).
const IID_IDIRECT3DINDEXBUFFER9: [u8; 16] = [
    0x5E, 0xD6, 0x9D, 0x7C, 0xF7, 0xD3, 0x29, 0x45, 0xAC, 0xEE, 0x78, 0x58, 0x30, 0xAC, 0xDE, 0x35,
];
/// `IID_IDirect3DSurface9` (`{0CFBAF3A-9FF6-429a-99F4-A279AAE8E0CA}`).
const IID_IDIRECT3DSURFACE9: [u8; 16] = [
    0x3A, 0xAF, 0xFB, 0x0C, 0xF6, 0x9F, 0x9A, 0x42, 0x99, 0xF4, 0xA2, 0x79, 0xAA, 0xE8, 0xE0, 0xCA,
];
/// `IID_IDirect3DSwapChain9` (`{794950F2-ADFC-458a-905E-10A10B0B503B}`).
const IID_IDIRECT3DSWAPCHAIN9: [u8; 16] = [
    0xF2, 0x50, 0x49, 0x79, 0xFC, 0xAD, 0x8A, 0x45, 0x90, 0x5E, 0x10, 0xA1, 0x0B, 0x0B, 0x50, 0x3B,
];

// D3DFORMAT values used by the COM surface.
const D3DFMT_A8R8G8B8: u32 = 21;
const D3DFMT_X8R8G8B8: u32 = 22;
const D3DFMT_INDEX16: u32 = 101;
const D3DFMT_INDEX32: u32 = 102;

/// Interface kind of a D3D9 COM object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    /// `IDirect3D9`.
    Direct3D,
    /// `IDirect3DDevice9`.
    Device,
    /// `IDirect3DTexture9`.
    Texture,
    /// `IDirect3DVertexBuffer9`.
    VertexBuffer,
    /// `IDirect3DIndexBuffer9`.
    IndexBuffer,
    /// `IDirect3DVertexShader9`.
    VertexShader,
    /// `IDirect3DPixelShader9`.
    PixelShader,
    /// `IDirect3DVertexDeclaration9`.
    VertexDeclaration,
    /// `IDirect3DSurface9`.
    Surface,
    /// `IDirect3DSwapChain9`.
    SwapChain,
}

#[derive(Clone, Copy, Debug)]
struct ComObject {
    kind: ObjectKind,
    refs: u32,
    /// Paired object: device <-> parent `IDirect3D9`, resources -> device.
    peer: u64,
    /// Guest address of the resource/blob payload.
    data: u64,
    /// Payload size in bytes (0 when unknown).
    size: u32,
    width: u32,
    height: u32,
    format: u32,
    /// Translated material key (shader objects).
    key: u32,
}

impl ComObject {
    fn new(kind: ObjectKind) -> Self {
        Self {
            kind,
            refs: 1,
            peer: 0,
            data: 0,
            size: 0,
            width: 0,
            height: 0,
            format: 0,
            key: 0,
        }
    }
}

/// One bound vertex stream.
#[derive(Clone, Copy, Debug, Default)]
struct StreamSource {
    buffer: u64,
    offset: u32,
    stride: u32,
}

/// Per-device D3D9 state.
#[derive(Debug)]
struct DeviceState {
    translator: D3d9Translator,
    commands: Vec<D3DCommand>,
    render_states: BTreeMap<u32, u32>,
    textures: BTreeMap<u32, u64>,
    streams: BTreeMap<u32, StreamSource>,
    indices: u64,
    fvf: u32,
    vertex_declaration: u64,
    vertex_shader: u64,
    pixel_shader: u64,
    viewport: Option<[u32; 6]>,
    scissor: Option<[i32; 4]>,
    render_target: u64,
    backbuffer: u64,
    width: u32,
    height: u32,
    present_interval: u32,
    behavior_flags: u32,
    scene_active: bool,
    diagnostics: Vec<String>,
}

impl DeviceState {
    fn new() -> Self {
        Self {
            translator: D3d9Translator::new(),
            commands: Vec::new(),
            render_states: BTreeMap::new(),
            textures: BTreeMap::new(),
            streams: BTreeMap::new(),
            indices: 0,
            fvf: 0,
            vertex_declaration: 0,
            vertex_shader: 0,
            pixel_shader: 0,
            viewport: None,
            scissor: None,
            render_target: 0,
            backbuffer: 0,
            width: 640,
            height: 480,
            present_interval: 1,
            behavior_flags: 0,
            scene_active: false,
            diagnostics: Vec::new(),
        }
    }
}

/// Vtable addresses for one guest architecture.
#[derive(Clone, Copy, Debug, Default)]
struct Vtables {
    arch: Option<GuestArch>,
    direct3d: u64,
    device: u64,
    texture: u64,
    vertex_buffer: u64,
    index_buffer: u64,
    vertex_shader: u64,
    pixel_shader: u64,
    vertex_declaration: u64,
    surface: u64,
    swapchain: u64,
}

/// D3D9 COM objects, device state and guest vtables.
#[derive(Debug, Default)]
pub struct D3d9 {
    objects: BTreeMap<u64, ComObject>,
    devices: BTreeMap<u64, DeviceState>,
    vtables: Vtables,
    exports: BTreeMap<&'static str, u64>,
    x86_com_this: u64,
    diagnostics: Vec<String>,
}

impl D3d9 {
    /// Create empty D3D9 state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the x86 `ECX` value (`this`) of the next COM method call.
    pub fn set_x86_com_this(&mut self, this: u64) {
        self.x86_com_this = this;
    }

    /// Last recorded x86 COM `this` pointer.
    #[must_use]
    pub fn x86_com_this(&self) -> u64 {
        self.x86_com_this
    }

    /// Number of live COM objects.
    #[must_use]
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// Recorded diagnostics from rejected translator/COM operations.
    #[must_use]
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Drain the translated command queue of every device.
    pub fn take_commands(&mut self) -> Vec<D3DCommand> {
        let mut out = Vec::new();
        for device in self.devices.values_mut() {
            out.append(&mut device.commands);
        }
        out
    }

    /// Translated commands queued on one device (not drained).
    #[must_use]
    pub fn commands(&self, device: u64) -> &[D3DCommand] {
        self.devices
            .get(&device)
            .map_or(&[][..], |d| d.commands.as_slice())
    }

    /// Translator state of one device.
    #[must_use]
    pub fn translator_state(&self, device: u64) -> Option<&D3d9State> {
        self.devices.get(&device).map(|d| d.translator.state())
    }

    /// Diagnostics recorded on one device.
    #[must_use]
    pub fn device_diagnostics(&self, device: u64) -> &[String] {
        self.devices
            .get(&device)
            .map_or(&[][..], |d| d.diagnostics.as_slice())
    }

    /// Vtable address of a COM object (read from guest memory).
    #[must_use]
    pub fn vtable_of(&self, win32: &Win32, object: u64) -> u64 {
        let _ = &self.objects;
        d3dcom::read_ptr(win32, object)
    }

    fn record_diagnostic(&mut self, message: String) {
        const LIMIT: usize = 256;
        if self.diagnostics.len() < LIMIT {
            self.diagnostics.push(message);
        }
    }
}

fn iid_for(kind: ObjectKind) -> Option<[u8; 16]> {
    match kind {
        ObjectKind::Direct3D => Some(IID_IDIRECT3D9),
        ObjectKind::Device => Some(IID_IDIRECT3DDEVICE9),
        ObjectKind::Texture => Some(IID_IDIRECT3DTEXTURE9),
        ObjectKind::VertexBuffer => Some(IID_IDIRECT3DVERTEXBUFFER9),
        ObjectKind::IndexBuffer => Some(IID_IDIRECT3DINDEXBUFFER9),
        ObjectKind::Surface => Some(IID_IDIRECT3DSURFACE9),
        ObjectKind::SwapChain => Some(IID_IDIRECT3DSWAPCHAIN9),
        ObjectKind::VertexShader
        | ObjectKind::PixelShader
        | ObjectKind::VertexDeclaration => None,
    }
}

// ----- vtable method tables ------------------------------------------------
//
// Each entry: (slot, export name, thunk, x86 stack argument words excluding
// `this`). The same tables build the vtable and drive x86 stdcall cleanup.

type Method = (usize, &'static str, NativeThunk, u32);

const DIRECT3D_METHODS: &[Method] = &[
    (0, "IDirect3D9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3D9_AddRef", com_add_ref, 0),
    (2, "IDirect3D9_Release", com_release, 0),
    (4, "IDirect3D9_GetAdapterCount", direct3d9_get_adapter_count, 0),
    (5, "IDirect3D9_GetAdapterIdentifier", direct3d9_get_adapter_identifier, 3),
    (6, "IDirect3D9_GetAdapterModeCount", direct3d9_get_adapter_mode_count, 2),
    (7, "IDirect3D9_EnumAdapterModes", direct3d9_enum_adapter_modes, 4),
    (8, "IDirect3D9_GetAdapterDisplayMode", direct3d9_get_adapter_display_mode, 2),
    (9, "IDirect3D9_CheckDeviceType", direct3d9_check_device_type, 5),
    (10, "IDirect3D9_CheckDeviceFormat", direct3d9_check_device_format, 6),
    (11, "IDirect3D9_CheckDeviceMultiSampleType", direct3d9_check_multi_sample_type, 6),
    (12, "IDirect3D9_CheckDepthStencilMatch", direct3d9_check_depth_stencil_match, 5),
    // CheckDeviceFormatConversion (slot 13) was missing: every later
    // slot was off by one and the real CreateDevice slot (16) read
    // past the 16-slot vtable into a call to address 0 (HIGH-7).
    (13, "IDirect3D9_CheckDeviceFormatConversion", direct3d9_check_device_format_conversion, 4),
    (14, "IDirect3D9_GetDeviceCaps", direct3d9_get_device_caps, 3),
    (15, "IDirect3D9_GetAdapterMonitor", direct3d9_get_adapter_monitor, 1),
    (16, "IDirect3D9_CreateDevice", direct3d9_create_device, 6),
];

const DEVICE_METHODS: &[Method] = &[
    (0, "IDirect3DDevice9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DDevice9_AddRef", com_add_ref, 0),
    (2, "IDirect3DDevice9_Release", com_release, 0),
    (6, "IDirect3DDevice9_GetDirect3D", device_get_direct3d, 1),
    (7, "IDirect3DDevice9_GetDeviceCaps", device_get_device_caps, 1),
    (8, "IDirect3DDevice9_GetDisplayMode", device_get_display_mode, 1),
    (9, "IDirect3DDevice9_GetCreationParameters", device_get_creation_parameters, 1),
    (14, "IDirect3DDevice9_GetSwapChain", device_get_swap_chain, 2),
    (16, "IDirect3DDevice9_Reset", device_reset, 1),
    (17, "DevicePresent", device_present, 4),
    (18, "IDirect3DDevice9_GetBackBuffer", device_get_back_buffer, 4),
    (23, "IDirect3DDevice9_CreateTexture", device_create_texture, 8),
    (26, "IDirect3DDevice9_CreateVertexBuffer", device_create_vertex_buffer, 6),
    (27, "IDirect3DDevice9_CreateIndexBuffer", device_create_index_buffer, 6),
    (37, "IDirect3DDevice9_SetRenderTarget", device_set_render_target, 2),
    (38, "IDirect3DDevice9_GetRenderTarget", device_get_render_target, 2),
    (41, "IDirect3DDevice9_BeginScene", device_begin_scene, 0),
    (42, "IDirect3DDevice9_EndScene", device_end_scene, 0),
    (43, "IDirect3DDevice9_Clear", device_clear, 6),
    (44, "IDirect3DDevice9_SetTransform", device_set_transform, 2),
    (45, "IDirect3DDevice9_GetTransform", device_get_transform, 2),
    (47, "IDirect3DDevice9_SetViewport", device_set_viewport, 1),
    (48, "IDirect3DDevice9_GetViewport", device_get_viewport, 1),
    (49, "IDirect3DDevice9_SetMaterial", device_set_material, 1),
    (50, "IDirect3DDevice9_GetMaterial", device_get_material, 1),
    (57, "IDirect3DDevice9_SetRenderState", device_set_render_state, 2),
    (58, "IDirect3DDevice9_GetRenderState", device_get_render_state, 2),
    (64, "IDirect3DDevice9_GetTexture", device_get_texture, 2),
    (65, "IDirect3DDevice9_SetTexture", device_set_texture, 2),
    (66, "IDirect3DDevice9_GetTextureStageState", device_get_texture_stage_state, 3),
    (67, "IDirect3DDevice9_SetTextureStageState", device_set_texture_stage_state, 3),
    (68, "IDirect3DDevice9_GetSamplerState", device_get_sampler_state, 3),
    (69, "IDirect3DDevice9_SetSamplerState", device_set_sampler_state, 3),
    (75, "IDirect3DDevice9_SetScissorRect", device_set_scissor_rect, 1),
    (76, "IDirect3DDevice9_GetScissorRect", device_get_scissor_rect, 1),
    (81, "IDirect3DDevice9_DrawPrimitive", device_draw_primitive, 3),
    (82, "IDirect3DDevice9_DrawIndexedPrimitive", device_draw_indexed_primitive, 6),
    (83, "IDirect3DDevice9_DrawPrimitiveUP", device_draw_primitive_up, 4),
    (84, "IDirect3DDevice9_DrawIndexedPrimitiveUP", device_draw_indexed_primitive_up, 8),
    (86, "IDirect3DDevice9_CreateVertexDeclaration", device_create_vertex_declaration, 2),
    (87, "IDirect3DDevice9_SetVertexDeclaration", device_set_vertex_declaration, 1),
    (88, "IDirect3DDevice9_GetVertexDeclaration", device_get_vertex_declaration, 1),
    (89, "IDirect3DDevice9_SetFVF", device_set_fvf, 1),
    (90, "IDirect3DDevice9_GetFVF", device_get_fvf, 1),
    (91, "IDirect3DDevice9_CreateVertexShader", device_create_vertex_shader, 2),
    (92, "IDirect3DDevice9_SetVertexShader", device_set_vertex_shader, 1),
    (93, "IDirect3DDevice9_GetVertexShader", device_get_vertex_shader, 1),
    (94, "IDirect3DDevice9_DeleteVertexShader", device_delete_vertex_shader, 1),
    (101, "IDirect3DDevice9_SetStreamSource", device_set_stream_source, 4),
    (102, "IDirect3DDevice9_GetStreamSource", device_get_stream_source, 4),
    (105, "IDirect3DDevice9_SetIndices", device_set_indices, 1),
    (106, "IDirect3DDevice9_GetIndices", device_get_indices, 1),
    (107, "IDirect3DDevice9_CreatePixelShader", device_create_pixel_shader, 2),
    (108, "IDirect3DDevice9_SetPixelShader", device_set_pixel_shader, 1),
    (109, "IDirect3DDevice9_GetPixelShader", device_get_pixel_shader, 1),
    (110, "IDirect3DDevice9_DeletePixelShader", device_delete_pixel_shader, 1),
];

const TEXTURE_METHODS: &[Method] = &[
    (0, "IDirect3DTexture9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DTexture9_AddRef", com_add_ref, 0),
    (2, "IDirect3DTexture9_Release", com_release, 0),
    (3, "IDirect3DTexture9_GetDevice", resource_get_device, 1),
    (10, "IDirect3DTexture9_GetType", resource_get_type, 0),
    (17, "IDirect3DTexture9_GetLevelDesc", texture_get_level_desc, 2),
    (18, "IDirect3DTexture9_GetLevel", texture_get_level, 2),
    (19, "IDirect3DTexture9_LockRect", texture_lock_rect, 4),
    (20, "IDirect3DTexture9_UnlockRect", texture_unlock_rect, 1),
    (21, "IDirect3DTexture9_AddDirtyRect", texture_add_dirty_rect, 1),
];

const VERTEX_BUFFER_METHODS: &[Method] = &[
    (0, "IDirect3DVertexBuffer9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DVertexBuffer9_AddRef", com_add_ref, 0),
    (2, "IDirect3DVertexBuffer9_Release", com_release, 0),
    (3, "IDirect3DVertexBuffer9_GetDevice", resource_get_device, 1),
    (10, "IDirect3DVertexBuffer9_GetType", resource_get_type, 0),
    (11, "IDirect3DVertexBuffer9_Lock", vertex_buffer_lock, 4),
    (12, "IDirect3DVertexBuffer9_Unlock", vertex_buffer_unlock, 0),
    (13, "IDirect3DVertexBuffer9_GetDesc", vertex_buffer_get_desc, 1),
];

const INDEX_BUFFER_METHODS: &[Method] = &[
    (0, "IDirect3DIndexBuffer9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DIndexBuffer9_AddRef", com_add_ref, 0),
    (2, "IDirect3DIndexBuffer9_Release", com_release, 0),
    (3, "IDirect3DIndexBuffer9_GetDevice", resource_get_device, 1),
    (10, "IDirect3DIndexBuffer9_GetType", resource_get_type, 0),
    (11, "IDirect3DIndexBuffer9_Lock", index_buffer_lock, 4),
    (12, "IDirect3DIndexBuffer9_Unlock", index_buffer_unlock, 0),
    (13, "IDirect3DIndexBuffer9_GetDesc", index_buffer_get_desc, 1),
];

const VERTEX_SHADER_METHODS: &[Method] = &[
    (0, "IDirect3DVertexShader9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DVertexShader9_AddRef", com_add_ref, 0),
    (2, "IDirect3DVertexShader9_Release", com_release, 0),
    (3, "IDirect3DVertexShader9_GetDevice", resource_get_device, 1),
    (4, "IDirect3DVertexShader9_GetFunction", shader_get_function, 2),
];

const PIXEL_SHADER_METHODS: &[Method] = &[
    (0, "IDirect3DPixelShader9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DPixelShader9_AddRef", com_add_ref, 0),
    (2, "IDirect3DPixelShader9_Release", com_release, 0),
    (3, "IDirect3DPixelShader9_GetDevice", resource_get_device, 1),
    (4, "IDirect3DPixelShader9_GetFunction", shader_get_function, 2),
];

const VERTEX_DECLARATION_METHODS: &[Method] = &[
    (0, "IDirect3DVertexDeclaration9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DVertexDeclaration9_AddRef", com_add_ref, 0),
    (2, "IDirect3DVertexDeclaration9_Release", com_release, 0),
    (3, "IDirect3DVertexDeclaration9_GetDevice", resource_get_device, 1),
    (4, "IDirect3DVertexDeclaration9_GetDeclaration", declaration_get_declaration, 2),
];

const SURFACE_METHODS: &[Method] = &[
    (0, "IDirect3DSurface9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DSurface9_AddRef", com_add_ref, 0),
    (2, "IDirect3DSurface9_Release", com_release, 0),
    (3, "IDirect3DSurface9_GetDevice", resource_get_device, 1),
    (10, "IDirect3DSurface9_GetType", resource_get_type, 0),
    (12, "IDirect3DSurface9_GetDesc", surface_get_desc, 1),
    (13, "IDirect3DSurface9_LockRect", surface_lock_rect, 3),
    (14, "IDirect3DSurface9_UnlockRect", surface_unlock_rect, 0),
    (15, "IDirect3DSurface9_GetDC", surface_get_dc, 1),
    (16, "IDirect3DSurface9_ReleaseDC", surface_release_dc, 1),
];

const SWAPCHAIN_METHODS: &[Method] = &[
    (0, "IDirect3DSwapChain9_QueryInterface", com_query_interface, 2),
    (1, "IDirect3DSwapChain9_AddRef", com_add_ref, 0),
    (2, "IDirect3DSwapChain9_Release", com_release, 0),
    (3, "SwapChainPresent", swapchain_present, 4),
    (5, "IDirect3DSwapChain9_GetBackBuffer", swapchain_get_back_buffer, 3),
    (8, "IDirect3DSwapChain9_GetDevice", swapchain_get_device, 1),
];

fn all_methods() -> impl Iterator<Item = &'static Method> {
    DIRECT3D_METHODS
        .iter()
        .chain(DEVICE_METHODS)
        .chain(TEXTURE_METHODS)
        .chain(VERTEX_BUFFER_METHODS)
        .chain(INDEX_BUFFER_METHODS)
        .chain(VERTEX_SHADER_METHODS)
        .chain(PIXEL_SHADER_METHODS)
        .chain(VERTEX_DECLARATION_METHODS)
        .chain(SURFACE_METHODS)
        .chain(SWAPCHAIN_METHODS)
}

/// Stack argument bytes an x86 stdcall/thiscall callee pops for `name`
/// (lower-case, normalized), or `None` for unknown exports.
#[must_use]
pub fn x86_stdcall_arg_bytes(name: &str) -> Option<u64> {
    if name == "direct3dcreate9" {
        return Some(4);
    }
    all_methods()
        .find(|(_, method, _, _)| method.eq_ignore_ascii_case(name))
        .map(|(_, _, _, words)| u64::from(*words) * 4)
}

// ----- guest pointer helpers ----------------------------------------------

fn export_address(
    win32: &mut Win32,
    module: &str,
    name: &'static str,
    thunk: NativeThunk,
) -> u64 {
    if let Some(address) = win32.d3d9.exports.get(name) {
        return *address;
    }
    let address = win32
        .register_native_export(module, name, thunk)
        .unwrap_or(0);
    win32.d3d9.exports.insert(name, address);
    address
}

fn build_vtable(win32: &mut Win32, module: &str, slots: usize, methods: &[Method]) -> u64 {
    let pointer = d3dcom::ptr_size(win32);
    let stub = export_address(win32, module, "D3D9ComStub", com_stub);
    let memory = win32
        .memory
        .allocate(slots as u64 * pointer, Protect::ReadWrite)
        .unwrap_or(0);
    if memory == 0 {
        return 0;
    }
    for slot in 0..slots {
        let _ = d3dcom::write_ptr(win32, memory + slot as u64 * pointer, stub);
    }
    for &(slot, name, thunk, _) in methods {
        let address = export_address(win32, module, name, thunk);
        let _ = d3dcom::write_ptr(win32, memory + slot as u64 * pointer, address);
    }
    memory
}

/// Build (or rebuild after an architecture switch) every D3D9 vtable.
fn ensure_vtables(win32: &mut Win32) {
    let arch = win32.arch();
    if win32.d3d9.vtables.arch == Some(arch) {
        return;
    }
    let direct3d = build_vtable(win32, D3D9_MODULE, 17, DIRECT3D_METHODS);
    let device = build_vtable(win32, D3D9_MODULE, 121, DEVICE_METHODS);
    let texture = build_vtable(win32, D3D9_MODULE, 22, TEXTURE_METHODS);
    let vertex_buffer = build_vtable(win32, D3D9_MODULE, 14, VERTEX_BUFFER_METHODS);
    let index_buffer = build_vtable(win32, D3D9_MODULE, 14, INDEX_BUFFER_METHODS);
    let vertex_shader = build_vtable(win32, D3D9_MODULE, 5, VERTEX_SHADER_METHODS);
    let pixel_shader = build_vtable(win32, D3D9_MODULE, 5, PIXEL_SHADER_METHODS);
    let vertex_declaration = build_vtable(win32, D3D9_MODULE, 5, VERTEX_DECLARATION_METHODS);
    let surface = build_vtable(win32, D3D9_MODULE, 17, SURFACE_METHODS);
    let swapchain = build_vtable(win32, D3D9_MODULE, 10, SWAPCHAIN_METHODS);
    win32.d3d9.vtables = Vtables {
        arch: Some(arch),
        direct3d,
        device,
        texture,
        vertex_buffer,
        index_buffer,
        vertex_shader,
        pixel_shader,
        vertex_declaration,
        surface,
        swapchain,
    };
}

fn create_object(win32: &mut Win32, kind: ObjectKind) -> u64 {
    ensure_vtables(win32);
    let vtable = match kind {
        ObjectKind::Direct3D => win32.d3d9.vtables.direct3d,
        ObjectKind::Device => win32.d3d9.vtables.device,
        ObjectKind::Texture => win32.d3d9.vtables.texture,
        ObjectKind::VertexBuffer => win32.d3d9.vtables.vertex_buffer,
        ObjectKind::IndexBuffer => win32.d3d9.vtables.index_buffer,
        ObjectKind::VertexShader => win32.d3d9.vtables.vertex_shader,
        ObjectKind::PixelShader => win32.d3d9.vtables.pixel_shader,
        ObjectKind::VertexDeclaration => win32.d3d9.vtables.vertex_declaration,
        ObjectKind::Surface => win32.d3d9.vtables.surface,
        ObjectKind::SwapChain => win32.d3d9.vtables.swapchain,
    };
    let object = win32
        .memory
        .allocate(0x20, Protect::ReadWrite)
        .unwrap_or(0);
    if object == 0 {
        return 0;
    }
    let _ = d3dcom::write_ptr(win32, object, vtable);
    win32
        .d3d9
        .objects
        .insert(object, ComObject::new(kind));
    if kind == ObjectKind::Device {
        win32.d3d9.devices.insert(object, DeviceState::new());
    }
    object
}

// ----- generic COM thunks --------------------------------------------------

fn com_query_interface(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let iid_ptr = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if out != 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
    }
    let Some(object) = win32.d3d9.objects.get(&this) else {
        return E_FAIL;
    };
    let kind = object.kind;
    if iid_ptr == 0 {
        return E_POINTER;
    }
    let mut iid = [0u8; 16];
    if win32.memory.read(iid_ptr, &mut iid).is_err() {
        return E_INVALIDARG;
    }
    if out == 0 {
        return E_POINTER;
    }
    if iid == IID_IUNKNOWN || Some(iid) == iid_for(kind) {
        let _ = d3dcom::write_ptr(win32, out, this);
        if let Some(object) = win32.d3d9.objects.get_mut(&this) {
            object.refs = object.refs.saturating_add(1);
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

fn com_add_ref(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    match win32.d3d9.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_add(1);
            u64::from(object.refs)
        }
        None => 0,
    }
}

fn com_release(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let mut remove = false;
    let refs = match win32.d3d9.objects.get_mut(&this) {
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
        // Free guest payload + object shell (HIGH-4): removed map
        // entries alone leaked both allocations per create/release.
        let data = win32
            .d3d9
            .objects
            .remove(&this)
            .map_or(0, |object| object.data);
        win32.d3d9.devices.remove(&this);
        if data != 0 {
            let _ = win32.memory.free(data);
        }
        if this != 0 {
            let _ = win32.memory.free(this);
        }
    }
    u64::from(refs)
}

fn com_stub(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

// ----- IDirect3D9 ----------------------------------------------------------

fn direct3d_create9(win32: &mut Win32, _args: &[u64]) -> u64 {
    create_object(win32, ObjectKind::Direct3D)
}

fn direct3d9_get_adapter_count(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    1
}

fn write_display_mode(win32: &mut Win32, out: u64, width: u32, height: u32, format: u32) {
    let _ = win32.memory.write_u32(out, width);
    let _ = win32.memory.write_u32(out + 4, height);
    let _ = win32.memory.write_u32(out + 8, 60);
    let _ = win32.memory.write_u32(out + 12, format);
}

fn adapter_modes(format: u32) -> &'static [(u32, u32)] {
    match format {
        D3DFMT_A8R8G8B8 | D3DFMT_X8R8G8B8 => &[(640, 480), (800, 600), (1024, 768), (1280, 720)],
        _ => &[],
    }
}

fn direct3d9_get_adapter_identifier(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 2);
    if out == 0 {
        return E_POINTER;
    }
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    // D3DADAPTER_IDENTIFIER9: Driver[512], Description[512], DeviceName[32],
    // LARGE_INTEGER DriverVersion (8), VendorId/DeviceId/SubSysId/Revision,
    // GUID DeviceIdentifier, DWORD WHQLLevel = 1100 bytes on both widths.
    let mut block = vec![0u8; 1100];
    let description = b"NexArch CPU Direct3D9";
    block[512..512 + description.len()].copy_from_slice(description);
    let device_name = b"NexArch D3D9";
    block[1024..1024 + device_name.len()].copy_from_slice(device_name);
    let _ = win32.memory.write(out, &block);
    S_OK
}

fn direct3d9_get_adapter_mode_count(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let format = d3dcom::com_arg(win32, args, 1) as u32;
    if adapter != 0 {
        return 0;
    }
    adapter_modes(format).len() as u64
}

fn direct3d9_enum_adapter_modes(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let format = d3dcom::com_arg(win32, args, 1) as u32;
    let mode = d3dcom::com_arg(win32, args, 2) as usize;
    let out = d3dcom::com_arg(win32, args, 3);
    if out == 0 {
        return E_POINTER;
    }
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    match adapter_modes(format).get(mode) {
        Some(&(width, height)) => {
            write_display_mode(win32, out, width, height, format);
            S_OK
        }
        None => D3DERR_INVALIDCALL,
    }
}

fn direct3d9_get_adapter_display_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    write_display_mode(win32, out, 1024, 768, D3DFMT_X8R8G8B8);
    S_OK
}

fn supported_display_format(format: u32) -> bool {
    matches!(format, 21 | 22 | 23 | 25 | 26 | 27)
}

fn direct3d9_check_device_type(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let device_type = d3dcom::com_arg(win32, args, 1) as u32;
    let display_format = d3dcom::com_arg(win32, args, 2) as u32;
    let backbuffer_format = d3dcom::com_arg(win32, args, 3) as u32;
    let _windowed = d3dcom::com_arg(win32, args, 4);
    if adapter != 0 || !(1..=4).contains(&device_type) {
        return D3DERR_INVALIDCALL;
    }
    if supported_display_format(display_format) && supported_display_format(backbuffer_format) {
        S_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

fn direct3d9_check_device_format(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let usage = d3dcom::com_arg(win32, args, 3) as u32;
    let check_format = d3dcom::com_arg(win32, args, 5) as u32;
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    if usage == 0 && (supported_display_format(check_format) || check_format == D3DFMT_INDEX16 || check_format == D3DFMT_INDEX32) {
        S_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

fn direct3d9_check_device_format_conversion(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let source_format = d3dcom::com_arg(win32, args, 2) as u32;
    let target_format = d3dcom::com_arg(win32, args, 3) as u32;
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    if supported_display_format(source_format) && supported_display_format(target_format) {
        S_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

fn direct3d9_check_multi_sample_type(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let multi_sample = d3dcom::com_arg(win32, args, 4) as u32;
    let quality_out = d3dcom::com_arg(win32, args, 5);
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    if multi_sample == 0 {
        if quality_out != 0 {
            let _ = win32.memory.write_u32(quality_out, 0);
        }
        S_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

fn direct3d9_check_depth_stencil_match(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let adapter_format = d3dcom::com_arg(win32, args, 2) as u32;
    let render_target_format = d3dcom::com_arg(win32, args, 3) as u32;
    let depth_stencil_format = d3dcom::com_arg(win32, args, 4) as u32;
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    if supported_display_format(adapter_format)
        && (supported_display_format(render_target_format)
            || render_target_format == D3DFMT_A8R8G8B8)
        && (depth_stencil_format == 0
            || supported_display_format(depth_stencil_format))
    {
        S_OK
    } else {
        D3DERR_NOTAVAILABLE
    }
}

/// Fill a guest `D3DCAPS9` (304 bytes; layout is pointer-free, identical on
/// x86 and x64). Only capabilities the CPU backend actually offers are
/// advertised; everything else stays zero.
fn write_device_caps(win32: &mut Win32, out: u64, device_type: u32) {
    if out == 0 {
        return;
    }
    let mut caps = vec![0u8; 304];
    let mut put = |offset: usize, value: u32| {
        caps[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    };
    put(0, device_type); // DeviceType
    put(4, 0); // AdapterOrdinal
    put(28, 0x0000_0800 | 0x0001_0000); // DevCaps: DRAWPRIMTLVERTEX | HWTRANSFORMANDLIGHT
    put(88, 2048); // MaxTextureWidth
    put(92, 2048); // MaxTextureHeight
    put(100, 2048); // MaxTextureRepeat
    put(140, 8); // FVFCaps: 8 texture coordinates
    put(148, 8); // MaxTextureBlendStages
    put(152, 8); // MaxSimultaneousTextures
    put(172, 0); // MaxVertexBlendMatrixIndex
    put(180, 0x000F_FFFF); // MaxPrimitiveCount
    put(184, 0x000F_FFFF); // MaxVertexIndex
    put(188, 16); // MaxStreams
    put(192, 2048); // MaxStreamStride
    put(196, 0xFFFE_0200); // VertexShaderVersion: VS 2.0
    put(200, 256); // MaxVertexShaderConst
    put(204, 0xFFFF_0200); // PixelShaderVersion: PS 2.0
    put(208, 1.0f32.to_bits()); // PixelShader1xMaxValue
    put(240, 1); // NumSimultaneousRTs
    let _ = win32.memory.write(out, &caps);
}

fn direct3d9_get_device_caps(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let device_type = d3dcom::com_arg(win32, args, 1) as u32;
    let out = d3dcom::com_arg(win32, args, 2);
    if adapter != 0 {
        return D3DERR_INVALIDCALL;
    }
    if out == 0 {
        return E_POINTER;
    }
    write_device_caps(win32, out, device_type);
    S_OK
}

fn direct3d9_get_adapter_monitor(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    if adapter != 0 {
        return 0;
    }
    // Synthetic primary-monitor handle.
    0x0001_0001
}

fn present_parameter_offsets(win32: &Win32) -> (u64, u64) {
    // hDeviceWindow follows the seven leading DWORDs, aligned to a pointer;
    // Windowed follows hDeviceWindow.
    if win32.arch() == GuestArch::X64 {
        (32, 40)
    } else {
        (28, 32)
    }
}

fn direct3d9_create_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let adapter = d3dcom::com_arg(win32, args, 0);
    let device_type = d3dcom::com_arg(win32, args, 1) as u32;
    let _focus = d3dcom::com_arg(win32, args, 2);
    let behavior = d3dcom::com_arg(win32, args, 3) as u32;
    let params = d3dcom::com_arg(win32, args, 4);
    let out = d3dcom::com_arg(win32, args, 5);
    if out == 0 {
        return E_POINTER;
    }
    if adapter != 0 || params == 0 || !(1..=4).contains(&device_type) {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    }
    let width = win32.memory.read_u32(params).unwrap_or(0);
    let height = win32.memory.read_u32(params + 4).unwrap_or(0);
    let (_, windowed_at) = present_parameter_offsets(win32);
    let windowed = win32.memory.read_u32(params + windowed_at).unwrap_or(1);
    let present_interval = win32
        .memory
        .read_u32(params + if win32.arch() == GuestArch::X64 { 60 } else { 52 })
        .unwrap_or(0);
    let device = create_object(win32, ObjectKind::Device);
    if device == 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d9.objects.get_mut(&device) {
        object.peer = this;
    }
    if let Some(state) = win32.d3d9.devices.get_mut(&device) {
        state.width = if width == 0 { 640 } else { width };
        state.height = if height == 0 { 480 } else { height };
        state.behavior_flags = behavior;
        state.present_interval = present_interval;
        let _ = windowed;
    }
    let _ = d3dcom::write_ptr(win32, out, device);
    S_OK
}

// ----- IDirect3DDevice9 ----------------------------------------------------

fn device_get_direct3d(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let parent = win32.d3d9.objects.get(&this).map_or(0, |o| o.peer);
    d3dcom::write_out_ptr(win32, out, parent)
}

fn device_get_device_caps(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let _ = this;
    write_device_caps(win32, out, 1);
    S_OK
}

fn device_get_display_mode(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let (width, height) = win32
        .d3d9
        .devices
        .get(&this)
        .map_or((640, 480), |d| (d.width, d.height));
    write_display_mode(win32, out, width, height, D3DFMT_X8R8G8B8);
    S_OK
}

fn device_get_creation_parameters(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let flags = win32
        .d3d9
        .devices
        .get(&this)
        .map_or(0, |d| d.behavior_flags);
    let _ = win32.memory.write_u32(out, 0); // AdapterOrdinal
    let _ = win32.memory.write_u32(out + 4, 1); // D3DDEVTYPE_HAL
    let hwnd_at = if win32.arch() == GuestArch::X64 { 8 } else { 8 };
    let flags_at = if win32.arch() == GuestArch::X64 { 16 } else { 12 };
    let _ = d3dcom::write_ptr(win32, out + hwnd_at, 0);
    let _ = win32.memory.write_u32(out + flags_at, flags);
    S_OK
}

fn device_get_swap_chain(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let index = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    if index != 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    }
    let swapchain = create_object(win32, ObjectKind::SwapChain);
    if swapchain == 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d9.objects.get_mut(&swapchain) {
        object.peer = this;
    }
    let _ = d3dcom::write_ptr(win32, out, swapchain);
    S_OK
}

fn device_reset(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let params = d3dcom::com_arg(win32, args, 0);
    let width = if params != 0 {
        win32.memory.read_u32(params).unwrap_or(0)
    } else {
        0
    };
    let height = if params != 0 {
        win32.memory.read_u32(params + 4).unwrap_or(0)
    } else {
        0
    };
    let Some(state) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    if width != 0 {
        state.width = width;
    }
    if height != 0 {
        state.height = height;
    }
    state.translator = D3d9Translator::new();
    state.render_states.clear();
    state.textures.clear();
    state.streams.clear();
    state.indices = 0;
    state.fvf = 0;
    state.vertex_declaration = 0;
    state.vertex_shader = 0;
    state.pixel_shader = 0;
    state.viewport = None;
    state.scissor = None;
    state.scene_active = false;
    S_OK
}

fn feed(device: &mut DeviceState, op: u32, args: &[u32]) -> Result<(), String> {
    match device.translator.translate(op, args) {
        Ok(Some(command)) => {
            device.commands.push(command);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => {
            let message = format!("D3D9 token {op:#06x}: {error}");
            device.diagnostics.push(message.clone());
            Err(message)
        }
    }
}

fn device_present(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_PRESENT, &[]) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_back_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let index = d3dcom::com_arg(win32, args, 1);
    let out = d3dcom::com_arg(win32, args, 3);
    if out == 0 {
        return E_POINTER;
    }
    if index != 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    }
    let (surface, hr) = backbuffer_surface(win32, this);
    let _ = d3dcom::write_ptr(win32, out, surface);
    hr
}

/// Shared back-buffer surface for a device (also used by
/// `IDirect3DSwapChain9::GetBackBuffer`, which previously always
/// returned `D3DERR_NOTFOUND`).
fn backbuffer_surface(win32: &mut Win32, this: u64) -> (u64, u64) {
    let (width, height, existing) = match win32.d3d9.devices.get(&this) {
        Some(device) => (device.width, device.height, device.backbuffer),
        None => return (0, D3DERR_INVALIDCALL),
    };
    if existing != 0 && win32.d3d9.objects.contains_key(&existing) {
        return (existing, S_OK);
    }
    // Checked size (guest D3DPRESENT_PARAMETERS): u32×u32×4 can
    // overflow u64 and the allocation itself must be capped.
    let Some(size) = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|v| v.checked_mul(4))
        .filter(|&v| v <= (256 << 20))
    else {
        return (0, d3dcom::E_OUTOFMEMORY);
    };
    let surface = create_object(win32, ObjectKind::Surface);
    if surface == 0 {
        return (0, d3dcom::E_OUTOFMEMORY);
    }
    let data = win32
        .memory
        .allocate(size.max(4), Protect::ReadWrite)
        .unwrap_or(0);
    if let Some(object) = win32.d3d9.objects.get_mut(&surface) {
        object.peer = this;
        object.data = data;
        object.size = size as u32;
        object.width = width;
        object.height = height;
        object.format = D3DFMT_A8R8G8B8;
    }
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.backbuffer = surface;
    }
    (surface, S_OK)
}

fn device_begin_scene(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.scene_active = true;
    }
    S_OK
}

fn device_end_scene(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.scene_active = false;
    }
    S_OK
}

fn device_clear(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let flags = d3dcom::com_arg(win32, args, 2) as u32;
    let color = d3dcom::com_arg(win32, args, 3) as u32;
    // On x86 Z and Stencil are stack arguments; on x64 Z travels in XMM0,
    // which the thunk ABI does not expose, and Stencil is args[4].
    let x86 = win32.arch() == GuestArch::X86;
    let z_bits = if x86 {
        d3dcom::com_arg(win32, args, 4) as u32
    } else {
        0
    };
    let stencil = if x86 {
        d3dcom::com_arg(win32, args, 5) as u32
    } else {
        d3dcom::com_arg(win32, args, 4) as u32
    };
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let mut result = S_OK;
    if flags & 1 != 0 && feed(device, gfx9::OP_CLEAR, &[d3dcom::argb_to_rgba(color)]).is_err() {
        result = D3DERR_INVALIDCALL;
    }
    if flags & 2 != 0 || flags & 4 != 0 {
        if x86 && flags & 2 != 0 {
            let flags_word = if flags & 4 != 0 { 3 } else { 1 };
            if feed(
                device,
                gfx9::OP_CLEAR_DEPTH,
                &[z_bits, stencil, flags_word],
            )
            .is_err()
            {
                result = D3DERR_INVALIDCALL;
            }
        } else {
            device.diagnostics.push(
                "D3D9 Clear: depth/stencil parameters arrive in XMM0 on x64 and are not \
                 readable through the thunk ABI; only the colour buffer is cleared"
                    .to_owned(),
            );
            result = D3DERR_INVALIDCALL;
        }
    }
    result
}

fn device_set_transform(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let which = d3dcom::com_arg(win32, args, 0) as u32;
    let matrix = d3dcom::com_arg(win32, args, 1);
    let slot = match which {
        256 => gfx9::transform_kind::WORLD,
        2 => gfx9::transform_kind::VIEW,
        3 => gfx9::transform_kind::PROJECTION,
        16 => gfx9::transform_kind::TEXTURE0,
        _ => return D3DERR_INVALIDCALL,
    };
    if matrix == 0 {
        return E_POINTER;
    }
    let mut words = Vec::with_capacity(17);
    words.push(slot);
    for i in 0..16u64 {
        match win32.memory.read_u32(matrix + i * 4) {
            Ok(word) => words.push(word),
            Err(_) => return E_INVALIDARG,
        }
    }
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_TRANSFORM, &words) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_transform(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let which = d3dcom::com_arg(win32, args, 0) as u32;
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let state = device.translator.state();
    let matrix = match which {
        256 => state.world_matrix(),
        2 => state.view_matrix(),
        3 => state.projection_matrix(),
        16 => state.texture0_matrix(),
        _ => return D3DERR_INVALIDCALL,
    };
    for (column, values) in matrix.cols.iter().enumerate() {
        for (row, value) in [values.x, values.y, values.z, values.w].iter().enumerate() {
            let _ = win32
                .memory
                .write_u32(out + (column * 4 + row) as u64 * 4, value.to_bits());
        }
    }
    S_OK
}

fn device_set_viewport(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let viewport = d3dcom::com_arg(win32, args, 0);
    if viewport == 0 {
        return E_POINTER;
    }
    let mut words = [0u32; 6];
    for (i, word) in words.iter_mut().enumerate() {
        match win32.memory.read_u32(viewport + i as u64 * 4) {
            Ok(value) => *word = value,
            Err(_) => return E_INVALIDARG,
        }
    }
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_VIEWPORT, &words) {
        Ok(()) => {
            device.viewport = Some(words);
            S_OK
        }
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_viewport(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let words = device
        .viewport
        .unwrap_or([0, 0, device.width, device.height, 0, 1.0f32.to_bits()]);
    for (i, word) in words.iter().enumerate() {
        let _ = win32.memory.write_u32(out + i as u64 * 4, *word);
    }
    S_OK
}

/// Read a guest `D3DCOLORVALUE` (4 floats r,g,b,a at `at`) packed in
/// the translator's word convention. `D3DMATERIAL9` Diffuse is at
/// +0 and Emissive at +48 — the old code read Diffuse as a packed
/// D3DCOLOR at +0 and Emissive at +12 (Diffuse's alpha float bits),
/// so material colours fed to the translator were garbage.
fn read_color_value(win32: &Win32, at: u64) -> u32 {
    let channel = |offset: u64| {
        d3dcom::read_f32(win32, at + offset)
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    };
    let byte = |v: f32| (v * 255.0).round() as u32;
    let argb = (byte(channel(12)) << 24)
        | (byte(channel(0)) << 16)
        | (byte(channel(4)) << 8)
        | byte(channel(8));
    d3dcom::argb_to_rgba(argb)
}

fn device_set_material(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let material = d3dcom::com_arg(win32, args, 0);
    if material == 0 {
        return E_POINTER;
    }
    let diffuse = read_color_value(win32, material);
    let emissive = read_color_value(win32, material + 48);
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_MATERIAL, &[diffuse, emissive]) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_material(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    // D3DMATERIAL9 (72 bytes): Diffuse@0, Ambient@16, Specular@32,
    // Emissive@48 (all D3DCOLORVALUE float quads), Power@64,
    // TextureTransform@68. Only the white diffuse / transparent
    // emissive the translator supports is ever recorded, so the rest
    // round-trips as zeros.
    let _ = win32.memory.write(out, &[0u8; 72]);
    let diffuse = device.translator.state().material_diffuse();
    let mut put = |at: u64, v: u8| {
        let _ = win32
            .memory
            .write_u32(at, f32::from(v).div_euclid(255.0).to_bits());
    };
    put(out, diffuse.r);
    put(out + 4, diffuse.g);
    put(out + 8, diffuse.b);
    put(out + 12, diffuse.a);
    S_OK
}

fn rgba_to_argb(word: u32) -> u32 {
    d3dcom::argb_to_rgba(word)
}

fn device_set_render_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let state_id = d3dcom::com_arg(win32, args, 0) as u32;
    let value = d3dcom::com_arg(win32, args, 1) as u32;
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_RENDER_STATE, &[state_id, value]) {
        Ok(()) => {
            device.render_states.insert(state_id, value);
            S_OK
        }
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_render_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let state_id = d3dcom::com_arg(win32, args, 0) as u32;
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let value = device
        .render_states
        .get(&state_id)
        .copied()
        .unwrap_or_else(|| D3d9State::default_render_state(state_id));
    let _ = win32.memory.write_u32(out, value);
    S_OK
}

fn device_set_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stage = d3dcom::com_arg(win32, args, 0) as u32;
    let texture = d3dcom::com_arg(win32, args, 1);
    if texture != 0
        && win32
            .d3d9
            .objects
            .get(&texture)
            .map_or(true, |o| o.kind != ObjectKind::Texture)
    {
        return D3DERR_INVALIDCALL;
    }
    if stage != 0 {
        if let Some(device) = win32.d3d9.devices.get_mut(&this) {
            device.diagnostics.push(format!(
                "D3D9 SetTexture: stage {stage} > 0 has no CPU sampling path (only stage 0 is modelled)"
            ));
            device.textures.insert(stage, texture);
        }
        return D3DERR_INVALIDCALL;
    }
    let words = [
        texture as u32,
        (texture >> 32) as u32,
    ];
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_TEXTURE, &words) {
        Ok(()) => {
            device.textures.insert(0, texture);
            S_OK
        }
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stage = d3dcom::com_arg(win32, args, 0) as u32;
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    let texture = win32
        .d3d9
        .devices
        .get(&this)
        .map_or(0, |d| d.textures.get(&stage).copied().unwrap_or(0));
    let _ = d3dcom::write_ptr(win32, out, texture);
    S_OK
}

fn device_set_texture_stage_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stage = d3dcom::com_arg(win32, args, 0) as u32;
    let state_id = d3dcom::com_arg(win32, args, 1) as u32;
    let value = d3dcom::com_arg(win32, args, 2) as u32;
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(
        device,
        gfx9::OP_SET_TEXTURE_STAGE_STATE,
        &[stage, state_id, value],
    ) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_texture_stage_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stage = d3dcom::com_arg(win32, args, 0) as usize;
    let state_id = d3dcom::com_arg(win32, args, 1) as u32;
    let out = d3dcom::com_arg(win32, args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(stage_state) = device.translator.state().stage_state(stage) else {
        return D3DERR_INVALIDCALL;
    };
    let value = match state_id {
        gfx9::texture_stage_state::COLOROP => stage_state.color_op,
        gfx9::texture_stage_state::COLORARG1 => stage_state.color_arg1,
        gfx9::texture_stage_state::COLORARG2 => stage_state.color_arg2,
        gfx9::texture_stage_state::ALPHAOP => stage_state.alpha_op,
        gfx9::texture_stage_state::ADDRESSU => stage_state.address_u,
        gfx9::texture_stage_state::ADDRESSV => stage_state.address_v,
        gfx9::texture_stage_state::MAGFILTER => stage_state.mag_filter,
        gfx9::texture_stage_state::MINFILTER => stage_state.min_filter,
        gfx9::texture_stage_state::MIPFILTER => stage_state.mip_filter,
        _ => 0,
    };
    let _ = win32.memory.write_u32(out, value);
    S_OK
}

fn device_set_sampler_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let sampler = d3dcom::com_arg(win32, args, 0) as u32;
    let state_id = d3dcom::com_arg(win32, args, 1) as u32;
    let value = d3dcom::com_arg(win32, args, 2) as u32;
    // The D3D9 sampler enum shares D3DTSS_* numbers; map the ones the
    // translator's sampler token understands (filter/address words).
    let (filter, address_u, address_v, address_w) = match state_id {
        1 => (value, 1, 1, 1),  // D3DSAMP_MAGFILTER
        2 => (value, 1, 1, 1),  // D3DSAMP_MINFILTER
        3 => (value, 1, 1, 1),  // D3DSAMP_MIPFILTER
        6 => (2, value, 1, 1),  // D3DSAMP_ADDRESSU
        7 => (2, 1, value, 1),  // D3DSAMP_ADDRESSV
        8 => (2, 1, 1, value),  // D3DSAMP_ADDRESSW
        _ => {
            if let Some(device) = win32.d3d9.devices.get_mut(&this) {
                device.diagnostics.push(format!(
                    "D3D9 SetSamplerState: sampler state {state_id} is outside the CPU sampler subset"
                ));
            }
            return D3DERR_INVALIDCALL;
        }
    };
    let words = [
        sampler,
        map_sampler_filter(filter),
        map_address(address_u),
        map_address(address_v),
        map_address(address_w),
        0,          // mip LOD bias
        1,          // max anisotropy
        0xFF,       // comparison func: none
        0,          // min LOD
        u32::MAX,   // max LOD: unbounded
        0,          // border color
    ];
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_SAMPLER, &words) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

/// D3DTEXF_* (0 none, 1 point, 2 linear, ...) -> translator filter vocabulary
/// (0 nearest, 1 bilinear, 2 trilinear).
fn map_sampler_filter(filter: u32) -> u32 {
    match filter {
        0 | 1 => 0,
        2 => 1,
        3 => 2,
        _ => 0,
    }
}

/// D3DTADDRESS_* (1 wrap, 2 mirror, 3 clamp, 4 border, 5 mirror-once) ->
/// D3D11 address-mode numbering (1 wrap, 2 mirror, 3 clamp, 4 border).
fn map_address(address: u32) -> u32 {
    match address {
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        _ => 1,
    }
}

fn device_get_sampler_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let _sampler = d3dcom::com_arg(win32, args, 0);
    let _state_id = d3dcom::com_arg(win32, args, 1);
    let _out = d3dcom::com_arg(win32, args, 2);
    E_NOTIMPL
}

fn device_set_scissor_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let rect = d3dcom::com_arg(win32, args, 0);
    if rect == 0 {
        return E_POINTER;
    }
    let left = win32.memory.read_u32(rect).unwrap_or(0) as i32;
    let top = win32.memory.read_u32(rect + 4).unwrap_or(0) as i32;
    let right = win32.memory.read_u32(rect + 8).unwrap_or(0) as i32;
    let bottom = win32.memory.read_u32(rect + 12).unwrap_or(0) as i32;
    let (width, height) = ((right - left).max(0), (bottom - top).max(0));
    let words = [1, left as u32, top as u32, width as u32, height as u32];
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(device, gfx9::OP_SET_SCISSOR, &words) {
        Ok(()) => {
            device.scissor = Some([left, top, right, bottom]);
            S_OK
        }
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_get_scissor_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let (left, top, right, bottom) = win32
        .d3d9
        .devices
        .get(&this)
        .and_then(|d| d.scissor)
        .map_or((0, 0, 0, 0), |r| (r[0], r[1], r[2], r[3]));
    let _ = win32.memory.write_u32(out, left as u32);
    let _ = win32.memory.write_u32(out + 4, top as u32);
    let _ = win32.memory.write_u32(out + 8, right as u32);
    let _ = win32.memory.write_u32(out + 12, bottom as u32);
    S_OK
}

// ----- FVF vertex decoding -------------------------------------------------

#[derive(Clone, Debug, Default)]
struct VertexLayout {
    position_words: usize,
    transformed: bool,
    blend_words: usize,
    normal_words: usize,
    psize_words: usize,
    diffuse: bool,
    specular: bool,
    tex_sizes: Vec<usize>,
}

impl VertexLayout {
    fn from_fvf(fvf: u32) -> Option<Self> {
        let (position_words, transformed, blend_words) = match fvf & 0x00E {
            0x002 => (3, false, 0),
            0x004 => (4, true, 0),
            0x006 => (3, false, 1),
            0x008 => (3, false, 2),
            0x00A => (3, false, 3),
            0x00C => (3, false, 4),
            0x00E => (3, false, 5),
            _ => return None,
        };
        let tex_count = ((fvf >> 8) & 0xF) as usize;
        if tex_count > 8 {
            return None;
        }
        let mut tex_sizes = Vec::with_capacity(tex_count);
        for i in 0..tex_count {
            tex_sizes.push(match (fvf >> (16 + i as u32 * 2)) & 0x3 {
                0 => 2,
                1 => 3,
                2 => 4,
                _ => 1,
            });
        }
        Some(Self {
            position_words,
            transformed,
            blend_words,
            normal_words: if fvf & 0x010 != 0 { 3 } else { 0 },
            psize_words: if fvf & 0x020 != 0 { 1 } else { 0 },
            diffuse: fvf & 0x040 != 0,
            specular: fvf & 0x080 != 0,
            tex_sizes,
        })
    }

    fn stride(&self) -> usize {
        self.position_words
            + self.blend_words
            + self.normal_words
            + self.psize_words
            + usize::from(self.diffuse)
            + usize::from(self.specular)
            + self.tex_sizes.iter().sum::<usize>()
    }
}

/// Decode one vertex into the translator's inline word format
/// `[x, y, z_or_rhw, u, v, packed_rgba]`.
fn read_vertex(win32: &Win32, layout: &VertexLayout, address: u64) -> Option<[u32; 6]> {
    let mut at = address;
    let x = d3dcom::read_f32(win32, at)?;
    at += 4;
    let y = d3dcom::read_f32(win32, at)?;
    at += 4;
    let z = d3dcom::read_f32(win32, at)?;
    at += 4;
    let mut rhw = 1.0f32;
    if layout.transformed {
        rhw = d3dcom::read_f32(win32, at)?;
        at += 4;
    }
    at += (layout.blend_words + layout.normal_words + layout.psize_words) as u64 * 4;
    let color = if layout.diffuse {
        let color = win32.memory.read_u32(at).ok()?;
        at += 4;
        color
    } else {
        0xFFFF_FFFF
    };
    if layout.specular {
        at += 4;
    }
    let (u, v) = match layout.tex_sizes.first() {
        Some(&size) => {
            let u = d3dcom::read_f32(win32, at)?;
            let v = if size >= 2 {
                d3dcom::read_f32(win32, at + 4)?
            } else {
                0.0
            };
            (u, v)
        }
        None => (0.0, 0.0),
    };
    Some([
        x.to_bits(),
        y.to_bits(),
        if layout.transformed {
            rhw.to_bits()
        } else {
            z.to_bits()
        },
        u.to_bits(),
        v.to_bits(),
        d3dcom::argb_to_rgba(color),
    ])
}

/// Expand a primitive into a triangle-corner list (source vertex numbers).
fn primitive_corners(kind: u32, primitive_count: u32, start: u32) -> Option<Vec<u32>> {
    if primitive_count > 65_535 {
        return None;
    }
    let mut out = Vec::with_capacity(primitive_count as usize * 3);
    match kind {
        4 => {
            for i in 0..primitive_count * 3 {
                out.push(start.wrapping_add(i));
            }
        }
        5 => {
            for t in 0..primitive_count {
                let i = start.wrapping_add(t);
                if t % 2 == 0 {
                    out.extend([i, i.wrapping_add(1), i.wrapping_add(2)]);
                } else {
                    out.extend([i.wrapping_add(1), i, i.wrapping_add(2)]);
                }
            }
        }
        6 => {
            for t in 0..primitive_count {
                out.extend([start, start.wrapping_add(t + 1), start.wrapping_add(t + 2)]);
            }
        }
        _ => return None,
    }
    Some(out)
}

fn device_material_and_texture(win32: &Win32, this: u64) -> (u32, u64) {
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return (0, 0);
    };
    let texture = device.textures.get(&0).copied().unwrap_or(0);
    (
        device.translator.state().lit_material_key(texture != 0),
        texture,
    )
}

/// Submit triangle corners from a vertex stream to the translator.
fn draw_corners(
    win32: &mut Win32,
    this: u64,
    layout: &VertexLayout,
    vertex_base: u64,
    stride: u32,
    available: u64,
    corners: &[u32],
    indexed: bool,
    material: u32,
    texture: u64,
) -> u64 {
    if stride == 0 || corners.is_empty() {
        return D3DERR_INVALIDCALL;
    }
    let tex_lo = texture as u32;
    let tex_hi = (texture >> 32) as u32;
    let vertex_bytes = layout.stride() as u64;
    for chunk in corners.chunks(4095) {
        let mut words: Vec<u32> = Vec::with_capacity(chunk.len() * 6);
        for &vertex in chunk {
            let at = vertex_base
                .wrapping_add(u64::from(vertex).wrapping_mul(u64::from(stride)));
            if available != u64::MAX {
                let offset = at.wrapping_sub(vertex_base);
                if offset.saturating_add(vertex_bytes) > available {
                    return D3DERR_INVALIDCALL;
                }
            }
            let Some(vertex_words) = read_vertex(win32, layout, at) else {
                return D3DERR_INVALIDCALL;
            };
            words.extend(vertex_words);
        }
        let count = chunk.len() as u32;
        let mut args: Vec<u32> = Vec::with_capacity(words.len() + 5 + chunk.len());
        let op = if layout.transformed {
            args.extend([count, 0, tex_lo, tex_hi]);
            gfx9::OP_DRAW_TRANSFORMED
        } else if indexed {
            args.extend([count, 0, tex_lo, tex_hi, count]);
            gfx9::OP_DRAW_LIT
        } else {
            args.extend([count, material, tex_lo, tex_hi]);
            gfx9::OP_DRAW_PRIMITIVE
        };
        args.extend(words);
        if !layout.transformed && indexed {
            args.extend(0..count);
        }
        let Some(device) = win32.d3d9.devices.get_mut(&this) else {
            return D3DERR_INVALIDCALL;
        };
        if feed(device, op, &args).is_err() {
            return D3DERR_INVALIDCALL;
        }
    }
    S_OK
}

fn draw_stream(win32: &mut Win32, this: u64, corners: &[u32], indexed: bool) -> u64 {
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(layout) = VertexLayout::from_fvf(device.fvf) else {
        return D3DERR_INVALIDCALL;
    };
    let stream = device.streams.get(&0).copied().unwrap_or_default();
    if stream.buffer == 0 {
        return D3DERR_INVALIDCALL;
    }
    let Some(object) = win32.d3d9.objects.get(&stream.buffer) else {
        return D3DERR_INVALIDCALL;
    };
    let data = object.data;
    let size = u64::from(object.size);
    let (material, texture) = device_material_and_texture(win32, this);
    draw_corners(
        win32,
        this,
        &layout,
        data.wrapping_add(u64::from(stream.offset)),
        stream.stride,
        size.saturating_sub(u64::from(stream.offset)),
        corners,
        indexed,
        material,
        texture,
    )
}

fn device_draw_primitive(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let kind = d3dcom::com_arg(win32, args, 0) as u32;
    let start = d3dcom::com_arg(win32, args, 1) as u32;
    let count = d3dcom::com_arg(win32, args, 2) as u32;
    let Some(corners) = primitive_corners(kind, count, start) else {
        if let Some(device) = win32.d3d9.devices.get_mut(&this) {
            device.diagnostics.push(format!(
                "D3D9 DrawPrimitive: primitive type {kind} is not a triangle list/strip/fan"
            ));
        }
        return D3DERR_INVALIDCALL;
    };
    draw_stream(win32, this, &corners, false)
}

fn device_draw_indexed_primitive(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let kind = d3dcom::com_arg(win32, args, 0) as u32;
    let base_vertex = d3dcom::com_arg(win32, args, 1) as u32;
    let _min_index = d3dcom::com_arg(win32, args, 2);
    let _num_vertices = d3dcom::com_arg(win32, args, 3);
    let start_index = d3dcom::com_arg(win32, args, 4) as u32;
    let count = d3dcom::com_arg(win32, args, 5) as u32;
    let Some(mut corners) = primitive_corners(kind, count, 0) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(ib) = win32.d3d9.objects.get(&device.indices) else {
        return D3DERR_INVALIDCALL;
    };
    let (data, size, format) = (ib.data, u64::from(ib.size), ib.format);
    let index_bytes = if format == D3DFMT_INDEX32 { 4 } else { 2 };
    for corner in &mut corners {
        let at = u64::from(start_index.wrapping_add(*corner)) * index_bytes;
        if at + index_bytes > size {
            return D3DERR_INVALIDCALL;
        }
        let raw = if index_bytes == 4 {
            win32.memory.read_u32(data + at).unwrap_or(0)
        } else {
            u32::from(win32.memory.read_u16(data + at).unwrap_or(0))
        };
        *corner = raw.wrapping_add(base_vertex);
    }
    draw_stream(win32, this, &corners, true)
}

fn device_draw_primitive_up(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let kind = d3dcom::com_arg(win32, args, 0) as u32;
    let count = d3dcom::com_arg(win32, args, 1) as u32;
    let data = d3dcom::com_arg(win32, args, 2);
    let stride = d3dcom::com_arg(win32, args, 3) as u32;
    let Some(corners) = primitive_corners(kind, count, 0) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(layout) = VertexLayout::from_fvf(device.fvf) else {
        return D3DERR_INVALIDCALL;
    };
    let (material, texture) = device_material_and_texture(win32, this);
    draw_corners(
        win32, this, &layout, data, stride, u64::MAX, &corners, false, material, texture,
    )
}

fn device_draw_indexed_primitive_up(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let kind = d3dcom::com_arg(win32, args, 0) as u32;
    let _min_vertex = d3dcom::com_arg(win32, args, 1);
    let _num_vertices = d3dcom::com_arg(win32, args, 2);
    let count = d3dcom::com_arg(win32, args, 3) as u32;
    let index_data = d3dcom::com_arg(win32, args, 4);
    let index_format = d3dcom::com_arg(win32, args, 5) as u32;
    let vertex_data = d3dcom::com_arg(win32, args, 6);
    let stride = d3dcom::com_arg(win32, args, 7) as u32;
    let Some(mut corners) = primitive_corners(kind, count, 0) else {
        return D3DERR_INVALIDCALL;
    };
    let index_bytes = match index_format {
        D3DFMT_INDEX16 => 2,
        D3DFMT_INDEX32 => 4,
        _ => return D3DERR_INVALIDCALL,
    };
    for (position, corner) in corners.iter_mut().enumerate() {
        let at = index_data + position as u64 * index_bytes;
        *corner = if index_bytes == 4 {
            win32.memory.read_u32(at).unwrap_or(0)
        } else {
            u32::from(win32.memory.read_u16(at).unwrap_or(0))
        };
    }
    let Some(device) = win32.d3d9.devices.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let Some(layout) = VertexLayout::from_fvf(device.fvf) else {
        return D3DERR_INVALIDCALL;
    };
    let (material, texture) = device_material_and_texture(win32, this);
    draw_corners(
        win32, this, &layout, vertex_data, stride, u64::MAX, &corners, true, material, texture,
    )
}

fn device_create_vertex_declaration(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let declaration = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if declaration == 0 || out == 0 {
        return E_POINTER;
    }
    // D3DVERTEXELEMENT9 elements are 8 bytes; stream 0xFF terminates.
    let mut size = 0u32;
    for i in 0..=32u64 {
        let stream = win32.memory.read_u16(declaration + i * 8).unwrap_or(0xFFFF);
        size = (i as u32 + 1) * 8;
        if stream == 0xFF {
            break;
        }
    }
    let data = win32
        .memory
        .allocate(u64::from(size), Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    let mut bytes = vec![0u8; size as usize];
    let _ = win32.memory.read(declaration, &mut bytes);
    let _ = win32.memory.write(data, &bytes);
    let object = create_object(win32, ObjectKind::VertexDeclaration);
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d9.objects.get_mut(&object) {
        entry.peer = this;
        entry.data = data;
        entry.size = size;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn device_set_vertex_declaration(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let declaration = d3dcom::com_arg(win32, args, 0);
    if declaration != 0
        && win32
            .d3d9
            .objects
            .get(&declaration)
            .map_or(true, |o| o.kind != ObjectKind::VertexDeclaration)
    {
        return D3DERR_INVALIDCALL;
    }
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.vertex_declaration = declaration;
        device.fvf = 0;
    }
    S_OK
}

fn device_get_vertex_declaration(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let declaration = win32
        .d3d9
        .devices
        .get(&this)
        .map_or(0, |d| d.vertex_declaration);
    d3dcom::write_out_ptr(win32, out, declaration)
}

fn device_set_fvf(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let fvf = d3dcom::com_arg(win32, args, 0) as u32;
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.fvf = fvf;
        device.vertex_declaration = 0;
    }
    S_OK
}

fn device_get_fvf(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let fvf = win32.d3d9.devices.get(&this).map_or(0, |d| d.fvf);
    let _ = win32.memory.write_u32(out, fvf);
    S_OK
}

// ----- shader objects -----------------------------------------------------

/// D3D9 vertex-shader version token prefix (`0xFFFE` high word).
const VS_TOKEN: u32 = 0xFFFE;
/// D3D9 pixel-shader version token prefix (`0xFFFF` high word).
const PS_TOKEN: u32 = 0xFFFF;

fn create_shader(win32: &mut Win32, blob: u64, out: u64, vertex: bool) -> u64 {
    if blob == 0 || out == 0 {
        return E_POINTER;
    }
    let token = win32.memory.read_u32(blob).unwrap_or(0);
    let mut key = 0u32;
    let mut data = blob;
    let mut size = 0u32;
    if token == u32::from_le_bytes(*b"DXBC") {
        let total = win32.memory.read_u32(blob + 24).unwrap_or(0);
        if total == 0 || total > 0x10_0000 {
            return E_INVALIDARG;
        }
        let mut bytes = vec![0u8; total as usize];
        if win32.memory.read(blob, &mut bytes).is_err() {
            return E_INVALIDARG;
        }
        let translator = ShaderTranslator;
        match translator.translate_dxbc(&bytes) {
            Ok(material) => key = material,
            Err(error) => {
                win32.last_error = 0x8007_0057_u32; // E_INVALIDARG
                if let Some(device) = win32.d3d9.devices.values_mut().next() {
                    device.diagnostics.push(format!("D3D9 CreateShader: DXBC rejected: {error}"));
                }
                return E_FAIL;
            }
        }
        data = win32
            .memory
            .allocate(u64::from(total), Protect::ReadWrite)
            .unwrap_or(0);
        if data == 0 {
            return d3dcom::E_OUTOFMEMORY;
        }
        let _ = win32.memory.write(data, &bytes);
        size = total;
    } else {
        let stage = token >> 16;
        let expected = if vertex { VS_TOKEN } else { PS_TOKEN };
        if stage != expected {
            return D3DERR_INVALIDCALL;
        }
    }
    let object = create_object(
        win32,
        if vertex {
            ObjectKind::VertexShader
        } else {
            ObjectKind::PixelShader
        },
    );
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d9.objects.get_mut(&object) {
        entry.data = data;
        entry.size = size;
        entry.key = key;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn device_create_vertex_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let blob = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    create_shader(win32, blob, out, true)
}

fn device_create_pixel_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let blob = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    create_shader(win32, blob, out, false)
}

fn set_shader(win32: &mut Win32, this: u64, shader: u64, vertex: bool) -> u64 {
    if shader != 0 {
        let expected = if vertex {
            ObjectKind::VertexShader
        } else {
            ObjectKind::PixelShader
        };
        if win32
            .d3d9
            .objects
            .get(&shader)
            .map_or(true, |o| o.kind != expected)
        {
            return D3DERR_INVALIDCALL;
        }
    }
    let (vertex_shader, pixel_shader) = {
        let Some(device) = win32.d3d9.devices.get_mut(&this) else {
            return D3DERR_INVALIDCALL;
        };
        if vertex {
            device.vertex_shader = shader;
        } else {
            device.pixel_shader = shader;
        }
        (device.vertex_shader, device.pixel_shader)
    };
    let vertex_bound = u32::from(vertex_shader != 0);
    let vertex_key = win32
        .d3d9
        .objects
        .get(&vertex_shader)
        .map_or(0, |o| o.key);
    let pixel_bound = u32::from(pixel_shader != 0);
    let pixel_key = win32.d3d9.objects.get(&pixel_shader).map_or(0, |o| o.key);
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(
        device,
        gfx9::OP_SET_SHADER,
        &[vertex_bound, vertex_key, pixel_bound, pixel_key],
    ) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn device_set_vertex_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let shader = d3dcom::com_arg(win32, args, 0);
    set_shader(win32, this, shader, true)
}

fn device_set_pixel_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let shader = d3dcom::com_arg(win32, args, 0);
    set_shader(win32, this, shader, false)
}

fn device_get_vertex_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let shader = win32
        .d3d9
        .devices
        .get(&this)
        .map_or(0, |d| d.vertex_shader);
    d3dcom::write_out_ptr(win32, out, shader)
}

fn device_get_pixel_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let shader = win32.d3d9.devices.get(&this).map_or(0, |d| d.pixel_shader);
    d3dcom::write_out_ptr(win32, out, shader)
}

fn device_delete_vertex_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let shader = d3dcom::com_arg(win32, args, 0);
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        if device.vertex_shader == shader {
            device.vertex_shader = 0;
        }
    }
    release_object(win32, shader);
    S_OK
}

fn device_delete_pixel_shader(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let shader = d3dcom::com_arg(win32, args, 0);
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        if device.pixel_shader == shader {
            device.pixel_shader = 0;
        }
    }
    release_object(win32, shader);
    S_OK
}

fn release_object(win32: &mut Win32, object: u64) {
    if object == 0 {
        return;
    }
    let remove = match win32.d3d9.objects.get_mut(&object) {
        Some(entry) => {
            entry.refs = entry.refs.saturating_sub(1);
            entry.refs == 0
        }
        None => false,
    };
    if remove {
        win32.d3d9.objects.remove(&object);
    }
}

fn shader_get_function(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let data_out = d3dcom::com_arg(win32, args, 0);
    let size_out = d3dcom::com_arg(win32, args, 1);
    let Some(object) = win32.d3d9.objects.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let (data, size) = (object.data, object.size);
    if data_out != 0 {
        let _ = d3dcom::write_ptr(win32, data_out, data);
    }
    if size_out != 0 {
        let _ = win32.memory.write_u32(size_out, size);
    }
    S_OK
}

fn declaration_get_declaration(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let data_out = d3dcom::com_arg(win32, args, 0);
    let size_out = d3dcom::com_arg(win32, args, 1);
    let Some(object) = win32.d3d9.objects.get(&this) else {
        return D3DERR_INVALIDCALL;
    };
    let (data, size) = (object.data, object.size);
    if data_out != 0 {
        let _ = d3dcom::write_ptr(win32, data_out, data);
    }
    if size_out != 0 {
        let _ = win32.memory.write_u32(size_out, size);
    }
    S_OK
}

// ----- resources ----------------------------------------------------------

fn format_bytes_per_pixel(format: u32) -> Option<u32> {
    match format {
        21 | 22 => Some(4),          // A8R8G8B8, X8R8G8B8
        23 | 25 | 26 | 27 | 51 => Some(2), // R5G6B5, A1R5G5B5, X1R5G5B5, A4R4G4B4, A8L8
        28 | 50 => Some(1),          // A8, L8
        _ => None,
    }
}

fn device_create_texture(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let width = d3dcom::com_arg(win32, args, 0) as u32;
    let height = d3dcom::com_arg(win32, args, 1) as u32;
    let levels = d3dcom::com_arg(win32, args, 2) as u32;
    let format = d3dcom::com_arg(win32, args, 4) as u32;
    let out = d3dcom::com_arg(win32, args, 6);
    if out == 0 {
        return E_POINTER;
    }
    if width == 0 || height == 0 || levels > 1 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    }
    let Some(bpp) = format_bytes_per_pixel(format) else {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    };
    let size = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(u64::from(bpp));
    if size > 0x1000_0000 {
        return D3DERR_INVALIDCALL;
    }
    let data = win32
        .memory
        .allocate(size.max(4), Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    let object = create_object(win32, ObjectKind::Texture);
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d9.objects.get_mut(&object) {
        entry.peer = this;
        entry.data = data;
        entry.size = size as u32;
        entry.width = width;
        entry.height = height;
        entry.format = format;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn device_create_vertex_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let length = d3dcom::com_arg(win32, args, 0) as u32;
    let fvf = d3dcom::com_arg(win32, args, 2) as u32;
    let out = d3dcom::com_arg(win32, args, 4);
    if out == 0 {
        return E_POINTER;
    }
    if length == 0 {
        return D3DERR_INVALIDCALL;
    }
    let data = win32
        .memory
        .allocate(u64::from(length), Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    let object = create_object(win32, ObjectKind::VertexBuffer);
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d9.objects.get_mut(&object) {
        entry.peer = this;
        entry.data = data;
        entry.size = length;
        entry.format = fvf;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn device_create_index_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let length = d3dcom::com_arg(win32, args, 0) as u32;
    let format = d3dcom::com_arg(win32, args, 2) as u32;
    let out = d3dcom::com_arg(win32, args, 4);
    if out == 0 {
        return E_POINTER;
    }
    if length == 0 || !matches!(format, D3DFMT_INDEX16 | D3DFMT_INDEX32) {
        return D3DERR_INVALIDCALL;
    }
    let data = win32
        .memory
        .allocate(u64::from(length), Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    let object = create_object(win32, ObjectKind::IndexBuffer);
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d9.objects.get_mut(&object) {
        entry.peer = this;
        entry.data = data;
        entry.size = length;
        entry.format = format;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn resource_get_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let peer = win32.d3d9.objects.get(&this).map_or(0, |o| o.peer);
    d3dcom::write_out_ptr(win32, out, peer)
}

fn resource_get_type(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    match win32.d3d9.objects.get(&this).map(|o| o.kind) {
        Some(ObjectKind::Texture) => 3,
        Some(ObjectKind::VertexBuffer) => 6,
        Some(ObjectKind::IndexBuffer) => 7,
        Some(ObjectKind::VertexDeclaration) => 8,
        Some(ObjectKind::VertexShader) => 9,
        Some(ObjectKind::PixelShader) => 10,
        Some(ObjectKind::Surface) => 1,
        _ => 0,
    }
}

fn write_surface_desc(
    win32: &mut Win32,
    out: u64,
    object: &ComObject,
    resource_type: u32,
) {
    let _ = win32.memory.write_u32(out, object.format);
    let _ = win32.memory.write_u32(out + 4, resource_type);
    let _ = win32.memory.write_u32(out + 8, 0); // Usage
    let _ = win32.memory.write_u32(out + 12, 1); // D3DPOOL_MANAGED
    let _ = win32.memory.write_u32(out + 16, 0); // MultiSampleType
    let _ = win32.memory.write_u32(out + 20, 0); // MultiSampleQuality
    let _ = win32.memory.write_u32(out + 24, object.width);
    let _ = win32.memory.write_u32(out + 28, object.height);
}

fn texture_get_level_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let level = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if out == 0 {
        return E_POINTER;
    }
    if level != 0 {
        return D3DERR_INVALIDCALL;
    }
    let Some(object) = win32.d3d9.objects.get(&this).cloned() else {
        return D3DERR_INVALIDCALL;
    };
    write_surface_desc(win32, out, &object, 3);
    S_OK
}

fn texture_get_level(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let _level = d3dcom::com_arg(win32, args, 0);
    let _out = d3dcom::com_arg(win32, args, 1);
    E_NOTIMPL
}

fn write_locked_rect(win32: &mut Win32, out: u64, pitch: u32, bits: u64) {
    // D3DLOCKED_RECT { INT Pitch; void *pBits; } - pBits follows the
    // pointer-aligned pitch.
    let _ = win32.memory.write_u32(out, pitch);
    let ptr_at = if win32.arch() == GuestArch::X64 { 8 } else { 4 };
    let _ = d3dcom::write_ptr(win32, out + ptr_at, bits);
}

fn lock_resource(
    win32: &mut Win32,
    object: u64,
    offset: u64,
    size: u64,
    out: u64,
    rect: Option<(u32, u32)>,
    locked_rect: bool,
) -> u64 {
    if out == 0 {
        return E_POINTER;
    }
    let Some(entry) = win32.d3d9.objects.get(&object) else {
        return D3DERR_INVALIDCALL;
    };
    let (data, bytes, width, format) = (entry.data, u64::from(entry.size), entry.width, entry.format);
    let bpp = u64::from(format_bytes_per_pixel(format).unwrap_or(4));
    let pitch = u64::from(width) * bpp;
    if offset > bytes || offset.saturating_add(size) > bytes {
        return D3DERR_INVALIDCALL;
    }
    let (pitch_out, bits) = match rect {
        Some((left, top)) => (
            pitch as u32,
            data + top as u64 * pitch + left as u64 * bpp,
        ),
        None => (pitch as u32, data + offset),
    };
    if locked_rect {
        write_locked_rect(win32, out, pitch_out, bits);
    } else {
        // Vertex/index buffer Lock takes a plain `void **`.
        let _ = d3dcom::write_ptr(win32, out, bits);
    }
    S_OK
}

fn texture_lock_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let level = d3dcom::com_arg(win32, args, 0);
    let rect = d3dcom::com_arg(win32, args, 1);
    let out = d3dcom::com_arg(win32, args, 2);
    if level != 0 {
        return D3DERR_INVALIDCALL;
    }
    let rect = if rect == 0 {
        None
    } else {
        Some((
            win32.memory.read_u32(rect).unwrap_or(0),
            win32.memory.read_u32(rect + 4).unwrap_or(0),
        ))
    };
    lock_resource(win32, this, 0, 0, out, rect, true)
}

fn texture_unlock_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    S_OK
}

fn texture_add_dirty_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    S_OK
}

fn vertex_buffer_lock(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let offset = d3dcom::com_arg(win32, args, 0);
    let size = d3dcom::com_arg(win32, args, 1);
    let out = d3dcom::com_arg(win32, args, 2);
    lock_resource(win32, this, offset, size, out, None, false)
}

fn vertex_buffer_unlock(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d9.x86_com_this);
    S_OK
}

fn vertex_buffer_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.d3d9.objects.get(&this).cloned() else {
        return D3DERR_INVALIDCALL;
    };
    let _ = win32.memory.write_u32(out, object.format); // FVF
    let _ = win32.memory.write_u32(out + 4, 6); // D3DRTYPE_VERTEXBUFFER
    let _ = win32.memory.write_u32(out + 8, 0); // Usage
    let _ = win32.memory.write_u32(out + 12, 1); // Pool
    let _ = win32.memory.write_u32(out + 16, object.size);
    // D3DVERTEXBUFFER_DESC/D3DINDEXBUFFER_DESC are 20 bytes (5 fields):
    // a sixth u32 at +20 corrupted the guest's following stack variable.
    S_OK
}

fn index_buffer_lock(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let offset = d3dcom::com_arg(win32, args, 0);
    let size = d3dcom::com_arg(win32, args, 1);
    let out = d3dcom::com_arg(win32, args, 2);
    lock_resource(win32, this, offset, size, out, None, false)
}

fn index_buffer_unlock(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d9.x86_com_this);
    S_OK
}

fn index_buffer_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.d3d9.objects.get(&this).cloned() else {
        return D3DERR_INVALIDCALL;
    };
    let _ = win32.memory.write_u32(out, object.format);
    let _ = win32.memory.write_u32(out + 4, 7); // D3DRTYPE_INDEXBUFFER
    let _ = win32.memory.write_u32(out + 8, 0);
    let _ = win32.memory.write_u32(out + 12, 1);
    let _ = win32.memory.write_u32(out + 16, object.size);
    // D3DVERTEXBUFFER_DESC/D3DINDEXBUFFER_DESC are 20 bytes (5 fields):
    // a sixth u32 at +20 corrupted the guest's following stack variable.
    S_OK
}

fn surface_get_desc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let Some(object) = win32.d3d9.objects.get(&this).cloned() else {
        return D3DERR_INVALIDCALL;
    };
    write_surface_desc(win32, out, &object, 1);
    S_OK
}

fn surface_lock_rect(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let rect = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    let rect = if rect == 0 {
        None
    } else {
        Some((
            win32.memory.read_u32(rect).unwrap_or(0),
            win32.memory.read_u32(rect + 4).unwrap_or(0),
        ))
    };
    lock_resource(win32, this, 0, 0, out, rect, true)
}

fn surface_unlock_rect(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d9.x86_com_this);
    S_OK
}

fn surface_get_dc(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    // The GDI surface path is not modelled; report the data pointer as a
    // pseudo-DC so callers can at least keep a non-null handle.
    let data = win32.d3d9.objects.get(&this).map_or(0, |o| o.data);
    if out != 0 {
        let _ = d3dcom::write_ptr(win32, out, data);
    }
    if data == 0 { D3DERR_INVALIDCALL } else { S_OK }
}

fn surface_release_dc(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d9.x86_com_this);
    S_OK
}

// ----- stream / index binding ---------------------------------------------

fn device_set_stream_source(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stream = d3dcom::com_arg(win32, args, 0) as u32;
    let buffer = d3dcom::com_arg(win32, args, 1);
    let offset = d3dcom::com_arg(win32, args, 2) as u32;
    let stride = d3dcom::com_arg(win32, args, 3) as u32;
    if stream >= 16 {
        return D3DERR_INVALIDCALL;
    }
    if buffer != 0
        && win32
            .d3d9
            .objects
            .get(&buffer)
            .map_or(true, |o| o.kind != ObjectKind::VertexBuffer)
    {
        return D3DERR_INVALIDCALL;
    }
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.streams.insert(
            stream,
            StreamSource {
                buffer,
                offset,
                stride,
            },
        );
    }
    S_OK
}

fn device_get_stream_source(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let stream = d3dcom::com_arg(win32, args, 0) as u32;
    let buffer_out = d3dcom::com_arg(win32, args, 1);
    let offset_out = d3dcom::com_arg(win32, args, 2);
    let stride_out = d3dcom::com_arg(win32, args, 3);
    let source = win32
        .d3d9
        .devices
        .get(&this)
        .and_then(|d| d.streams.get(&stream).copied())
        .unwrap_or_default();
    if buffer_out != 0 {
        let _ = d3dcom::write_ptr(win32, buffer_out, source.buffer);
    }
    if offset_out != 0 {
        let _ = win32.memory.write_u32(offset_out, source.offset);
    }
    if stride_out != 0 {
        let _ = win32.memory.write_u32(stride_out, source.stride);
    }
    S_OK
}

fn device_set_indices(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let buffer = d3dcom::com_arg(win32, args, 0);
    if buffer != 0
        && win32
            .d3d9
            .objects
            .get(&buffer)
            .map_or(true, |o| o.kind != ObjectKind::IndexBuffer)
    {
        return D3DERR_INVALIDCALL;
    }
    if let Some(device) = win32.d3d9.devices.get_mut(&this) {
        device.indices = buffer;
    }
    S_OK
}

fn device_get_indices(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let buffer = win32.d3d9.devices.get(&this).map_or(0, |d| d.indices);
    d3dcom::write_out_ptr(win32, out, buffer)
}

// ----- render target / swapchain ------------------------------------------

fn device_set_render_target(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let index = d3dcom::com_arg(win32, args, 0);
    let surface = d3dcom::com_arg(win32, args, 1);
    if index != 0 {
        return D3DERR_INVALIDCALL;
    }
    if surface != 0
        && win32
            .d3d9
            .objects
            .get(&surface)
            .map_or(true, |o| o.kind != ObjectKind::Surface)
    {
        return D3DERR_INVALIDCALL;
    }
    let Some(device) = win32.d3d9.devices.get_mut(&this) else {
        return D3DERR_INVALIDCALL;
    };
    if feed(device, gfx9::OP_SET_RENDER_TARGET, &[0]).is_err() {
        return D3DERR_INVALIDCALL;
    }
    device.render_target = surface;
    S_OK
}

fn device_get_render_target(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let index = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if index != 0 {
        return D3DERR_INVALIDCALL;
    }
    let target = win32.d3d9.devices.get(&this).map_or(0, |d| {
        if d.render_target != 0 {
            d.render_target
        } else {
            d.backbuffer
        }
    });
    d3dcom::write_out_ptr(win32, out, target)
}

fn swapchain_present(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let device = win32.d3d9.objects.get(&this).map_or(0, |o| o.peer);
    if device == 0 {
        return D3DERR_INVALIDCALL;
    }
    let Some(state) = win32.d3d9.devices.get_mut(&device) else {
        return D3DERR_INVALIDCALL;
    };
    match feed(state, gfx9::OP_PRESENT, &[]) {
        Ok(()) => S_OK,
        Err(_) => D3DERR_INVALIDCALL,
    }
}

fn swapchain_get_back_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let index = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let device = win32.d3d9.objects.get(&this).map_or(0, |o| o.peer);
    if index != 0 || device == 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return D3DERR_INVALIDCALL;
    }
    // Delegate to the device backbuffer surface (previously this
    // unconditionally returned D3DERR_NOTFOUND).
    let (surface, hr) = backbuffer_surface(win32, device);
    let _ = d3dcom::write_ptr(win32, out, surface);
    hr
}

fn swapchain_get_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d9.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let device = win32.d3d9.objects.get(&this).map_or(0, |o| o.peer);
    d3dcom::write_out_ptr(win32, out, device)
}

// ----- registration -------------------------------------------------------

/// Register the D3D9 COM surface (idempotent). `Win32::new` calls this.
pub fn register_d3d9_modules(win32: &mut Win32) {
    if win32.proc_address(D3D9_MODULE, DIRECT3D_CREATE9).is_some() {
        return;
    }
    let _ = export_address(win32, D3D9_MODULE, DIRECT3D_CREATE9, direct3d_create9);
    ensure_vtables(win32);
}

/// Every registered D3D9 COM thunk as `(address, module, name)`, so a session
/// can route guest calls through interface vtables.
#[must_use]
pub fn com_thunk_addresses(win32: &Win32) -> Vec<(u64, String, String)> {
    win32
        .d3d9
        .exports
        .iter()
        .map(|(name, address)| (*address, D3D9_MODULE.to_owned(), (*name).to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_win32(arch: GuestArch) -> Win32 {
        let mut win32 = Win32::new();
        win32.set_arch(arch);
        win32
    }

    fn slot_address(win32: &Win32, object: u64, slot: usize) -> u64 {
        let vtable = d3dcom::read_ptr(win32, object);
        d3dcom::read_ptr(win32, vtable + slot as u64 * d3dcom::ptr_size(win32))
    }

    fn create_direct3d(win32: &mut Win32) -> u64 {
        win32
            .dispatch(D3D9_MODULE, DIRECT3D_CREATE9, &[u64::from(D3D_SDK_VERSION)])
            .unwrap()
    }

    fn create_device(win32: &mut Win32, direct3d: u64) -> u64 {
        let params = win32.memory.allocate(64, Protect::ReadWrite).unwrap();
        win32.memory.write_u32(params, 320).unwrap();
        win32.memory.write_u32(params + 4, 240).unwrap();
        win32.memory.write_u32(params + 8, D3DFMT_X8R8G8B8).unwrap();
        win32.memory.write_u32(params + 12, 1).unwrap();
        win32.memory.write_u32(params + 24, 1).unwrap(); // D3DSWAPEFFECT_DISCARD
        let (_, windowed_at) = present_parameter_offsets(win32);
        win32.memory.write_u32(params + windowed_at, 1).unwrap();
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_device = slot_address(win32, direct3d, 16);
        let this = direct3d;
        let hr = win32
            .call_address(
                create_device,
                &[this, 0, 1, 0, 0x40, params, out],
            )
            .unwrap();
        assert_eq!(hr, S_OK);
        d3dcom::read_ptr(win32, out)
    }

    #[test]
    fn direct3d_create9_returns_com_object() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        assert_ne!(direct3d, 0);
        assert_eq!(w.d3d9.object_count(), 1);
        // GetAdapterCount through the vtable.
        let get_count = slot_address(&w, direct3d, 4);
        assert_eq!(w.call_address(get_count, &[direct3d]), Some(1));
        // Release.
        let release = slot_address(&w, direct3d, 2);
        assert_eq!(w.call_address(release, &[direct3d]), Some(0));
        assert_eq!(w.d3d9.object_count(), 0);
    }

    #[test]
    fn query_interface_round_trip() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let qi = slot_address(&w, direct3d, 0);
        let iid = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write(iid, &IID_IDIRECT3D9).unwrap();
        assert_eq!(
            w.call_address(qi, &[direct3d, iid, out]),
            Some(S_OK)
        );
        assert_eq!(d3dcom::read_ptr(&w, out), direct3d);
        let unknown = [0x5Au8; 16];
        w.memory.write(iid, &unknown).unwrap();
        assert_eq!(
            w.call_address(qi, &[direct3d, iid, out]),
            Some(E_NOINTERFACE)
        );
    }

    #[test]
    fn device_creation_and_present() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let device = create_device(&mut w, direct3d);
        assert_ne!(device, 0);
        // BeginScene / EndScene.
        let begin = slot_address(&w, device, 41);
        let end = slot_address(&w, device, 42);
        assert_eq!(w.call_address(begin, &[device]), Some(S_OK));
        assert_eq!(w.call_address(end, &[device]), Some(S_OK));
        // GetBackBuffer returns a surface.
        let back_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let get_back = slot_address(&w, device, 18);
        assert_eq!(
            w.call_address(get_back, &[device, 0, 0, 1, back_out]),
            Some(S_OK)
        );
        assert_ne!(d3dcom::read_ptr(&w, back_out), 0);
        // Present queues the translator's Present token.
        let present = slot_address(&w, device, 17);
        assert_eq!(w.call_address(present, &[device, 0, 0, 0, 0]), Some(S_OK));
        let commands = w.d3d9.take_commands();
        assert!(commands.contains(&D3DCommand::Present), "{commands:?}");
    }

    fn create_stream_buffer(win32: &mut Win32, device: u64, bytes: u32) -> u64 {
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot_address(win32, device, 26);
        let hr = win32
            .call_address(create, &[device, u64::from(bytes), 0, 0, 1, out, 0])
            .unwrap();
        assert_eq!(hr, S_OK);
        d3dcom::read_ptr(win32, out)
    }

    fn bind_stream(win32: &mut Win32, device: u64, buffer: u64, stride: u32) {
        let set = slot_address(win32, device, 101);
        assert_eq!(
            win32.call_address(set, &[device, 0, buffer, 0, u64::from(stride)]),
            Some(S_OK)
        );
    }

    fn set_fvf(win32: &mut Win32, device: u64, fvf: u32) {
        let set = slot_address(win32, device, 89);
        assert_eq!(win32.call_address(set, &[device, u64::from(fvf)]), Some(S_OK));
    }

    #[test]
    fn transformed_draw_reaches_translator() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let device = create_device(&mut w, direct3d);
        let stride = 20u32; // XYZRHW (4 floats) + diffuse
        let buffer = create_stream_buffer(&mut w, device, stride * 3);
        let lock_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let vb_lock = slot_address(&w, buffer, 11);
        assert_eq!(
            w.call_address(vb_lock, &[buffer, 0, 0, lock_out, 0]),
            Some(S_OK)
        );
        let data = d3dcom::read_ptr(&w, lock_out);
        for (i, (x, y)) in [(10.0f32, 10.0f32), (60.0, 10.0), (60.0, 60.0)]
            .iter()
            .enumerate()
        {
            let at = data + i as u64 * u64::from(stride);
            w.memory.write_u32(at, x.to_bits()).unwrap();
            w.memory.write_u32(at + 4, y.to_bits()).unwrap();
            w.memory.write_u32(at + 8, 0.5f32.to_bits()).unwrap(); // z
            w.memory.write_u32(at + 12, 1.0f32.to_bits()).unwrap(); // rhw
            w.memory.write_u32(at + 16, 0xFFFF_FFFF).unwrap(); // diffuse
        }
        let unlock = slot_address(&w, buffer, 12);
        assert_eq!(w.call_address(unlock, &[buffer]), Some(S_OK));
        bind_stream(&mut w, device, buffer, stride);
        set_fvf(&mut w, device, 0x004 | 0x040); // XYZRHW | DIFFUSE
        let draw = slot_address(&w, device, 81);
        assert_eq!(
            w.call_address(draw, &[device, 4, 0, 1]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d9.device_diagnostics(device)
        );
        let commands = w.d3d9.take_commands();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, D3DCommand::DrawTransformed { .. })),
            "{commands:?}"
        );
    }

    #[test]
    fn untransformed_indexed_draw_reaches_translator() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let device = create_device(&mut w, direct3d);
        let stride = 16u32; // XYZ + diffuse
        let buffer = create_stream_buffer(&mut w, device, stride * 4);
        let lock_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let vb_lock = slot_address(&w, buffer, 11);
        w.call_address(vb_lock, &[buffer, 0, 0, lock_out, 0]);
        let data = d3dcom::read_ptr(&w, lock_out);
        for i in 0..4u64 {
            let at = data + i * u64::from(stride);
            w.memory
                .write_u32(at, (i as f32 * 10.0).to_bits())
                .unwrap();
            w.memory.write_u32(at + 4, 0.0f32.to_bits()).unwrap();
            w.memory.write_u32(at + 8, 0.5f32.to_bits()).unwrap();
            w.memory.write_u32(at + 12, 0xFFFF_FFFF).unwrap();
        }
        bind_stream(&mut w, device, buffer, stride);
        set_fvf(&mut w, device, 0x002 | 0x040);
        // Index buffer with 6 u16 indices.
        let ib_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_ib = slot_address(&w, device, 27);
        w.call_address(
            create_ib,
            &[device, 12, 0, u64::from(D3DFMT_INDEX16), 1, ib_out, 0],
        );
        let ib = d3dcom::read_ptr(&w, ib_out);
        let ib_lock_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let ib_lock = slot_address(&w, ib, 11);
        w.call_address(ib_lock, &[ib, 0, 0, ib_lock_out, 0]);
        let ib_data = d3dcom::read_ptr(&w, ib_lock_out);
        for (i, index) in [0u16, 1, 2, 1, 3, 2].iter().enumerate() {
            w.memory
                .write_u16(ib_data + i as u64 * 2, *index)
                .unwrap();
        }
        let set_indices = slot_address(&w, device, 105);
        assert_eq!(
            w.call_address(set_indices, &[device, ib]),
            Some(S_OK)
        );
        let draw = slot_address(&w, device, 82);
        assert_eq!(
            w.call_address(draw, &[device, 4, 0, 0, 4, 0, 2]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d9.device_diagnostics(device)
        );
        let commands = w.d3d9.take_commands();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, D3DCommand::DrawTriangles { .. })),
            "{commands:?}"
        );
    }

    #[test]
    fn x86_vtable_entries_are_32_bit_and_thiscall_works() {
        let mut w = new_win32(GuestArch::X86);
        let direct3d = create_direct3d(&mut w);
        let vtable = d3dcom::read_ptr(&w, direct3d);
        let get_count_at = vtable + 4 * 4;
        let entry = u64::from(w.memory.read_u32(get_count_at).unwrap());
        assert_ne!(entry, 0);
        assert_eq!(
            entry,
            w.proc_address(D3D9_MODULE, "IDirect3D9_GetAdapterCount")
                .unwrap()
                & 0xFFFF_FFFF
        );
        // thiscall: `this` in ECX, no stack arguments.
        w.d3d9.set_x86_com_this(direct3d);
        assert_eq!(w.call_address(entry, &[]), Some(1));
        // CreateDevice on x86: this in ECX, six stack arguments.
        let params = w.memory.allocate(56, Protect::ReadWrite).unwrap();
        w.memory.write_u32(params, 320).unwrap();
        w.memory.write_u32(params + 4, 240).unwrap();
        w.memory.write_u32(params + 8, D3DFMT_X8R8G8B8).unwrap();
        w.memory.write_u32(params + 32, 1).unwrap(); // windowed (x86 offset)
        let out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        let create = w
            .proc_address(D3D9_MODULE, "IDirect3D9_CreateDevice")
            .unwrap();
        w.d3d9.set_x86_com_this(direct3d);
        assert_eq!(
            w.call_address(create, &[0, 1, 0, 0x40, params, out]),
            Some(S_OK)
        );
        assert_ne!(w.memory.read_u32(out).unwrap(), 0);
    }

    #[test]
    fn texture_lock_rect_round_trip() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let device = create_device(&mut w, direct3d);
        let tex_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot_address(&w, device, 23);
        assert_eq!(
            w.call_address(
                create,
                &[device, 8, 4, 1, 0, u64::from(D3DFMT_A8R8G8B8), 1, tex_out, 0]
            ),
            Some(S_OK)
        );
        let texture = d3dcom::read_ptr(&w, tex_out);
        assert_ne!(texture, 0);
        let locked = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        let lock = slot_address(&w, texture, 19);
        assert_eq!(
            w.call_address(lock, &[texture, 0, 0, locked, 0]),
            Some(S_OK)
        );
        let pitch = w.memory.read_u32(locked).unwrap();
        assert_eq!(pitch, 32);
        let bits = d3dcom::read_ptr(&w, locked + 8);
        assert_ne!(bits, 0);
        w.memory.write_u32(bits, 0x1234_5678).unwrap();
        assert_eq!(w.memory.read_u32(bits).unwrap(), 0x1234_5678);
        let desc = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        let get_desc = slot_address(&w, texture, 17);
        assert_eq!(
            w.call_address(get_desc, &[texture, 0, desc]),
            Some(S_OK)
        );
        assert_eq!(w.memory.read_u32(desc).unwrap(), D3DFMT_A8R8G8B8);
        assert_eq!(w.memory.read_u32(desc + 24).unwrap(), 8);
        assert_eq!(w.memory.read_u32(desc + 28).unwrap(), 4);
    }

    #[test]
    fn render_state_and_shader_objects() {
        let mut w = new_win32(GuestArch::X64);
        let direct3d = create_direct3d(&mut w);
        let device = create_device(&mut w, direct3d);
        let set_state = slot_address(&w, device, 57);
        assert_eq!(
            w.call_address(set_state, &[device, 1, 1]), // ZENABLE = TRUE
            Some(S_OK)
        );
        // Unsupported state is rejected loudly, not silently dropped.
        assert_eq!(
            w.call_address(set_state, &[device, 2, 2]), // FILLMODE = WIREFRAME
            Some(D3DERR_INVALIDCALL)
        );
        assert!(!w.d3d9.device_diagnostics(device).is_empty());

        // A D3D9 SM2 vertex shader token stream is accepted; a DXBC-less
        // wrong-stage blob is rejected.
        let code = w.memory.allocate(64, Protect::ReadWrite).unwrap();
        w.memory
            .write_u32(code, 0xFFFE_0200)
            .unwrap(); // vs_2_0
        w.memory.write_u32(code + 4, 0x0000_FFFF).unwrap(); // end token
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create = slot_address(&w, device, 91);
        assert_eq!(
            w.call_address(create, &[device, code, out]),
            Some(S_OK)
        );
        let shader = d3dcom::read_ptr(&w, out);
        assert_ne!(shader, 0);
        let set = slot_address(&w, device, 92);
        assert_eq!(
            w.call_address(set, &[device, shader]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d9.device_diagnostics(device)
        );
        // A pixel-shader token stream cannot be created as a vertex shader.
        let out2 = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(create, &[device, code, out2]),
            Some(S_OK)
        );
        w.memory.write_u32(code, 0xFFFF_0200).unwrap();
        assert_eq!(
            w.call_address(create, &[device, code, out2]),
            Some(D3DERR_INVALIDCALL)
        );
    }
}
