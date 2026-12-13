//! Guest-facing D3D12 device/COM surface and the shader-bytecode entry
//! points.
//!
//! `d3d12.dll` exports `D3D12CreateDevice`, `D3D12GetInterface` and
//! `D3D12SerializeRootSignature`; `d3dcompiler_47.dll` exports `D3DCompile`,
//! `D3DCompile2` and `D3DCreateBlob`. COM objects are guest pointers to guest
//! vtables of registered native export thunks, with pointer-sized entries
//! following the guest architecture (the [`crate::d3d9`] pattern).
//!
//! # D3D12
//!
//! `D3D12CreateDevice` returns an `ID3D12Device`; the device creates a command
//! queue, command allocator, graphics command list, root-signature object and
//! fence. The graphics command list records into the
//! [`nexarch_graphics::d3d12::D3d12Translator`]:
//! `ClearRenderTargetView`, `ResourceBarrier` (transition/UAV),
//! `OMSetRenderTargets`, `SetPipelineState` and `Close` translate real
//! tokens; the command queue's `ExecuteCommandLists` flushes a list through
//! the translator (`OP_PRESENT`, which closes and executes the recorded
//! list) and queues the resulting [`D3DCommand`]s for the session; the session
//! drains the queue after every API call (`NexArch::drain_d3d12_commands`).
//! `DrawInstanced`/`DrawIndexedInstanced` decode positions (float3 at
//! stream-0 offset 0) from the bound vertex buffer into `OP_DRAW_INDEXED`
//! tokens; full input-layout decoding from pipeline-state blobs is not
//! modelled, and triangle strips expand to sliding triples.
//! `D3D12SerializeRootSignature` fails honestly: the CPU translator has no
//! root-signature model (`OP_SET_ROOT_SIGNATURE` is an explicit unsupported
//! token), so it returns `E_FAIL` with a diagnostic blob and `last_error`.
//! `D3D12GetInterface` reports `CLASS_E_CLASSNOTAVAILABLE` for every class
//! (debug layers and SDK configuration interfaces are not modelled).
//!
//! # Shader bytecode
//!
//! The workspace has **no HLSL front end** (no compiler, lexer or
//! preprocessor for HLSL exists in any crate), so `D3DCompile`/`D3DCompile2`
//! return `E_FAIL`, set `last_error` to `ERROR_NOT_SUPPORTED`, write a null
//! code blob and (when requested) an `ID3DBlob` carrying the diagnostic
//! text. Precompiled DXBC blobs still flow through the D3D9 shader creation
//! path ([`crate::d3d9`]) and the DXBC translator in `nexarch_graphics`.
//!
//! # x86
//!
//! COM methods are `thiscall` on x86 (`this` in `ECX`, recorded by the
//! session in `set_x86_com_this`), the same convention [`crate::d3d9`]
//! implements. D3D12 is x64-only on real Windows; the x86 layout support here
//! keeps the COM tables pointer-width-correct.

use std::collections::BTreeMap;

use nexarch_common::{GuestArch, GuestMemory, Protect};
use nexarch_graphics::D3DCommand;
use nexarch_graphics::d3d12::{self as gfx12, D3d12Translator, ResourceState};

use crate::api::{NativeThunk, Win32};
use crate::d3dcom;

/// D3D12 module name.
pub const D3D12_MODULE: &str = "d3d12.dll";
/// Shader compiler module name.
pub const D3DCOMPILER_MODULE: &str = "d3dcompiler_47.dll";

const S_OK: u64 = d3dcom::S_OK;
const E_FAIL: u64 = d3dcom::E_FAIL;
const E_NOTIMPL: u64 = d3dcom::E_NOTIMPL;
const E_NOINTERFACE: u64 = d3dcom::E_NOINTERFACE;
const E_POINTER: u64 = d3dcom::E_POINTER;
const E_INVALIDARG: u64 = d3dcom::E_INVALIDARG;
const CLASS_E_CLASSNOTAVAILABLE: u64 = d3dcom::CLASS_E_CLASSNOTAVAILABLE;
/// `ERROR_NOT_SUPPORTED`.
const ERROR_NOT_SUPPORTED: u32 = 50;

const IID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
/// `IID_ID3D12Device` (`{189819F1-1DB6-4B57-BE54-1821339B85F7}`).
const IID_ID3D12DEVICE: [u8; 16] = [
    0xF1, 0x19, 0x98, 0x18, 0xB6, 0x1D, 0x57, 0x4B, 0xBE, 0x54, 0x18, 0x21, 0x33, 0x9B, 0x85, 0xF7,
];
/// `IID_ID3D12CommandQueue` (`{0EC870A6-5D7E-4C22-8CFC-5BAAE07616ED}`).
const IID_ID3D12COMMANDQUEUE: [u8; 16] = [
    0xA6, 0x70, 0xC8, 0x0E, 0x7E, 0x5D, 0x22, 0x4C, 0x8C, 0xFC, 0x5B, 0xAA, 0xE0, 0x76, 0x16, 0xED,
];
/// `IID_ID3D12GraphicsCommandList` (`{5B160D0F-AC1B-4185-8BA8-B3AE42A5A455}`).
const IID_ID3D12GRAPHICSCOMMANDLIST: [u8; 16] = [
    0x0F, 0x0D, 0x16, 0x5B, 0x1B, 0xAC, 0x85, 0x41, 0x8B, 0xA8, 0xB3, 0xAE, 0x42, 0xA5, 0xA4, 0x55,
];
/// `IID_ID3D12CommandAllocator` (`{6102DEE4-AF59-4B09-B999-B44D73F09B24}`).
const IID_ID3D12COMMANDALLOCATOR: [u8; 16] = [
    0xE4, 0xDE, 0x02, 0x61, 0x59, 0xAF, 0x09, 0x4B, 0xB9, 0x99, 0xB4, 0x4D, 0x73, 0xF0, 0x9B, 0x24,
];
/// `IID_ID3D12Fence` (`{0A753DCF-C4D8-4B91-ADF6-BE5A60D95A76}`).
const IID_ID3D12FENCE: [u8; 16] = [
    0xCF, 0x3D, 0x75, 0x0A, 0xD8, 0xC4, 0x91, 0x4B, 0xAD, 0xF6, 0xBE, 0x5A, 0x60, 0xD9, 0x5A, 0x76,
];
/// `IID_ID3DBlob` (`{8BA5FB08-5195-40e2-AC58-0D989C3A0102}`).
const IID_ID3DBLOB: [u8; 16] = [
    0x08, 0xFB, 0xA5, 0x8B, 0x95, 0x51, 0xE2, 0x40, 0xAC, 0x58, 0x0D, 0x98, 0x9C, 0x3A, 0x01, 0x02,
];

/// `D3D12_COMMAND_LIST_TYPE_DIRECT`.
const D3D12_COMMAND_LIST_TYPE_DIRECT: u32 = 0;

/// Interface kind of a D3D12 COM object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    /// `ID3D12Device`.
    Device,
    /// `ID3D12CommandQueue`.
    CommandQueue,
    /// `ID3D12CommandAllocator`.
    CommandAllocator,
    /// `ID3D12GraphicsCommandList`.
    GraphicsCommandList,
    /// `ID3D12Fence`.
    Fence,
    /// `ID3D12RootSignature` and other device children.
    Child,
    /// `ID3DBlob`.
    Blob,
}

#[derive(Clone, Copy, Debug)]
struct ComObject {
    kind: ObjectKind,
    refs: u32,
    /// Owning device (children) or paired object.
    peer: u64,
    /// Guest payload address (blob bytes / root signature blob).
    data: u64,
    size: u32,
    /// Fence completed value or pipeline material key.
    value: u64,
}

impl ComObject {
    fn new(kind: ObjectKind) -> Self {
        Self {
            kind,
            refs: 1,
            peer: 0,
            data: 0,
            size: 0,
            value: 0,
        }
    }
}

