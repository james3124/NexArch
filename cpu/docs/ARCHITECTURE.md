# CPU Graphics Engine — System Architecture

**Status:** design proposal v1
**Target:** Android, arm64-v8a, API 26+ (API 31+ for perf hints / thermal)
**Hard constraint:** no Vulkan, OpenGL ES, D3D, Metal, or any GPU compute/render backend.
**Primary design goal:** a game running on this engine must cost *little CPU, little RAM, and effectively zero virtual RAM*, and must fall to near-zero cost when nothing on screen changes.

---

## 1. The resource problem, stated honestly

A CPU rasterizer is fill-rate-bound. Nothing in the architecture can change that; what it can change is **how many pixels are touched per frame** and **how many bytes are moved per pixel**.

At 1280×720 a naive immediate-mode CPU renderer touches ~0.9M pixels, and with 2–3× overdraw that is 2–2.5M pixel-shader invocations plus ~20MB of traffic per frame. At 60 Hz that is 1.2GB/s and roughly 4–6 cores. That is the failure case we are designing *against*.

The architecture therefore rests on four measurable rules:

| Rule | Mechanism | Effect |
|---|---|---|
| Never touch a pixel twice | front-to-back per-tile bins + early-Z | overdraw shading → ~1.0× |
| Never touch a pixel that did not change | damage tracking, layer tile caches, frame skip | static scene → 0 px/frame |
| Never move a byte more than once | zero-copy present, render into the window buffer | no 3.7MB/frame memcpy |
| Never allocate during gameplay | arenas, pools, ring buffers, budget governor | 0 allocator calls/frame, flat RSS |

Everything else in this document is in service of those four rules.

**Steady-state targets on the reference device** (Unisoc T606: 2×A75 + 6×A55 @1.61GHz, 3.7GB LPDDR4X, Android):

| Scenario | CPU (of 8 cores) | RSS | Swap |
|---|---|---|---|
| Static menu / paused game | < 3% (near 0 when idle) | 35–45 MB | 0 |
| 2D game, 60 fps, 720p | 0.6–1.0 core | 45–60 MB | 0 |
| 3D game, 60 fps, internal 0.75× → 720p | 1.5–2.2 cores | 60–80 MB | 0 |
| 3D game, 30 fps fallback (thermal) | 1.0–1.4 cores | 60–80 MB | 0 |
| Worst case (budget exhausted) | hard-capped, see §13 | ≤ 96 MB | 0 |

The ceiling is enforced, not hoped for: the governor degrades quality before it lets the engine exceed its budget, and the memory subsystem refuses allocations that would breach the cap.

---

## 2. Design principles

1. **Cost proportional to change, not to screen area.** Damage rects and dirty tiles are first-class, not an optimization pass.
2. **One buffer, zero copies.** The renderer writes directly into the `ANativeWindow` buffer; the compositor does the scaling.
3. **Latency over throughput.** One frame of latency, vsync-paced, no internal frame queues deeper than 1.
4. **Fixed budgets, enforced.** CPU ms, bytes/frame, RSS, and texture residency all have hard caps checked at runtime.
5. **Cache-first data layout.** 32×32 tiles, SoA vertex data, 4-pixel NEON blocks; working set designed to sit in L1/L2, not to saturate DRAM.
6. **No dynamic dispatch in the pixel loop.** Material variants are compile-time microkernels selected once per draw, not per pixel.
7. **Swap is a failure state.** Virtual memory is used for cold, file-backed assets only, and any swap-in traffic during gameplay triggers an emergency purge.
8. **Graceful on 2 big cores.** Never assume 8 cores. Parallelism is data-driven (tile count), so a 2-core device simply runs fewer tiles concurrently at the same per-frame cost.

---

## 3. System context

