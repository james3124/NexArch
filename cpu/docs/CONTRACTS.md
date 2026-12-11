# Cross-crate contracts (v1, locked)

This file is the **authoritative interface specification** for the implementation
agents. `docs/ARCHITECTURE.md` describes *why*; this file describes *exactly
what* each crate exposes. Do not rename or re-shape a public item listed here
without recording the change in your final report. Extra helper APIs are fine.

Rules for every crate:

- Edition 2024, `rust-version = "1.85"`, workspace lints. Warnings are OK.
- Use `gfx_core` types (`Rgba8`, `Rect`, `Vec2/3/4`, `Mat4`, `Handle`,
  `HandleArena`, `Result`, `GfxError`, `Tier`) — never duplicate them.
- No GPU API, no `unsafe` unless required (SIMD, mmap, raw framebuffer). Every
  `unsafe` block gets a `// SAFETY:` comment.
- Library code must not `unwrap()` on runtime data; use `Result`/`Option`.
- Add unit tests. `cargo test -p <crate>` must pass before you report.
- The host is `aarch64-unknown-linux-gnu`; NEON is baseline on AArch64.

---

## `gfx-core` (already implemented — do not edit)

Public items used by everyone:

```rust
pub struct Rgba8 { pub r: u8, pub g: u8, pub b: u8, pub a: u8 }
impl Rgba8 {
    const TRANSPARENT/BLACK/WHITE/RED/GREEN/BLUE;
    const fn new(r,g,b,a) -> Self;
    const fn rgb(r,g,b) -> Self;
    const fn from_u32(u32) -> Self;  // r | g<<8 | b<<16 | a<<24
    const fn to_u32(self) -> u32;
    fn from_f32(r,g,b,a) -> Self;
    fn to_f32(self) -> [f32;4];
    const fn mul_alpha(self, a: u8) -> Self;
    fn blend_over(self, dst: Self) -> Self;
    fn lerp(self, o: Self, t: f32) -> Self;
    fn luma(self) -> u8;
}

pub struct Vec2 { x, y }   // + - * / Neg, dot, length, normalize, lerp, min, max
pub struct Vec3 { x, y, z } // + cross, to_vec4
pub struct Vec4 { x, y, z, w }
pub struct Mat4 { pub cols: [Vec4;4] } // column-major
impl Mat4 { IDENTITY, from_cols, transform_vec4, transform_point, mul_mat, *,
            translation, scaling, rotation_x/y/z, perspective, orthographic, look_at }
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }
impl Rect { EMPTY, new, from_min_max, is_empty, right, bottom, area, union,
            intersection, intersects, contains_point, clamp_to, translate, inflate }
pub struct Aabb { pub min: Vec3, pub max: Vec3 } // EMPTY, new, is_empty, expand_point, expand, center, extent, radius, intersects_sphere
pub struct Handle<T>; impl Handle<T> { index, generation, to_raw()->u64, from_raw(u64) }
pub struct HandleArena<T>; // insert, remove, get, get_mut, contains, len, is_empty, clear, iter
pub enum GfxError { InvalidConfig(&'static str), OutOfMemory, BudgetExceeded{requested,cap},
                    SurfaceLost, FrameInProgress, Unsupported(&'static str), Io(String), Other(String) }
pub type Result<T> = core::result::Result<T, GfxError>;

pub enum SurfaceFormat { Rgba8888, Rgb565 } // bytes_per_pixel()
pub enum Tier { Q0,Q1,Q2,Q3,Q4 } // index, from_index, down, up, params()
pub struct TierParams { scale: f32, max_visible_tris: u32, tex_budget: usize, aa: AaMode, lighting: LightingMode, target_fps: u16 }
pub struct Budget { cpu_ms, frame_interval_ms, rss_soft, rss_hard, rss_cap, tex_budget } // balanced(), low_memory(), unlimited()
pub struct Config { width, height, format, tier, threads, budget, vsync, refresh_hz } // new(), headless(), validate(), workers(), internal_size()
pub enum ThreadPolicy { Auto, Fixed(u8), Single } // resolve()->usize

pub struct Stats { frame_index, frame_ms, update_ms, bin_ms, raster_ms, present_ms,
                   tiles, tris, draws, px_tested, px_shaded, tex_fetches, bytes_written,
                   damage_px, rss_bytes, swap_in_delta, swap_out_delta, tier, presented,
                   frame_allocations } // Default; overdraw(), fill_rate()

pub struct SurfaceBuffer { ptr: *mut u8, len, width, height, stride, format }
impl SurfaceBuffer { new, pixel_count, pixel_stride, unsafe as_u32_mut, unsafe as_u16_mut, unsafe as_bytes_mut }
pub trait Surface {
    fn size(&self) -> (u32,u32);
    fn format(&self) -> SurfaceFormat;
    fn set_geometry(&mut self, w:u32,h:u32,fmt:SurfaceFormat) -> Result<()>;
    fn lock(&mut self) -> Result<SurfaceBuffer>;
    fn unlock_and_post(&mut self, dirty: Rect) -> Result<()>;
    fn is_lost(&self) -> bool { false }
}
pub struct InputRing; // push(InputEvent)->bool, pop()->Option, drain(&mut Vec)->usize, is_empty, len
pub enum InputEvent { PointerDown{pointer,x,y}, PointerMove{pointer,x,y}, PointerUp{pointer},
                      Key{code,pressed}, Scroll{dy}, Resize{width,height}, Pause, Resume }
pub const TILE_SIZE: u32 = 32;
```

