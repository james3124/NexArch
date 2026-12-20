# Unity runtime mapping — NTR Kazoku, and launcher-side conventions

Component map of what the reference Unity game demands from the Windows
layer, what NexArch provides for it, and — from a reference Android
launcher — the packaging/launch/save conventions Unity titles arrive
with in the wild.

Companion documents: `runtime_compat_mapping.md` (aggregate three-game
view; where the two disagree, the aggregate's §4 scan rows win for
import counts), `missing_functions_plan.md` (MF1–MF4 sequencing for the
gaps named here), `renpy_runtime_mapping.md` (the sibling companion for
the Ren'Py tree — same status vocabulary), `compat_patch_plan.md`
(how device-reported gaps become reports/patch packs).

- Reference game: **NTR Kazoku** (`NTR Kazoku.exe`, x64, Unity/Mono) —
  the Unity/D3D11 member of the three-game reference set and the
  MF1 exit-gate title in `missing_functions_plan.md` §4.
- **The game tree is not present on this machine at the time of
  writing** (`/home/Project/games/` is empty). Every import count below
  is quoted from the 2026-12-11 literal scan recorded in
  `runtime_compat_mapping.md` §4, not re-measured here. Re-measure with
  the §1/App. C method of the Ren'Py mapping before trusting a number
  after the tree changes.
- Code citations were verified against HEAD `2606d35` plus the
  2026-12-14 working tree (the MF0/MF1 session changes). The tree is
  edited concurrently: line numbers drift — grep by symbol name.

## Evidence tags

Every non-obvious claim carries one of these tags:

| tag | meaning |
|---|---|
| **[scan]** | recorded in the 2026-12-11 literal import/strings scan (`runtime_compat_mapping.md` §2/§4/§12) |
| **[code]** | verified in NexArch source at the time of writing (file:line cited; drift-prone) |
| **[ref]** | reference-derived from `001-lovely-singh/AnyPlay-Plugin-Unity` — a **rebranded Winlator fork** (LGPL-2.1). Facts about launcher-side conventions only; **no code or text from that repository is copied into NexArch, and its bundled prebuilt `.so` binaries must never be loaded or shipped** (single squashed rebrand commit, unverifiable provenance). For engine-behaviour references prefer upstream `brunodev85/winlator`. |
| **[conv]** | published Unity standalone-player convention, **not** re-verified against the NTR Kazoku binaries (absent from this machine). Marked rows are hypotheses for the harness to confirm. |

Status vocabulary (same as `renpy_runtime_mapping.md`): **impl** (export
registered with a real implementation), **partial** (inert/approximate or
subset), **missing** (no export registered — `GetProcAddress`/import thunk
cannot resolve), **guest** (supplied by a DLL shipped with the game),
**n/a**.

---

## 1. Engine profile

Quoted from `runtime_compat_mapping.md` §2 [scan]:

| | NTR Kazoku |
|---|---|
| Main exe | `NTR Kazoku.exe` (x64) |
| Engine | Unity (Mono) |
| Scripting | C# / Mono |
| Graphics | D3D11 (default), D3D12 optional |
| Audio | FMOD, winmm, dsound |
| Input | Unity Input System → XInput/HID |
| Networking | ws2_32 (53) |
| Media | Unity video (media foundation) |
| Shipped runtime DLLs | `UnityPlayer`, `MonoBleedingEdge/mono-2.0-bdwgc`, `D3D12/D3D12Core`, `UnityCrashHandler64` |

The defining demand pattern [scan §2 note]: **Unity loads D3D11/D3D12
and XInput dynamically**, so the static import counts (2 D3D11
functions, 3 DXGI functions) badly understate what the game calls. The
string evidence lists `D3D11CreateDevice`, `D3D11On12CreateDevice`,
`CreateDXGIFactory(1/2)`, `DXGIGetDebugInterface(1)`,
`D3D12CreateDevice`, `D3D12SerializeRootSignature`, `D3D12GetInterface`,
`D3D12RegisterLayers`, `XInputGetState`, `XInputGetCapabilities`,
`XInputSetState`, `waveOut*`, `dsound.dll`, `vulkan-1.dll`. §6 maps
each demand to its NexArch surface.

## 2. Game tree inventory (Unity standalone layout)

Canonical Unity standalone Windows tree [conv], with the rows the scan
actually confirms for NTR Kazoku [scan §2/§4] marked:

```
NTR Kazoku.exe                  guest exe (x64) — the scanned PE
UnityPlayer.dll                 [scan] engine DLL (guest, executed by NexArch)
NTR Kazoku_Data/                [conv] boot.config, globalgamemanagers,
                                resources.assets, sharedassets*, levels,
                                Managed/Assembly-CSharp.dll (+ deps)
MonoBleedingEdge/etc/mono/
  mono-2.0-bdwgc.dll            [scan] Mono runtime (guest DLL)
mscoree.dll                     [scan] CLR host shim (guest DLL)
D3D12.dll / D3D12Core.dll       [scan] D3D12 runtime (system DLL on real
                                Windows; guest-shipped here)
UnityCrashHandler64.exe         [scan] crash reporter (guest exe)
fmod*.dll / FMOD audio files    [scan §2 audio row names FMOD; the DLL
                                set itself was not itemised by the scan]
```

The `<exe>_Data` working-directory convention matters to NexArch
directly: the session seeds the guest cwd to `C:\<exe stem>_Data` when
that directory exists in the sandbox, because "Unity standalone players
open boot.config (and sibling files) relative to a working directory of
`<exe>_Data`" [code `session.rs` `load()`, the `data_dir` seeding block;
comment at the time of writing sits near `session.rs:1264`].