```
┌─────────────────────────────── Android app process ───────────────────────────────┐
│                                                                                   │
│  Kotlin shell (UI thread)                     Render thread (native, big core)    │
│  ┌──────────────────────┐   JNI (rare)        ┌───────────────────────────────┐   │
│  │ Activity / SurfaceView│ ───────────────►   │ gfx-android: Device           │   │
│  │ Choreographer pulse   │ ◄─── stats ─────── │  frame loop, present, stats   │   │
│  │ input → ring buffer   │                    └───────────────┬───────────────┘   │
│  └──────────────────────┘                                    │                   │
│                                                              ▼                   │
│  ┌───────────────────────────────────────────────────────────────────────────┐   │
│  │                      engine core (Rust, no_std-able)                      │   │
│  │  scene/2D lists → cull → transform → clip → bin → tile jobs → raster      │   │
│  │  memory: arenas / pools / residency / budget                              │   │
│  └───────────────────────────────┬───────────────────────────────────────────┘   │
│                                  │ work-stealing tile queue                     │
│         ┌────────────────────────┼────────────────────────┐                      │
│         ▼                        ▼                        ▼                      │
│   raster worker 0          raster worker 1          raster worker N-1           │
│   (persistent, parked)     (persistent, parked)     (persistent, parked)        │
│                                                                                  │
│  ANativeWindow (SurfaceView buffer) ◄── zero-copy present, dirty rects           │
└──────────────────────────────────────────────────────────────────────────────────┘
                                   │
                                   ▼
                    SurfaceFlinger / hardware composer
                    (system-side scaling + composition)
```

Two threads by default; N−1 workers exist but sit in `futex` wait when there is no work. No thread is created or destroyed at runtime.

---

## 4. Crate map

```
cpu-gfx/
├── crates/
│   ├── gfx-core/      math (vec/mat, fixed-point), color, handles, errors, config, time
│   ├── gfx-mem/       arenas, slab pools, ring buffers, RSS accounting, budget, swap guard
│   ├── gfx-simd/      NEON + scalar kernels: blend, copy, fill, edge-eval, texture fetch
│   ├── gfx-raster/    triangle setup, tile bins, edge-function rasterizer, Z, coverage
│   ├── gfx-shade/     material variants, microkernels, lighting, tone/dither
│   ├── gfx-tex/       formats, mip chains, block decode, residency cache, samplers
│   ├── gfx-2d/        path flattening, scanline AA, gradients, glyph atlas, damage
│   ├── gfx-3d/        scene graph, meshes, camera, cull, clip, batching
│   ├── gfx-sched/     thread pool, tile queue, affinity, frame clock
│   ├── gfx-engine/    Device/Frame orchestration, present path, governor
│   ├── gfx-android/   cdylib: JNI, ANativeWindow, choreographer, thermal, lifecycle
│   └── gfx-tools/     golden-image harness, asset cooker, bench runner
├── android/           Gradle project; Kotlin shell; SurfaceView; manifest
└── docs/
```

Dependency direction is strictly downward: `gfx-engine → gfx-3d/gfx-2d →
gfx-raster → gfx-simd → gfx-core`. Only `gfx-android` knows about Android. The
core builds and runs on host `aarch64-linux-gnu` for tests and benchmarks — the
same ISA as the device, so host numbers are representative.

Runtime dependencies are deliberately tiny: `libc`, `bytemuck`, and a hand-rolled work-stealing deque. No `rayon`, no `serde`, no `log` in hot paths, no async runtime.

---

## 5. Frame pipeline

```
 input ring ──► update ──► visibility (cull) ──► transform/clip ──► bin ──► tiles
                                                                              │
   ┌──────────────────────────────────────────────────────────────────────────┘
   ▼
 [parallel] for each dirty tile in front-to-back depth order:
     setup  →  edge-function raster  →  early-Z  →  shade  →  blend
   │
   ▼
 resolve damage rects ──► present (lock → GPU-less copy if needed → unlockAndPost)
```

Stage budgets at 60 fps (total wall ≤ 12 ms, leaving 4.6 ms of vsync slack):

| Stage | Budget | Runs on |
|---|---|---|
| Input drain + animation update | 1.0 ms | render thread |
| Cull + LOD select | 1.0 ms | render thread + workers |
| Transform / clip / bin | 1.5 ms | workers |
| Tile raster + shade | 7.0 ms wall | workers (parallel) |
| Damage resolve + present | 0.8 ms | render thread |
| Governor + telemetry | 0.2 ms | render thread |

