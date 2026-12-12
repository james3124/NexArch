# NexArch — Missing Functions Implementation Plan

> **Status:** plan, 2026-12-11. Companion documents:
> `docs/runtime_compat_mapping.md` (the inventory this plan
> operationalises — symbol-level evidence per DLL), `docs/opcode_mapping.md`
> (CPU coverage), `docs/renpy_runtime_mapping.md`, and
> `docs/compat_patch_plan.md` (how gaps discovered on devices get
> reported and hot-patched while this plan's work is in flight).
> `docs/kotlin_shell_plan.md` §16.3 owns how failures surface in the UI.
>
> **Question this answers:** which functions does a real Windows game
> need that NexArch does not yet provide (or only approximates), in
> what order should they be implemented, and how will we know each
> one is done?

---

## 1. Where we actually are (evidence summary)

The three reference games (Cocos x86, Ren'Py x64, Unity x64) import
against a surface that is already broad:

- **Win32 exports:** distinct missing imported symbols **0 / 0 / 0**
  for kernel32 and user32 across the three games (2026-12-11 literal
  scan, `runtime_compat_mapping.md` §4–§5); COM, IME, shell, version,
  HID, crypto and Winsock surfaces cover their imported sets.
- **CPU:** 766/766 corpus mnemonics decoded, 0 undecoded instructions
  in the reference corpus sweep (`opcode_mapping.md` §2, Batch G7).
- **Graphics/audio/input surfaces exist** (D3D9/11/12 COM objects,
  waveOut/DSound mixing, XInput) with honest `E_NOTIMPL`/`E_FAIL`
  returns at the remaining edges.

So the remaining work is **not** "add the missing exports for these
three games" — it is:

1. **Execution depth** behind exports that exist (shader execution,
   D3D12 drain, GS/rasterizer feeding, async IO semantics).
2. **Inert approximations** that games can see through (fonts, icons,
   IME composition, menus, HID reports).
3. **Long-tail functions** that *other* games import (or resolve
   dynamically via `LoadLibrary`/`GetProcAddress`, which static
   import scans undercount — `runtime_compat_mapping.md` §12) and
   that the three reference games happen not to need.
4. **Honest-failure stubs** (`secur32`, `ncrypt`, `D3DCompile`,
   aggregating COM) that should become real or stay explicitly
   unimplemented with correct error codes.

Every work item below names its **compat key** (`dll!export` or
subsystem tag) so device reports (`compat_patch_plan.md` §2) and
patch packs feed straight into this backlog.

## 2. Method (how items enter and leave this plan)

- **Inventory:** static import scans per game binary (method in
  `runtime_compat_mapping.md` §1/App. C), plus dynamic-demand
  discovery: `UNSUPPORTED_API` / `MISSING_EXPORT` /
  `UNKNOWN_OPCODE` compat events from device sessions
  (`compat_patch_plan.md` §2), plus harness runs (`game-harness.yml`
  reference-game captures).
- **Done criteria per function:** (a) exported with correct ABI for
  x86 and x64 guests, (b) semantics covered by a focused harness
  fixture (tiny PE calling just this function, asserting guest-visible
  results), (c) reference-game suite still green, (d) mapping doc
  updated in the same commit.
- **Honest stubs stay until implemented:** a function that returns a
  correct error code today is *not* silently removed; it graduates
  through stub → functional → proven, in that order.

## 3. The catalog

Priority tiers: **P0** = blocks a class of games from booting or
running correctly · **P1** = blocks features/levels within running
games · **P2** = polish, fidelity, rare paths.

### 3.1 Graphics execution depth (P0 — biggest visual gap)

| Function / capability | Compat key | State today | Implementation sketch |
|---|---|---|---|
| HLSL front end (`D3DCompile`, `D3DCompile2`) | `d3dcompiler_47!D3DCompile*` | Honest `E_FAIL` + diagnostic blob (`graphics`/`windows/src/d3d12.rs` area) | HLSL→DXBC compiler subset (SM5): lexer/parser for declarations, expressions, intrinsic calls; emit DXBC via existing validator/translator. Start with the profiles Unity/Ren'Py SDL actually compile at runtime (vs_5_0/ps_5_0 common subset). |
| D3D12 command-list execution to surface | `d3d12!ExecuteCommandLists` drain | Lists record into the D3D12 translator; not executed to the surface | Wire the recorded token stream into the existing present path (the D3D11 drain is the template). |
| Full pixel-shader program execution | `d3d11!PSSetShader` execution | PS CB0 read as rasterizer tint only | Execute DXBC PS per-pixel (or per-tile batched) instead of tint: reuse `shaders.rs` DXBC interpreter with real rasterizer output targets. |
| Geometry-shader output → rasterizer | `d3d11!GSSetShader` feeding | GS executes parsed geometry (attribute passthrough otherwise) | Feed GS-emitted primitives into the rasterizer vertex path (today: parsed only). |
| Render-to-texture formats | `d3d11!OMSetRenderTargets` + MRT | Size-matched RGBA8/BGRA8 copy-back on `Present` only | Generalise the copy-back: arbitrary formats, MRTs, depth formats, resolve semantics. |
| `OpenSharedResource` / shared handles | `d3d11!OpenSharedResource*` | Not modelled | HANDLE table mapping guest handles to engine textures (mostly bookkeeping once MRT/copy-back lands). |
| `CheckCounter*` / `CheckFeatureSupport` beyond current answers | `d3d11!Check*` | Honest partial answers | Answer from the translator's real capability set (formats, tiers) instead of constants. |
| `D3D12SerializeRootSignature` | `d3d12!D3D12SerializeRootSignature` | Fails diagnostic (no root-signature model) | Model root signatures (descriptor tables/root CBVs) — prerequisite for real D3D12 execution. |
| `D3D12GetInterface` | `d3d12!D3D12GetInterface` | `CLASS_E_CLASSNOTAVAILABLE` | Return the device interface object once root signatures exist. |
| `DXGIGetDebugInterface1` | `dxgi!DXGIGetDebugInterface1` | Not exported | Debug-layer object (mostly no-op validation hooks); export with inert-but-correct vtable. |
| Remaining `E_NOTIMPL` vtable slots | `d3d11!*` (14 slots across d3d9/d3d11/d3d12/d3dcom per grep) | `E_NOTIMPL` | Enumerate per-interface from the COM headers; implement or document per slot in `runtime_compat_mapping.md` §6.2. |
| Real font outlines (GDI) | `gdi32!CreateFont*` rendering | 8×8 raster font stands in (`TextOut*`) | Embed a vector font rasterizer (public-domain TTF subset) behind the existing `TextOut` path; keep 8×8 as fallback. |

### 3.2 CPU / execution core (P1 — correctness edges)

| Function / capability | Compat key | State today | Implementation sketch |
|---|---|---|---|
| EVEX broadcast operands | `cpu!EVEX` | Approximated (truncated lanes) | Full broadcast operand decode for the implemented EVEX subset. |
| Writemasking beyond LL=2 subset | `cpu!EVEX-k` | Merge/zero only on LL=2 moves/FP arith | Extend mask application to the remaining EVEX forms. |
| Gather/scatter | `cpu!VGATHER*` | Length-decode to fault trap | Implement element gather/scatter over the existing scalar paths. |
| XOP forms | `cpu!XOP` | Length-decode to fault trap | Rare in games; implement only if compat reports demand it. |
| x87 environment loads | `cpu!FLDENV/FRSTOR` | No-op | Save/restore the x87 control/status environment words. |
| C++ exception unwinding | `msvcrt!__CxxFrameHandler3`, `!_CxxThrowException`, `!__CppXcptFilter` | Registered stubs; setjmp capture works, catch unwinding does not | Two-phase unwind over `.pdata` + personality routines: implement `__CxxFrameHandler3` chain walk (FuncInfo/try blocks) on top of the existing `RtlVirtualUnwind` machinery. This is the single biggest *correctness* gap for C++ games (many indie titles are C++). |
| Termination handlers in unwind | `kernel32!RtlUnwindEx` | Resets chain, does not invoke termination handlers | Invoke `UNW_FLAG_EHANDLER`/`UHANDLER` handlers during unwind (shares machinery with C++ EH above). |
| `_pipe` | `msvcrt!_pipe` | Fails honestly (Win32 `CreatePipe` exists) | Map onto silver: implement over the aio/pipe handle model or leave failing — low value, document. |

### 3.3 Win32 API long tail (P1/P2 — other games' imports)

| Function | DLL | State today | Notes |
|---|---|---|---|
| `WSASocketW`, `WSADuplicateSocketW` | `ws2_32` | Missing (extended socket creation) | Map onto the existing socket model (protocol/provider info ignored → real socket). |
| `WSASendTo`, `WSARecvFrom` | `ws2_32` | Missing (buffer datagram variants exist) | Thin wrappers over `sendto`/`recvfrom` paths. |
| `WSAAddressToStringW` / `WSAStringToAddressW` | `ws2_32` | Missing | Text conversion over `sockaddr` ↔ string (host resolver for names). |
| `GetNameInfoW`, `inet_ntop` | `ws2_32` | Missing (A forms exist) | Wide-form twins of implemented calls. |
| Overlapped/async WSA + blocking-socket parking | `ws2_32` | Would-block returns recorded; no completion semantics | OVERLAPPED completion via the scheduler event path (mirrors file async IO below). |
| `Get/SetNamedSecurityInfoW` | `advapi32` | Missing (named-object security) | Record descriptors by name in the sandbox store (ACLs already recorded, not enforced). |
| `OpenProcessToken` (+ token family) | `advapi32` | Missing | Synthetic token handle with the recorded security posture. |
| `RegNotifyChangeKeyValue` | `advapi32` | Missing | Watch registration + event fire on sandboxed registry writes. |
| `CreateProcessAsUserW` | `advapi32` | Missing | Delegate to `CreateProcess` model (no user switching in sandbox). |
| CryptoAPI beyond SHA-1/MD5 | `advapi32`/`bcrypt` | Other algorithms `ERROR_NOT_SUPPORTED` | Add SHA-256/512 (bcrypt already has AES; hash set is small). |
| `CertGetCertificateChain`, `CertVerifyCertificateChainPolicy` | `crypt32` | Approximations | Real chain building over mounted system stores (currently empty) — value is low until a game verifies TLS chains offline. |
| SSPI (`secur32`) | `secur32` | Honest failure codes only | Real SSPI needs a TLS stack — defer; keep honest codes. |
| NCrypt key storage | `ncrypt` | Honest failures (`NTE_*`) | Persisted key store file format if a game demands it (compat reports will say). |
| Icons from PE resources | `shell32`/`user32` | `ExtractIcon*` zero icons; `LookupIconIdFromDirectory` picks ids only | Implement PE `GRPICONDIR` rasterisation (the Shell's `PeIcon` is a Kotlin twin — share the format logic). |
| Dropped-file delivery (`WM_DROPFILES` source) | `shell32` | Empty drop lists | Host→guest drop plumbing (Android drag/SAF intents); niche on Android. |
| `SHFileOperationW` extras | `shell32` | No recycle bin, wildcards, or progress UI | Wildcards are cheap; recycle bin is a folder convention (`$Recycle.Bin` in sandbox). |
| Menus (real item model) | `user32` | Inert (no item model) | Menu handles + item state; games that draw their own menus won't care — implement when a title is observed using native menus. |
| IME composition | `imm32` | Inert context, no composition state | Real composition strings/candidate window for text-heavy VNs (Ren'Py IME paths). |
| HID report parsing/delivery | `hid` | One synthetic inert device | Parse the synthetic descriptor into reports; deliver real pad reports via the existing `input::InputState`. |
| `CoCreateFreeThreadedMarshaler`, `CoGetObjectContext`, `RoGetAgileReference` | `ole32` | Unregistered | Agile/marshal object model — implement the free-threaded marshaler stub-object pattern first. |
| `IErrorInfo` method execution | `ole32` | Pointer stored, methods not executed | Guest COM object with working `GetDescription`/`GetSource`/`HelpFile`. |
| `GetObjectA/W` completeness | `gdi32` | Fills BITMAP/LOGBRUSH/LOGFONTW from object model | Fill the remaining object types as games demand them. |

### 3.4 Audio & input (P1)

| Function / capability | Compat key | State today | Implementation sketch |
|---|---|---|---|
| DirectInput 8 | `dinput8.dll` (absent entirely) | Older games (pre-XInput era) poll via DI8 | Device objects over `input::InputState` (keyboard/mouse/pad), `IDirectInput8::CreateDevice`, acquire/poll/get-device-state. |
| XAudio2 | `xaudio2_*` (absent) | Modern indie titles increasingly use XAudio2 voices | Voice graph → existing `RingSink` mixer: buffers, volume/pan/frequency, callbacks. Report-driven priority. |
| WASAPI | `mmdeviceapi` (absent) | Rare in games; mostly tools | Defer unless compat reports demand it. |
| DirectSound 3D buffers | `dsound!IDirectSound3D*` | 2D buffers only ("no 3D buffers") | 3D listener/buffer position → per-buffer gain/pan from distance (cheap approximation first). |
| `waveIn` real capture | `winmm!waveIn*` | Silent zero-filled buffers | Host mic is out of scope on Android shell; keep silent, document. |
| MCI non-WAV elements | `winmm!mciSendString*` | WAV only; others `MCIERR_*` | MP3/OGG decode only if a game demands it via MCI (most use their own decoders). |

### 3.5 Loader / process model (P2 — robustness)

| Function / capability | Compat key | State today | Notes |
|---|---|---|---|
| Dynamic-demand discovery | `loader!GetProcAddress` miss logging | Structured errors exist | Feed every miss into compat events (`compat_patch_plan.md` §2) — this is how §3.3/§3.4 items get prioritised by real demand instead of guesses. |
| PE quirks (truncated resources, odd subsystems, bound imports) | `loader!pe` | Bounded, tolerant | Add fixtures per quirk as reports arrive; keep `LOADER_REJECT` events descriptive. |
| `.pdata` unwind-info versions | `loader!pe` | Unsupported version → `InvalidImage` | Accept-and-ignore newer unwind versions where safe. |
| Relocation types | `loader!relocations` | Unknown types skipped, never fatal | Log-and-skip is the policy; revisit only on evidence. |

## 4. Milestones

Sequencing follows impact on "a game actually runs", not ease:

### MF0 — Measurement plumbing (unblocks prioritisation)

- [ ] Compat-event counters for the §3.3/§3.4 long tail wired from
      session layer (unknown API/export names aggregated per session),
      per `compat_patch_plan.md` §2 — after this, priority arguments
      cite device data instead of static scans alone.
- [ ] Harness fixture template: one tiny PE per function (call →
      assert guest-visible result), reusing the existing test-app
      pattern in `cpu/src/executor.rs` test suites.

### MF1 — Execution depth that changes what games can do (P0)

- [ ] D3D12 command-list execution to surface.
- [ ] Full PS program execution (replace CB0 tint).
- [ ] GS output feeding the rasterizer.
- [ ] Render-to-texture beyond RGBA8/BGRA8 copy-back.
- [ ] HLSL front end subset for `D3DCompile`/`D3DCompile2`
      (SM5 profiles Unity emits at runtime).

Exit gate: NTR Kazoku (Unity/D3D11 static path) and Hokage (SDL D3D9)
render through the full path in the harness with presented frames;
`runtime_compat_mapping.md` §6.2 updated from "exported" to
"executing" per entry.

### MF2 — Correctness core (P1, C++/async-heavy titles)

- [ ] C++ exception unwinding (`__CxxFrameHandler3` chain + termination
      handlers in `RtlUnwindEx`).
- [ ] Overlapped/async IO completion semantics (file + WSA):
      completion routines/ports over the scheduler wait path.
- [ ] DirectInput 8 device objects.

Exit gate: a C++-exception-throwing fixture PE catches and recovers;
an overlapped-read fixture completes via completion routine; a
DI8-polling fixture reads pad state.

### MF3 — Long-tail APIs by reported demand (P1/P2)

Ordered by compat-report volume, seeded with this list:

- [ ] `ws2_32` extended family (`WSASocketW` … `inet_ntop`).
- [ ] XAudio2 voice subset (if reports demand it).
- [ ] Named-object security + token APIs + `RegNotifyChangeKeyValue`.
- [ ] SHA-256/512 for CryptoAPI/bcrypt.
- [ ] PE icon extraction (icons in shell/user32 paths).
- [ ] IME composition state.
- [ ] Font outlines (vector rasterizer behind `TextOut`).

Exit gate per item: fixture passes; mapping doc row updated;
compat issue for that key closed referencing the engine build.

### MF4 — Fidelity polish (P2)

- [ ] EVEX broadcast/write-mask completion, gather/scatter.
- [ ] Cert chain building/policy (if demanded).
- [ ] Real HID report delivery, menu item model, `SHFileOperationW`
      wildcards/recycle-bin convention.
- [ ] Marshaler/agile COM objects, `IErrorInfo` execution.

## 5. Testing strategy (per item)

1. **Fixture PE per function** in the harness (`tests/compatibility`
   fixtures pattern): asserts the guest-visible contract (return
   values, output buffers, side effects) under x86 **and** x64 where
   applicable.
2. **Reference-game regression:** the three-game harness captures
   must not regress (presented verdicts + step/API counts compared —
   the project already treats these as first-class evidence).
3. **Re-measure:** after each milestone, re-run the §1 inventory
   method (literal import scan + dynamic-demand aggregation) and
   update `runtime_compat_mapping.md` §5/§6 tables and
   `opcode_mapping.md` §2 in the same commit.
4. **Device spot-check:** `docs/android_qa.md` §1 script on the
   affected engine kind (Unity/D3D11 for graphics items, Ren'Py for
   IME/input items) when the item touches a shell-visible path.

## 6. Risks & mitigations

| Risk | Mitigation |
|---|---|
| Building functions no game calls (static-scan noise) | MF0 measurement first; compat reports gate MF3 ordering (§2) |
| HLSL front end balloons | SM5 subset scoped to observed runtime-compiled profiles; honest `E_FAIL` remains the fallback for unsupported constructs |
| Full PS execution costs perf on CPU rasterizer | Batching/tile execution over the existing DXBC interpreter; profile budgets in the Shell already exist to trade quality |
| C++ EH subtlety (corrupt FuncInfo, multiple inheritance) | Fixture-first: implement against generated test PEs (MSVC-style tables), not against one game's binary |
| Scope creep into "emulate all of Windows" | This plan's catalog is the boundary; new entries require a compat report or a reference-game import scan line |

## 7. Decisions

| # | Decision | Rationale |
|---|---|---|
| MF-D1 | Inventory source of truth stays `runtime_compat_mapping.md` + `opcode_mapping.md`; this plan only sequences | Avoids drift between two catalogs |
| MF-D2 | Demand (device compat events) outranks static import counts for MF3 order | Dynamic `GetProcAddress` demand is invisible to import scans (§12 caveat) |
| MF-D3 | Honest error codes are acceptable end-states for truly out-of-scope surfaces (SSPI/NCrypt/WASAPI) until demand appears | Correct failure > fake success for games' fallback paths |
| MF-D4 | Fixture-PE-first development per function | Matches the repo's evidence culture (harness verdicts over claims) |
