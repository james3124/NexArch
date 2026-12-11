# NexArch cross-crate contracts (v1)

Authoritative interface spec for the NexArch modules added on top of the
existing `cpu-gfx` CPU renderer. The renderer crates (`gfx-*`) are locked:
do not edit them. Reuse `gfx_core` types (`Rgba8`, `Rect`, `Handle`,
`HandleArena`, `Result`, `GfxError`) instead of duplicating them.

Workspace: `/home/Project/Nex/NexArch/cpu` (existing workspace, extended).
Edition 2024, rust-version 1.85, workspace lints. No new workspace.
`cargo test --workspace` must pass. Library code must not `unwrap()` on
runtime data. Every `unsafe` block needs a `// SAFETY:` comment. No GPU
backend, no Vulkan/OpenGL ES, no APK build locally (CI only).

## `nexarch-common` (foundation — written by the lead)

```rust
pub enum GuestArch { X86, X64 }        // bits(), name(), from_machine(u16)
pub enum Protect { None, Read, ReadWrite, ReadExecute, ReadWriteExecute }
pub enum NexError {
    InvalidImage(&'static str), Unsupported(&'static str), InvalidConfig(&'static str),
    InvalidAddress(u64), OutOfMemory, AccessDenied, NotFound(String), Io(String),
    Decode { address: u64 }, UnresolvedImport(String), Graphics(String), Other(String),
}
pub type Result<T> = core::result::Result<T, NexError>;
pub trait GuestMemory {                 // shared guest physical/virtual byte view
    fn read(&self, addr: u64, out: &mut [u8]) -> Result<()>;
    fn write(&mut self, addr: u64, bytes: &[u8]) -> Result<()>;
    fn read_u8(&self, addr: u64) -> Result<u8> { ... }
    fn read_u16(&self, addr: u64) -> Result<u16> { ... }   // little endian
    fn read_u32(&self, addr: u64) -> Result<u32> { ... }
    fn read_u64(&self, addr: u64) -> Result<u64> { ... }
    fn write_u8/u16/u32/u64(&mut self, addr, value) -> Result<()> { ... }
}
pub const fn align_up(value: u64, alignment: u64) -> u64;
```

## `nexarch-cpu` (crate dir `crates/cpu`)

Modules: `decoder`, `executor`, `jit`, `registers`, `cache`.