---

## `gfx-mem`

```rust
pub struct Arena<T: bytemuck::Pod>; // capacity in elements
impl<T: Pod> Arena<T> {
    fn new(capacity: usize) -> Self;
    fn with_capacity_bytes(bytes: usize) -> Self;
    fn alloc(&mut self, value: T) -> Option<&mut T>;
    fn alloc_slice(&mut self, values: &[T]) -> Option<&mut [T]>;
    fn alloc_zeroed(&mut self, count: usize) -> Option<&mut [T]>;
    fn reset(&mut self);
    fn len(&self) -> usize;          // elements allocated
    fn capacity(&self) -> usize;     // elements
    fn used_bytes(&self) -> usize;
    fn remaining_bytes(&self) -> usize;
}
pub struct SlabPool<T>;
impl<T> SlabPool<T> { fn new(capacity: usize)->Self; fn alloc(&mut self, v:T)->Option<usize>;
                      fn free(&mut self, idx:usize)->Option<T>; fn get(&self,idx)->Option<&T>;
                      fn get_mut(&mut self,idx)->Option<&mut T>; fn len(&self)->usize; fn capacity(&self)->usize }
pub struct RingBuffer<T>; // SPSC, capacity rounded up to power of two
impl<T> RingBuffer<T> { fn new(capacity:usize)->Self; fn push(&self,v:T)->bool; fn pop(&self)->Option<T>;
                        fn len(&self)->usize; fn capacity(&self)->usize }
pub struct RssSampler; // reads /proc/self/statm; non-Linux -> 0
impl RssSampler { fn new()->Self; fn sample(&mut self)->usize; fn last(&self)->usize }
pub struct SwapGuard;  // reads /proc/vmstat pswpin/pswpout
pub struct SwapDelta { pub in_pages: u64, pub out_pages: u64 }
impl SwapGuard { fn new()->Self; fn sample(&mut self)->SwapDelta }
pub enum Pressure { Normal, Soft, Hard, Cap }
pub struct BudgetTracker;
impl BudgetTracker { fn new(soft:usize,hard:usize,cap:usize)->Self; fn try_reserve(&mut self,bytes:usize)->Result<()>;
                     fn release(&mut self,bytes:usize); fn used(&self)->usize; fn pressure(&self)->Pressure }
pub struct MmapRegion; // read-only file mapping
impl MmapRegion { fn map_file(file:&std::fs::File, offset:u64, len:usize)->std::io::Result<Self>;
                  fn as_slice(&self)->&[u8]; fn len(&self)->usize }
impl Drop for MmapRegion { /* munmap */ }
pub struct Pak; // demand-paged 64 KiB pages of a .pak file
impl Pak { fn open(path:&std::path::Path)->Result<Self>; fn len(&self)->usize; fn page_size(&self)->usize;
           fn page_count(&self)->usize; fn page(&mut self,index:usize,frame:u64)->Result<&[u8]>;
           fn evict_lru(&mut self,target_bytes:usize)->usize; fn resident_bytes(&self)->usize;
           fn pin(&mut self,index:usize); fn unpin(&mut self,index:usize) }
pub enum AllocClass { Frame, Persistent, Residency, Scratch }
pub struct ByteAccounting; // add(class,bytes), remove(class,bytes), total(), by_class(class)
```

