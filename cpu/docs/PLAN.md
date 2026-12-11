# Implementation Plan

Companion to `docs/ARCHITECTURE.md`. Each phase ends with something runnable on the device and a numbers table.

**Prerequisites (blocking, currently missing in this workspace):**
- Android NDK r27+ (`sdkmanager "ndk;27.2.12479018"`) — the SDK present here has build-tools only.
- Gradle 8.x + JDK 21 (JDK is present; Gradle is not).
- `cargo-ndk` (`cargo install cargo-ndk`).
- `adb` for device install/benchmark.
- Host: rustc 1.100.0, target `aarch64-linux-android` already installed. Host is aarch64, so native tests/benchmarks are representative.

---

## Phase 0 — Skeleton and honest baseline (1 week)

- Cargo workspace with the crate map from §4 (empty but compiling).
- Kotlin app: `SurfaceView`, `SurfaceHolder.Callback`, `Choreographer`, JNI create/frame/pause/destroy.
- Native: lock window buffer, fill with a gradient, unlock/post, 60 fps.
- Host harness: `cargo test` + `bench` binary.

**Gate:** solid 60 fps at 720p on device; 0 allocations/frame; measured baseline of an empty frame (expect < 0.5 ms CPU).

## Phase 1 — Memory subsystem (1 week)

- Arenas (typed, reset-per-frame), slab pools, ring buffers, byte accounting.
- RSS sampler, soft/hard/cap enforcement, swap guard, `onTrimMemory` hook.
- `.pak` format + `mmap` + 64 KB residency pages + LRU.

**Gate:** 10-minute soak with zero RSS drift; forced pressure test purges correctly; no `malloc` in the frame path (instrumented).

## Phase 2 — Present path and damage (1 week)

- Zero-copy present with dirty rects; buffer-count 2; RGB565 + dither path.
- Frame skip when damage is empty; vsync pacing correctness (no missed deadlines over 5 min).
- Measure geometry-switch cost vs. in-engine upscale; pick one (ADR).

**Gate:** static scene = 0 presents, < 0.3 ms/frame; scrolling 2D layer = only damage region repainted.

## Phase 3 — Raster core, single thread (2 weeks)

- 16.8 fixed-point setup, guard-band clip, edge-function rasterizer, tile depth, early-Z.
- NEON blend/copy/fill kernels + scalar fallback; golden-image tests.
- Scanline 2D path rasterizer with 8× coverage AA.

**Gate:** 2D AA demo matches reference images; single-thread fill rate ≥ 60 Mpix/s shaded at 720p on one A75.

## Phase 4 — Threading (1 week)

- Persistent worker pool, work-stealing tile queue, batched futex wake, priorities.
- Deterministic mode for tests; straggler penalty.

**Gate:** 6-worker scaling ≥ 3.2× on 2 big + 4 little at Q2; idle pool consumes 0% CPU; no thread churn across 10k frames.

## Phase 5 — 3D pipeline (2–3 weeks)

- Scene graph, instancing, frustum cull, LOD, SoA transform, near-plane clip, binning + depth sort.
- Texture formats, mips, bilinear sampler, material variants, Gouraud lighting.
- Full 3D demo scene with 50k tris.

**Gate:** `3d_corridor` at Q2, 60 fps, p95 ≤ 12 ms, ≤ 2.2 cores, RSS ≤ 80 MB.

## Phase 6 — Governor and telemetry (1 week)

- Tier table, control law, thermal/battery/swap inputs, HUD overlay.
- Benchmark harness with JSON reports and regression thresholds.

**Gate:** forced thermal simulation (fake sensor input) degrades smoothly with ≤ 1 tier change per 10 s; all §17 gates pass.

## Phase 7 — Streaming and virtual-memory hardening (1 week)

- Demand paging with lookahead, stream thread, prefetch cap, eviction under pressure.
- Large-scene test (200 MB assets on a 3.7 GB device, 96 MB RSS cap).

**Gate:** zero swap over a 30-minute large-scene run; asset hitch < 1 frame (prefetch hit rate > 95%).

## Phase 8 — Optimization pass (2 weeks)

- Deferred/visibility-buffer mode, software HZBO, tile size A/B, upscale A/B.
- Cache-behavior tuning with `perf`/simpleperf; kill the top 5 hotspots.
- 30-minute thermal soak on the T606.

**Gate:** `3d_outdoor` at Q2 60 fps; overdraw ≤ 1.3×; no tier below Q1 during soak.

## Phase 9 — API freeze and docs (1 week)

- Public API final, semver, examples: 2D platformer demo, 3D spinning scene, UI toolkit sample.
- Full docs: API reference, porting guide, performance guide.

**Gate:** a fresh sample app builds from the docs alone.

---

## Ongoing risks

| Risk | Trigger | Response |
|---|---|---|
| Fill rate below target on A55-heavy devices | phase 3 gate | lower default tier; 16×16 tiles for little cores |
| `setBuffersGeometry` jank | phase 2 | in-engine upscale path |
| NDK/Gradle toolchain friction | phase 0 | pin versions, vendor a `cargo-ndk` wrapper |
| Thermal throttling on T606 | phase 8 soak | 30 fps mode, Q0 fallback |
| Scope creep into "GPU emulation" | any | reject: no API surface that requires a GPU backend |