```rust
pub enum Gpr { Rax,Rcx,Rdx,Rbx,Rsp,Rbp,Rsi,Rdi,R8..R15 }  // + index(), from_index()
pub struct Mem { pub base: Option<Gpr>, pub index: Option<Gpr>, pub scale: u8,
                 pub disp: i64, pub size: u8 }
pub enum Operand { Reg(Gpr), Imm(u64), Mem(Mem) }
pub enum Cond { E,Ne,L,Ge,Le,G,A,Ae,B,Be,S,Ns,O,No,P,Np }
pub enum Opcode {
    Nop, Hlt, Mov, Movzx, Movsx, Lea, Add, Adc, Sub, Sbb, And, Or, Xor, Cmp,
    Test, Inc, Dec, Neg, Not, Mul, Imul, Div, Idiv, Shl, Shr, Sar, Rol, Ror,
    Push, Pop, Jmp, Jcc(Cond), Call, Ret, Leave, Setcc(Cond), Cmovcc(Cond),
    Xchg, Cdq, Cwde, RepMovsb, Unknown,
}
pub struct Instruction { pub address:u64, pub length:u8, pub width:u8,
    pub op:Opcode, pub operands:[Operand;3], pub operand_count:u8, pub lock:bool }
pub struct Decoder { pub mode: GuestArch }
impl Decoder {
    pub fn new(mode: GuestArch) -> Self;
    pub fn decode(&self, bytes:&[u8], address:u64) -> Result<Instruction>; // only bytes of one insn needed
}
pub const FLAG_CF:u64=1; FLAG_PF=4; FLAG_AF=16; FLAG_ZF=64; FLAG_SF=128; FLAG_OF=2048;
pub struct Registers { pub gpr:[u64;16], pub rip:u64, pub flags:u64, pub xmm:[[u8;16];16] }
impl Registers {
    pub fn new(mode:GuestArch)->Self;
    pub fn read(&self, r:Gpr, width:u8)->u64;   // width 1/2/4/8, masks correctly (AH etc. via Rsp+4 convention unnecessary)
    pub fn write(&mut self, r:Gpr, width:u8, value:u64); // 32-bit writes zero-extend
    pub fn flag(&self, bit:u64)->bool; pub fn set_flag(&mut self, bit:u64, v:bool);
}
pub enum StepOutcome { Stepped, Halted, BranchTaken(u64) }
pub struct Executor<M: GuestMemory> { pub regs:Registers, pub mem:M, pub steps:u64 }
impl<M:GuestMemory> Executor<M> {
    pub fn new(mode:GuestArch, mem:M)->Self;
    pub fn step(&mut self)->Result<StepOutcome>;      // decodes at rip, executes, advances rip
    pub fn run(&mut self, max_steps:u64)->Result<()>;  // stops at Hlt
    pub fn run_basic_block(&mut self, max_steps:u64)->Result<()>; // stops at any branch
}
#[derive(Copy,Clone,Debug,PartialEq,Eq)] pub struct BlockKey { pub address:u64, pub mode:GuestArch, pub epoch:u32 }
pub struct BasicBlock { pub key:BlockKey, pub end:u64, pub instructions:Vec<Instruction>, pub checksum:u64 }
pub struct TranslationCache { /* fixed capacity, LRU */ }
impl TranslationCache {
    pub fn new(capacity:usize)->Self;
    pub fn get(&self, key:BlockKey)->Option<&BasicBlock>;
    pub fn insert(&mut self, block:BasicBlock)->bool;
    pub fn invalidate(&mut self, address:u64)->usize;
    pub fn invalidate_range(&mut self, address:u64, len:u64)->usize; // overlapping entries
    pub fn invalidate_all(&mut self);
    pub fn stats(&self)->CacheStats;  // hits, misses, evictions, entries
}
pub enum IrOp { LoadReg{u8}, StoreReg{u8}, LoadImm(u64), LoadMem{base:u8,index:u8,scale:u8,disp:i64,size:u8},
                StoreMem{...}, Add, Sub, And, Or, Xor, Shl, Shr, Sar, Cmp, SetFlags, Branch Cond... }
pub struct CompiledBlock { pub start:u64, pub end:u64, pub ops:Vec<IrOp> }
pub struct Jit { pub cache:TranslationCache }
impl Jit {
    pub fn new(capacity:usize)->Self;
    pub fn compile(&mut self, address:u64, bytes:&[u8], mode:GuestArch)->Result<&CompiledBlock>;
    pub fn invalidate(&mut self, address:u64)->usize;
    pub fn invalidate_range(&mut self, address:u64, len:u64)->usize; // blocks + cache entries
}
```
`jit` is an IR-based dynamic recompiler: decode → canonical IR → memoized
block. Document that a native AArch64 emission backend is future work; the IR
path is fully functional and tested, not a stub.

## `nexarch-windows` (crate dir `crates/windows`)

Modules: `api`, `error_codes`, `exceptions`, `heap`, `handle`, `memory`,
`path`, `process`, `sync`, `threads`.