`Pak::page` must mmap the page on demand (`libc::mmap` over the file fd) and
`munmap` on eviction; it must never read the whole file. `Arena` must not
allocate after construction. `RingBuffer` is lock-free SPSC.

---

## `gfx-simd`

All functions are safe wrappers with an AArch64 NEON path and a scalar
fallback. Add `pub mod scalar` and `pub mod neon` (NEON gated on
`target_arch = "aarch64"`) so tests can compare them.

```rust
pub fn fill_u32(dst: &mut [u32], color: u32);
pub fn fill_rect_u32(dst: &mut [u32], stride: usize, rect: Rect, color: u32);
pub fn copy_u32(dst: &mut [u32], src: &[u32]);
pub fn blend_over_u32(dst: &mut [u32], src: &[u32]);          // straight-alpha src-over
pub fn blend_solid_u32(dst: &mut [u32], color: u32, count: usize); // src-over, same color
pub fn gradient_u32(dst: &mut [u32], c0: u32, c1: u32);       // horizontal
pub fn upscale_nearest_u32(dst: &mut [u32], dw: usize, dh: usize, src: &[u32], sw: usize, sh: usize);
pub fn rgba8888_to_565_dither(dst: &mut [u16], src: &[u32], w: usize, h: usize); // 4x4 Bayer
pub fn dispatch_name() -> &'static str; // "neon" or "scalar"
```

Tests must compare NEON and scalar outputs byte-for-byte on random buffers.

---

## `gfx-tex`

```rust
pub enum Format { Rgba8, Rgb565, R8, Bc1 }
pub enum Wrap { Clamp, Repeat }
pub struct MipLevel { pub width:u32, pub height:u32, pub data:Vec<u8> }
pub struct Texture { pub width:u32, pub height:u32, pub format:Format, pub levels:Vec<MipLevel> }
impl Texture {
    fn from_rgba8(width:u32,height:u32,data:Vec<u8>)->Self;       // generates mips
    fn from_rgba8_no_mips(width:u32,height:u32,data:Vec<u8>)->Self;
    fn solid(width:u32,height:u32,color:Rgba8)->Self;
    fn checker(width:u32,height:u32,a:Rgba8,b:Rgba8,cell:u32)->Self;
    fn generate_mips(&mut self);
    fn level(&self,lod:u32)->Option<&MipLevel>;
    fn sample(&self,u:f32,v:f32,lod:f32,wrap:Wrap)->Rgba8;       // trilinear if mips present
    fn sample_bilinear(&self,u:f32,v:f32,wrap:Wrap)->Rgba8;
    fn sample_nearest(&self,u:f32,v:f32,wrap:Wrap)->Rgba8;
    fn bytes(&self)->usize;
    fn decode_bc1(data:&[u8],width:u32,height:u32)->Vec<u8>;     // RGBA8 output
}
pub struct TextureCache;
impl TextureCache {
    fn new(budget:usize)->Self;
    fn insert(&mut self,tex:Texture)->Handle<Texture>;
    fn get(&self,h:Handle<Texture>)->Option<&Texture>;
    fn get_mut(&mut self,h:Handle<Texture>)->Option<&mut Texture>;
    fn remove(&mut self,h:Handle<Texture>)->Option<Texture>;
    fn touch(&mut self,h:Handle<Texture>,frame:u64);
    fn evict_lru(&mut self,target_bytes:usize)->usize;
    fn used_bytes(&self)->usize; fn budget(&self)->usize; fn len(&self)->usize;
    fn arena(&self)->&HandleArena<Texture>; // for the shading layer
}
```

