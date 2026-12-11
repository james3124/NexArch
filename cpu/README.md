# cpu-gfx — NexArch native backend

This workspace is the native backend of NexArch (see `../project.txt`). It
contains the CPU-only graphics engine described below plus the Windows
compatibility, PE loading, CPU translation, audio, input and profile crates
added by NexArch. The module interfaces are locked in
[`docs/NEXARCH_CONTRACTS.md`](docs/NEXARCH_CONTRACTS.md); the renderer
interfaces remain in [`docs/CONTRACTS.md`](docs/CONTRACTS.md).

A CPU-only graphics API and rendering engine for Android. No Vulkan, no OpenGL ES, no GPU backend — rasterization, shading, memory and presentation all happen on the CPU, with the built-in Android compositor used only as a display sink.

- [Architecture](docs/ARCHITECTURE.md) — system design, resource model, budgets.
- [Plan](docs/PLAN.md) — phases, gates, risks.
- [Contracts](docs/CONTRACTS.md) — locked cross-crate interfaces.
- [Build & test](docs/BUILD.md) — host tests, benchmarks, golden images, Android.
- [Android](docs/ANDROID.md) — NDK/Gradle build and lifecycle rules.

## Resource contract

| Scenario | CPU | RSS | Swap |
|---|---|---|---|
| Static menu | ~0 | 35–45 MB | 0 |
| 2D @60, 720p | 0.6–1.0 core | 45–60 MB | 0 |
| 3D @60, 0.75× internal | 1.5–2.2 cores | 60–80 MB | 0 |

## Layout

```
crates/   gfx-core  gfx-mem  gfx-simd  gfx-raster  gfx-shade
          gfx-tex   gfx-2d   gfx-3d    gfx-sched   gfx-engine
          gfx-android  gfx-tools
android/  SurfaceView shell + JNI glue
docs/     architecture, plan, contracts, build, android
```