Stages are a job graph with one fork/join point (bin → tiles) and one optional second join (tiles → resolve). No stage is allowed to be an unbounded loop over assets; anything that could be is a streaming job on the low-priority queue.

---

## 6. Memory architecture

### 6.1 Four allocation classes

| Class | Backing | Lifetime | Used for |
|---|---|---|---|
| **Frame arena** | one 8 MB anon region, bump pointer | reset at frame start | bins, clipped verts, draw records, damage lists |
| **Persistent pool** | anon, `MADV_HUGEPAGE` | app lifetime, fixed slots | framebuffer staging, tile depth, mesh/texture descriptors, ring buffers |
| **Residency cache** | `mmap` of `.pak` file (read-only) | LRU, evictable | texture pages, mesh pages, audio, fonts |
| **Decode scratch** | anon, reused, `MADV_DONTNEED` on release | per-asset | block decompression, mip generation |

Rules: no `malloc` in the frame path; arenas are typed (`Arena<T>` of `Pod`), so a bad reset cannot corrupt a persistent object; every allocation is tagged with a class so the budget governor can attribute RSS.

Allocation sizes are fixed where possible: 32×32 tiles, 4 KB bin chunks, 8 MB arenas, 64 KB command rings. Fixed sizes make fragmentation a non-issue and make "fits in budget" a static property.

### 6.2 Framebuffer and buffers

- The **present buffer** is owned by the window system (`ANativeWindow_lock`), never by us. No engine-side full-screen color buffer exists in the default path.
- **Tile depth** is per worker: 32×32 × f32 = 4 KB, reused for every tile. Total: one per thread × 4 KB = 32 KB.
- **Optional full-frame depth + triangle ID** (1.8 MB + 3.7 MB at 720p) exists only in `static-camera` mode, is allocated lazily, and is the first thing freed under pressure.
- **Sparse 2D layer cache**: 32×32 RGBA tiles allocated on demand, capped at 12 MB; an empty layer costs 0 bytes.
- **Glyph atlas**: 2 MB, single 2048² texture, LRU eviction by last-used frame.

At 720p the engine's own steady-state footprint is ~60 MB, of which ~40 MB is evictable caches.

### 6.3 Budget enforcement

```
soft = 72 MB  → evict least-recently-used residency pages until below
hard = 84 MB  → drop quality tier, free optional buffers (static-camera depth/ID)
cap  = 96 MB  → refuse allocations; degrade to Q0; log
```

RSS is sampled every 10 frames from `/proc/self/statm` (one `read`, no parse libraries) and cross-checked in debug against an internal byte counter. A mismatch > 5% indicates a leak path and aborts in debug builds.

### 6.4 Virtual memory policy

The engine never asks the kernel to swap. It does the paging itself, which is exactly the job a GPU driver would normally do for us:

1. **Assets live in packed `.pak` files**, `mmap`ed `PROT_READ`, `MAP_PRIVATE`. Pages are file-backed and therefore reclaimable by the kernel without swap. An eviction is `munmap` of a slice, not a write to swap.
2. **Page granularity is 64 KB** — texture mip level 0 is split into 64 KB pages; the residency manager tracks each page's last-use frame.
3. **Demand paging with lookahead.** The scene's next-N assets are prefetched with `MADV_WILLNEED` on the low-priority queue while the current frame renders. Prefetch is capped at 4 MB in flight.
4. **Pressure response:** `onTrimMemory(RUNNING_LOW)` → drop all non-pinned pages; `RUNNING_CRITICAL` → drop pinned-but-not-rendered pages and shrink layer caches.
5. **Swap guard.** `/proc/vmstat` `pswpin` is sampled every 500 ms. Any non-zero delta during gameplay is treated as an emergency: purge all caches, force Q0, and stop prefetch. Swapping is never a steady state — if it happens, the engine is already broken and must retreat.

Why this is enough: the live working set is bounded by the quality tier (max visible textures + depth + bins ≈ 55 MB at Q3), so the kernel never has a reason to page us out. The 3.7 GB device has no problem holding that; the goal is that *the system's* memory pressure is irrelevant to frame time, because none of our hot data is evictable.