Mip generation is a box filter. Bilinear sampling uses 8.8 fixed weights.
`Bc1` decode is a real DXT1 block decoder (4×4 blocks, 2-bit indices, 1-bit
transparent mode).

---

## `gfx-raster` (critical layout)

```rust
pub const TILE: u32 = 32;
pub const TILE_AREA: usize = 1024;

#[repr(C)]
#[derive(Clone,Copy,Debug,Default,bytemuck::Pod,bytemuck::Zeroable)]
pub struct Vtx { pub x:i32, pub y:i32, pub z:f32, pub u:f32, pub v:f32, pub color:u32 } // 24 B

#[repr(C)]
#[derive(Clone,Copy,Debug,bytemuck::Pod,bytemuck::Zeroable)]
pub struct TriRec {
    pub v: [Vtx;3],       // 72 B
    pub tex: u64,         // 8 B, Handle<Texture>::to_raw(), u64::MAX = none
    pub mat: u32,         // 4 B, MaterialKey
    pub color: u32,       // 4 B, packed Rgba8
    pub normal: [f32;3],  // 12 B
    pub depth_key: u8,    // 1 B, 0 = nearest
    pub pad: [u8;3],      // 3 B  (total 104 B, 8-aligned, no padding)
}
pub const NO_TEXTURE: u64 = u64::MAX;

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub struct TileBin { pub offset: u32, pub count: u32 }

pub struct Binner;
impl Binner {
    fn new(width:u32,height:u32,tile:u32)->Self;
    fn clear(&mut self);
    fn reserve(&mut self,max_tris:usize); // pre-grow refs; no alloc during bin()
    fn bin(&mut self,tris:&[TriRec])->BinStats; // count -> scatter -> per-tile counting sort by depth_key
    fn bins(&self)->&[TileBin];
    fn refs(&self)->&[u32];
    fn tiles_x(&self)->u32; fn tiles_y(&self)->u32; fn tile_size(&self)->u32;
}
#[derive(Clone,Copy,Debug,Default)]
pub struct BinStats { pub tris:u32, pub refs:u32, pub tiles_touched:u32 }

#[derive(Clone,Copy,Debug,Default)]
pub struct RasterStats { pub px_tested:u64, pub px_shaded:u64, pub tex_fetches:u64, pub tris:u32, pub tiles:u32 }

#[derive(Clone,Copy,Debug)]
pub struct Fragment {
    pub x:i32, pub y:i32, pub z:f32, pub u:f32, pub v:f32, pub inv_w:f32,
    pub bary:[f32;3],
}

pub trait Shade { fn shade(&self, tri:&TriRec, frag:&Fragment) -> Rgba8; }

pub struct TileTarget {
    pub color: *mut u32, pub stride: usize,
    pub depth: [f32; TILE_AREA],
    pub tile_x: u32, pub tile_y: u32, pub width: u32, pub height: u32,
    pub z_max: f32, pub dirty: Rect,
}
impl TileTarget {
    /// # Safety: `color` must point at a framebuffer of at least
    /// `stride * height` u32 pixels, and this tile's pixels must not be
    /// written by another target concurrently.
    unsafe fn new(color:*mut u32,stride:usize,tile_x:u32,tile_y:u32,width:u32,height:u32)->Self;
    fn write(&mut self,x:i32,y:i32,color:u32);
    fn depth_at(&self,x:i32,y:i32)->f32;
    fn set_depth(&mut self,x:i32,y:i32,z:f32);
}

fn rasterize_tri<S: Shade>(tri:&TriRec, shader:&S, target:&mut TileTarget, stats:&mut RasterStats) -> bool;
fn rasterize_tile_bin<S: Shade>(refs:&[u32],tris:&[TriRec],shader:&S,target:&mut TileTarget,stats:&mut RasterStats);
fn tile_index(tile_x:u32,tile_y:u32,tiles_x:u32)->usize;
fn triangle_screen_bounds(tri:&TriRec,width:u32,height:u32)->Option<Rect>;
```