/// Vtable addresses for one guest architecture.
#[derive(Clone, Copy, Debug, Default)]
struct Vtables {
    arch: Option<GuestArch>,
    device: u64,
    queue: u64,
    allocator: u64,
    command_list: u64,
    child: u64,
    blob: u64,
}

/// Per-command-list input-assembler state for draw recording.
#[derive(Clone, Debug, Default)]
struct IaState {
    /// Vertex buffers by slot: (guest address, stride in bytes).
    vertex_buffers: Vec<(u64, u32)>,
    /// Index buffer: (guest address, DXGI_FORMAT).
    index_buffer: Option<(u64, u32)>,
    /// `D3D_PRIMITIVE_TOPOLOGY` (0 = unset, treated as triangle list).
    topology: u32,
}

/// D3D12 COM objects, per-command-list translators and guest vtables.
#[derive(Debug, Default)]
pub struct D3d12 {
    objects: BTreeMap<u64, ComObject>,
    command_lists: BTreeMap<u64, D3d12Translator>,
    list_ia: BTreeMap<u64, IaState>,
    vtables: Vtables,
    exports: BTreeMap<&'static str, (u64, &'static str)>,
    commands: Vec<D3DCommand>,
    x86_com_this: u64,
    diagnostics: Vec<String>,
}

impl D3d12 {
    /// Create empty D3D12 state.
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

    /// Recorded diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Drain the translated command queue.
    pub fn take_commands(&mut self) -> Vec<D3DCommand> {
        std::mem::take(&mut self.commands)
    }

    /// Queued translated commands (not drained).
    #[must_use]
    pub fn commands(&self) -> &[D3DCommand] {
        &self.commands
    }

    /// Vtable address of a COM object.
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
        ObjectKind::Device => Some(IID_ID3D12DEVICE),
        ObjectKind::CommandQueue => Some(IID_ID3D12COMMANDQUEUE),
        ObjectKind::CommandAllocator => Some(IID_ID3D12COMMANDALLOCATOR),
        ObjectKind::GraphicsCommandList => Some(IID_ID3D12GRAPHICSCOMMANDLIST),
        ObjectKind::Fence => Some(IID_ID3D12FENCE),
        ObjectKind::Child => None,
        ObjectKind::Blob => Some(IID_ID3DBLOB),
    }
}

// ----- vtable method tables ------------------------------------------------

type Method = (usize, &'static str, NativeThunk, u32);

const DEVICE_METHODS: &[Method] = &[
    (0, "D3D12Device_QueryInterface", com_query_interface, 2),
    (1, "D3D12Device_AddRef", com_add_ref, 0),
    (2, "D3D12Device_Release", com_release, 0),
    (7, "D3D12Device_GetNodeCount", device_get_node_count, 0),
    (8, "D3D12Device_CreateCommandQueue", device_create_command_queue, 3),
    (9, "D3D12Device_CreateCommandAllocator", device_create_command_allocator, 3),
    (12, "D3D12Device_CreateCommandList", device_create_command_list, 6),
    (13, "D3D12Device_CheckFeatureSupport", device_check_feature_support, 3),
    (16, "D3D12Device_CreateRootSignature", device_create_root_signature, 5),
    (36, "D3D12Device_CreateFence", device_create_fence, 5),
    (37, "D3D12Device_GetDeviceRemovedReason", device_get_removed_reason, 0),
];

const QUEUE_METHODS: &[Method] = &[
    (0, "D3D12Queue_QueryInterface", com_query_interface, 2),
    (1, "D3D12Queue_AddRef", com_add_ref, 0),
    (2, "D3D12Queue_Release", com_release, 0),
    (7, "D3D12Queue_GetDevice", object_get_device, 1),
    (10, "D3D12Queue_ExecuteCommandLists", queue_execute_command_lists, 2),
    (11, "D3D12Queue_SetMarker", queue_marker, 3),
    (12, "D3D12Queue_BeginEvent", queue_marker, 3),
    (13, "D3D12Queue_EndEvent", queue_noop, 0),
    (14, "D3D12Queue_Signal", queue_signal_wait, 3),
    (15, "D3D12Queue_Wait", queue_signal_wait, 3),
    (16, "D3D12Queue_GetTimestampFrequency", queue_get_timestamp_frequency, 1),
];

const ALLOCATOR_METHODS: &[Method] = &[
    (0, "D3D12Allocator_QueryInterface", com_query_interface, 2),
    (1, "D3D12Allocator_AddRef", com_add_ref, 0),
    (2, "D3D12Allocator_Release", com_release, 0),
    (7, "D3D12Allocator_GetDevice", object_get_device, 1),
    (8, "D3D12Allocator_Reset", allocator_reset, 0),
];

const COMMAND_LIST_METHODS: &[Method] = &[
    (0, "D3D12CommandList_QueryInterface", com_query_interface, 2),
    (1, "D3D12CommandList_AddRef", com_add_ref, 0),
    (2, "D3D12CommandList_Release", com_release, 0),
    (7, "D3D12CommandList_GetDevice", object_get_device, 1),
    (8, "D3D12CommandList_GetType", command_list_get_type, 0),
    (9, "D3D12CommandList_Close", command_list_close, 0),
    (10, "D3D12CommandList_Reset", command_list_reset, 2),
    (11, "D3D12CommandList_ClearState", command_list_clear_state, 1),
    (24, "D3D12CommandList_OMSetStencilRef", command_list_noop, 1),
    (25, "D3D12CommandList_SetPipelineState", command_list_set_pipeline_state, 1),
    (26, "D3D12CommandList_ResourceBarrier", command_list_resource_barrier, 2),
    (28, "D3D12CommandList_SetDescriptorHeaps", command_list_noop, 2),
    (30, "D3D12CommandList_SetGraphicsRootSignature", command_list_noop, 1),
    (34, "D3D12CommandList_SetGraphicsRoot32BitConstant", command_list_noop, 3),
    (38, "D3D12CommandList_SetGraphicsRootConstantBufferView", command_list_noop, 2),
    (40, "D3D12CommandList_SetGraphicsRootShaderResourceView", command_list_noop, 2),
    (42, "D3D12CommandList_SetGraphicsRootUnorderedAccessView", command_list_noop, 2),
    (43, "D3D12CommandList_IASetIndexBuffer", command_list_ia_set_index_buffer, 1),
    (44, "D3D12CommandList_IASetVertexBuffers", command_list_ia_set_vertex_buffers, 3),
    (45, "D3D12CommandList_SOSetTargets", command_list_noop, 3),
    (46, "D3D12CommandList_OMSetRenderTargets", command_list_om_set_render_targets, 4),
    (48, "D3D12CommandList_ClearRenderTargetView", command_list_clear_rtv, 4),
    (57, "D3D12CommandList_BeginEvent", command_list_marker, 3),
    (58, "D3D12CommandList_EndEvent", command_list_noop, 0),
    (59, "D3D12CommandList_ExecuteIndirect", command_list_noop, 6),
    (52, "D3D12CommandList_DrawInstanced", command_list_draw_instanced, 4),
    (53, "D3D12CommandList_DrawIndexedInstanced", command_list_draw_indexed_instanced, 5),
    (60, "D3D12CommandList_IASetPrimitiveTopology", command_list_ia_set_primitive_topology, 1),
];

const CHILD_METHODS: &[Method] = &[
    (0, "D3D12Child_QueryInterface", com_query_interface, 2),
    (1, "D3D12Child_AddRef", com_add_ref, 0),
    (2, "D3D12Child_Release", com_release, 0),
    (3, "D3D12Child_GetPrivateData", child_get_private_data, 3),
    (4, "D3D12Child_SetPrivateData", child_set_private_data, 4),
    (5, "D3D12Child_SetPrivateDataInterface", child_set_private_data, 3),
    (6, "D3D12Child_SetName", child_set_name, 1),
    (7, "D3D12Child_GetDevice", object_get_device, 1),
    // ID3D12Fence methods (only fence objects expose them; other children
    // share this vtable and return a benign default).
    (8, "D3D12Child_GetCompletedValue", child_get_completed_value, 0),
    (9, "D3D12Child_SetEventOnCompletion", child_set_event_on_completion, 3),
    (10, "D3D12Child_Signal", child_signal, 3),
];

const BLOB_METHODS: &[Method] = &[
    (0, "ID3DBlob_QueryInterface", com_query_interface, 2),
    (1, "ID3DBlob_AddRef", com_add_ref, 0),
    (2, "ID3DBlob_Release", com_release, 0),
    (3, "ID3DBlob_GetBufferPointer", blob_get_buffer_pointer, 0),
    (4, "ID3DBlob_GetBufferSize", blob_get_buffer_size, 0),
];

fn all_methods() -> impl Iterator<Item = &'static Method> {
    DEVICE_METHODS
        .iter()
        .chain(QUEUE_METHODS)
        .chain(ALLOCATOR_METHODS)
        .chain(COMMAND_LIST_METHODS)
        .chain(CHILD_METHODS)
        .chain(BLOB_METHODS)
}