### 6.5 What is explicitly never swapped or paged

- the locked `ANativeWindow` buffer,
- per-worker tile depth,
- the current frame's bins and vertex scratch,
- the thread pool's stacks after warm-up (bounded: 8 × 512 KB VA, ~40 KB resident each),
- the glyph atlas while text is on screen.

---

## 7. CPU architecture

### 7.1 Thread model

```
render thread (main, BIG, nice -8)
  ├─ worker 0..N-1  (BIG first, then LITTLE; nice -4)
  └─ stream thread  (LITTLE, nice 4)  — pak decode, mip gen, prefetch
```

- `N = clamp(cores - 1, 1, 6)`; on the T606 that is 6 workers (2 big + 4 little).
- Workers are persistent, parked on a futex; wake cost ~5 µs for the whole pool (one futex wake per worker, issued in the same cache line batch).
- Priority via `androidSetThreadPriority` / `setpriority`; affinity is *not* forced (Android may reject it) — the scheduler's EAS handles placement, and work-stealing prevents a slow little core from becoming a straggler.
- The **stream thread never blocks a frame**. Its queue is bounded (8 MB) and drops low-value work (mip generation of invisible textures) rather than back-pressuring the renderer.

### 7.2 Work distribution

Work unit = one 32×32 tile. At 720p that is 40×23 = 920 tiles; at 0.75× (960×540) it is 510. Tiles are distributed by a Chase–Lev style deque: the render thread owns the global queue, workers steal in batches of 4 tiles to amortize contention. Tiles are assigned in **interleaved order** (`tile_id * 7 mod n`) so that adjacent tiles land on different workers and share L2 only when beneficial.

Straggler control: after all tiles are claimed, the render thread joins rasterization. Budget overrun is measured per worker; a worker that exceeds 1.5× the median gets no more steals next frame (soft penalty, decays).

### 7.3 Why this keeps CPU low

- Idle = parked threads, not spins.
- Small scenes = few tiles = few woken workers (the queue is drained before the rest wake).
- Static scene = no tiles at all = zero work.
- No per-frame thread wakeup storm: one batched wake.
- No allocation = no `mmap`/`brk`, no page faults after warm-up.
- No syscalls in the raster loop; one `lock`/`post` pair per frame.

Measured cost to expect: at Q2 (0.75×, 510 tiles, ~1.6× overdraw) on the T606, raster ≈ 2.5–3.5 ms wall with 2 big cores, plus 1.5 ms for update/bin. That is ~1.5–2.2 cores at 60 fps — 20–28% of the SoC.

---

## 8. Raster core

### 8.1 Coordinate and depth format

- Screen space: `i32` with 8 fractional bits (16.8), guard band ±16k px. This keeps edge functions in `i32` with no overflow and lets stepping by a 32-px tile be a simple shift.
- Depth: `f32` storing **1/w** (larger = nearer), tested with `>=`, interpolated linearly in screen space (no perspective divide needed). Tile depth 32×32×4B = 4 KB.
- Interpolation: `z`, `1/w`, `u/w`, `v/w`, and flat attributes are plane equations stepped in `i32`/`f32` per 4-px block; `u,v` recovered with one reciprocal per 4 px (`vrecpe` + one Newton step, ~4 cycles).

### 8.2 Triangle setup (once per triangle)

1. Screen-space bbox → tile range.
2. Backface test on the signed area; reject before touching bins (also the depth-sort key).
3. Guard-band clip: reject fully outside; clip only triangles crossing the near plane (rare, one plane). No full 3D clipping — screen-space scissor handles the rest.
4. Write a compact triangle record into the frame arena:

```rust
#[repr(C)]
struct TriRec {          // 48 B, 16-aligned for NEON
    v: [Vtx; 3],         // x,y screen i16.8 packed + z, u/w, v/w
    tex: TexHandle,      // 8 B: page base + sampler id
    mat: MaterialKey,    // 4 B: variant id, flags
    depth_key: u8,       // front-to-back bucket
    _pad: [u8; 3],
}
```