```rust
pub struct Region { pub base:u64, pub size:u64, pub protect:Protect, pub committed:bool, pub data:Vec<u8> }
pub struct WindowsMemory { regions:Vec<Region>, next_base:u64, page_size:u64 }
impl WindowsMemory {
    pub fn new()->Self;
    pub fn page_size(&self)->u64;                       // 4096
    pub fn reserve(&mut self, base:u64, size:u64)->Result<u64>;
    pub fn commit(&mut self, addr:u64, size:u64, protect:Protect)->Result<()>;
    pub fn allocate(&mut self, size:u64, protect:Protect)->Result<u64>;
    pub fn protect(&mut self, addr:u64, size:u64, p:Protect)->Result<()>;
    pub fn free(&mut self, addr:u64)->Result<()>;
    pub fn query(&self, addr:u64)->Option<&Region>;
    pub fn is_executable(&self, addr:u64)->bool;
}
impl nexarch_common::GuestMemory for WindowsMemory { ... } // real bytes, bounds checked
pub struct HeapManager { ... } // create/destroy, alloc/realloc/free, alloc count
pub enum KernelObject { Event{signaled:bool,manual:bool}, Mutex{owner:u32,depth:u32}, Semaphore{count:i32,limit:i32}, Thread{id:u32}, File{name:String} }
pub struct HandleTable { slots:Vec<(u64,KernelObject)> } // Windows-like handles (4-aligned)
impl HandleTable { pub fn new()->Self; pub fn insert(&mut self,obj:KernelObject)->u64;
    pub fn get(&self,h:u64)->Option<&KernelObject>; pub fn get_mut(...); pub fn close(&mut self,h:u64)->bool }
pub struct Environment { vars:..., command_line:String }
pub struct ThreadManager { threads:Vec<ThreadInfo>, next_id:u32, current:u32 }
pub struct SyncManager { /* signals waits, wait timeout returns WAIT_TIMEOUT (258) */ }
pub enum ApiFn { GetLastError, SetLastError, VirtualAlloc, VirtualFree, VirtualProtect,
    HeapCreate, HeapAlloc, HeapFree, GetModuleHandleA, GetProcAddress, GetEnvironmentVariableA,
    SetEnvironmentVariableA, GetCommandLineA, OutputDebugStringA, GetTickCount64, Sleep,
    CreateEventA, SetEvent, ResetEvent, WaitForSingleObject, CreateMutexA, ReleaseMutex,
    CreateThread, GetCurrentThreadId, GetSystemInfo, ExitProcess, MultiByteToWideChar }
pub struct Win32 { pub memory:WindowsMemory, pub heap:HeapManager, pub handles:HandleTable,
    pub env:Environment, pub threads:ThreadManager, pub last_error:u32, pub exited:bool }
impl Win32 {
    pub fn new()->Self;
    pub fn resolve(module:&str, name:&str)->Option<ApiFn>;  // case-insensitive; kernel32/kernelbase/ntdll
    pub fn call(&mut self, f:ApiFn, args:&[u64])->u64;
    pub fn dispatch(&mut self, module:&str, name:&str, args:&[u64])->Option<u64>;
}
pub mod error_codes { pub const ERROR_SUCCESS:u32=0; pub const ERROR_INVALID_PARAMETER:u32=87; ... }
pub mod exceptions { pub struct SehFrame {...}; pub struct SehManager {...} // install/uninstall/dispatch }
pub mod path { pub fn to_host(path:&str)->String; pub fn to_windows(path:&str)->String; pub fn normalize(path:&str)->String }
pub mod process { pub struct ProcessParams {...}; pub fn initialize(params)->Result<...> }
```

## `nexarch-loader` (crate dir `crates/loader`)

Modules: `pe`, `dll`, `imports`, `exports`, `relocations`, `tls`.

