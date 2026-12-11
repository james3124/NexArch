# Building and testing cpu-gfx

## Host (recommended while developing)

The host is `aarch64-unknown-linux-gnu` — the same ISA as the target device, so
native tests and benchmarks are representative.

```sh
cargo test --workspace
cargo run -p gfx-tools --bin bench -- --scene 3d_corridor --seconds 10 --report text
cargo run -p gfx-tools --bin golden -- --scene menu_static --update
cargo run -p gfx-tools --bin golden -- --scene menu_static
```

The engine renders headlessly through `gfx_tools::HeapSurface`, so no display
server, GPU, or Android device is required for correctness tests.

### Benchmarks

```sh
# 2D platformer at 60 fps, 720p, Q2
cargo run --release -p gfx-tools --bin bench -- \
  --scene 2d_platformer --seconds 30 --width 1280 --height 720 --tier Q2

# JSON report to a file
cargo run --release -p gfx-tools --bin bench -- \
  --scene 3d_corridor --seconds 30 --report json --out corridor.json
```

`bench` reports avg/p50/p95/p99/max frame time, RSS, tier, overdraw ratio, fill
rate, frames, and present count. `menu_static` is the static-frame gate: after
the first frame it must report zero presents.

### Golden images

`golden` writes/compares uncompressed P6 PPM files under `tests/golden/`.
PPM keeps the harness dependency-free; convert with any image tool if needed.

```sh
cargo run -p gfx-tools --bin golden -- --scene 3d_corridor --update
cargo run -p gfx-tools --bin golden -- --scene 3d_corridor
```

### Asset cooking

```sh
cargo run -p gfx-tools --bin cook -- assets/ assets.pak
cargo run -p gfx-tools --bin cook -- --list assets.pak
```

## Android

Prerequisites (see `docs/ANDROID.md` for details):

- Android NDK r27+ (`sdkmanager "ndk;27.2.12479018"`)
- `cargo-ndk` (`cargo install cargo-ndk`)
- Gradle 8.x + JDK 21
- `adb`

```sh
cargo ndk -t arm64-v8a build --release
mkdir -p android/app/src/main/jniLibs/arm64-v8a
cp target/aarch64-linux-android/release/libgfx_android.so \
   android/app/src/main/jniLibs/arm64-v8a/
cd android && gradle assembleDebug
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

The Android crate is cfg-gated to `target_os = "android"`; on the host it
compiles to an empty library so `cargo test --workspace` still works.

## Workspace layout

```
crates/
  gfx-core      math, fixed point, color, handles, config/tiers, time, surface, input
  gfx-mem       arenas, slabs, rings, RSS/swap sampling, budget, mmap/pak residency
  gfx-simd      NEON + scalar fill/copy/blend/gradient/upscale/565-dither kernels
  gfx-raster    triangle setup, tile bins, edge-function raster, depth, early-Z
  gfx-shade     material variants, lighting microkernels, dither
  gfx-tex       formats, mips, bilinear/trilinear samplers, BC1, residency cache
  gfx-2d        damage, display lists, paths + AA, gradients, text, images
  gfx-3d        meshes, camera, cull, near clip, transform, binning
  gfx-sched     persistent worker pool, parallel_for, frame clock
  gfx-engine    Device/Frame orchestration, present path, governor
  gfx-android   JNI + ANativeWindow surface + render thread (cdylib)
  gfx-tools     HeapSurface, demo scenes, bench/golden/cook
android/        Kotlin SurfaceView shell + Gradle project
docs/           architecture, plan, contracts, build, Android
```