5. Append a 4-byte `(tri_id)` reference to each overlapping tile bin.

### 8.3 Tile bins

Per tile: a `u32` offset into a shared `u32` array, plus a count. Bins are filled by a two-pass count-then-scatter using an atomic-free scheme (per-worker local bins, then merge) so binning parallelizes without contention.

After binning, each tile's references are **counting-sorted by `depth_key`** (8 bits, 256 buckets, O(n) with a 256-entry scratch). Front-to-back order is what makes early-Z effective; without it, overdraw shading doubles.

### 8.4 Tile raster loop

For each bin entry, in depth order:

1. **Coarse reject:** recompute the triangle's bbox against the tile; skip if the tile is fully behind the tile's current max depth (per-tile z-max cache) — kills most occluded geometry for free.
2. **Edge setup for the tile:** evaluate the three edge functions at the tile origin (3 muls), then step by 1 px horizontally / 32 px vertically.
3. **4-px NEON block:** 4 edge evaluations, `vtst`-style coverage mask, early-out if empty. Depth test the covered lanes with `vcgt`; if all fail, skip shading.
4. **Shade** the surviving lanes (texture fetch + material microkernel), **blend**, **store**.
5. **Update tile z-max** for the coarse reject of later triangles (one store).

Cost per shaded 4-px block on A75 NEON: ~14–20 cycles for bilinear + modulate + alpha blend. At 1.6 GHz, ≈ 0.35 Gpx/s per core theoretical for fully covered blocks; expect 0.12–0.18 Gpx/s with real coverage and gaps.

### 8.5 Anti-aliasing

- **3D:** MSAA is unaffordable. Default is post-process edge AA on the *damage* region only (cheap 4-tap local contrast blend, ~3 ops/px), or 2× supersampling in Q4.
- **2D:** analytic scanline coverage (8 sub-samples vertically) — this is where AA is actually visible and worth paying for.

---

## 9. Shading model

A material is a **compile-time variant**, not a runtime shader:

```rust
enum Variant { Unlit, UnlitTex, Lit1, Lit1Tex, Lit1SpecTex, LitVtxColor, UI, ... }
```

The renderer's pixel loop is a generic function instantiated per variant, and the draw call stores a small `fn` pointer chosen once. No per-pixel branch, no interpreter, no JIT (JIT would need W^X memory and cost RAM).

Lighting: one directional light + hemispheric ambient in the base variant, evaluated per **vertex** (Gouraud) or per **4-px block** with a cheap Lambert approximation. Per-pixel specular is a Q4-only option.

Escape hatch: a bytecode interpreter for user shaders exists but is documented as 3–5× slower and capped at 1 draw per frame — the intended path is always a variant.

---

## 10. 2D engine

- **Path → edges → scanline.** Coverage is accumulated in a per-tile `u8` coverage buffer, then a single NEON span blend. An 8× vertical supersample inside the span keeps quality high without a second pass.
- **Fills:** solid, linear/radial gradient via a 256-entry LUT (precomputed per gradient, not per pixel), image with the same samplers as 3D.
- **Text:** grayscale coverage glyphs in a 2 MB atlas, subpixel-positioned via 4 pre-baked phase variants per glyph (no runtime filter). LCD filtering off by default (costs 3× width).
- **Layers:** a `Layer` is a sparse tile set + damage list. A 200×60 button costs 12 tiles (48 KB), not a full screen.
- **Damage propagation:** every draw op reports an integer rect; the compositor unions rects, merges if > 8 rects or > 40% of screen, and blits only those tiles into the present buffer.

This is the path that makes menus and VN-style games cost ~0: idle UI is literally not redrawn.

---

## 11. 3D engine

```
Scene { meshes, instances, materials, lights }
  └─ cull:  per-instance sphere vs frustum  →  per-mesh cluster (optional)  →  per-tile coarse-Z
  └─ LOD:   screen-space error, 3 levels, hysteresis 1 frame
  └─ xform: SoA positions (x,y,z,w arrays), NEON 4-wide, per instance
  └─ clip:  near plane only, then screen-space scissor
  └─ bin:   tile refs, depth-keyed
```