## 3. Startup path

Reconstructed from the profile, the scan's string evidence, and the
loader/session code — the game binaries are needed to confirm the exact
order [conv + code]:

1. **`NTR Kazoku.exe`** (x64 PE) — standard MSVC/UCRT startup, then
   loads `UnityPlayer.dll` (the engine) [conv].
2. **`UnityPlayer.dll`** initialises the Mono runtime through the CLR
   host (`mscoree.dll` → `MonoBleedingEdge/etc/mono/mono-2.0-bdwgc.dll`)
   and executes the managed assemblies under
   `NTR Kazoku_Data/Managed/` [conv]. Mono and the engine are **guest
   DLLs executed by NexArch** — the host must map and resolve their
   exports, not implement them [scan §4 row "UnityPlayer,
   MonoBleedingEdge, D3D12Core, mscoree (CLR host)"].
3. **Dynamic Windows demands**: Unity resolves D3D11/D3D12, DXGI and
   XInput via `LoadLibrary` + `GetProcAddress` at runtime [scan §12
   caveat], which is why the MF0 compat-event counters
   (`UnsupportedApi`/`MissingExport` on `GetProcAddress` misses [code
   `session.rs` `builtin_get_proc_address`]) matter for Unity titles:
   the static scan cannot see this demand.
4. **Guest-side paths**: Unity/Mono use absolute guest paths such as
   `C:/MonoBleedingEdge/...`; the session's guest `LoadLibrary` path
   resolves those through the sandbox policy mounts before the loader
   search paths [code `session.rs` `guest_load_library`, comment at the
   time of writing near `session.rs:1528`].
5. **Command line / PEB**: `load()` seeds the guest executable path and
   command line (`"C:\NTR Kazoku.exe"`) and initialises the PEB before
   the entry point runs [code `session.rs` `load()`]. Unity launch
   flags (see §9) arrive on this command line [conv].

## 4. Import coverage (2026-12-11 literal scan)

Quoted from `runtime_compat_mapping.md` §4 [scan] — not re-measured
here (binaries absent):

| Module | Slots | Covered | NexArch treatment |
|---|---:|---:|---|
| kernel32 | 770 | 770 | built-in shim + `k32extra` tail |
| user32 | 143 | 143 | `windows::user32` |
| ws2_32 | 87 | 87 | host-backed sockets (`net.rs`) |
| advapi32 | 40 | 40 | registry + crypto/security subset |
| winmm | 28 | 28 | native `winmm.dll` module |
| ole32 / oleaut32 / shell32 / version / imm32 / setupapi / hid | 21/10/13/9/8/5/14 | all | as in aggregate §5.1 |
| gdi32 / bcrypt / crypt32 / opengl32 | 5/5/7/6 | all | as in aggregate §5.1 |
| dxgi | 3 | 3 | `CreateDXGIFactory(1/2)` guest COM objects |
| d3d11 (dynamic) | – | – | `D3D11CreateDevice` guest COM surface |
| UnityPlayer, MonoBleedingEdge, D3D12Core, mscoree | – | – | guest DLLs executed by NexArch |

**Total: 1,561 / 1,561 slots covered** [scan]. No measured static
export gap remains for this game; the open items are execution depth
behind the graphics COM surfaces (§6) and the dynamic-demand long tail
(§11), not missing names.

## 5. Guest runtime DLL roles

| DLL | role | NexArch treatment |
|---|---|---|
| `UnityPlayer.dll` | engine: rendering, input, audio, asset pipeline | **guest** — mapped and executed; its Win32/D3D demand rides the surfaces in §6–§8 |
| `mono-2.0-bdwgc.dll` + `mscoree.dll` | Mono CLR host for the C# assemblies | **guest** — the loader must resolve Mono's exports (it is one of the third-party DLL classes the aggregate §12 warns about) |
| `D3D12.dll` / `D3D12Core.dll` | D3D12 runtime | **guest** system DLLs; their API demand lands on NexArch's `d3d12` COM surface (§6) |
| `UnityCrashHandler64.exe` | crash reporter child process | **guest** — would run as a bounded child via the session's `CreateProcess` intercept if ever spawned [code `session.rs` `guest_create_process`] |
| FMOD libraries | audio middleware | **guest** — its `waveOut*`/dsound output lands on the implemented host sink (§8) |

## 6. Graphics demand map

Dynamic demands from the strings evidence [scan §2] mapped to NexArch
surfaces [code + plan §3.1]:

| demand | NexArch surface | status | plan key |
|---|---|---|---|
| `D3D11CreateDevice` | `d3d11.rs` guest COM: 20 device, 35 context, 5 factory, 3 adapter, 5 DXGI-device, 9 swapchain interface methods (counts per `renpy_runtime_mapping.md` §5); remaining vtable slots are `ComStub` → `E_NOTIMPL` | **partial** — name/COM level complete for the common path; draw/clear/Present drain to the translator and execute to the surface | MF1 |
| `D3D11On12CreateDevice` | `d3d11.rs` `d3d11_on12_create_device` (near `d3d11.rs:5709`) — creates the same D3D11 device/immediate-context pair and reports feature level 11_0; the D3D12 queue wrapping is **not** modelled | **partial** (documented approximation) | – |
| `CreateDXGIFactory(1/2)` | dxgi factory COM objects | **impl** (3/3 static imports + dynamic names) | – |
| `DXGIGetDebugInterface(1)` | `d3d11.rs` `dxgi_get_debug_interface` — honest `E_NOINTERFACE` + null out pointer (no debug layer modelled) | **partial** (honest failure; note `missing_functions_plan.md` §3.1's "not exported" row is stale — both names are registered now) | §3.1 |
| `D3D12CreateDevice` | `d3d12.rs` guest COM object model (device/queue/allocator/list/fence) | **impl** (object level) | MF1 |
| `ID3D12CommandQueue::ExecuteCommandLists` drain | lists translate to `D3DCommand`s, queue on `Win32::d3d12`, and the session drains them in `call_api` → `graphics.execute` → Present | **impl to surface** — proven end-to-end by the session fixture `d3d12_command_list_executes_to_the_surface` (COM chain → drain → Present → pixel) and `d3d12_conformance_minimal_scene` (golden) | MF1 item 1 (closed 2026-12-14) |
| `D3D12SerializeRootSignature` | honest diagnostic failure — no root-signature model | **missing** | MF1 (§3.1) |
| `D3D12GetInterface` | `CLASS_E_CLASSNOTAVAILABLE` | **missing** | MF1 (§3.1) |
| `D3D12RegisterLayers` | not registered anywhere in the windows crate | **missing** (probe; harmless until a layer stack is modelled) | – |
| `D3DCompile` / `D3DCompile2` | honest `E_FAIL` + diagnostic `ID3DBlob` (`d3d12.rs`); precompiled DXBC blobs are validated by the DXBC translator and accepted by D3D9 shader creation | **partial** — runtime HLSL compilation is the MF1 front-end item | MF1 (§3.1) |
| `vulkan-1.dll` | no Vulkan module registered | **missing** (Unity probes it; low value until a Vulkan path exists) | – |

Execution depth behind the D3D11 surface (what the MF1 items change):
pixel shaders currently reduce to a rasterizer tint from the CB0 vec4s
the bound PS reads; geometry shaders are parsed with a stream-output
subset executed per primitive and declared-attribute passthrough
otherwise; render-to-texture is a size-matched RGBA8/BGRA8 copy-back on
Present [code per `renpy_runtime_mapping.md` §10 P2 #14 and plan §3.1].
The MF1 exit gate is precisely this game: "NTR Kazoku (Unity/D3D11
static path) … render[s] through the full path in the harness with
presented frames" [plan §4].

## 7. Input demand

Unity Input System → XInput/HID [scan §2]:

| demand | NexArch surface | status | plan key |
|---|---|---|---|
| XInput (`XInputGetState`, `XInputGetCapabilities`, `XInputSetState`; dynamic wide-name loads) | `xinput.rs` registers `XInput1_3/1_4/9_1_0`; `input::InputState` models pads; host input routes through `push_input` | **impl** | – |
| `hid.dll` (14 static imports; Unity Input System HID backend) | one synthetic **inert** device; no report parsing/delivery | **partial** | §3.3 (HID report parsing) |
| raw input / keyboard-mouse messages | `user32` raw input + synthesized `WM_KEY*`/mouse routing from host input | **impl** | – |
| IME (text fields; `imm32` 8 imports) | 9/9 mapped but inert (no composition state) | **partial** | §3.3 (IME composition) |

## 8. Audio demand

| demand | NexArch surface | status |
|---|---|---|
| FMOD (guest middleware) | executes as guest code; its device output rides winmm/dsound below | **guest** |
| `waveOut*` (winmm, 28 static imports) | `winmm.rs` — PCM buffers mix into the shared `audio::RingSink` host playback queue | **impl** |
| `dsound.dll` (dynamic string demand) | `dsound.rs` — `DirectSoundCreate(8)` COM surface; locked buffer spans mix into the same ring; unsupported formats get `DSERR_BADFORMAT` | **impl** |
| Unity video (media foundation) | FMOD/Unity audio + video decode are guest-side; host provides the sink only | **guest** |

## 9. Launcher-side conventions (reference-derived)

Source: `001-lovely-singh/AnyPlay-Plugin-Unity` [ref]. Provenance
warning first: that repository is a **rebranded Winlator fork**
(LGPL-2.1, `com.winlator` code under a `com.anyunity` application id,
single squashed commit, 24 unverifiable prebuilt `.so` binaries). Only
its *conventions* are recorded here — facts, not code — and its binaries
are never to be bundled or loaded. These conventions describe how Unity
titles reach an Android Windows-compatibility layer in the wild, which
informs NexArch's shell/UX work even though NexArch's engine
architecture (own PE loader + CPU translation, no Wine/Box86/DXVK) is
deliberately different.

| convention | detail [ref] | relevance to NexArch |
|---|---|---|
| Zip-packaged games | games ship as a single zip; the launcher unpacks once into private storage because the compatibility layer needs real files (cache marker file, LRU of 2 games) | NexArch's sandbox file model has the same "real files" requirement; unpacking is a shell concern, and the compat/sandbox docs should expect zipped game trees |
| Exe discovery | strict search first for the Unity layout (exe with a sibling `<name>_Data` folder), then a Wolf-RPG-Editor variant (`Game.exe`/`GamePro.exe` + `Config.exe` + `Data`, no `_Data`), then any exe, then subdirectories | the `<name>_Data` sibling is the same signal the session uses for cwd seeding (§2); a "pick the right exe in a zipped tree" step belongs in the shell's add-game flow |
| Launch flags | the launcher passes a `game_args` string through to the game as Unity command-line flags, with a debug config file able to override them | Unity honours command-line flags (`-screen-fullscreen` and friends [conv]); NexArch seeds the guest command line at `load()` (§3.5) — a shell "launch options" field would ride the same path |
| Fullscreen hotkey | Alt+Enter toggles fullscreen for Unity titles (F4 for Wolf RPG); an auto-fullscreen key press can be disabled by config | the guest's Alt+Enter handling rides user32 keyboard input; no engine work implied |
| Saves | Unity `PlayerPrefs` live in the registry (the launcher explicitly does **not** cover them with its save symlinks); file saves live under `AppData\LocalLow`/`Roaming`/`Local` and `Documents`, which launchers link to a public save folder | NexArch's sandbox registry (`registry.rs`) already models `PlayerPrefs`-style writes; the shell could adopt the "saves in one public place" convention for user visibility |
| Unity log | launchers ask Unity for "its own log file" location rather than hardcoding it | diagnostics export (android_qa.md) could surface the guest log path the same way |

## 10. Unity-specific NexArch support in code

What already exists for Unity titles, with citations [code] (line
numbers from the 2026-12-14 working tree; grep by symbol if drifted):

- **`<exe>_Data` cwd seeding** — `load()` sets the guest current
  directory to `C:\<exe stem>_Data` when present (boot.config and
  sibling reads) [`session.rs` `load()`, near `:1264`].
- **Command line + exe path + PEB seeding** — `load()` seeds
  `set_executable_path`/`set_command_line`/`init_peb` before entry
  [`session.rs` `load()`].
- **Absolute guest-path resolution** — guest `LoadLibrary` of paths like
  `C:/MonoBleedingEdge/...` resolves through sandbox policy mounts
  first [`session.rs` `guest_load_library`, near `:1528`].
- **D3D11/D3D12/DXGI COM surfaces** — `d3d11.rs`, `d3d12.rs`, `d3dcom.rs`
  (§6); the D3D12 drain-to-surface path is e2e-tested
  [`d3d12_command_list_executes_to_the_surface`, added 2026-12-14].
- **XInput modules + host-input routing** — `xinput.rs`,
  `input::InputState`, `push_input` (§7).
- **Sandbox registry** — models `PlayerPrefs`/HKCU-style writes for
  guest save/settings paths (`registry.rs`).
- **Compat-event counters (MF0)** — `GetProcAddress` misses and
  unresolved imports aggregate per session (`compat.rs`,
  `session.rs` `record_compat_event`) — the discovery channel for
  Unity's dynamic demand that static scans undercount (§3.3).

## 11. Ranked gaps and risks (Unity view)

Ordered by the MF sequencing in `missing_functions_plan.md`; keys are
the plan's compat keys:

1. **`d3dcompiler_47!D3DCompile*`** (MF1, P0) — Unity compiles HLSL at
   runtime for some paths; today an honest `E_FAIL`. The HLSL front-end
   subset (SM5 profiles Unity emits) is the largest single item.
2. **PS execution depth** (MF1, P0) — CB0-tint approximation; full
   per-pixel DXBC execution is the biggest visual gap.
3. **`d3d12!D3D12SerializeRootSignature` / `D3D12GetInterface`** (MF1,
   P0) — root-signature model is the prerequisite for real D3D12
   execution beyond the current clear/draw/Present path.
4. **GS output → rasterizer** (MF1) — stream-output subset exists;
   primitive feeding to the rasterizer does not.
5. **Render-to-texture formats** (MF1) — size-matched RGBA8/BGRA8
   copy-back only.
6. **`hid` real reports** (§3.3, P2) — Unity Input System's HID backend
   sees one inert device; pad reports should ride `input::InputState`.
7. **IME composition** (§3.3, P2) — text-heavy Unity UI/VN paths.
8. **`D3D12RegisterLayers`, `vulkan-1.dll`, `DXGIGetDebugInterface1`**
   — probes with no consumer; keep honest failures until demanded
   (MF-D3: correct failure > fake success).
9. **`D3D11On12CreateDevice` queue wrapping ignored** — documented
   approximation; revisit only if a Unity title actually wraps queues.

Risk note [scan §12]: import counts are static — presence proves the
thunk resolves, not that the implementation is complete, and Unity's
dynamic demand is larger than its import tables. The MF0 counters are
the tool for closing that blind spot from device sessions.

## 12. Verification and re-measurement

- **Import/strings scan**: rerun the literal scan method of
  `runtime_compat_mapping.md` §1/App. C against the game tree when it is
  present, then update §4/§5 here and the aggregate §4 in the same
  commit.
- **Harness**: `game-harness.yml` reference-game captures — the MF1
  exit gate (NTR Kazoku rendering through the full path with presented
  frames) is the acceptance test for §6 items 1–5.
- **Device QA**: `docs/android_qa.md` §1 script on the Unity/D3D11
  engine kind; export diagnostics with the game selected and check the
  session log for `UNSUPPORTED_API`/`MISSING_EXPORT` compat events
  (§3.3 dynamic demand made visible).
- **Reference repo**: `AnyPlay-Plugin-Unity` facts in §9 were read from
  its `UnityZipExtractor.java`, `LaunchActivity.java`,
  `SaveRedirector.java`, `AndroidManifest.xml` and `build.gradle` at the
  2026-12-14 clone; re-verify against upstream `brunodev85/winlator`
  before acting on any of them, and never import its binaries.

## Appendix A — evidence index

| claim | source |
|---|---|
| engine profile, shipped DLLs, dynamic-demand strings | `runtime_compat_mapping.md` §2 [scan] |
| 1,561/1,561 import coverage table | `runtime_compat_mapping.md` §4 (2026-12-11 literal scan) |
| dynamic-demand caveat, third-party DLL classes | `runtime_compat_mapping.md` §12 |
| D3DCompile honest `E_FAIL` + DXBC translation | `runtime_compat_mapping.md` §6 row; `windows/src/d3d12.rs` |
| D3D11 method counts, `E_NOTIMPL` remainder | `renpy_runtime_mapping.md` §5 ANGLE row; `windows/src/d3d11.rs` |
| `D3D11On12CreateDevice` approximation | `windows/src/d3d11.rs` `d3d11_on12_create_device` |
| `DXGIGetDebugInterface(1)` honest `E_NOINTERFACE` | `windows/src/d3d11.rs` `dxgi_get_debug_interface` |
| D3D12 drain-to-surface e2e proof | `nexarch-core/src/session.rs` test `d3d12_command_list_executes_to_the_surface` (2026-12-14); `d3d12_conformance_minimal_scene` |
| `<exe>_Data` cwd seeding, command line/PEB, Mono path resolution | `nexarch-core/src/session.rs` `load()` / `guest_load_library` |
| compat-event counters | `nexarch-common/src/compat.rs`; `session.rs` `record_compat_event`/`builtin_get_proc_address` |
| HID inert device, IME inert | `runtime_compat_mapping.md` hid row; `missing_functions_plan.md` §3.3 |
| zip/exe-discovery/launch-flag/save conventions | `AnyPlay-Plugin-Unity` `UnityZipExtractor.java`, `LaunchActivity.java`, `SaveRedirector.java`, `AndroidManifest.xml` [ref] |
| Unity flag conventions (Alt+Enter, `-screen-*`) | [conv] — harness-confirm before relying on them |