/// Stack argument bytes an x86 stdcall/thiscall callee pops for `name`
/// (covers both `d3d12.dll` and `d3dcompiler_47.dll` exports).
#[must_use]
pub fn x86_stdcall_arg_bytes(name: &str) -> Option<u64> {
    match name {
        "d3d12createdevice" => return Some(16),
        "d3d12getinterface" => return Some(12),
        "d3d12serializerootsignature" => return Some(16),
        "d3dcompile" => return Some(44),
        "d3dcompile2" => return Some(56),
        "d3dcreateblob" => return Some(8),
        _ => {}
    }
    all_methods()
        .find(|(_, method, _, _)| method.eq_ignore_ascii_case(name))
        .map(|(_, _, _, words)| u64::from(*words) * 4)
}

// ----- guest pointer helpers ----------------------------------------------

fn export_address(
    win32: &mut Win32,
    module: &'static str,
    name: &'static str,
    thunk: NativeThunk,
) -> u64 {
    if let Some((address, _)) = win32.d3d12.exports.get(name) {
        return *address;
    }
    let address = win32
        .register_native_export(module, name, thunk)
        .unwrap_or(0);
    win32.d3d12.exports.insert(name, (address, module));
    address
}

fn build_vtable(
    win32: &mut Win32,
    module: &'static str,
    slots: usize,
    methods: &[Method],
) -> u64 {
    let pointer = d3dcom::ptr_size(win32);
    let stub = export_address(win32, module, "D3D12ComStub", com_stub);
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

fn ensure_vtables(win32: &mut Win32) {
    let arch = win32.arch();
    if win32.d3d12.vtables.arch == Some(arch) {
        return;
    }
    let device = build_vtable(win32, D3D12_MODULE, 64, DEVICE_METHODS);
    let queue = build_vtable(win32, D3D12_MODULE, 20, QUEUE_METHODS);
    let allocator = build_vtable(win32, D3D12_MODULE, 10, ALLOCATOR_METHODS);
    let command_list = build_vtable(win32, D3D12_MODULE, 64, COMMAND_LIST_METHODS);
    let child = build_vtable(win32, D3D12_MODULE, 12, CHILD_METHODS);
    let blob = build_vtable(win32, D3DCOMPILER_MODULE, 5, BLOB_METHODS);
    win32.d3d12.vtables = Vtables {
        arch: Some(arch),
        device,
        queue,
        allocator,
        command_list,
        child,
        blob,
    };
}

fn create_object(win32: &mut Win32, kind: ObjectKind) -> u64 {
    ensure_vtables(win32);
    let vtable = match kind {
        ObjectKind::Device => win32.d3d12.vtables.device,
        ObjectKind::CommandQueue => win32.d3d12.vtables.queue,
        ObjectKind::CommandAllocator => win32.d3d12.vtables.allocator,
        ObjectKind::GraphicsCommandList => win32.d3d12.vtables.command_list,
        ObjectKind::Fence | ObjectKind::Child => win32.d3d12.vtables.child,
        ObjectKind::Blob => win32.d3d12.vtables.blob,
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
        .d3d12
        .objects
        .insert(object, ComObject::new(kind));
    if kind == ObjectKind::GraphicsCommandList {
        win32
            .d3d12
            .command_lists
            .insert(object, D3d12Translator::new());
    }
    object
}

/// Create an `ID3DBlob` over a copy of `bytes`.
fn create_blob(win32: &mut Win32, bytes: &[u8]) -> u64 {
    let data = win32
        .memory
        .allocate(bytes.len().max(1) as u64, Protect::ReadWrite)
        .unwrap_or(0);
    if data == 0 {
        return 0;
    }
    let _ = win32.memory.write(data, bytes);
    let object = create_object(win32, ObjectKind::Blob);
    if object == 0 {
        return 0;
    }
    if let Some(entry) = win32.d3d12.objects.get_mut(&object) {
        entry.data = data;
        entry.size = bytes.len() as u32;
    }
    object
}

// ----- generic COM thunks --------------------------------------------------

fn com_query_interface(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let iid_ptr = d3dcom::com_arg(win32, args, 0);
    let out = d3dcom::com_arg(win32, args, 1);
    if out != 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
    }
    let Some(object) = win32.d3d12.objects.get(&this) else {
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
        if let Some(object) = win32.d3d12.objects.get_mut(&this) {
            object.refs = object.refs.saturating_add(1);
        }
        S_OK
    } else {
        E_NOINTERFACE
    }
}

fn com_add_ref(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    match win32.d3d12.objects.get_mut(&this) {
        Some(object) => {
            object.refs = object.refs.saturating_add(1);
            u64::from(object.refs)
        }
        None => 0,
    }
}

fn com_release(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let mut remove = false;
    let refs = match win32.d3d12.objects.get_mut(&this) {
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
        // Free guest payload + object shell and drop IA state
        // (HIGH-4): map removal alone leaked all three.
        let data = win32
            .d3d12
            .objects
            .remove(&this)
            .map_or(0, |object| object.data);
        win32.d3d12.command_lists.remove(&this);
        win32.d3d12.list_ia.remove(&this);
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

fn object_get_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    let peer = win32.d3d12.objects.get(&this).map_or(0, |o| o.peer);
    d3dcom::write_out_ptr(win32, out, peer)
}

// ----- ID3D12Device -------------------------------------------------------

fn d3d12_create_device(win32: &mut Win32, args: &[u64]) -> u64 {
    let _adapter = d3dcom::plain_arg(args, 0);
    let min_feature_level = d3dcom::plain_arg(args, 1) as u32 & 0xFFFF;
    let iid_ptr = d3dcom::plain_arg(args, 2);
    let out = d3dcom::plain_arg(args, 3);
    if out == 0 {
        return E_POINTER;
    }
    // D3D_FEATURE_LEVEL_11_0 = 0xb000 is the highest level modelled.
    if min_feature_level > 0xb000 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return E_INVALIDARG;
    }
    if iid_ptr != 0 {
        let mut iid = [0u8; 16];
        if win32.memory.read(iid_ptr, &mut iid).is_ok()
            && iid != IID_IUNKNOWN
            && iid != IID_ID3D12DEVICE
        {
            let _ = d3dcom::write_ptr(win32, out, 0);
            return E_NOINTERFACE;
        }
    }
    let device = create_object(win32, ObjectKind::Device);
    if device == 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
        return d3dcom::E_OUTOFMEMORY;
    }
    let _ = d3dcom::write_ptr(win32, out, device);
    S_OK
}