Raster rules:

- 16.8 fixed point, `i64` edge functions, pixel centers at `x+0.5`.
- Screen-space y grows downward; front faces have positive signed area.
  Backfaces (area ≤ 0) are rejected before binning.
- Depth is `1/w`; larger is nearer; test `z >= depth`, init depth `0.0`.
- `u`,`v` in `Vtx` are already `u/w`, `v/w`. In `Fragment`, `u` and `v` are
  recovered as `(u/w)/(1/w)`.
- Top-left fill rule to avoid double-shading shared edges.
- `target.dirty` is unioned with the tile-local bbox actually shaded.

`Binner::bin` is two-pass (count then scatter) and must not allocate after
`reserve()` has been called with `tris.len()`. Bins are front-to-back
(`depth_key` ascending).

---

## `gfx-shade`

```rust
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Variant { Unlit, UnlitTex, Lit1, Lit1Tex, Lit1SpecTex, LitVtxColor, Ui }
impl Variant { const fn from_u32(u32)->Self; const fn as_u32(self)->u32; }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct MaterialKey(pub u32);
impl MaterialKey {
    const fn new(v:Variant, flags:u32)->Self; // variant | flags<<8
    const fn variant(self)->Variant;
}

#[derive(Clone,Copy,Debug)]
pub struct DirectionalLight { pub direction: Vec3, pub color: Rgba8, pub ambient: Rgba8 }
impl Default for DirectionalLight; // direction (-0.5,-1,-0.3) normalized, white, 0x202020

#[derive(Clone,Copy,Debug,Default)]
pub struct Lighting { pub light: DirectionalLight }

pub struct ShadeResources<'a> {
    pub textures: &'a HandleArena<Texture>,
    pub lighting: Lighting,
}

fn rasterize_bin(refs:&[u32], tris:&[TriRec], res:&ShadeResources<'_>,
                 target:&mut TileTarget, stats:&mut RasterStats);
fn rasterize_tri(tri:&TriRec, res:&ShadeResources<'_>, target:&mut TileTarget, stats:&mut RasterStats);
fn dither_565(color:Rgba8,x:i32,y:i32)->u16; // 4x4 Bayer
```

`rasterize_bin` matches `Variant::from_u32(tri.mat & 0xFF)` **once per
triangle** and calls `gfx_raster::rasterize_tri::<VariantShader>`. No
per-pixel dynamic dispatch. Texture variants look up `tri.tex` in
`res.textures`; `NO_TEXTURE` falls back to unlit. Lighting uses `tri.normal`
and `res.lighting`.

---

## `gfx-2d`

```rust
pub struct DamageTracker;
impl DamageTracker {
    fn new()->Self; fn with_limits(max_rects:usize,merge_fraction:f32)->Self;
    fn clear(&mut self); fn add(&mut self,rect:Rect); fn is_empty(&self)->bool;
    fn rects(&self)->&[Rect]; fn merged(&self)->Option<Rect>;
    fn total_area(&self)->u64; fn take_merged(&mut self)->Option<Rect>;
}

pub enum DrawOp {
    Rect { rect:Rect, color:Rgba8 },
    RoundRect { rect:Rect, radius:f32, color:Rgba8 },
    Image { rect:Rect, texture:u64, uv:Rect, alpha:u8 }, // texture = Handle::to_raw
    LinearGradient { rect:Rect, c0:Rgba8, c1:Rgba8 },
    RadialGradient { rect:Rect, center:Vec2, radius:f32, c0:Rgba8, c1:Rgba8 },
    Path { path:Path, color:Rgba8 },
    Text { x:i32, y:i32, text:String, color:Rgba8, scale:u32 },
}
pub struct DisplayList;
impl DisplayList {
    fn new()->Self; fn clear(&mut self); fn push(&mut self,op:DrawOp); fn ops(&self)->&[DrawOp];
    fn rect(&mut self,rect:Rect,color:Rgba8); fn round_rect(...); fn image(...);
    fn linear_gradient(...); fn radial_gradient(...); fn text(...); fn path(...);
}

pub struct Path; // move_to, line_to, quad_to, cubic_to, close, rect, circle
impl Path { fn new()->Self; fn is_empty(&self)->bool; fn bounds(&self)->Rect }
fn flatten_path(path:&Path,tolerance:f32,out:&mut Vec<Vec2>);

pub struct Renderer2D;
impl Renderer2D {
    fn new()->Self;
    fn render(&mut self, list:&DisplayList, textures:&HandleArena<Texture>,
              pixels:&mut [u32], stride:usize, width:u32, height:u32) -> Rect;
}
```

