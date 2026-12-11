# NexArch system overview

NexArch is a layered translation stack. Each layer has one job and talks to the
next through the interfaces locked in `cpu/docs/NEXARCH_CONTRACTS.md`.

```
Android UI (Kotlin, SurfaceView)
        │ InputEvent / surface lifecycle
        ▼
android-bridge ──► nexarch-core (session: load, step, draw, present)
                      │
      ┌───────────────┼────────────────┬─────────────────┐
      ▼               ▼                ▼                 ▼
   loader          cpu translator    windows         graphics
 PE32/PE32+      decode → IR →       Win32 API,       D3D cmds →
 IAT/EAT         cached blocks       VM, objects      CPU renderer
      │               │                │                 │
      └───────────────┴────────────────┴─────────────────┘
                      ▼
        gfx-* CPU renderer (raster, shade, texture, 2D/3D)
                      ▼
              ANativeWindow / heap surface
```

## Design rules

1. Never assume the host can execute x86-64 code; every guest instruction is
   decoded and executed by NexArch.
2. Windows compatibility is implemented in Rust, not by booting Windows.
3. Graphics rendering happens on the CPU through the existing `gfx-*` crates.
   Vulkan, OpenGL ES and GPU backends are not dependencies.
4. Core execution features are real implementations, not placeholders.
5. Correctness first; optimization is measured, not assumed.
6. Host tests and integration tests run without an APK build.

## Data flow for one frame

1. Android delivers input events into `InputState` through the JNI bridge.
2. `nexarch-core` steps the guest translator up to the configured step budget.
   Calls to registered Windows API thunks dispatch into `Win32`.
3. Guest graphics commands are translated by `nexarch-graphics` into renderer
   draws and executed into a CPU framebuffer.
4. The frame is posted to the Android surface; the compositor only presents it.

## Budgets

The renderer's resource contract remains authoritative (see `cpu/README.md`):
static menus are near-zero cost, 2D at 720p stays under one core, and 3D at
0.75× internal resolution stays within the tier budget. The Windows layer uses
page-granular committed memory and refuses operations outside mapped regions.