fn d3d12_get_interface(win32: &mut Win32, args: &[u64]) {
    let out = d3dcom::plain_arg(args, 2);
    if out != 0 {
        let _ = d3dcom::write_ptr(win32, out, 0);
    }
    win32.d3d12.record_diagnostic(
        "D3D12GetInterface: no D3D12 interface class is modelled (debug layers / SDK configuration are unavailable)"
            .to_owned(),
    );
}

fn d3d12_get_interface_thunk(win32: &mut Win32, args: &[u64]) -> u64 {
    d3d12_get_interface(win32, args);
    CLASS_E_CLASSNOTAVAILABLE
}

fn device_get_node_count(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    1
}

fn device_create_command_queue(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let queue = create_object(win32, ObjectKind::CommandQueue);
    if queue == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d12.objects.get_mut(&queue) {
        object.peer = this;
    }
    let _ = d3dcom::write_ptr(win32, out, queue);
    S_OK
}

fn device_create_command_allocator(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 2);
    if out == 0 {
        return E_POINTER;
    }
    let allocator = create_object(win32, ObjectKind::CommandAllocator);
    if allocator == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d12.objects.get_mut(&allocator) {
        object.peer = this;
    }
    let _ = d3dcom::write_ptr(win32, out, allocator);
    S_OK
}

fn device_create_command_list(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 5);
    if out == 0 {
        return E_POINTER;
    }
    let list = create_object(win32, ObjectKind::GraphicsCommandList);
    if list == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d12.objects.get_mut(&list) {
        object.peer = this;
    }
    let _ = d3dcom::write_ptr(win32, out, list);
    S_OK
}

fn device_check_feature_support(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let feature = d3dcom::com_arg(win32, args, 0) as u32;
    let data = d3dcom::com_arg(win32, args, 1);
    let size = d3dcom::com_arg(win32, args, 2);
    if data == 0 {
        return E_INVALIDARG;
    }
    match feature {
        // D3D12_FEATURE_FEATURE_LEVELS: MaxSupportedFeatureLevel is the
        // third member (after the count and requested-levels pointer).
        4 => {
            let at = if win32.arch() == GuestArch::X64 { 16 } else { 8 };
            if size < at + 4 {
                return E_INVALIDARG;
            }
            let _ = win32.memory.write_u32(data + at, 0xb000); // FL_11_0
            S_OK
        }
        // D3D12_FEATURE_SHADER_MODEL: HighestShaderModel.
        9 => {
            if size < 4 {
                return E_INVALIDARG;
            }
            let _ = win32.memory.write_u32(data, 0x50); // SM 5.0
            S_OK
        }
        // D3D12_FEATURE_D3D12_OPTIONS and friends: report the zero tier
        // honestly by clearing the caller's struct.
        10 => {
            let mut zeros = vec![0u8; size.min(0x1000) as usize];
            let _ = win32.memory.write(data, &mut zeros);
            S_OK
        }
        _ => {
            win32.d3d12.record_diagnostic(format!(
                "D3D12 CheckFeatureSupport: feature {feature} is not modelled"
            ));
            E_INVALIDARG
        }
    }
}

fn device_create_root_signature(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let blob = d3dcom::com_arg(win32, args, 1);
    let size = d3dcom::com_arg(win32, args, 2) as u32;
    let out = d3dcom::com_arg(win32, args, 4);
    if out == 0 {
        return E_POINTER;
    }
    let object = create_object(win32, ObjectKind::Child);
    if object == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(entry) = win32.d3d12.objects.get_mut(&object) {
        entry.peer = this;
        entry.data = blob;
        entry.size = size;
    }
    let _ = d3dcom::write_ptr(win32, out, object);
    S_OK
}

fn device_create_fence(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    // UINT64 InitialValue occupies two x86 stack words, one x64 register.
    let initial = d3dcom::com_arg(win32, args, 0);
    let riid = d3dcom::com_arg(win32, args, 2);
    let out = d3dcom::com_arg(win32, args, 3);
    if out == 0 {
        return E_POINTER;
    }
    if riid != 0 {
        let mut iid = [0u8; 16];
        if win32.memory.read(riid, &mut iid).is_ok()
            && iid != IID_IUNKNOWN
            && iid != IID_ID3D12FENCE
        {
            let _ = d3dcom::write_ptr(win32, out, 0);
            return E_NOINTERFACE;
        }
    }
    let fence = create_object(win32, ObjectKind::Fence);
    if fence == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    if let Some(object) = win32.d3d12.objects.get_mut(&fence) {
        object.peer = this;
        object.value = initial;
    }
    let _ = d3dcom::write_ptr(win32, out, fence);
    S_OK
}

