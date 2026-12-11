# NexArch

Android x86-64 Windows game compatibility and execution system.

NexArch translates x86/x86-64 Windows applications and PC games into work the
host ARM64 device can perform directly. It is a compatibility and translation
layer, not a Windows virtual machine and not a frontend around another
emulator. Windows graphics APIs are translated into the project's own CPU-only
renderer; the Android compositor is used only as the final display sink.

## Layout

```
NexArch/
├── cpu/                 existing Rust workspace (NexArch's native backend)
│   ├── crates/
│   │   ├── nexarch-common/    shared vocabulary, error and memory contract
│   │   ├── cpu/               x86/x64 decoder, executor, IR recompiler, cache
│   │   ├── windows/           Win32/NT compatibility, memory, objects, SEH
│   │   ├── loader/            PE32/PE32+, DLLs, IAT/EAT, relocations, TLS
│   │   ├── graphics/          D3D 9/10/11/12 → CPU renderer translation
│   │   ├── audio/             waveOut-compatible mixer and PCM sink
│   │   ├── input/             touch/key/controller → XInput-compatible state
│   │   ├── android-bridge/    JNI + native session lifecycle
│   │   ├── profiles/          game compatibility database
│   │   ├── logging/           bounded trace log
│   │   ├── nexarch-core/      session orchestration
│   │   └── gfx-*/             existing CPU-only software renderer
│   ├── android/               NexArch Shell (Kotlin app) + JNI glue
│   ├── docs/                  renderer contracts and NexArch contracts
│   └── tests/                 unit and golden-image tests
├── assets/                    compatibility data, profiles, shader/texture assets
├── docs/                      system-level documentation
└── tests/                     cross-module integration scenarios
```

The workspace lives in `cpu/` because that is the existing project: see
`project.txt` §"Existing Project Location". Do not create a second workspace.

## Build and test

Host checks (CI also runs these):

```sh
cd cpu
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace --all-targets
```

Android artifacts are built by GitHub Actions only; do not build a full APK
locally.

## Android Shell

`cpu/android/` contains **NexArch Shell**, the Kotlin Android app
(`dev.nexarch`) that carries the engine to a phone or tablet: a game
library, in-place import (folder / ZIP / single executable — games
stay where they live and play from their own folders), per-game
profiles, touch/gamepad/keyboard input, audio, and tap-to-export
diagnostics. Everything a user does is in the app's UI; no commands
to type. The full design is `docs/kotlin_shell_plan.md`.

APKs are built by GitHub Actions only:

- every push to `main` (and every PR) runs the `ci` workflow (host
  tests + JVM unit tests + `assembleDebug`/`assembleRelease`, plus
  `assembleDebugAndroidTest` so the device-only instrumented tests
  stay compilable; APKs uploaded as artifacts);
- tagging `v*` builds the release APK and publishes a GitHub
  release (signed when keystore secrets are set); dispatching
  `release` manually builds and uploads the APK artifact only.

On-device QA (reference games, abuse/accessibility scripts,
performance gates) is tracked in `docs/android_qa.md`.

## Current scope

Implemented now: the modular native backend (CPU translation with an IR-based
dynamic recompiler and translation cache, Windows memory/API/object emulation,
PE/DLL loading, CPU graphics translation, audio, input, profiles, logging) on
top of the existing CPU software renderer. See `docs/architecture/OVERVIEW.md`
and `cpu/docs/NEXARCH_CONTRACTS.md` for exact interfaces.

Future, explicitly optional: a native AArch64 machine-code emission backend for
the recompiler and an optional GPU acceleration backend. Neither replaces the
CPU renderer.