`Renderer2D::render` draws every op and returns the union of the rects it
touched (tight damage). Paths use an 8× vertical supersampled scanline coverage
buffer and one span blend. Text uses a built-in 5×7 bitmap font for ASCII
32..=126, scaled by `scale`, drawn through the same coverage blend. Images use
`Texture::sample_bilinear` and `alpha`. Layers/glyph atlas are optional extras
but `Renderer2D` must own any scratch it needs and reuse it across frames.

---

## `gfx-3d`

```rust
pub struct Vertex { pub position:Vec3, pub normal:Vec3, pub uv:Vec2, pub color:Rgba8 }
pub struct Mesh { pub vertices:Vec<Vertex>, pub indices:Vec<u32>, pub bounds:Aabb }
impl Mesh { fn new(vertices:Vec<Vertex>,indices:Vec<u32>)->Self; fn cube(size:f32)->Self;
            fn plane(size:f32,subdiv:u32)->Self; fn sphere(radius:f32,segments:u32,rings:u32)->Self }

pub struct Instance {
    pub mesh: Handle<Mesh>,
    pub transform: Mat4,
    pub material: MaterialKey,
    pub texture: Option<Handle<Texture>>,
}

pub struct Camera {
    pub position:Vec3, pub target:Vec3, pub up:Vec3,
    pub fov_y:f32, pub near:f32, pub far:f32,
    pub view:Mat4, pub proj:Mat4, pub view_proj:Mat4,
    pub frustum: [Vec4;6],
}
impl Camera {
    fn new(position:Vec3,target:Vec3,up:Vec3,fov_y:f32,near:f32,far:f32)->Self;
    fn update(&mut self, aspect:f32);
    fn frustum_planes(&mut self);
}

pub struct Scene {
    pub meshes: HandleArena<Mesh>,
    pub instances: Vec<Instance>,
    pub lighting: Lighting,
}
impl Scene { fn new()->Self; fn add_mesh(&mut self,mesh:Mesh)->Handle<Mesh>; fn add_instance(&mut self,inst:Instance) }

pub struct FrameParams { pub viewport:Rect, pub width:u32, pub height:u32, pub tier:Tier }
pub struct RenderStats { pub submitted:u32, pub culled:u32, pub tris:u32 }

fn build_triangles(scene:&Scene, camera:&Camera, params:&FrameParams,
                   out:&mut Vec<TriRec>) -> RenderStats;
```

`build_triangles` transforms instances, culls against the camera frustum,
near-plane clips, projects to screen (16.8), computes `depth_key`
(`255 - z*255`), fills `TriRec` including `mat`, `tex`, `color`, `normal`, and
respects `tier.params().max_visible_tris`. `out` is cleared first.

---

## `gfx-sched`

```rust
pub struct Pool;
impl Pool {
    fn new(threads:usize)->Self;
    fn threads(&self)->usize;
    /// Persistent workers; blocks until every chunk is processed. Chunks are
    /// claimed from an atomic cursor in `chunk`-sized batches.
    fn parallel_for<F>(&self, len:usize, chunk:usize, f:F) where F: Fn(usize,usize) + Sync;
    fn shutdown(&mut self);
    fn stats(&self)->PoolStats;
}
pub struct PoolStats { pub jobs:u64, pub steals:u64 }

pub struct FrameClock;
impl FrameClock { fn new(hz:f32)->Self; fn interval_ms(&self)->f32; fn wait(&mut self); fn tick(&mut self)->f32 }

pub struct DeterministicExecutor;
impl DeterministicExecutor { fn parallel_for<F>(&self,len:usize,chunk:usize,f:F) where F: Fn(usize,usize) }
```