fn device_get_removed_reason(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

// ----- child object methods ----------------------------------------------

fn child_get_private_data(_win32: &mut Win32, _args: &[u64]) -> u64 {
    E_NOTIMPL
}

fn child_set_private_data(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn child_set_name(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn child_get_completed_value(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    win32.d3d12.objects.get(&this).map_or(0, |o| o.value)
}

fn child_set_event_on_completion(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn child_signal(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let value = d3dcom::com_arg(win32, args, 0);
    if let Some(object) = win32.d3d12.objects.get_mut(&this) {
        object.value = value;
    }
    S_OK
}

// ----- queue / allocator --------------------------------------------------

fn queue_execute_command_lists(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let count = d3dcom::com_arg(win32, args, 0).min(64);
    let lists = d3dcom::com_arg(win32, args, 1);
    let mut queued: Vec<D3DCommand> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for i in 0..count {
        let list = if lists != 0 {
            d3dcom::read_ptr(win32, lists + i * d3dcom::ptr_size(win32))
        } else {
            0
        };
        let Some(translator) = win32.d3d12.command_lists.get_mut(&list) else {
            continue;
        };
        // OP_PRESENT closes and executes the recorded list, flushing it.
        match translator.translate(gfx12::OP_PRESENT, &[]) {
            Ok(Some(command)) => queued.push(command),
            Ok(None) => {}
            Err(error) => errors.push(format!("D3D12 ExecuteCommandLists: {error}")),
        }
    }
    win32.d3d12.commands.extend(queued);
    for error in errors {
        win32.d3d12.record_diagnostic(error);
    }
    S_OK
}

fn queue_marker(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn queue_noop(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d12.x86_com_this);
    S_OK
}

fn queue_signal_wait(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    // Fences are inert: the CPU translator runs the recorded list
    // synchronously in ExecuteCommandLists, so Signal/Wait have nothing to
    // order.
    S_OK
}

fn queue_get_timestamp_frequency(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let out = d3dcom::com_arg(win32, args, 0);
    if out == 0 {
        return E_POINTER;
    }
    let _ = win32.memory.write_u64(out, 1_000_000);
    S_OK
}

fn allocator_reset(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d12.x86_com_this);
    S_OK
}

// ----- graphics command list ---------------------------------------------

fn command_list_get_type(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d12.x86_com_this);
    u64::from(D3D12_COMMAND_LIST_TYPE_DIRECT)
}

fn translate_list_token(win32: &mut Win32, this: u64, op: u32, words: &[u32]) -> u64 {
    let mut queued: Vec<D3DCommand> = Vec::new();
    let mut error: Option<String> = None;
    let result = match win32.d3d12.command_lists.get_mut(&this) {
        Some(translator) => match translator.translate(op, words) {
            Ok(Some(command)) => {
                queued.push(command);
                S_OK
            }
            Ok(None) => S_OK,
            Err(err) => {
                error = Some(format!("D3D12 command list token {op:#06x}: {err}"));
                E_FAIL
            }
        },
        None => E_INVALIDARG,
    };
    win32.d3d12.commands.extend(queued);
    if let Some(message) = error {
        win32.d3d12.record_diagnostic(message);
    }
    result
}

fn command_list_close(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    // Closing an empty list is valid in D3D12; nothing to seal.
    if win32
        .d3d12
        .command_lists
        .get(&this)
        .is_some_and(|translator| translator.current_list_state().is_none())
    {
        return S_OK;
    }
    translate_list_token(win32, this, gfx12::OP_CLOSE_LIST, &[])
}

/// Decode one vertex position (float3 at offset 0 of the stride) into the
/// translator's 6-word vertex record (position xyz, uv 0, white colour).
fn decode_d3d12_position(win32: &Win32, location: u64, stride: u32, vertex: u32) -> [u32; 6] {
    let stride = u64::from(if stride == 0 { 16 } else { stride });
    let at = location + u64::from(vertex) * stride;
    let read = |off: u64| d3dcom::read_f32(win32, at + off).unwrap_or(0.0).to_bits();
    [read(0), read(4), read(8), 0, 0, u32::MAX]
}

fn emit_d3d12_draw(
    win32: &mut Win32,
    this: u64,
    indices: &[u32],
    decoded: &[[u32; 6]],
) {
    let mut words = vec![
        decoded.len() as u32,
        0, // material (pipeline-state material applied by the translator)
        0,
        0, // texture handle words
        indices.len() as u32,
    ];
    for vertex in decoded {
        words.extend_from_slice(vertex);
    }
    words.extend_from_slice(indices);
    let _ = translate_list_token(win32, this, gfx12::OP_DRAW_INDEXED, &words);
}

/// `IASetVertexBuffers(StartSlot, NumViews, pViews)`.
fn command_list_ia_set_vertex_buffers(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let start = d3dcom::com_arg(win32, args, 0) as usize;
    let count = d3dcom::com_arg(win32, args, 1).min(16) as usize;
    let views = d3dcom::com_arg(win32, args, 2);
    // Guest start slot is uncapped input to a Vec resize below
    // (HIGH-1): IA stages bind a handful of vertex buffers; drop
    // absurd starts instead of allocating gigabytes.
    if views == 0 || start > 1024 {
        return S_OK;
    }
    let ptr_size = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
    let record = if win32.arch() == GuestArch::X64 { 24u64 } else { 12 };
    let mut views_data = Vec::with_capacity(count);
    for i in 0..count {
        let at = views + i as u64 * record;
        let location = d3dcom::read_ptr(win32, at);
        let stride = win32.memory.read_u32(at + 2 * ptr_size).unwrap_or(0);
        views_data.push((location, stride));
    }
    let ia = win32.d3d12.list_ia.entry(this).or_default();
    if ia.vertex_buffers.len() < start + count {
        ia.vertex_buffers.resize(start + count, (0, 0));
    }
    for (i, entry) in views_data.into_iter().enumerate() {
        ia.vertex_buffers[start + i] = entry;
    }
    S_OK
}

/// `IASetIndexBuffer(pView)`.
fn command_list_ia_set_index_buffer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let view = d3dcom::com_arg(win32, args, 0);
    let computed = if view == 0 {
        None
    } else {
        let ptr_size = if win32.arch() == GuestArch::X64 { 8u64 } else { 4 };
        Some((
            d3dcom::read_ptr(win32, view),
            win32.memory.read_u32(view + 2 * ptr_size).unwrap_or(0),
        ))
    };
    win32.d3d12.list_ia.entry(this).or_default().index_buffer = computed;
    S_OK
}

/// `IASetPrimitiveTopology(PrimitiveTopology)`.
fn command_list_ia_set_primitive_topology(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let topology = d3dcom::com_arg(win32, args, 0) as u32;
    win32.d3d12.list_ia.entry(this).or_default().topology = topology;
    S_OK
}

fn d3d12_draw_supported(topology: u32) -> bool {
    // 0 = unset (assume triangle list), 3 = triangle list in
    // D3D_PRIMITIVE_TOPOLOGY (POINTLIST=1, LINELIST=3... use the D3D11
    // numbering the translator is built around: 4 = TRIANGLELIST,
    // 5 = TRIANGLESTRIP) — accept unset/list/strip only.
    matches!(topology, 0 | 4 | 5)
}

/// `DrawInstanced(VertexCountPerInstance, InstanceCount, StartVertexLocation, StartInstanceLocation)`:
/// instance counts are recorded once (identical instances rasterize to
/// the same pixels in this model).
fn command_list_draw_instanced(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let vertex_count = d3dcom::com_arg(win32, args, 0) as usize;
    let start = d3dcom::com_arg(win32, args, 2) as u32;
    let Some(ia) = win32.d3d12.list_ia.get(&this).cloned() else {
        return S_OK;
    };
    if !d3d12_draw_supported(ia.topology) {
        return S_OK;
    }
    let Some(&(location, stride)) = ia.vertex_buffers.first() else {
        return S_OK;
    };
    if location == 0 {
        return S_OK;
    }
    // Validate BEFORE building the full index vector (HIGH-1): the
    // post-build 4096 cap was unreachable protection — a guest
    // vertex_count of ~4B allocated the whole Vec first.
    if start as usize + vertex_count > 4096 {
        return S_OK;
    }
    let indices: Vec<u32> = if ia.topology == 5 {
        // Triangle strip → sliding triples (winding flips ignored).
        let mut idx = Vec::new();
        for i in 0..vertex_count.saturating_sub(2) {
            idx.extend([start + i as u32, start + i as u32 + 1, start + i as u32 + 2]);
        }
        idx
    } else {
        let count = vertex_count / 3 * 3;
        (0..count as u32).map(|i| start + i).collect()
    };
    let vertex_total = indices.iter().max().map_or(0, |m| *m as usize + 1);
    if !(3..=4096).contains(&vertex_total) {
        return S_OK;
    }
    let decoded: Vec<[u32; 6]> = (0..vertex_total as u32)
        .map(|v| decode_d3d12_position(win32, location, stride, v))
        .collect();
    emit_d3d12_draw(win32, this, &indices, &decoded);
    S_OK
}

/// `DrawIndexedInstanced(IndexCountPerInstance, InstanceCount, StartIndexLocation, BaseVertexLocation, StartInstanceLocation)`.
fn command_list_draw_indexed_instanced(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let index_count = d3dcom::com_arg(win32, args, 0) as usize;
    let start_index = d3dcom::com_arg(win32, args, 2) as u32;
    let base_vertex = d3dcom::com_arg(win32, args, 3) as u32 as i32;
    let Some(ia) = win32.d3d12.list_ia.get(&this).cloned() else {
        return S_OK;
    };
    if !d3d12_draw_supported(ia.topology) {
        return S_OK;
    }
    let Some(&(location, stride)) = ia.vertex_buffers.first() else {
        return S_OK;
    };
    let Some((index_location, index_format)) = ia.index_buffer else {
        return S_OK;
    };
    if location == 0 || index_location == 0 {
        return S_OK;
    }
    let index_stride: u64 = if index_format == 57 { 2 } else { 4 }; // R16_UINT else R32_UINT
    let mut indices = Vec::new();
    for i in 0..index_count {
        let at = index_location + u64::from(start_index) * index_stride + i as u64 * index_stride;
        let raw = if index_stride == 4 {
            u64::from(win32.memory.read_u32(at).unwrap_or(0))
        } else {
            u64::from(win32.memory.read_u16(at).unwrap_or(0))
        };
        let vertex = raw as i64 + i64::from(base_vertex);
        if (0..4096).contains(&vertex) {
            indices.push(vertex as u32);
        }
    }
    indices.truncate(indices.len() / 3 * 3);
    if indices.is_empty() {
        return S_OK;
    }
    let vertex_total = indices.iter().max().map_or(0, |m| *m as usize + 1);
    if !(3..=4096).contains(&vertex_total) {
        return S_OK;
    }
    let decoded: Vec<[u32; 6]> = (0..vertex_total as u32)
        .map(|v| decode_d3d12_position(win32, location, stride, v))
        .collect();
    emit_d3d12_draw(win32, this, &indices, &decoded);
    S_OK
}

fn command_list_reset(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    if let Some(translator) = win32.d3d12.command_lists.get_mut(&this) {
        *translator = D3d12Translator::new();
        win32.d3d12.list_ia.remove(&this);
        S_OK
    } else {
        E_INVALIDARG
    }
}

fn command_list_clear_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn command_list_noop(win32: &mut Win32, _args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, _args, win32.d3d12.x86_com_this);
    S_OK
}