```rust
pub enum Machine { I386=0x14c, Amd64=0x8664, Unknown(u16) }
pub struct Section { pub name:String, pub virtual_address:u32, pub virtual_size:u32,
    pub raw_offset:u32, pub raw_size:u32, pub characteristics:u32 }
pub struct ImportDescriptor { pub module:String, pub lookup_rva:u32, pub address_rva:u32 }
pub struct Export { pub name:String, pub ordinal:u16, pub rva:u32, pub forwarder:Option<String> }
pub struct RelocEntry { pub rva:u32, pub kind:u16 }
pub struct TlsDirectory { pub start_rva:u32, pub end_rva:u32, pub index_rva:u32, pub callbacks_rva:u32 }
pub struct PeImage { pub machine:Machine, pub arch:GuestArch, pub image_base:u64,
    pub entry_rva:u32, pub size_of_image:u32, pub section_alignment:u32, pub file_alignment:u32,
    pub sections:Vec<Section>, pub imports:Vec<ImportDescriptor>, pub exports:Vec<Export>,
    pub relocations:Vec<RelocEntry>, pub tls:Option<TlsDirectory>,
    pub subsystem:u16, pub dll_characteristics:u16 }
impl PeImage {
    pub fn parse(bytes:&[u8])->Result<Self>;            // bounds checked, no panics on bad input
    pub fn section_for_rva(&self,rva:u32)->Option<&Section>;
    pub fn offset_for_rva(&self,rva:u32)->Option<usize>;
    pub fn read_rva(&self,rva:u32,len:usize)->Option<&[u8]>;
    pub fn resolve_forwarder(&self,name:&str)->Option<&Export>;
}
pub struct LoadedModule { pub name:String, pub path:String, pub base:u64, pub size:u64,
    pub image:PeImage, pub entry_point:u64, pub is_native:bool }
pub struct Loader { pub modules:Vec<LoadedModule>, pub search_paths:Vec<PathBuf>,
    pub overrides:HashMap<String,PathBuf> }
impl Loader {
    pub fn new()->Self;
    pub fn add_search_path(&mut self, path:PathBuf);
    pub fn set_override(&mut self, name:&str, path:PathBuf);
    pub fn find(&self, name:&str)->Option<&LoadedModule>;         // case-insensitive
    pub fn load_file(&mut self,path:&Path,mem:&mut WindowsMemory,win32:&mut Win32)->Result<u64>; // returns base
    pub fn load_bytes(&mut self,name:&str,bytes:&[u8],mem:&mut WindowsMemory,win32:&mut Win32)->Result<u64>;
    pub fn map_image(&mut self, ...)->Result<u64>;
    pub fn resolve_imports(...)->Result<usize>;   // native DLLs via win32.dispatch; IAT patched in guest memory
    pub fn apply_relocations(...)->Result<usize>; // IMAGE_REL_BASED_DIR64/HIGHLOW/ABSOLUTE
    pub fn initialize_tls(...)->Result<bool>;
    pub fn entry_point(&self, base:u64)->Option<u64>;
}
```

## `nexarch-graphics` (crate dir `crates/graphics`)

Modules: `d3d9`, `d3d10`, `d3d11`, `d3d12`, `shaders`, `rasterizer`, `textures`, `buffers`, `framebuffer`.

```rust
pub enum GraphicsApi { D3D9, D3D10, D3D11, D3D12 }
pub enum D3DCommand {
    Clear { color:Rgba8 },
    DrawTriangles { vertices:Vec<Vertex>, indices:Vec<u32>, material:u32, texture:Option<u64> },
    DrawRect { rect:Rect, color:Rgba8 },
    Present,
}
pub struct GraphicsDevice<S: Surface> { engine:Device<S>, api:GraphicsApi }
impl<S:Surface> GraphicsDevice<S> {
    pub fn new(surface:S, config:Config, api:GraphicsApi)->Result<Self>;
    pub fn create_texture(&mut self, texture:Texture)->u64;    // Handle::to_raw
    pub fn texture(&self, raw:u64)->Option<&Texture>;
    pub fn execute(&mut self, cmd:D3DCommand)->Result<()>;      // batches into the current frame
    pub fn present(&mut self)->Result<gfx_core::Stats>;
    pub fn engine(&self)->&Device<S>;
    pub fn engine_mut(&mut self)->&mut Device<S>;
}
// Translation entry points (real bytecode/command conversions for the supported subset):
pub mod d3d9  { pub fn translate(op:u32, args:&[u32])->Result<Option<D3DCommand>>; }
pub mod d3d11 { pub fn translate(op:u32, args:&[u32])->Result<Option<D3DCommand>>; }
pub mod shaders { pub struct ShaderTranslator; impl ShaderTranslator {
    pub fn translate_dxbc(&self, code:&[u8])->Result<u32>; }  // -> MaterialKey bits, fails clearly on unsupported tokens
```