- **Meshes** are stored SoA, 16-byte aligned, indexed; vertices are 3×f32 position + 2×f16 UV + packed normal/color = 20–24 B. Vertex cache is a 64 KB per-worker scratch.
- **Instancing** is the default for repeated props: transform once per instance, share the binning work when instances share a bin mask (static grid).
- **Occlusion:** optional software hierarchical Z built from the previous frame's depth at 1/8 resolution (720p → 160×90, 14 KB). It costs one blit and kills 30–60% of hidden draws in indoor scenes. Off at Q0–Q1.
- **Textures:** trilinear only at Q3+; bilinear with mip bias at Q2; nearest with mip at Q0. Minification without mips is the single biggest cache-thrash risk, so mips are mandatory, not optional.

---

## 12. Present path

```
ANativeWindow_setBuffersGeometry(w, h, WINDOW_FORMAT_RGBA_8888)   // once per resize
loop:
  ANativeWindow_lock(&buf, &dirty)        // returns CPU pointer, no GPU involvement
  render damage tiles directly into buf   // zero-copy
  ANativeWindow_unlockAndPost()
```

- **Direct-to-buffer is the default.** Rendering into the locked buffer removes the 3.7 MB/frame copy that a separate framebuffer would cost (~0.9 ms and ~220 MB/s).
- **Dirty rects:** `ANativeWindow_lock`'s `inOutDirtyBounds` is set to the union of damage; the compositor then updates only that region. If a device ignores it, we still save the internal work — only the compositor's copy is larger.
- **Buffer count** 2; never 3 (triple buffering adds a frame of latency and 3.7 MB).
- **Format:** RGBA_8888 default; RGB_565 at Q0 with ordered 4×4 dithering applied during shading so gradients don't band (dither costs ~2 ops/px, worth it for 50% bandwidth).
- **Adaptive resolution:** switch `setBuffersGeometry` only at tier transitions (it reallocates buffers, ~5–15 ms stall). Alternative A/B-tested in phase 2: keep native geometry and upscale in `gfx-simd` (~0.6 ms at 2× nearest) if geometry switching proves janky on the target.
- **Frame pacing:** `AChoreographer_postFrameCallback` (API 24+) → render on the vsync callback, post before the deadline. No `sleep`, no busy-wait, no spin on the buffer queue.
- **Skip when static:** if damage is empty and no animation is pending, we do not lock or post. The previous buffer stays on screen; CPU cost of that frame is a governor tick (~20 µs).

---

## 13. Resource governor

The governor is the component that makes "little CPU" an invariant instead of a hope.

### Inputs (sampled, never blocking)

| Signal | Source | Cadence |
|---|---|---|
| frame time (p50/p95, EWMA) | `clock_gettime` around the frame | every frame |
| raster stage time | per-worker counters | every frame |
| tiles / px tested / px shaded | atomic-free per-worker counters, summed at join | every frame |
| RSS | `/proc/self/statm` | every 10 frames |
| swap in/out | `/proc/vmstat` | every 500 ms |
| thermal status | `AThermal_getCurrentThermalStatus` (API 30+) | every 500 ms |
| battery saver | `PowerManager.isPowerSaveMode` via JNI | on change |

### Outputs

A single discrete **quality tier Q0–Q4** plus three knobs: render scale, visible-triangle budget, texture residency budget. Tiers are the only interface — the rest of the engine never reads the sensors.

| Tier | Scale | Max vis. tris | Tex budget | AA | Lighting | Target |
|---|---|---|---|---|---|---|
| Q0 | 0.50 | 20k | 12 MB | off | unlit/Gouraud | 30 fps |
| Q1 | 0.60 | 40k | 18 MB | off | Gouraud | 30–60 |
| Q2 | 0.75 | 80k | 24 MB | edge | Gouraud | 60 |
| Q3 | 1.00 | 150k | 32 MB | edge | 1 dir + ambient | 60 |
| Q4 | 1.00 | 250k | 40 MB | 2× SS | + spec | 60 (flagship) |