fn command_list_marker(win32: &mut Win32, args: &[u64]) -> u64 {
    let _this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    S_OK
}

fn command_list_set_pipeline_state(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let pipeline = d3dcom::com_arg(win32, args, 0);
    if pipeline == 0 {
        return S_OK;
    }
    let Some(object) = win32.d3d12.objects.get(&pipeline) else {
        return E_INVALIDARG;
    };
    let material = object.value as u32;
    if material == 0 {
        win32.d3d12.record_diagnostic(
            "D3D12 SetPipelineState: the pipeline state has no translated material key \
             (CreateGraphicsPipelineState is not modelled)"
                .to_owned(),
        );
        return E_NOTIMPL;
    }
    translate_list_token(win32, this, gfx12::OP_SET_PIPELINE_STATE, &[material])
}

/// Map a `D3D12_RESOURCE_STATES` value onto the translator's wire state.
fn map_resource_state(state: u32) -> Option<ResourceState> {
    match state {
        0 => Some(ResourceState::Common),
        0x4 => Some(ResourceState::RenderTarget),
        0x8 => Some(ResourceState::UnorderedAccess),
        0x10 => Some(ResourceState::DepthWrite),
        0x20 => Some(ResourceState::DepthRead),
        0x40 => Some(ResourceState::NonPixelShaderResource),
        0x80 => Some(ResourceState::PixelShaderResource),
        0x200 => Some(ResourceState::IndirectArgument),
        0x400 => Some(ResourceState::CopyDest),
        0x800 => Some(ResourceState::CopySource),
        0x1000 => Some(ResourceState::ResolveDest),
        0x2000 => Some(ResourceState::ResolveSource),
        0xAC3 => Some(ResourceState::GenericRead),
        _ => None,
    }
}

fn command_list_resource_barrier(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let count = d3dcom::com_arg(win32, args, 0).min(64) as u32;
    let barriers = d3dcom::com_arg(win32, args, 1);
    if barriers == 0 {
        return E_POINTER;
    }
    let x64 = win32.arch() == GuestArch::X64;
    let stride = if x64 { 32 } else { 24 };
    let (type_at, flags_at, resource_at, sub_at, before_at, after_at) = if x64 {
        (0u64, 4u64, 8u64, 16u64, 20u64, 24u64)
    } else {
        (0, 4, 8, 12, 16, 20)
    };
    let mut tokens: Vec<Vec<u32>> = Vec::new();
    let mut registers: Vec<(u64, ResourceState)> = Vec::new();
    for i in 0..u64::from(count) {
        let at = barriers + i * stride;
        let barrier_type = win32.memory.read_u32(at + type_at).unwrap_or(0xFFFF_FFFF);
        let flags = win32.memory.read_u32(at + flags_at).unwrap_or(0);
        let resource = d3dcom::read_ptr(win32, at + resource_at);
        let subresource = win32.memory.read_u32(at + sub_at).unwrap_or(0);
        let before = win32.memory.read_u32(at + before_at).unwrap_or(0);
        let after = win32.memory.read_u32(at + after_at).unwrap_or(0);
        match barrier_type {
            // D3D12_RESOURCE_BARRIER_TYPE_TRANSITION.
            0 => {
                let (Some(before_state), Some(after_state)) =
                    (map_resource_state(before), map_resource_state(after))
                else {
                    win32.d3d12.record_diagnostic(format!(
                        "D3D12 ResourceBarrier: unsupported state transition {before:#x} -> {after:#x}"
                    ));
                    return E_INVALIDARG;
                };
                registers.push((resource, before_state));
                let translator_flags = if flags & 1 != 0 {
                    gfx12::barrier_flags::BEGIN_ONLY
                } else if flags & 2 != 0 {
                    gfx12::barrier_flags::END_ONLY
                } else {
                    0
                };
                tokens.push(vec![
                    resource as u32,
                    (resource >> 32) as u32,
                    before_state.to_bits(),
                    after_state.to_bits(),
                    subresource,
                    translator_flags,
                ]);
            }
            // D3D12_RESOURCE_BARRIER_TYPE_UAV.
            2 => {
                tokens.push(vec![
                    resource as u32,
                    (resource >> 32) as u32,
                    ResourceState::UnorderedAccess.to_bits(),
                    ResourceState::UnorderedAccess.to_bits(),
                    u32::MAX,
                    gfx12::barrier_flags::UAV,
                ]);
            }
            _ => {
                win32.d3d12.record_diagnostic(format!(
                    "D3D12 ResourceBarrier: barrier type {barrier_type} is not modelled"
                ));
                return E_INVALIDARG;
            }
        }
    }
    for (resource, initial) in registers {
        let registered = win32
            .d3d12
            .command_lists
            .get_mut(&this)
            .map(|translator| {
                translator
                    .tracker()
                    .current(resource, u32::MAX)
                    .is_some()
                    || translator.register_resource(resource, initial)
            })
            .unwrap_or(false);
        let _ = registered;
    }
    let mut result = S_OK;
    for token in tokens {
        if translate_list_token(win32, this, gfx12::OP_BARRIER, &token) != S_OK {
            result = E_FAIL;
        }
    }
    result
}

fn command_list_clear_rtv(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let _rtv = d3dcom::com_arg(win32, args, 0);
    let color = d3dcom::com_arg(win32, args, 1);
    if color == 0 {
        return E_POINTER;
    }
    let mut components = [0f32; 4];
    for (i, component) in components.iter_mut().enumerate() {
        match d3dcom::read_f32(win32, color + i as u64 * 4) {
            Some(value) => *component = value,
            None => return E_INVALIDARG,
        }
    }
    let packed = gfx_core::Rgba8::from_f32(
        components[0],
        components[1],
        components[2],
        components[3],
    )
    .to_u32();
    translate_list_token(win32, this, gfx12::OP_CLEAR, &[packed])
}

fn command_list_om_set_render_targets(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    let count = d3dcom::com_arg(win32, args, 0) as u32;
    if count == 0 || count > 8 {
        return E_INVALIDARG;
    }
    translate_list_token(win32, this, gfx12::OP_SET_RENDER_TARGET, &[count])
}

// ----- ID3DBlob -----------------------------------------------------------

fn blob_get_buffer_pointer(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    win32.d3d12.objects.get(&this).map_or(0, |o| o.data)
}

fn blob_get_buffer_size(win32: &mut Win32, args: &[u64]) -> u64 {
    let this = d3dcom::com_this(win32, args, win32.d3d12.x86_com_this);
    win32.d3d12.objects.get(&this).map_or(0, |o| u64::from(o.size))
}

// ----- D3DCompiler --------------------------------------------------------

fn write_blob_out(win32: &mut Win32, out: u64, blob: u64) {
    if out != 0 {
        let _ = d3dcom::write_ptr(win32, out, blob);
    }
}

