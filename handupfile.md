# Handoff - NexArch runtime surface

State of the Windows-compatibility layer at the end of the 2026-12-08 session,
for whoever continues it.

## Where things stand

- HEAD: `5d6e0e4` (GDI CreateDIBitmap) on `master`. Tree is clean and green.
- Verified:
  - `cargo test -p nexarch-windows --lib` -> 194 passed, 0 failed
  - `cargo test -p nexarch-core --lib` -> 29 passed, 0 failed
  - `cargo check --workspace --all-targets` -> clean
- CPU decode coverage: a sweep over the three reference games (1,808,907
  unique encodings / 16,441,254 instructions) decodes with 0 Unknown.
- Cocos reference title (`real_game_smoke`) runs a 60k-step budget cleanly:
  `result=Ok`, 6,467,699 steps, 63,909 API calls.

## Reference games (`/home/Project/games`)

| Game | Engine | Arch |
|---|---|---|
| 6th Month for You and Me | Cocos2d-x | x86 |
| Hokage's Adopted Son | Ren'Py / Python 2.7 | x64 |
| NTR Kazoku | Unity / Mono | x64 |

Harnesses: `cpu/crates/nexarch-core/tests/real_game_{smoke,hokage,ntr_kazoku}.rs`
(run with `--ignored --nocapture`; `NEXARCH_GAME_STEPS`, `NEXARCH_GAME_TRACE`,
`NEXARCH_GAME_PPM` control them).

## Implemented runtime surface

- **CPU**: x86/x64 decoder + interpreter + IR JIT; full reference-game
  encoding coverage; x87 subset; SSE/SSE2/SSSE3/SSE4.1/AVX subset; VEX maps;
  EVEX decoded with 512-bit truncation to 256.
- **Windows core** (`windows/src/api.rs`): memory/heap, files, registry,
  threads, events/mutex/semaphores, TLS, critical sections, SRW locks,
  condition variables, pointer encoding, time, string conversion.
- **CRT shim** (`dispatch_crt`): stdio, string/memory, ctype, argv/env,
  errno, `_stat64`, `_initterm_e` semantics, `_malloc_crt`, locks, `onexit`.
- **Loader**: PE32/PE32+, imports/exports/forwarders, relocations, TLS,
  dependency graph, case-preserving sandbox paths.
- **Session** (`nexarch-core/src/session.rs`): guest PEB/TEB, SEH delivery,
  `initterm`, `GetProcAddress` for builtin modules, `RtlLookupFunctionEntry`,
  `RtlCaptureContext`, `RtlVirtualUnwind`, `RaiseException`, `RtlUnwind`
  (chain reset only), `SendMessage`/`DispatchMessage` wndproc re-entry,
  `EnumWindows`, `DialogBoxParam`, D3D11 context bridge on `Present`.
- **user32** (`windows/src/user32.rs`): classes, windows, message queue with
  hWnd/id filters, `DefWindowProc`, timers, capture, window longs,
  `GetSystemMetrics`, icon-directory lookup, `MessageBox`.
- **GDI** (`windows/src/gdi32.rs`): DCs, bitmaps, DIB sections,
  `BitBlt`/`StretchBlt`, `Get/SetDIBits`, `CreateDIBitmap`, `FillRect`,
  8x8-font `TextOut` rasterisation, text extent.
- **COM/D3D11** (`windows/src/d3d11.rs`): guest COM objects with vtables in
  guest memory, device/context/factory/swapchain/buffer/texture, `Map`/`Unmap`,
  class registry behind `CoCreateInstance`, `Present` flush.
- **Other**: HID (inert device), shell folder paths, version.dll fixed info,
  BCrypt/CryptoAPI SHA-1 + MD5, Crypt32 empty stores, Winsock startup,
  TCP loopback, UDP, DNS via the host resolver, SAFEARRAY core.

## Remaining work

1. **Crypt32 certificate parsing** - `CertCreateCertificateContext`,
   `CertEnumCertificatesInStore` over real ASN.1 data (stores are empty today).
2. **Truly blocking `GetMessage`** - the queue supports hWnd/id filtering;
   blocking needs the scheduler wait path.
3. **Most `ID3D11DeviceContext` methods** - resource views, shaders, draw
   rasterisation (the translator needs a full token stream with vertex data),
   clear, present details.
4. **Non-loopback networking** - real outbound sockets, `GetAddrInfoExW`,
   async WSA.
5. Smaller: `VariantChangeType` conversions beyond the copy case,
   `RtlUnwind` termination handlers, EVEX masking/broadcast, x87 environment
   restore.

## Architecture notes

- Layering: `nexarch-common` (interfaces) <- `cpu`, `loader`, `windows`,
  `graphics`, ... <- `nexarch-core` (session orchestration).
- API dispatch order in `Win32::dispatch`: `resolve()` (ApiFn table), then
  `dispatch_kernel32_extra`, then `dispatch_crt`, then native module exports
  (user32, gdi32, d3d11, opengl...).
- `Win32::new()` registers every subsystem; module bases live in
  `BUILTIN_MODULES`.
- x86 stdcall cleanup counts live in `nexarch-core/src/session.rs`
  (`x86_stdcall_arg_bytes`) - **add an entry for every new API**, or the stack
  drifts (this caused the Cocos null-return bug).
- COM: objects are guest pointers to guest vtables; each slot is a registered
  native export thunk; unimplemented slots share an `E_NOTIMPL` stub.

## How to verify

```sh
cd cpu
cargo fmt --all --check
cargo clippy --workspace --all-targets
cargo test --workspace --all-targets
# corpus decode sweep: see crates/cpu/examples/decode_sweep.rs
```

APK builds are CI-only (see `README.md`); do not build the Android app locally.

## Caveats

- Import counts are static; a missing symbol does not prove it is called.
- Several subsystems are intentional approximations (documented in
  `docs/runtime_compat_mapping.md` and the opcode mapping).
- The working tree is shared with other automated editing - re-check
  `git status` before large edits, and prefer the edit tool over scripted
  rewrites.