### Control law

```
budget = frame_interval × 0.75          // 12.4 ms at 60 Hz
err    = p95_frame_time / budget
if err > 1.05 for 500 ms  → tier -= 1   (immediate, no debounce on the way down)
if err < 0.60 for 3 s     → tier += 1   (slow, hysteresis)
thermal ≥ MODERATE        → tier = min(tier, Q2)
thermal ≥ SEVERE          → tier = Q0, cap 30 fps
battery saver             → tier = min(tier, Q1)
swap_in > 0               → tier = Q0, purge caches, stop prefetch
```

Degradation order is fixed: resolution → draw distance → lighting → AA → max tris. Resolution first because fill rate dominates; AA last because it is the cheapest to keep.

Asymmetric response (fast down, slow up) prevents oscillation, which is more damaging to perceived smoothness than a stable lower tier.

---

## 14. Android integration

### Boundary

JNI is crossed **twice per app lifetime** (create/destroy) plus events. Per-frame data (input, timing) goes through a shared `AtomicU32` ring the Kotlin side writes and the native side drains — zero JNI in the frame loop.

### Kotlin side

```kotlin
class GfxView(ctx: Context) : SurfaceView(ctx), SurfaceHolder.Callback, Choreographer.FrameCallback {
    external fun nativeCreate(surface: Surface, w: Int, h: Int, refreshHz: Float)
    external fun nativeFrame(nanos: Long)   // called from Choreographer
    external fun nativePause(); external fun nativeResume(); external fun nativeDestroy()
    // SurfaceHolder.Callback → nativeCreate / nativeDestroy
    // onTouchEvent → lock-free ring (nativePollInput)
}
```

Lifecycle rules:
- `surfaceDestroyed` → stop the render thread, `ANativeWindow_release`, then return. Must never touch the window after returning (a classic crash).
- `onPause` → stop vsync callbacks, park workers, flush telemetry.
- `onTrimMemory(level)` → residency purge by level.
- Configuration change → recreate with new size; tier and caches survive.

### NDK specifics

- `aarch64-linux-android` target; `minSdk 26`, `targetSdk 34`.
- `-C target-feature=+neon` is baseline on arm64 (NEON is mandatory in AArch64); runtime dispatch only exists for optional dot-product/FP16 paths.
- `ANativeWindow_fromSurface` once, `setBuffersGeometry`, never `eglCreateWindowSurface` — no EGL, no GL.
- `AChoreographer` for vsync callbacks (API 24+); jank stats via `ATrace` / FrameTimeline rather than any GL extension.

### Build

- `cargo ndk -t arm64-v8a build --release` (or a CMake wrapper), `cdylib` linked into the APK's `lib/arm64-v8a/`.
- Gradle: standard `externalNativeBuild` or `jniLibs` drop-in. No CMake needed for the Rust-only path.
- `panic = "abort"`, `lto = "fat"`, `codegen-units = 1`, `strip = "symbols"` to cut ~1.5 MB.

---

## 15. Public API sketch

```rust
let mut dev = Device::new(Config {
    surface: window,                  // ANativeWindow*
    budget: Budget::balanced(),       // cpu.ms, rss.bytes, tiers
    threads: ThreadPolicy::Auto,
})?;

loop {
    let mut f = dev.begin_frame();    // drains input, ticks governor
    f.clear(Color::BLACK);
    f.set_camera(&cam);
    f.draw_scene(&scene);             // culled + binned + rasterized
    f.draw_ui(&ui_list);              // 2D display list, damage-tracked
    f.present()?;                     // locks, renders damage, posts; returns Stats
}
```

- Handles are generational indices (`TextureId(u32)`, `MeshId(u32)`), never `Arc<Mutex<…>>`.
- `Stats { frame_ms, raster_ms, tiles, px_shaded, rss_bytes, tier, swap_delta }` is the only observability surface; it feeds the on-device HUD and the governor.

---

## 16. Failure modes and their mitigations