/// `D3DCompile`/`D3DCompile2`: there is no HLSL front end in the workspace,
/// so this is an honest failure with a diagnostic blob.
fn d3d_compile(win32: &mut Win32, args: &[u64], compile2: bool) -> u64 {
    let entrypoint = if compile2 {
        d3dcom::plain_arg(args, 6)
    } else {
        d3dcom::plain_arg(args, 5)
    };
    let target = if compile2 {
        d3dcom::plain_arg(args, 7)
    } else {
        d3dcom::plain_arg(args, 6)
    };
    let code_out = if compile2 {
        d3dcom::plain_arg(args, 12)
    } else {
        d3dcom::plain_arg(args, 9)
    };
    let error_out = if compile2 {
        d3dcom::plain_arg(args, 13)
    } else {
        d3dcom::plain_arg(args, 10)
    };
    let entrypoint = read_guest_cstring(win32, entrypoint);
    let target = read_guest_cstring(win32, target);
    let message = format!(
        "D3DCompile{}: HLSL compilation is not supported by NexArch (no HLSL front end); \
         entry point {entrypoint:?}, target {target:?}. Supply precompiled DXBC bytecode instead.",
        if compile2 { "2" } else { "" }
    );
    win32.last_error = ERROR_NOT_SUPPORTED;
    win32.d3d12.record_diagnostic(message.clone());
    write_blob_out(win32, code_out, 0);
    if error_out != 0 {
        let blob = create_blob(win32, message.as_bytes());
        write_blob_out(win32, error_out, blob);
    }
    E_FAIL
}

fn d3d_compile_thunk(win32: &mut Win32, args: &[u64]) -> u64 {
    d3d_compile(win32, args, false)
}

fn d3d_compile2_thunk(win32: &mut Win32, args: &[u64]) -> u64 {
    d3d_compile(win32, args, true)
}

fn d3d_create_blob(win32: &mut Win32, args: &[u64]) -> u64 {
    let size = d3dcom::plain_arg(args, 0) as u32;
    let out = d3dcom::plain_arg(args, 1);
    if out == 0 {
        return E_POINTER;
    }
    // Guest-sized allocation cap (HIGH-1): real shader blobs are far
    // below this; an uncapped vec![0; size] aborts the host process.
    if size > (64 << 20) {
        return d3dcom::E_OUTOFMEMORY;
    }
    let bytes = vec![0u8; size as usize];
    let blob = create_blob(win32, &bytes);
    if blob == 0 {
        return d3dcom::E_OUTOFMEMORY;
    }
    let _ = d3dcom::write_ptr(win32, out, blob);
    S_OK
}