## `nexarch-audio`, `nexarch-input`, `nexarch-profiles`, `nexarch-logging`, `nexarch-android-bridge`

```rust
// audio
pub trait AudioSink { fn write(&mut self, pcm:&[i16])->Result<()>; fn sample_rate(&self)->u32; }
pub struct Mixer { ... } // fixed 8 voices, saturating mix, per-voice gain
pub struct WaveOut { ... } // waveOutOpen/Write/Reset/Close/Pause/Resume, buffer queue
// input
pub struct Gamepad { pub buttons:u16, pub left_stick:(i16,i16), pub right_stick:(i16,i16),
                     pub left_trigger:u8, pub right_trigger:u8, pub packet:u32 }
pub struct InputState { ... }
impl InputState { pub fn new()->Self; pub fn apply(&mut self, event:InputEvent);
    pub fn xinput_get_state(&self,slot:u32)->Option<Gamepad>; pub fn is_key_down(&self,vk:u8)->bool;
    pub fn pointer(&self)->(f32,f32); pub fn key_events(&self)->&[InputEvent] }
// profiles
pub struct CompatibilityProfile { pub id:String, pub exe:String, pub arch:GuestArch,
    pub dlls:Vec<String>, pub api:GraphicsApiOrName, pub settings:BTreeMap<String,String>,
    pub issues:Vec<String>, pub performance:String }
pub struct CompatibilityDb { profiles:Vec<CompatibilityProfile> }
impl CompatibilityDb { pub fn parse(text:&str)->Result<Self>; pub fn load(path:&Path)->Result<Self>;
    pub fn lookup(&self,exe:&str)->Option<&CompatibilityProfile>; pub fn len(&self)->usize;
    pub fn profiles(&self)->&[CompatibilityProfile] }
// logging
pub enum Level { Trace,Debug,Info,Warn,Error }
pub struct Logger { ... } // bounded ring, level filter, timestamps via std::time
impl Logger { pub fn new(capacity:usize, level:Level)->Self; pub fn log(&self, level:Level, target:&str, msg:&str);
    pub fn entries(&self)->Vec<LogEntry>; pub fn write_trace(&self,path:&Path)->Result<()> }
// android-bridge
pub struct NativeSession<S:Surface> { ... }
impl<S:Surface> NativeSession<S> {
    pub fn new(surface:S, config:Config)->Result<Self>;
    pub fn set_profile(&mut self, profile:&str);
    pub fn push_input(&mut self, event:InputEvent);
    pub fn frame(&mut self)->Result<gfx_core::Stats>;
    pub fn shutdown(&mut self);
}
// On Android target only: JNI entry points nativeCreate/nativeFrame/nativePause/
// nativeResume/nativeDestroy/nativeTouch (see gfx-android for the pattern).
```

## `nexarch-core`

```rust
pub struct SessionConfig { pub width:u32, pub height:u32, pub arch:GuestArch,
    pub api:GraphicsApi, pub max_steps_per_frame:u64 }
pub struct NexArch<S:Surface> { pub memory:WindowsMemory, pub win32:Win32, pub loader:Loader,
    pub cpu:Executor<WindowsMemoryView>, pub graphics:GraphicsDevice<S>, pub input:InputState,
    pub audio:WaveOut, pub logger:Logger, pub steps:u64 }
```
The lead owns this crate and the final end-to-end integration test.

## Test data

Host tests build synthetic PE images in memory (no binary fixtures needed).
Do not modify `gfx-*` crates, their golden images, or existing tests.
Do not run an APK build.