| Failure | Symptom | Mitigation |
|---|---|---|
| Fill-rate collapse (camera zoomed into dense geometry) | frame time 3–5× | p95 governor drops tier in ≤500 ms; tri budget clamps binning |
| Overdraw explosion (particles, transparency) | shaded px ≫ screen | sorted bins + per-tile coarse-Z; transparency budget (max 1 full-screen layer of blended px) |
| Texture cache thrash | raster 2× slower, DRAM traffic spikes | mip bias up, residency eviction, Q step |
| Thermal throttle | frame time rises while counters flat | `AThermal` → tier cap, 30 fps mode |
| Big-core contention (system background work) | straggler worker | work stealing + steal-batch; render thread joins |
| Locked-buffer stall (compositor slow) | present blocks 1–4 ms | never block beyond deadline; if `lock` would stall, skip frame and re-post previous |
| Swap activity | multi-ms hitches | swap guard → purge + Q0, and log as a bug |
| Surface destroyed mid-frame | crash | render thread joined before `surfaceDestroyed` returns; window pointer cleared under a mutex |
| Memory leak | RSS drifts, `statm` vs counter mismatch | debug assert; per-class accounting in release telemetry |

---

## 17. Measurement and acceptance

The architecture is only credible if it is measured. Every phase ships with a reproducible scene and a numbers table.

**Harness:** `gfx-tools bench --scene <id> --seconds 30 --report json` runs on the device (and on host aarch64 for regression). Scenes: `menu_static`, `2d_platformer`, `3d_corridor`, `3d_outdoor`, `particles_stress`.

**Per-frame metrics:** wall ms, raster ms, tiles, px tested, px shaded, overdraw ratio, tex fetches, bytes written, RSS, tier, swap delta.

**Acceptance gates:**

| Gate | Target |
|---|---|
| `menu_static` idle | < 0.3 ms/frame CPU after 2 s, 0 present calls |
| `2d_platformer` @60 | p95 ≤ 8 ms, ≤ 1.0 core, RSS ≤ 60 MB |
| `3d_corridor` @60 Q2 | p95 ≤ 12 ms, ≤ 2.2 cores, RSS ≤ 80 MB |
| overdraw ratio | ≤ 1.3× shaded px per screen px (Q2) |
| allocations per frame | 0 in steady state (instrumented counter) |
| swap delta during 10-min play | exactly 0 |
| tier stability | ≤ 1 tier change per 10 s after warm-up |
| 30-min thermal soak | no tier below Q1 on the T606 without throttle |

---

## 18. Open questions (decide during phase 2/3 with data)

1. **Present scaling:** geometry-switch vs. in-engine 2× nearest upscale. Needs measurement of `setBuffersGeometry` cost on the T606.
2. **Deferred vs. immediate shading:** visibility-buffer second pass is likely a win only at overdraw > 1.6×; make it a tier knob and measure.
3. **Tile size 32 vs. 16:** 16 fits A55's 32 KB L1 better and improves load balance, but quadruples bin refs. Measure on both core types.
4. **Worth of software HZBO:** costs ~0.4 ms to build; measure hit rate per scene.
5. **Rust thread pool vs. `crossbeam-deque`:** hand-rolled is ~40 KB less RSS and no dependency; validate steal throughput at 6 workers.

---

## 19. Appendix — tile math and cache fit

32×32 tile at 720p = 40×23 tiles = 920 tiles (900 visible).

| Working set per tile | Bytes |
|---|---|
| color (RGBA8888) | 4 KB |
| depth (f32) | 4 KB |
| coverage (AA, u8) | 1 KB |
| bin slice | ~0.5–2 KB |
| **total** | **~10 KB** |

10 KB fits in A55's 32 KB L1d with room for the triangle record and texture lines; on A75 (64 KB L1d) two tiles can interleave. This is why the tile is 32 and not 64: 64×64 × 9 B = 36 KB, which no longer fits an A55 L1 and pushes every access to L2 — roughly a 1.6× slowdown on the little cores.

Frame arena math: 20k triangles × 48 B = 960 KB of tri records; 120k bin refs × 4 B = 480 KB; clipped verts 4 MB worst case. 8 MB arena covers Q3 with headroom, which is why the arena is 8 MB and not 64 MB.