fn read_guest_cstring(win32: &Win32, pointer: u64) -> String {
    if pointer == 0 {
        return String::new();
    }
    let mut out = Vec::new();
    for i in 0..256u64 {
        match win32.memory.read_u8(pointer + i) {
            Ok(0) | Err(_) => break,
            Ok(byte) => out.push(byte),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn d3d12_serialize_root_signature(win32: &mut Win32, args: &[u64]) -> u64 {
    let blob_out = d3dcom::plain_arg(args, 2);
    let error_out = d3dcom::plain_arg(args, 3);
    let message = "D3D12SerializeRootSignature: root signature serialization is not modelled \
                   by NexArch (the CPU D3D12 translator binds descriptor tables directly); \
                   see OP_SET_ROOT_SIGNATURE";
    win32.last_error = ERROR_NOT_SUPPORTED;
    win32.d3d12.record_diagnostic(message.to_owned());
    write_blob_out(win32, blob_out, 0);
    if error_out != 0 {
        let blob = create_blob(win32, message.as_bytes());
        write_blob_out(win32, error_out, blob);
    }
    E_FAIL
}

// ----- registration -------------------------------------------------------

/// Register the D3D12 and D3DCompiler surfaces (idempotent).
pub fn register_d3d12_modules(win32: &mut Win32) {
    if win32.proc_address(D3D12_MODULE, "D3D12CreateDevice").is_some() {
        return;
    }
    let _ = export_address(win32, D3D12_MODULE, "D3D12CreateDevice", d3d12_create_device);
    let _ = export_address(
        win32,
        D3D12_MODULE,
        "D3D12GetInterface",
        d3d12_get_interface_thunk,
    );
    let _ = export_address(
        win32,
        D3D12_MODULE,
        "D3D12SerializeRootSignature",
        d3d12_serialize_root_signature,
    );
    let _ = export_address(win32, D3DCOMPILER_MODULE, "D3DCompile", d3d_compile_thunk);
    let _ = export_address(win32, D3DCOMPILER_MODULE, "D3DCompile2", d3d_compile2_thunk);
    let _ = export_address(win32, D3DCOMPILER_MODULE, "D3DCreateBlob", d3d_create_blob);
    ensure_vtables(win32);
}

/// Every registered D3D12/D3DCompiler COM thunk as `(address, module, name)`,
/// so a session can route guest calls through interface vtables.
#[must_use]
pub fn com_thunk_addresses(win32: &Win32) -> Vec<(u64, String, String)> {
    win32
        .d3d12
        .exports
        .iter()
        .map(|(name, (address, module))| (*address, (*module).to_owned(), (*name).to_owned()))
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

    fn create_device(win32: &mut Win32) -> u64 {
        let out = win32.memory.allocate(8, Protect::ReadWrite).unwrap();
        let iid = win32.memory.allocate(16, Protect::ReadWrite).unwrap();
        win32.memory.write(iid, &IID_ID3D12DEVICE).unwrap();
        assert_eq!(
            win32
                .dispatch(D3D12_MODULE, "D3D12CreateDevice", &[0, 0xb000, iid, out])
                .unwrap(),
            S_OK
        );
        d3dcom::read_ptr(win32, out)
    }

    #[test]
    fn device_creation_and_children() {
        let mut w = new_win32(GuestArch::X64);
        let device = create_device(&mut w);
        assert_ne!(device, 0);
        assert_eq!(w.d3d12.object_count(), 1);
        let get_nodes = slot_address(&w, device, 7);
        assert_eq!(w.call_address(get_nodes, &[device]), Some(1));

        // CreateCommandQueue, CreateCommandAllocator, CreateCommandList.
        let queue_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_queue = slot_address(&w, device, 8);
        let desc = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.call_address(create_queue, &[device, desc, 0, queue_out]),
            Some(S_OK)
        );
        let queue = d3dcom::read_ptr(&w, queue_out);
        assert_ne!(queue, 0);
        let alloc_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_alloc = slot_address(&w, device, 9);
        assert_eq!(
            w.call_address(create_alloc, &[device, 0, 0, alloc_out]),
            Some(S_OK)
        );
        let allocator = d3dcom::read_ptr(&w, alloc_out);
        let list_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_list = slot_address(&w, device, 12);
        assert_eq!(
            w.call_address(create_list, &[device, 0, 0, allocator, 0, 0, list_out]),
            Some(S_OK)
        );
        let list = d3dcom::read_ptr(&w, list_out);
        assert_ne!(list, 0);
        assert_eq!(w.d3d12.object_count(), 4);
    }

    #[test]
    fn command_list_clear_and_barrier_reach_translator() {
        let mut w = new_win32(GuestArch::X64);
        let device = create_device(&mut w);
        let alloc_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_alloc = slot_address(&w, device, 9);
        w.call_address(create_alloc, &[device, 0, 0, alloc_out]);
        let allocator = d3dcom::read_ptr(&w, alloc_out);
        let list_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_list = slot_address(&w, device, 12);
        w.call_address(create_list, &[device, 0, 0, allocator, 0, 0, list_out]);
        let list = d3dcom::read_ptr(&w, list_out);

        // OMSetRenderTargets(1, ptr, FALSE, NULL).
        let rtv_array = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let om = slot_address(&w, list, 46);
        assert_eq!(
            w.call_address(om, &[list, 1, rtv_array, 0, 0]),
            Some(S_OK)
        );
        // ClearRenderTargetView(handle, {1, 0, 0, 1}, 0, NULL).
        let color = w.memory.allocate(16, Protect::ReadWrite).unwrap();
        for (i, value) in [1.0f32, 0.0, 0.0, 1.0].iter().enumerate() {
            w.memory
                .write_u32(color + i as u64 * 4, value.to_bits())
                .unwrap();
        }
        let clear = slot_address(&w, list, 48);
        assert_eq!(
            w.call_address(clear, &[list, 0, color, 0, 0]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d12.diagnostics()
        );
        // Barrier: resource 0x42 Common -> RenderTarget.
        let barrier = w.memory.allocate(32, Protect::ReadWrite).unwrap();
        w.memory.write_u32(barrier, 0).unwrap(); // transition
        w.memory.write_u32(barrier + 4, 0).unwrap(); // flags
        w.memory.write_u64(barrier + 8, 0x42).unwrap(); // resource
        w.memory.write_u32(barrier + 16, u32::MAX).unwrap(); // subresource
        w.memory.write_u32(barrier + 20, 0).unwrap(); // before: COMMON
        w.memory.write_u32(barrier + 24, 4).unwrap(); // after: RENDER_TARGET
        let set_barrier = slot_address(&w, list, 26);
        assert_eq!(
            w.call_address(set_barrier, &[list, 1, barrier]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d12.diagnostics()
        );
        // Close, then execute on the queue.
        let close = slot_address(&w, list, 9);
        assert_eq!(w.call_address(close, &[list]), Some(S_OK));
        let queue_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_queue = slot_address(&w, device, 8);
        w.call_address(create_queue, &[device, 0, 0, queue_out]);
        let queue = d3dcom::read_ptr(&w, queue_out);
        let lists = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        w.memory.write_u64(lists, list).unwrap();
        let execute = slot_address(&w, queue, 10);
        assert_eq!(
            w.call_address(execute, &[queue, 1, lists]),
            Some(S_OK),
            "diagnostics: {:?}",
            w.d3d12.diagnostics()
        );
        let commands = w.d3d12.take_commands();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, D3DCommand::DrawTriangles { .. } | D3DCommand::Clear { .. } | D3DCommand::Present | D3DCommand::ResourceBarrier { .. })),
            "{commands:?}"
        );
        assert!(commands.iter().any(|c| matches!(c, D3DCommand::Present)));
    }

    #[test]
    fn draw_instanced_reaches_translator() {
        let mut w = new_win32(GuestArch::X64);
        let device = create_device(&mut w);
        let alloc_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_alloc = slot_address(&w, device, 9);
        w.call_address(create_alloc, &[device, 0, 0, alloc_out]);
        let allocator = d3dcom::read_ptr(&w, alloc_out);
        let list_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let create_list = slot_address(&w, device, 12);
        w.call_address(create_list, &[device, 0, 0, allocator, 0, 0, list_out]);
        let list = d3dcom::read_ptr(&w, list_out);
        // Vertex buffer: 3 verts × float3 (stride 12).
        let vb = w.memory.allocate(36, Protect::ReadWrite).unwrap();
        for (i, v) in [0.0f32, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0, 0.5, 0.0]
            .iter()
            .enumerate()
        {
            w.memory.write_u32(vb + i as u64 * 4, v.to_bits()).unwrap();
        }
        let views = w.memory.allocate(24, Protect::ReadWrite).unwrap();
        w.memory.write_u64(views, vb).unwrap();
        w.memory.write_u64(views + 8, 36).unwrap();
        w.memory.write_u32(views + 16, 12).unwrap();
        let set_vbs = slot_address(&w, list, 44);
        assert_eq!(w.call_address(set_vbs, &[list, 0, 1, views]), Some(S_OK));
        let set_topo = slot_address(&w, list, 60);
        assert_eq!(w.call_address(set_topo, &[list, 4]), Some(S_OK));
        let draw = slot_address(&w, list, 52);
        assert_eq!(w.call_address(draw, &[list, 3, 1, 0, 0]), Some(S_OK));
        let commands = w.d3d12.take_commands();
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, D3DCommand::DrawTriangles { .. })),
            "{commands:?}"
        );
    }

    #[test]
    fn serialize_root_signature_fails_honestly() {
        let mut w = new_win32(GuestArch::X64);
        let blob_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let error_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                D3D12_MODULE,
                "D3D12SerializeRootSignature",
                &[0, 1, blob_out, error_out]
            )
            .unwrap(),
            E_FAIL
        );
        assert_eq!(w.last_error, ERROR_NOT_SUPPORTED);
        assert_eq!(d3dcom::read_ptr(&w, blob_out), 0);
        let error_blob = d3dcom::read_ptr(&w, error_out);
        assert_ne!(error_blob, 0);
        let vtable = d3dcom::read_ptr(&w, error_blob);
        let get_size = d3dcom::read_ptr(&w, vtable + 4 * 8);
        let size = w.call_address(get_size, &[error_blob]).unwrap();
        assert!(size > 0);
        let get_pointer = d3dcom::read_ptr(&w, vtable + 3 * 8);
        let pointer = w.call_address(get_pointer, &[error_blob]).unwrap();
        let mut text = vec![0u8; size as usize];
        w.memory.read(pointer, &mut text).unwrap();
        assert!(String::from_utf8_lossy(&text).contains("not modelled"));
    }

    #[test]
    fn d3d_compile_fails_honestly_with_diagnostic_blob() {
        let mut w = new_win32(GuestArch::X64);
        let source = b"float4 main() : SV_Target { return 0; }\0";
        let source_ptr = w.memory.allocate(source.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(source_ptr, source).unwrap();
        let entry = b"main\0";
        let entry_ptr = w.memory.allocate(entry.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(entry_ptr, entry).unwrap();
        let target = b"ps_5_0\0";
        let target_ptr = w.memory.allocate(target.len() as u64, Protect::ReadWrite).unwrap();
        w.memory.write(target_ptr, target).unwrap();
        let code_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        let error_out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(
                D3DCOMPILER_MODULE,
                "D3DCompile",
                &[
                    source_ptr,
                    source.len() as u64 - 1,
                    0,
                    0,
                    0,
                    entry_ptr,
                    target_ptr,
                    0,
                    0,
                    code_out,
                    error_out
                ]
            )
            .unwrap(),
            E_FAIL
        );
        assert_eq!(w.last_error, ERROR_NOT_SUPPORTED);
        assert_eq!(d3dcom::read_ptr(&w, code_out), 0);
        assert_ne!(d3dcom::read_ptr(&w, error_out), 0);
        assert!(w.d3d12.diagnostics().iter().any(|d| d.contains("D3DCompile")));
    }

    #[test]
    fn d3d_create_blob_returns_buffer() {
        let mut w = new_win32(GuestArch::X64);
        let out = w.memory.allocate(8, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(D3DCOMPILER_MODULE, "D3DCreateBlob", &[16, out])
                .unwrap(),
            S_OK
        );
        let blob = d3dcom::read_ptr(&w, out);
        assert_ne!(blob, 0);
        let vtable = d3dcom::read_ptr(&w, blob);
        let get_pointer = d3dcom::read_ptr(&w, vtable + 3 * 8);
        let pointer = w.call_address(get_pointer, &[blob]).unwrap();
        w.memory.write_u32(pointer, 0xABCD).unwrap();
        assert_eq!(w.memory.read_u32(pointer).unwrap(), 0xABCD);
    }

    #[test]
    fn x86_vtable_entries_are_32_bit() {
        let mut w = new_win32(GuestArch::X86);
        let out = w.memory.allocate(4, Protect::ReadWrite).unwrap();
        assert_eq!(
            w.dispatch(D3D12_MODULE, "D3D12CreateDevice", &[0, 0xb000, 0, out])
                .unwrap(),
            S_OK
        );
        let device = u64::from(w.memory.read_u32(out).unwrap());
        assert_ne!(device, 0);
        let vtable = u64::from(w.memory.read_u32(device).unwrap());
        let get_nodes = u64::from(w.memory.read_u32(vtable + 7 * 4).unwrap());
        assert_eq!(
            get_nodes,
            w.proc_address(D3D12_MODULE, "D3D12Device_GetNodeCount")
                .unwrap()
                & 0xFFFF_FFFF
        );
        // thiscall: `this` in ECX.
        w.d3d12.set_x86_com_this(device);
        assert_eq!(w.call_address(get_nodes, &[]), Some(1));
    }
}