No thread is created or destroyed per frame. `Pool` parks workers on a condvar
and wakes them with one notify per job. `Drop` shuts down and joins.

---

## `gfx-engine` (orchestrator — written by the lead, not by crate agents)

```rust
pub struct Device<S: Surface>;
impl<S: Surface> Device<S> {
    fn new(surface:S, config:Config)->Result<Self>;
    fn begin_frame(&mut self)->Result<Frame<'_,S>>;
    fn stats(&self)->&Stats;
    fn tier(&self)->Tier;
    fn set_tier(&mut self,tier:Tier);
    fn create_texture(&mut self,tex:Texture)->Handle<Texture>;
    fn texture(&self,h:Handle<Texture>)->Option<&Texture>;
    fn set_lighting(&mut self,l:Lighting);
    fn input(&self)->&InputRing;
    fn set_thermal(&mut self,status:ThermalStatus);
}
pub struct Frame<'a,S:Surface>;
impl Frame<'_,S> {
    fn clear(&mut self,color:Rgba8);
    fn set_camera(&mut self,cam:&Camera);
    fn draw_scene(&mut self,scene:&Scene);
    fn draw_ui(&mut self,list:&DisplayList);
    fn draw_rect(&mut self,rect:Rect,color:Rgba8);
    fn present(self)->Result<Stats>;
}
pub enum ThermalStatus { Nominal, Light, Moderate, Severe, Critical }
```

The engine renders at `Config::internal_size()` and either writes directly to
the locked surface (when scale == 1.0 and format is RGBA8888) or into an owned
u32 buffer that is upscaled/565-dithered on present. A frame with no draw calls
does not lock or post the surface.

---

## `gfx-tools` (lead + harness agent)

```rust
pub struct HeapSurface; // Surface impl over a Vec<u8>
impl HeapSurface { fn new(w:u32,h:u32,fmt:SurfaceFormat)->Self; fn presents(&self)->u64;
                   fn last_dirty(&self)->Rect; fn pixels_rgba8(&self)->Option<&[u32]>;
                   fn save_ppm(&self,path:&Path)->std::io::Result<()> }
pub struct Demo { pub scene:Scene, pub camera:Camera, pub ui:Option<DisplayList>, pub animate:bool }
pub fn build_demo(id:&str,width:u32,height:u32)->Option<Demo>;
pub const SCENES: &[&str] = &["menu_static","2d_platformer","3d_corridor","3d_outdoor","particles_stress"];
```

`bench` accepts `--scene <id> --seconds <f> --width <u32> --height <u32> --tier <Q0..Q4>
--threads <n> --report json|text --out <path>`. It prints per-frame stats and
an aggregate (avg/p95/p99/max ms, RSS, tier, overdraw, fill rate, presents).
`golden` renders one frame to PPM and compares against `tests/golden/<id>.ppm`
(`--update` writes the reference). `cook` packs a directory into a `.pak`.

---

## `gfx-android`

`cdylib` built only for `target_os = "android"`. It implements `Surface` over
`ANativeWindow` and exposes JNI methods for `dev.cpugfx.GfxView`:

```
nativeCreate(surface: Surface, width: i32, height: i32, refreshHz: f32): jlong
nativeFrame(nanos: jlong)
nativePause() / nativeResume() / nativeDestroy()
nativeTouch(action: i32, pointer: i32, x: f32, y: f32)
```

A dedicated render thread owns the `Device`; `nativeFrame` signals it via a
condvar. `nativeDestroy` stops and joins the render thread **before** returning
so `surfaceDestroyed` can never race a locked buffer. The Kotlin shell uses
`SurfaceView` + `SurfaceHolder.Callback` + `Choreographer.FrameCallback`.

On non-Android targets the crate compiles to an empty library so the workspace
still checks on the host.
