# Ren'Py 7.4.11 runtime mapping - Hokage's Adopted Son 1.3

Complete component-by-component map of what the reference Ren'Py game demands
from the Windows layer, and what NexArch still lacks.

- Reference game: `/home/Project/games/HokagesAdoptedSon-1.3-win`
- Engine: Ren'Py 7.4.11 (`vc_version` 2266, `renpy/vc_version.py`), Python 2.7
  (`lib/windows-x86_64/libpython2.7.dll`), pygame_sdl2 + SDL2 statically linked
  into `librenpython.dll`
- Host pair: `HokagesAdoptedSon.exe` (PE32+, x86-64) and
  `HokagesAdoptedSon-32.exe` (PE32, i386), each dispatching to
  `lib/windows-x86_64` / `lib/windows-i686`
- NexArch sources verified against: `cpu/crates/windows/src`, `cpu/crates/graphics/src`,
  `cpu/crates/audio/src`, `cpu/crates/input/src`, `cpu/crates/loader/src`,
  `cpu/crates/nexarch-core/src` at **2026-12-11** (HEAD `d91635d`).
  Appendix B was re-measured 2026-12-10 and re-verified unchanged
  2026-12-11 (the Dec-11 batches landed outside the Ren'Py binaries'
  import sets; three-game totals are in `runtime_compat_mapping.md`).
  This is a **refresh** of the 2026-12-08 first pass, made after the
  implementation agents landed their work. Every status cell below was
  re-measured against the current tree, so the document reflects verified code
  rather than earlier snapshots. The tree is still edited concurrently:
  symbol counts drift, rerun Appendix C before trusting a number.
- Companion document: `docs/runtime_compat_mapping.md` (aggregate,
  three-game view). Where the two disagree, this document wins for this game:
  the older document aggregates every PE in the tree (including
  `chromedriver.exe`, `zsync.exe` and the ANGLE DLLs) and several of its rows
  predate the current code.

Status vocabulary:

| tag | meaning |
|---|---|
| **impl** | an export with that name is registered and has a real implementation |
| **partial** | export exists but is inert/approximate, or only some semantics are modelled |
| **missing** | no export is registered anywhere in the Rust tree (name-level check) |
| **guest** | supplied by a guest PE shipped with the game, not by NexArch |
| **n/a** | not reachable on this platform/path |

A registered name is not a behavioural guarantee: it proves the import thunk
resolves and dispatch reaches a thunk, not that every edge case matches
Windows. The reverse is precise: **missing means `GetProcAddress`/the import
thunk cannot resolve**, and the call falls through `Win32::dispatch` to the
"known module, unknown export" path (`ERROR_PROC_NOT_FOUND`, return 0) - see
`cpu/crates/windows/src/api.rs:2255` (`dispatch`) and
`cpu/crates/loader/src/loader.rs:800` (`resolve_symbol`, which deliberately
gives unknown system exports a callback id instead of failing the load).

---

## 1. Game tree inventory

```
HokagesAdoptedSon.exe           PE32+ x86-64  GUI launcher (72 imports)
HokagesAdoptedSon-32.exe        PE32  i386    GUI launcher (67 imports)
HokagesAdoptedSon.py            Ren'Py entry script (main() -> renpy.bootstrap)
renpy/                          full Python 2 Ren'Py 7.4.11 source (.py + .pyo)
game/                           .rpyc scripts, archive.rpa, images, fonts, movies
lib/windows-x86_64/             x64 runtime (see below)
lib/windows-i686/               x86 runtime (see below)
lib/python2.7/                  CPython 2.7 stdlib as .pyo (+ certifi, requests,
                                urllib3, ctypes, ssl, urllib2, httplib)
```

`lib/windows-x86_64/`:

| file | role |
|---|---|
| `librenpython.dll` (16 MB) | Python 2.7 + Ren'Py native modules + pygame_sdl2 + SDL2 + SDL_image + freetype + ffmpeg, all statically linked |
| `libpython2.7.dll` (6.6 MB) | CPython 2.7 interpreter (1124 exports), `_ssl`/OpenSSL, `_socket`, `_ctypes`, `zlib`, `bz2`, `hashlib`, `select`, `msvcrt`, `winreg` built in |
| `python.exe` / `pythonw.exe` | 61-import wrappers whose only non-CRT import is `librenpython.dll!renpython_main` |
| `libEGL.dll` / `libGLESv2.dll` | ANGLE (EGL 1.5 + GLES 2/3) for the `angle`/`gles` renderer fallbacks |
| `d3dcompiler_47.dll` | HLSL compiler used by ANGLE's D3D backends |
| `nvdrs.dll` | NVIDIA driver workaround loaded by Ren'Py via `ctypes.cdll.nvdrs` |
| `zsync.exe`, `zsyncmake.exe` | updater tools; **both are PE32 i386 even in the x64 directory** |
| `say.vbs` | SAPI text-to-speech helper |

`lib/windows-i686/` is the same set plus `libgcc_s_sjlj-1.dll` and
`libwinpthread-1.dll` (MinGW unwinder/pthreads).

`game/` also ships `chromedriver.exe` (x64, 379 imports) and a PyInstaller
Python 3.10 payload under `game/build/patreon_auth/` containing
`selenium` + `urllib.request`/`ssl`/`ctypes` - an external helper process for
Patreon authentication, not part of the Ren'Py runtime.

---

## 2. Startup path

### 2.1 Call order

1. **Launcher exe** - `HokagesAdoptedSon.exe` (PE32+, subsystem 2 GUI,
   entry point 0x4014c0). Its imports are the MSVC/UCRT startup set plus:
   `SetDllDirectoryA`, `LoadLibraryA`, `GetProcAddress`,
   `RtlAddFunctionTable`, `RtlCaptureContext`, `RtlLookupFunctionEntry`,
   `RtlVirtualUnwind`, `VerifyVersionInfoW`, `VerSetConditionMask`,
   `MessageBoxA` (from the PE import parse; see Appendix A).
   Its strings are `%s\lib\windows-x86_64`, `librenpython.dll`,
   `launcher_main`. The launcher therefore (inferred from imports + strings)
   formats `<exe dir>\lib\windows-x86_64`, calls `SetDllDirectoryA`, loads
   `librenpython.dll`, and calls its export `launcher_main`.
2. **`librenpython.dll`** (PE32+ DLL, 64 exports: `launcher_main`,
   `renpython_main`, `event_queue`, and the `init_*` entry points for
   pygame_sdl2/Ren'Py/Cython modules - full list in Appendix A). It statically imports
   `libpython2.7.dll` (239 Python C-API symbols) and the Win32/CRT surface
   mapped in this document. `python.exe`/`pythonw.exe` bypass the launcher and
   import `librenpython.dll!renpython_main` directly.
3. **`launcher_main`/`renpython_main`** initialize CPython (`Py_SetPythonHome`,
   `Py_Main`, ... from `libpython2.7.dll`) and execute `HokagesAdoptedSon.py`
   as `__main__`.
4. **`HokagesAdoptedSon.py`**: `path_to_renpy_base()` (line 148), `sys.path`,
   `import renpy.bootstrap`, `renpy.bootstrap.bootstrap(renpy_base)` (line 191).
5. **`renpy/bootstrap.py`**:
   `bootstrap()` (line 164) -> `renpy.log` (168) -> `renpy.arguments.bootstrap()`
   (209) -> **`import pygame_sdl2`** (270) -> `pygame_sdl2.import_as_pygame()`
   (272) -> `renpy.display.presplash.start()` (287) -> `import _renpy` (292) ->
   `renpy.import_all()` (306) -> `renpy.loader.init_importer()` (308) ->
   `renpy.main.main()` (331).
   For this game `presplash.start` returns before touching SDL: `game/` has no
   `presplash.png/jpg`, `presplash_foreground` or `presplash_background`
   (`renpy/display/presplash.py:88-96`). The first SDL window is therefore the
   main game window.
6. **`renpy/__init__.py`** runs during step 5 and immediately probes the OS:
   `platform.win32_ver()` (169) -> `get_windows_version()` (133) ->
   `ctypes.windll.Ntdll.RtlGetVersion` (157).
7. **`renpy/main.py:main()`** (342): config/loader/archive/script init, then
   `renpy.display.core.Interface()` (648-649).
8. **`Interface.start()`** (`renpy/display/core.py:2183`, invoked from
   `core.py:3286`):
   `renpy.audio.audio.init()` (2200) -> `pygame.display.init()` (2204) ->
   `pygame.mouse.init()` (2205) -> `post_init()` (2209) -> `set_mode()` (2227)
   -> `renpy.text.font.load_fonts()` (2230) -> periodic timer (2233) ->
   `renpy.display.controller.init()` (2239).
9. **`set_mode()`** (`core.py:2515`) picks a draw object
   (`get_draw_constructors`, `core.py:2367`). On Windows the order is
   `gl, angle, gles` and then the GL2 variants `gl2, angle2, gles2`, then `sw`
   (`core.py:2381-2414`); `config.gl2 = True` (`renpy/config.py:1011`), so the
   first attempt is **`gl2`**: `renpy.gl2.gl2draw.GL2Draw`.
10. **`GL2Draw.init()`** (`renpy/gl2/gl2draw.pyx:275`): set GL attributes
    (243-273), `pygame.display.set_mode((w,h), OPENGL|DOUBLEBUF)` (370),
    `renpy.uguu.gl.load()` (384), `check_missing_functions(...)` (385),
    `glGetString(GL_RENDERER/VERSION/EXTENSIONS)` (389-397), shader cache
    (417), texture loader (420), `on_resize` (422). `renpy/uguu/gl.pyx:1-10`
    resolves every GL entry point through `SDL_GL_GetProcAddress`.
11. **Audio** (`renpy/audio/audio.py:928`): `renpysound.init(...)` (955) ->
    SDL audio (DirectSound first if present, then winmm, disk, dummy -
    see §4.2) -> periodic mixer thread (987).

### 2.2 Earliest Win32/CRT calls, in order

| # | call | origin | NexArch status |
|---|---|---|---|
| 1 | UCRT startup: `_initialize_narrow_environment` / `_initialize_wide_environment`, `_initterm(_e)`, `_crt_atexit`, `__stdio_common_*` | `HokagesAdoptedSon.exe` CRT imports | **impl** - UCRT shim (`crtextra.rs`, `crtprintf.rs`, `crtmath.rs`); `_initterm(_e)` is driven by the session (`cpu/crates/nexarch-core/src/session.rs:3376`); the launcher now measures 72/72 covered |
| 2 | `GetStartupInfoA`, `GetSystemTimeAsFileTime`, `QueryPerformanceCounter`, `GetCurrentProcessId`, `GetCurrentThreadId`, `GetTickCount`, `VirtualQuery`, `SetUnhandledExceptionFilter`, `RtlAddFunctionTable` (x64) | `HokagesAdoptedSon.exe` -> KERNEL32 | **impl** - `RtlAddFunctionTable` is registered through `unwind.rs` (`RegisteredModule::register_function_table`) and driven by the session |
| 3 | `SetDllDirectoryA` -> `LoadLibraryA("librenpython.dll")` -> `GetProcAddress(...,"launcher_main")` | launcher | **impl** - `SetDllDirectoryA/W` are `ApiFn`s (`api.rs:1515-1516`) backed by `DllSearchState` (`library.rs:66-81`), and `LoadLibraryA` honours the configured search order |
| 4 | `Ntdll.RtlGetVersion` via ctypes | `renpy/__init__.py:157` | **impl** - `RtlGetVersion` fills `RTL_OSVERSIONINFO(EX)W` with the documented Windows 10 build 19045 block (`k32misc.rs`, registered into `ntdll.dll`) |
| 5 | `Py_Main`/`Py_SetPythonHome` into `libpython2.7.dll` | `librenpython.dll` | guest DLL (Python interpreter) |
| 6 | `pygame.display.init` -> `SDL_VideoInit` -> `RegisterClass*`, `LoadLibrary*`, `EnumDisplay*` | SDL2 windows backend | **impl** - user32 100/100, gdi32 31/31 for `librenpython`; see §4.1 |
| 7 | `pygame.display.set_mode(OPENGL)` -> `CreateWindowEx*`, `GetDC`, `Choose/SetPixelFormat`, `wglCreateContext`, `wglMakeCurrent`, `ShowWindow` | SDL2 + WGL | all registered (`user32`, `opengl.rs`, `glcompat.rs`) |
| 8 | `renpysound.init` -> SDL audio open (`waveOutOpen` on winmm, `DirectSoundCreate` if dsound loads) | SDL audio | `winmm` and `dsound` impl - both feed the shared host PCM ring (see §4.2) |
| 9 | `timeBeginPeriod`/`timeSetEvent`/`QueryPerformanceCounter` | SDL timer/audio | impl (`winmm`, kernel32) |

---

## 3. Shipped native binaries and PE import tables

Measured with `pefile` (2024.8.26) - full per-module counts in Appendix A.
Totals count named imports; ordinals are noted separately in the JSON dump.

| binary | arch | modules | import slots | notes |
|---|---|---:|---:|---|
| `HokagesAdoptedSon.exe` | x86-64 | 12 | 72 | KERNEL32 28, UCRT 43, USER32 1 |
| `HokagesAdoptedSon-32.exe` | i386 | 12 | 67 | KERNEL32 24, UCRT 42, USER32 1 |
| `lib/windows-x86_64/librenpython.dll` | x86-64 | 26 | 681 | of which 239 are Python C-API from the guest `libpython2.7.dll` |
| `lib/windows-i686/librenpython.dll` | i386 | 27 | 681 | adds `libgcc_s_sjlj-1.dll` (6) |
| `lib/windows-x86_64/libpython2.7.dll` | x86-64 | 22 | 385 | KERNEL32 128, WS2_32 38, ADVAPI32 24, UCRT 183, USER32 5 |
| `lib/windows-x86_64/libEGL.dll` | x86-64 | 1 | 90 | KERNEL32 only |
| `lib/windows-x86_64/libGLESv2.dll` | x86-64 | 4 | 130 | KERNEL32 109, USER32 15, GDI32 5, dxgi 1; delay-load d3d9 (5) |
| `lib/windows-x86_64/d3dcompiler_47.dll` | x86-64 | 8 | 211 | UCRT 109 (`_o_*` aliases), KERNEL32 75, ADVAPI32 12, RPCRT4 1 |
| `lib/windows-x86_64/nvdrs.dll` | x86-64 | 7 | 55 | KERNEL32 24, UCRT 31 |
| `lib/windows-x86_64/zsync.exe` | **i386** | 3 | 141 | msvcrt 84, KERNEL32 44, WS2_32 13 |
| `lib/windows-x86_64/zsyncmake.exe` | **i386** | 3 | 113 | updater tool |
| `game/chromedriver.exe` | x86-64 | 18 | 379 | dev tool, not the runtime |
| `lib/windows-x86_64/python.exe`/`pythonw.exe` | x86-64 | 11 | 61 | includes `librenpython.dll!renpython_main` |

Key structural facts:

- **Everything the engine needs is statically linked.** There is no
  `SDL2.dll`, `pygame_sdl2.pyd`, `_renpy.pyd`, `freetype.dll`, `libpng.dll` or
  `ffmpeg.dll`. `librenpython.dll` exports the Cython init entry points
  (`initpygame_sdl2_*`, `initrenpy_*`, `initrenpy_uguu_*`) and imports
  `PyImport_ExtendInittab`, which is how they become Python built-ins.
- `libpython2.7.dll` is a **guest** DLL: `librenpython.dll` imports 239
  `Py*` symbols from it. NexArch must map it and resolve its exports, not
  implement Python.
- `libGLESv2.dll` statically imports `dxgi.dll!CreateDXGIFactory1` and
  delay-loads `d3d9.dll` (`Direct3DCreate9`, `D3DPERF_*`); it loads
  `d3d11.dll`, `opengl32.dll`, `d3dcompiler_43/46/47.dll`, `ComBase.dll`
  dynamically (wide/ASCII strings, §10).

---

## 4. pygame_sdl2 -> SDL2 subsystem map

Evidence: the `SDL_*.c` file names embedded in `librenpython.dll` strings
(`strings librenpython.dll | grep -oE 'SDL_[a-z0-9_]+\.c'`) and its import
table. Compiled SDL components include `SDL_windowsvideo.c`,
`SDL_windowsmodes.c`, `SDL_windowsmouse.c`, `SDL_windowsshape.c`,
`SDL_windowevents.c`, `SDL_windows.c`, `SDL_winmm.c`, `SDL_directsound.c`,
`SDL_diskaudio.c`, `SDL_dummyaudio.c`, `SDL_xinput.c`, `SDL_xinputhaptic.c`,
`SDL_dinputhaptic.c`, `SDL_hidapi*.c`, `SDL_hid.c`, `SDL_render_d3d*.c`,
`SDL_render_gl.c`, `SDL_render_gles2.c`, `SDL_render_sw.c`, `SDL_egl.c`,
`SDL_vulkan_utils.c`.

### 4.1 Video / window / GL

| component | demanded symbols (static imports unless noted) | NexArch status | priority |
|---|---|---|---|
| SDL video core | `RegisterClassA/W`, `RegisterClassExA/W`, `CreateWindowExA/W`, `DestroyWindow`, `ShowWindow`, `SetWindowPos`, `SetWindowTextW`, `GetWindowTextW`, `GetWindowRect`, `GetClientRect`, `AdjustWindowRectEx`, `ClientToScreen`, `ScreenToClient`, `GetParent`, `GetMenu`, `GetFocus`, `SetFocus`, `GetPropW`/`SetPropW`/`RemovePropW`, `GetWindowLongW/PtrW`, `SetWindowLongW/PtrW`, `IsWindow`, `IsWindowVisible`, `IsIconic`, `WindowFromPoint`, `WindowFromDC`, `PtInRect`, `IsRectEmpty`, `ValidateRect`, `GetUpdateRect` | **impl** - the `user32.rs` export table (177 entries) includes these; measured user32 coverage of `librenpython` is **100/100** | P0/P2 |
| WGL / pixel format | `GetDC`, `ReleaseDC`, `ChoosePixelFormat`, `SetPixelFormat`, `DescribePixelFormat`, `GetPixelFormat`, `SwapBuffers`, `wglCreateContext`, `wglMakeCurrent`, `wglGetProcAddress`, `wglDeleteContext`, `wglGetCurrentContext/DC`, `wglShareLists`, `wglSwapBuffers`, `wglSwapIntervalEXT`, `wglChoosePixelFormatARB`, `wglCreateContextAttribsARB`, `wglGetExtensionsStringARB/EXT` | **impl** - `opengl.rs:3256-3257` registers `GetDC`/`ReleaseDC`; `glcompat.rs` registers 20 `wgl*` names; `opengl.rs`/`glcompat.rs` register the five pixel-format calls | P0 |
| GL function loading | `SDL_GL_GetProcAddress` per function (`renpy/uguu/gl.pyx:1-10`); GL1 requires 49 functions (`renpy/gl/glfunctions.py`), GL2 requires 58 (`renpy/gl2/gl2functions.py`) | **impl (name level)** - all 58 GL2 and all 49 GL1 required names are present in `glcompat.rs`/`opengl.rs`/`gl567.rs`; GLSL compiled/lowered on CPU (`graphics/src/gl_shader.rs`), FBOs (`gl_fbo.rs`), textures (`gl_tex.rs`) | P0 |
| Display modes | `EnumDisplaySettingsW`, `EnumDisplayDevicesW`, `ChangeDisplaySettingsExW`, `EnumDisplayMonitors`, `GetMonitorInfoW`, `MonitorFromWindow`, `SystemParametersInfoA/W` | **impl** in current `user32.rs` (all imported) | P0 |
| DPI | `SetProcessDPIAware` (dynamic via ctypes, `renpy/__init__.py`-adjacent `display/core.py:2153`, `presplash.py:102`), `SetProcessDpiAwareness`/`GetDpiForWindow` (dynamic from `user32.dll`/`shcore.dll`) | **impl** - `SetProcessDPIAware`, `IsProcessDPIAware`, `SetProcessDpiAwarenessContext` and `GetDpiForWindow` are registered into `user32.dll` by `k32misc.rs` (process-wide awareness flag, 96 DPI); SHCORE (`shcore.dll`: `SetProcessDpiAwareness`, `GetProcessDpiAwareness`, `GetDpiForMonitor`) is implemented in `k32misc.rs` as well | P1/P2 |
| Raw input | `RegisterRawInputDevices`, `GetRawInputData`, `GetRawInputDeviceList`, `GetRawInputDeviceInfoA` | **impl** in current `user32.rs` | P1 |
| Cursor / capture | `GetCursorPos`, `SetCursorPos`, `SetCursor`, `GetClipCursor`, `ClipCursor`, `SetCapture`, `ReleaseCapture` | **impl** | P1 |
| Icons | `LoadIconW`, `LoadCursorW`, `CreateIconFromResource`, `CreateIconIndirect`, `DestroyIcon`, `LookupIconIdFromDirectory(Ex)` | **impl** (`LookupIconId*` in `user32.rs`; rest current table) | P2 |
| Clipboard | `OpenClipboard`, `CloseClipboard`, `EmptyClipboard`, `GetClipboardData`, `SetClipboardData`, `IsClipboardFormatAvailable`, `GetClipboardSequenceNumber` | **impl** | P1 |
| IME | `ImmGetContext`, `ImmReleaseContext`, `ImmAssociateContext`, `ImmGet/SetCompositionStringW`, `ImmNotifyIME`, `ImmSetCandidateWindow`, `ImmGetCandidateListW`, `ImmSetCompositionWindow`, `ImmGetIMEFileNameA` | **partial** - 9/9 mapped but inert (`api.rs` imm32 path; no composition state) | P2 |
| Power | `GetSystemPowerStatus`, `SetThreadExecutionState` | **impl** (`k32extra.rs`: AC-line/battery summary; execution-state flags accepted) | P2 |
| Threads / sync | `CreateThread`, `_beginthreadex`, `_endthreadex`, `InitializeSRWLock`, `AcquireSRWLockExclusive`, `ReleaseSRWLockExclusive`, `SleepConditionVariableSRW`, `WakeAllConditionVariable`, `InitOnceBeginInitialize`, `InitOnceComplete`, `CreateEventA`, `WaitForSingleObject(Ex)` | **impl** - `InitializeSRWLock` is an `ApiFn` (`api.rs:130-131`), `InitOnce*` is in `session.rs:1785/1845`, and `_beginthreadex`/`_endthreadex` in `session.rs:2369-2435` | P1 |
| Timer | `QueryPerformanceCounter/Frequency`, `timeBeginPeriod`, `timeSetEvent`, `timeKillEvent`, `Sleep` | **impl** | P1 |
| Filesystem | `FindFirstFileExW`, `FindNextFileW`, `FindClose`, `GetFileAttributesExW`, `CreateFileW`, `ReadFile`, `WriteFile`, `SetFilePointerEx`, `GetFileSizeEx` | **impl** (`k32extra`, `files.rs`) | P1 |
| Locale | `GetLocaleInfoW`, `GetUserDefaultLCID`, `EnumSystemLocalesW`, `LCMapStringW`, `CompareStringW`, `GetStringTypeW`, `IsValidCodePage`, `IsValidLocale`, `GetACP`, `GetOEMCP`, `GetCPInfo` | **impl** (`k32extra`) | P1 |
| Locale (CRT) | `setlocale`, `localeconv` | **impl** (`crtextra.rs:584` and `:711`) | P1 |
| Sensors | `SDL_sensor.c` linked; no Windows sensor DLL imports appear | n/a | - |

### 4.2 Audio

| component | demanded symbols | NexArch status | priority |
|---|---|---|---|
| winmm backend | `waveOutOpen/Close/PrepareHeader/UnprepareHeader/Write/Reset/Pause/Restart/GetPosition/GetVolume/SetVolume/GetNumDevs/GetDevCapsA/W/GetID/GetErrorTextA/W/Message/Set/GetPlaybackRate/Set/GetPitch`, `waveIn*` | **impl** - 21/21 imported names registered in `winmm.rs`; `audio::WaveOut` mixer decodes PCM into the shared `audio::RingSink` playback queue | P1 |
| DirectSound backend | dynamic `DSOUND.DLL` -> `DirectSoundCreate` (string `DSOUND.DLL`, `DirectSound: failed to load DSOUND.DLL`) | **impl** - `windows/src/dsound.rs` registers `DirectSoundCreate`/`DirectSoundCreate8` and the `IDirectSound`/`IDirectSoundBuffer8` COM vtables; buffers are guest memory whose locked spans are mixed into the same ring as winmm. Unsupported formats get `DSERR_BADFORMAT` | P2 |
| WASAPI | **not compiled** - no `wasapi` string anywhere in `librenpython.dll` | n/a | - |
| disk/dummy | `SDL_diskaudio.c`, `SDL_dummyaudio.c` | n/a (host side) | - |
| Ren'Py mixer | `renpysound.init` -> `RPS_init` -> SDL audio; `Mixer`/`WaveOut` in `audio/src/lib.rs` | **impl (host sink)** - `audio::RingSink` implements the pull-side `Sink` trait (`drain`/`available`/`underruns`/`overruns`); winmm and DirectSound feed it, the host drains it via `Winmm::drain_audio`/`audio_sink`, and the Android bridge copies it into a short array through `nativeReadAudio` for AudioTrack/OpenSL | P1 |

### 4.3 Events, joystick, haptic

| component | demanded symbols | NexArch status | priority |
|---|---|---|---|
| Event loop | `GetMessageW`, `PeekMessageW`, `TranslateMessage`, `DispatchMessageW`, `PostMessageW`, `PostThreadMessageW`, `GetMessageExtraInfo`, `TrackMouseEvent` | **impl**; `GetMessage` blocks on the scheduler wait path (`api.rs` user32 path, session `guest_get_message`, `session.rs:3449`) | P0 |
| Host input -> messages | `push_input` mirrors the event and calls `user32::route_input_event` (`session.rs:4184-4189`), which synthesises `WM_KEYDOWN`/`WM_SYSKEYDOWN`/`WM_KEYUP`/`WM_SYSKEYUP` and mouse messages; `GetKeyState`/`GetKeyboardState` read real key state (`user32.rs:1912-1925`) | **impl** | P1 |
| XInput | dynamic wide `XInput1_3.dll`, `XInput1_4.dll`, `XInput9_1_0.dll`; `XInputGetState`, `XInputSetState`, `XInputGetCapabilities`, `XInputEnable`, `XInputGetBatteryInformation`, `XInputGetKeystroke` | **impl** - `xinput.rs` registers all three modules; `input::InputState` models pads | P1 |
| DirectInput | `SDL_DINPUT_*` haptic symbols present; **no `dinput8.dll` load string found** | **missing** (`dinput8` module absent) | P2 |
| HIDAPI | `hid.dll` (wide), `SetupDi*` (SETUPAPI 6) | HID **partial** (one inert synthetic device); SetupAPI **impl** - empty device set with documented Win32 error codes (`setupapi.rs`), so enumeration terminates cleanly | P2 |
| Haptic | XInput haptic thread strings, DInput haptic | **partial** (XInput vibration stored per slot in `xinput.rs`) | P2 |

### 4.4 Clipboard, IME, power, locale

Covered in 4.1. pygame_sdl2's `scrap` module (`initpygame_sdl2_scrap`) maps to SDL clipboard -> user32 clipboard exports, now implemented.

---

## 5. Ren'Py display and media paths

| path | evidence | NexArch status | priority |
|---|---|---|---|
| GL2 renderer (default) | `renpy/gl2/gl2draw.pyx`, `gl2shader.pyx`, `gl2texture.pyx`, `gl2model.pyx`; required list `renpy/gl2/gl2functions.py` (58 names) | **impl at name level**; CPU-lowered GL in `graphics/src/gl_*.rs`; 58/58 required names registered | P0 |
| GL1 renderer (fallback) | `renpy/gl/gldraw.pyx`, `glfunctions.py` (49 names) | **impl at name level**; 49/49 registered | P1 |
| Software renderer (last resort) | `renpy/display/swdraw.py:713-736` (`set_mode` without OPENGL, `pygame.display.update/flip`) | **impl (name level)** - `gdi32.rs` now registers 42 exports and all 31 gdi32 imports of `librenpython` are covered | P1 |
| ANGLE fallback (`angle2`) | `gl2draw.pyx:83-87` sets gles; `:261-265` sets `SDL_OPENGL_ES_DRIVER=1`; `libEGL.dll`/`libGLESv2.dll` shipped and referenced as strings in `librenpython.dll`; ANGLE has D3D11/D3D9/GL backends (source-path strings, `D3D11CreateDevice` ASCII, delay `d3d9.dll`, static `dxgi!CreateDXGIFactory1`) | **partial** - ANGLE itself is a guest DLL pair, but its D3D11 demand lands on NexArch's D3D11 COM surface: `d3d11.rs` implements 20 device, 35 context, 5 factory, 3 adapter, 5 DXGI-device and 9 swapchain interface-specific methods (plus the `IUnknown`/`ID3D11DeviceChild`/`IDXGIObject` common slots); draws queue complete token streams that `Present` drains into the translator, query `GetData` answers, guest textures/constant buffers mirror into the engine, and the remaining vtable slots are `ComStub` -> `E_NOTIMPL` | P2 (only if GL2 fails) |
| Text / fonts | `renpy/text/ftfont.pyx` cimports `freetype`, `ttgsubtable`; no freetype DLL ships | **impl** (freetype statically linked into `librenpython`; no DLL boundary) | P1 |
| Image loading | `pygame_sdl2.image`; SDL_image with libpng 1.6.37 and WebP (`WebPDecodeRGBAInto`), game uses `.webp` images | **impl** (all in-process; no DLL boundary) | P1 |
| Movie playback | `renpy/display/video.py`, `renpy/audio/music.py` (`RPS_video_*`); FFmpeg statically linked (configure line in `librenpython.dll`); game ships `Main Menu Effect.mp4` and `casino_spin_loop_1.avi` | **impl** in-process (FFmpeg); audio path depends on the Ren'Py mixer sink | P1 |
| PNG snapshot | `renpy/display/module.py` `save_png` (native) | in-process | P1 |

---

## 6. Win32 API surface demanded by this game, and NexArch status

Per-binary coverage is in Appendix B. The table below is the component view;
counts are for `librenpython.dll` (the engine) unless noted.

| family | imported (engine) | NexArch status | missing symbols that matter |
|---|---:|---|---|
| kernel32 | 102 | **impl** (102/102) | - |
| user32 | 100 | **impl** (100/100) | - |
| gdi32 | 31 | **impl** (31/31, 42 exports) | - |
| winmm | 21 | **impl** (21/21) | - |
| ws2_32 | 16 | **impl** (16/16) | - |
| imm32 | 9 | **partial** (9/9 inert) | - |
| shell32 | 6 | **impl** (6/6) | - |
| version | 3 | **impl** (3/3) | - |
| advapi32 | 3 | **impl** (full imported set incl. legacy `Reg*` forms) | - |
| bcrypt | 3 | **impl** (`BCryptOpen/CloseAlgorithmProvider`, `BCryptGenRandom`) | - |
| ole32 / oleaut32 | 3 / 1 | **impl** (`CoInitializeEx`, `CoCreateInstance`, `CoUninitialize`, `SysFreeString`) | - |
| setupapi | 6 | **impl** (empty device set) | - |
| libpython2.7 (guest) | 239 | **guest** - resolved from the shipped DLL by the loader | - |

### 6.1 CRT surface

`librenpython.dll` imports 138 UCRT slots from `api-ms-win-crt-*` (Appendix B),
all dispatched through `dispatch_crt` into three shims:
`crtextra.rs` (integer/string/file/time/locale/process subset - `getenv`,
`atoi`/`strtol`, wide-string helpers, `rand`, `time64`/`gmtime64`/`mktime64`,
`lseeki64`, filesystem wrappers, `setlocale`/`localeconv`), `crtprintf.rs`
(23 formatted I/O entries - the `__stdio_common_*` family) and `crtmath.rs`
(34 floating-point entries). The launcher now measures 72/72 covered.

The CRT tail imported by `librenpython.dll`/`libpython2.7.dll` is now closed
(2026-12-10). Covered: `setjmp`/`__intrinsic_setjmpex`/`longjmp` (the plain
`longjmp` import from `api-ms-win-crt-private-l1-1-0.dll` is resolved by the
session's `guest_longjmp`), `_fseeki64`, `_ftelli64`, `_sopen`, `_wsopen`,
`_wopen`, `_wfopen`, `_i64toa`/`_ui64toa`/`_ultoa`/`_ltoa`/`_itoa`,
`_strlwr`/`_strrev`/`_strupr`, `_assert`, `_locking`, `clearerr`,
`fgetpos`/`fsetpos`, `tmpfile`/`tmpnam`/`_tempnam`, `_setmode`, `_kbhit`,
`_dup`/`_dup2`, `strtok`, `raise` (handler queued and delivered by the
session), `system`, `_spawnv`/`_spawnve`/`_execv`/`_execve`, `_cwait`,
`__sys_errlist`/`__sys_nerr`, `_getwch`/`_getwche`/`_putwch`/`_ungetch`/
`_ungetwch`, `_mbstrlen`, `_heapmin`, `qsort`/`bsearch` (executed by the
session with the guest comparator called synchronously per comparison over
the guest array) and `_beginthreadex`/`_endthreadex` (delegated to the
`CreateThread` spawn path / `ExitThread`). `system`/`_spawnv`/`_execv` and
`CreateProcessA/W` are intercepted by the session and the child PE is
actually executed in a bounded sub-session (own architecture, so
cross-architecture children such as the i386 `zsync.exe` work from an x64
session); `_cwait` observes the real exit code.

---

## 7. Networking, updater, HTTP, COM/shell, DPI

### 7.1 Networking

- `librenpython.dll` imports 16 `ws2_32` functions (`WSAStartup`,
  `WSACleanup`, `WSAGetLastError`, `__WSAFDIsSet`, `socket`, `connect`, `bind`,
  `listen`, `accept`, `send`, `recv`, `select`, `setsockopt`, `getsockopt`,
  `ioctlsocket`, `getnameinfo`, `ntohl`); `libpython2.7.dll` imports 38
  (`getaddrinfo`, `gethostbyname`, `gethostbyaddr`, `gethostname`,
  `getprotobyname`, `getservbyname`, `getservbyport`, `inet_addr`,
  `inet_ntoa`, `recvfrom`, `sendto`, `shutdown`, `WSAIoctl`, ...).
- NexArch `net.rs` + `ws2_32` exports: **impl** for the imported set,
  including `getprotobyname`, `getservbyname`, `getservbyport` (protocol/
  service tables with guest `protoent`/`servent` builders in `api.rs`).
- Python HTTP/TLS stack is all in the guest tree: `lib/python2.7/{urllib2,
  httplib, ssl, socket}.pyo`, `requests`, `urllib3`, `certifi`; `_ssl` and
  OpenSSL are compiled into `libpython2.7.dll` (`init_ssl` export; strings
  `OpenSSL internal error`, `DTLSv1_2_method`). No external `libssl` DLL.
- The Ren'Py updater is `zsync.exe`/`zsyncmake.exe`, **i386** binaries inside
  the x64 directory (Appendix A). `CreateProcessA/W` is intercepted by the
  session (`guest_create_process`/`run_child_process` in `session.rs`) and
  the child is executed in a bounded sub-session that shares the sandbox
  and working directory in its own architecture, so cross-architecture
  execution (x64 session running the i386 `zsync` binaries) works; finished
  children are terminated with their real exit code (`_cwait`-visible,
  test `create_process_executes_cross_arch_child`). zsync's own CRT imports
  also include `_popen`/`_pclose` (empty-pipe streams: no child runs, reads hit EOF, `_pclose` fails `ECHILD`).
- `patreon_auth` is a separate PyInstaller Python 3.10 process (selenium +
  urllib/ssl + `chromedriver.exe`). It is not part of the Ren'Py engine; it
  would be a second guest program with a Python 3.10 runtime. **P2**.

### 7.2 COM, shell, version

| demand | source | NexArch status |
|---|---|---|
| `CoInitializeEx`, `CoCreateInstance`, `CoUninitialize` | librenpython ole32 (3) | **impl** (`ole.rs`) |
| `SysFreeString` | librenpython oleaut32 (1) | **impl** |
| `GetFileVersionInfoA/SizeA`, `VerQueryValueA` | librenpython version (3) | **impl** (`version.rs`) |
| `DragAcceptFiles`, `DragFinish`, `DragQueryFileW`, `ExtractIconExW`, `SHGetFolderPathW`, `ShellExecuteW` | librenpython shell32 (6) | **impl** (`shell32.rs`; icon extraction has no icon model, drop list is empty) |
| `ProgIDFromCLSID` | libpython2.7 ole32 | **impl** |
| `GetErrorInfo`, `SysAllocStringLen`, `SysStringLen` | libpython2.7 oleaut32 | **impl** |

### 7.3 DPI and desktop

- `renpy/display/core.py:2141-2179` `setup_dpi_scaling()`:
  `ctypes.windll.user32.SetProcessDPIAware`, `GetDC`, `gdi32.GetDeviceCaps(LOGPIXELSX)`,
  `ReleaseDC`. `SetProcessDPIAware` is **impl** now (registered into `user32.dll`
  by `k32misc.rs`, together with `IsProcessDPIAware`,
  `SetProcessDpiAwarenessContext` and `GetDpiForWindow`); `GetDC`/`ReleaseDC`/
  `GetDeviceCaps` are implemented. Scaling still resolves to 1.0 because the
  runtime reports 96 DPI.
- `renpy/display/presplash.py:102` also calls `SetProcessDPIAware` (not reached
  for this game - no presplash).
- `renpy/display/core.py:2121-2139` `setup_nvdrs()` does
  `from ctypes import cdll; cdll.nvdrs` and calls `disable_thread_optimization`,
  `restore_thread_optimization`, `get_nvdrs_error`. `nvdrs.dll`'s imports are
  now fully covered (55/55, including `RtlAddFunctionTable`, registered via
  `unwind.rs`); it still has to be found by name through the DLL search path.
  Failure is swallowed (`core.py:2116-2119`).
- `renpy/__init__.py:157` `ctypes.windll.Ntdll.RtlGetVersion` - **impl**
  (`k32misc.rs` fills `OSVERSIONINFO(EX)W` with the documented Windows 10
  build 19045 identity shared by `GetVersion`/`GetVersionEx`).

---

## 8. ctypes / windll usage across `renpy/*.py`

Exhaustive grep for `ctypes`, `windll`, `wintypes`, `LoadLibrary`,
`GetProcAddress`, `WinDLL` in the shipped `renpy/` sources:

| file:line | call | status |
|---|---|---|
| `renpy/__init__.py:138-157` | `ctypes.windll.Ntdll.RtlGetVersion(byref(OSVERSIONINFOEXW))` | **impl** - `RtlGetVersion` in `k32misc.rs` (registered into `ntdll.dll`) |
| `renpy/display/presplash.py:99-102` | `ctypes.windll.user32.SetProcessDPIAware()` | **impl** (path not taken here) |
| `renpy/display/core.py:1646-1651` | `ctypes.windll.user32.GetKeyState(VK_SHIFT)` (safe-mode check) | **impl** - `GetKeyState` reads the real keyboard/mouse state (`user32.rs:1912-1925`) |
| `renpy/display/core.py:2122-2127` | `ctypes.cdll.nvdrs` -> `disable_thread_optimization`, `restore_thread_optimization`, `get_nvdrs_error` | **impl** - nvdrs.dll imports are fully covered and the DLL search path (`SetDllDirectory` and friends) makes it loadable by bare name |
| `renpy/display/core.py:2150-2170` | `SetProcessDPIAware`, `GetDC`, `ReleaseDC`, `gdi32.GetDeviceCaps` | **impl** (all 4) |
| `renpy/exports.py:4108-4145` | `ctypes.cdll["librenpython.dll"]` etc., then `.SDL_GetError` | **impl** once `librenpython.dll` is loaded (the launcher's `SetDllDirectory` now makes it findable) |
| `renpy/exports.py:4148-4162` | `pygame_sdl2.display.get_window().get_sdl_window_pointer()` | native, no Win32 |
| `renpy/translation/__init__.py:891-893` | `ctypes.windll.kernel32.GetUserDefaultUILanguage()` | **impl** (`k32extra.rs` registers it) |

Implication: `ctypes` (`_ctypes` built into `libpython2.7.dll`) plus
`kernel32`/`user32`/`gdi32` must be able to load modules by bare name. In
NexArch `ctypes.windll.X` goes through the guest `LoadLibraryA`; the launcher's
`SetDllDirectoryA` (now implemented, `api.rs:1515`) puts `lib/windows-x86_64`
on that search path, so the modules shipped there resolve.

---

## 9. Dynamic DLL loads

Recovered from strings, minus static imports (`librenpython.dll` unless noted).
`(w)` = UTF-16 string only.

| DLL | evidence | demand |
|---|---|---|
| `librenpython.dll` | ctypes in `renpy/exports.py:4125`; launcher | P0 |
| `nvdrs.dll` | `ctypes.cdll.nvdrs` (`core.py:2123`) | P2 |
| `opengl32.dll` | string in librenpython/libGLESv2 | P0 (GL) |
| `d3d9.dll` | `D3D9.DLL`; libGLESv2 delay import | P2 (ANGLE D3D9 / SDL renderer) |
| `d3d11.dll` | string; ANGLE `D3D11CreateDevice` | P2 (ANGLE) |
| `dxgi.dll` | `DXGI.DLL`; libGLESv2 static `CreateDXGIFactory1` | P2 |
| `d3dcompiler_43/46/47.dll` | strings; `d3dcompiler_47.dll` shipped | P2 |
| `dsound.dll` | `DSOUND.DLL`, `DirectSound: failed to load DSOUND.DLL` | P2 (implemented: `windows/src/dsound.rs`) |
| `hid.dll` (w) | SDL HIDAPI | P2 |
| `XInput1_3.dll`, `XInput1_4.dll`, `XInput9_1_0.dll` (w) | SDL XInput | P1 |
| `libEGL.dll`, `libGLESv2.dll`, `libGLES_CM.dll`, `libGLESv1_CM.dll` | SDL EGL / Ren'Py angle path | P2 |
| `SHCORE.DLL` | SDL DPI (`GetDpiForMonitor`, `SetProcessDpiAwareness`) | P2 |
| `vulkan-1.dll` | SDL Vulkan utils | P2 |
| `ComBase.dll` | ANGLE | P2 |
| `dinput8.dll` | **not found as a string** (only `SDL_DINPUT_*` haptic symbols) | P2 |
| `mmdevapi.dll`/`avrt.dll` | **not present** - no WASAPI in this SDL build | - |
| `iphlpapi.dll` | no string in the engine binaries | - |
| `crypt32.dll` | no dynamic load; `libpython2.7` uses advapi32 CryptoAPI for random | - |

---

## 10. Ranked gaps (refreshed 2026-12-10)

### 10.1 Closed since the 2026-12-08 pass

| # | item | closed by |
|---|---|---|
| 1 | DLL directory plumbing | `SetDllDirectoryA/W` are `ApiFn`s (`api.rs:1515-1516`); `DllSearchState` (`library.rs:66-81`) models `SetDllDirectory`, `AddDllDirectory`, `SetDefaultDllDirectories` and the `LOAD_LIBRARY_SEARCH_*` flags. The launcher's 28 kernel32 imports are all covered. |
| 2 | UCRT startup | `crtextra.rs` (integer/string/file/time/locale), `crtprintf.rs` (23 formatted-I/O entries), `crtmath.rs` (34 FP entries); `_initterm(_e)` is still driven by the session (`session.rs:3376`). Launcher: 72/72 covered. |
| 3 | x64 SEH table registration | `RtlAddFunctionTable` via `RegisteredModule::register_function_table` (`unwind.rs:684`), `RtlDeleteFunctionTable` at `session.rs:1738/4473`; `RtlPcToFileHeader` at `session.rs:4475`. |
| 4 | SRW locks, INIT_ONCE, CRT threads | `InitializeSRWLock` is an `ApiFn` (`api.rs:130-131`); `InitOnceBeginInitialize/Complete` at `session.rs:1785/1845`; `_beginthreadex`/`_endthreadex` at `session.rs:2369-2435`. |
| 5 | Host input -> Win32 messages | `push_input` calls `user32::route_input_event` (`session.rs:4184-4189`), synthesising `WM_KEYDOWN/UP`, `WM_SYSKEY*` and mouse messages; `GetKeyState`/`GetKeyboardState` read real state (`user32.rs:1912-1925`). |
| 6 | user32 surface | 177 exports; all 100 user32 imports of `librenpython` covered (raw input, clipboard, window/display/monitor, cursor, icons). |
| 7 | gdi32 surface | 42 exports; all 31 gdi32 imports of `librenpython` covered (DC/bitmap/DIB/blit/text/font/gamma/region). |
| 8 | CRT math | `crtmath.rs` (34 entries), x64 XMM arguments and returns modelled; all 12 `librenpython` and all 13 `libpython2.7` math imports covered. |
| 9 | `nvdrs.dll` imports | 55/55 covered. |
| 10 | Clipboard and raw input | exported in `user32.rs` (verified 100/100). |
| 11 | DirectSound surface | `windows/src/dsound.rs` registers `DirectSoundCreate`/`DirectSoundCreate8` plus the `IDirectSound`/`IDirectSoundBuffer8` COM vtables; buffers lock/write/play and mix into the same host ring as winmm, unsupported formats report `DSERR_BADFORMAT`. |
| 12 | Ren'Py mixer host playback sink | `audio::RingSink` implements the pull-side `Sink` (`drain`/`available`/`underruns`/`overruns`); winmm and DirectSound feed it, `Winmm::drain_audio`/`audio_sink` expose it, and the Android bridge drains it through `nativeReadAudio`. |
| 13 | `librenpython` CRT tail | `longjmp` (plain import from `api-ms-win-crt-private`, resolved by the session's `guest_longjmp`), `_fseeki64`/`_ftelli64` (FILE-stream positioning, x86 two-slot offsets), `_sopen`/`_wsopen`, the `_i64toa`/`_ui64toa`/`_ultoa`/`_ltoa`/`_itoa` family, `_strlwr`/`_strrev`/`_strupr`, `_assert` - dispatched through `api.rs`/`crtextra.rs`. |
| 14 | `libpython2.7` CRT tail | `_wfopen`/`_wopen` (sandbox open model with sharing flags), `_locking` (advisory byte-range table), `clearerr`, `fgetpos`/`fsetpos` (64-bit `fpos_t`), `tmpfile`/`tmpnam`/`_tempnam`, `_setmode` (`O_TEXT`/`O_BINARY` bookkeeping), `_kbhit`, `_dup`/`_dup2` (reference-counted descriptors), `strtok`, `raise` (queued and drained into the guest handler by the session), `system`, `_spawnv`/`_spawnve`/`_execv`/`_execve` (honest `ENOENT`: children are recorded, never executed), `_cwait`, `__sys_errlist`/`__sys_nerr`, wide console input, `_mbstrlen`, `_heapmin`. |
| 15 | P2 platform extras | DPI/version probes (`SetProcessDPIAware`/`IsProcessDPIAware`/`SetProcessDpiAwarenessContext`/`GetDpiForWindow` in user32, `RtlGetVersion` in ntdll, consistent `GetVersion`/`GetVersionExA/W`), date/time formatting (`GetDateFormatA/W`, `GetTimeFormatA/W`), SetupAPI empty device set, `FreeLibraryAndExitThread` and `D3DPERF_*` - `k32misc.rs`, `setupapi.rs`, `d3dperf.rs`. |
| 16 | kernel32 + libpython kernel32 tails | `k32extra.rs` (64 exports: `MulDiv`, `GlobalLock/Unlock`, `lstrlenW`/`lstrcatW`, `SetErrorMode`, `GetProcessAffinityMask`, `CancelIo`, `GetOverlappedResult`, toolhelp snapshots, `DeviceIoControl`, console buffer/attribute, power APIs, fibers, `CreatePipe`, `MoveFileA/W`, `SetFileTime`, `SetConsoleCtrlHandler`, `GetProcessTimes`, `IsBadStringPtrA/W`, `GenerateConsoleCtrlEvent`) — `librenpython` KERNEL32 102/102, `libpython2.7` KERNEL32 128/128 (Appendix B, 2026-12-10). |
| 17 | Child/DLL process execution | `CreateProcessA/W` session intercept (`guest_create_process`/`run_child_process`, `session.rs`) executes children in bounded sub-sessions in their own architecture (cross-arch works, test `create_process_executes_cross_arch_child`); `system`/`_spawnv`/`_execv` ride the same path and `_cwait` sees real exit codes. |
| 18 | Legacy registry APIs + `GetUserName` | `RegCreateKeyA/W`, `RegQueryValueA/W`, `RegFlushKey`, `RegQueryInfoKeyA/W`, `RegConnectRegistryA/W` (local-machine form), `RegLoadKeyA/W`/`RegSaveKeyA/W` (subtree snapshot roundtrip through the sandbox file manager), `GetUserNameA/W` — `api.rs` on the `registry.rs` store (test `registry_legacy_apis_save_load_and_threads`). |
| 19 | CRT `qsort`/`bsearch`, `_beginthreadex`/`_endthreadex` | `qsort`/`bsearch` session intercepts call the guest comparator synchronously over the guest array (`guest_qsort_range`/`guest_bsearch`, test `guest_qsort_and_bsearch_sort_guest_array`); `_beginthreadex` delegates to the `CreateThread` spawn path and `_endthreadex` to `ExitThread` in `dispatch_crt`. `RtlUnwindEx` intercept typo (`rtlununwindex`) also fixed in the session SEH dispatch. |

### P0 - before the main menu appears

No measured P0 export gap remains: the launcher resolves 72/72 imports and no
remaining `librenpython` miss is on the boot path. The open P0 items are
verification risks, not missing exports:

| # | item | evidence | risk |
|---|---|---|---|
| 1 | **GL present path end-to-end** | all 58 GL2-required names (`renpy/gl2/gl2functions.py`) and 20 `wgl*` calls are registered; `SwapBuffers` is in `glcompat.rs` | the CPU-lowered GL must actually present the frame to the surface - needs a run, not a symbol check |
| 2 | **Exception unwinding during boot** | `session.rs` matches `"rtlunwind" \| "rtlunwindex"` in the SEH dispatch | **closed** - the typo is fixed; `RtlUnwindEx` is intercepted like `RtlUnwind` |

### P1 - rendering, input, audio, text during play

| # | gap | evidence |
|---|---|---|
| 3 | kernel32 tail (17 names): `MulDiv` (SDL DPI math), `GlobalLock/GlobalUnlock`, `lstrlenW/lstrcatW`, `SetErrorMode`, `GetProcessAffinityMask`, `CancelIo`, `GetOverlappedResult`, `CreateToolhelp32Snapshot`, `Process32First/Next`, `DeviceIoControl`, `GetConsoleScreenBufferInfo`, `SetConsoleTextAttribute`, `GetSystemPowerStatus`, `SetThreadExecutionState` | **closed** - all implemented in `k32extra.rs` (toolhelp snapshots enumerate the modelled process/thread tables; `MulDiv` does the 64-bit intermediate math with divide-by-zero → `INT_MAX`) | `librenpython` KERNEL32 now 102/102 (Appendix B) |
| 4 | CRT tail (now covered - see 10.1 #13): `longjmp`, `_fseeki64`, `_ftelli64`, `_sopen`, `_wsopen`, `_i64toa/_ui64toa/_ultoa/_ltoa/_itoa`, `_strlwr/_strrev/_strupr`, `_assert` | `librenpython` UCRT imports; overall 406/442 |
| 5 | Python-DLL CRT tail (now covered - see 10.1 #14): `_locking`, `_wfopen`, `_wopen`, `clearerr`, `fgetpos`, `fsetpos`, `tmpfile`, `tmpnam`, `_tempnam`, `_setmode`, `_kbhit`, `_dup2`, `_dup`, `strtok`, `raise`, `system`, `__sys_errlist/__sys_nerr`, `_getwch/_getwche/_putwch/_ungetch`, `_mbstrlen`, `_heapmin`, `_cwait/_spawnv/_spawnve/_execve/_execv` | `libpython2.7` UCRT + KERNEL32 imports |
| 6 | `RtlUnwindEx` not intercepted (typo `rtlununwindex`) | **closed** - session SEH dispatch matches `rtlunwindex` |
| 8 | `SetProcessDPIAware`, `RtlGetVersion` - DPI/version probes | **closed** - `k32misc.rs` registers `SetProcessDPIAware`/`IsProcessDPIAware`/`SetProcessDpiAwarenessContext`/`GetDpiForWindow` (user32) and `RtlGetVersion` (ntdll); `display/core.py:2153`, `renpy/__init__.py:157` |
| 9 | `GetDateFormatW`, `GetTimeFormatW` | **closed** - `k32misc.rs` implements `GetDateFormatA/W` and `GetTimeFormatA/W` (SYSTEMTIME input, locale flags, picture strings, size query, `ERROR_INSUFFICIENT_BUFFER`) |
| 10 | `libpython2.7` kernel32 tail: fibers (`CreateFiber`, `ConvertThreadToFiber`, `SwitchToFiber`, ...), `CreatePipe`, `MoveFileA/W`, `SetFileTime`, `SetConsoleCtrlHandler`, `GetProcessTimes`, `GetVersion`, `IsBadStringPtrA/W`, `GenerateConsoleCtrlEvent` | **closed** - all implemented (`k32extra.rs` fibers/pipes/toolhelp, `k32misc.rs` `GetVersion`/`GetVersionExA/W`, bad-string probes over committed guest memory, control events queued and delivered to `SetConsoleCtrlHandler` handlers by the session); `libpython2.7` KERNEL32 now 128/128 (Appendix B) |

### P2 - optional

| # | gap | evidence |
|---|---|---|
| 12 | SetupAPI `SetupDi*` (6) - HID/joystick enumeration | **closed** - `setupapi.rs` returns a valid empty device set (`ERROR_NO_MORE_ITEMS` on every enumeration call, `ERROR_INVALID_HANDLE` for foreign elements) |
| 13 | `GetSystemPowerStatus`, `SetThreadExecutionState` - battery/screensaver | **closed** - `k32extra.rs` |
| 14 | ANGLE D3D11 remainder: instanced/indirect draws, deferred contexts (`CreateDeferredContext`/`FinishCommandList`/`ExecuteCommandList`), texture copies/resolve/`GenerateMips`, UAV clears, context getters (slots 73-110), HS/DS/CS recording, `CreateTexture1D/3D`, `CreatePredicate`/`CreateCounter` are implemented; still `E_NOTIMPL` or recorded-only: stream-output capture (a parsed GS with `emit_stream` is executed per primitive — topology grouping, ISGN-harvested inputs, mov/arithmetic subset — emitting declared components to the SO buffer; unparseable GS falls back to declared-attribute passthrough), UAV/compute execution (dispatch executes the SM5 subset — mov/add/iadd/mul/imul/logic/movc/ld_raw/store_raw, typed-UAV loads/stores and atomics — over guest UAV buffers), render-to-texture beyond size-matched RGBA8/BGRA8 copy-back on Present, constant-register evaluation (VS CBs evaluated in the token path; PS CB0 evaluated as a rasterizer tint = product of the vec4s the bound PS reads), `OpenSharedResource`, `CheckCounter*`/`CheckFeatureSupport` | `d3d11.rs`; `FreeLibraryAndExitThread` implemented in `k32misc.rs` |
| 15 | `D3DPERF_*` (4) - ANGLE D3D9 backend profiling exports | **closed** - `d3dperf.rs` registers the full family (inert but typed, no profiler attached) into `d3d9.dll` |
| 16 | Cross-arch child processes: `zsync.exe`/`zsyncmake.exe` are i386 inside the x64 tree | **closed** - `CreateProcessA/W` is session-intercepted and executed in a bounded sub-session in the child's own architecture (test `create_process_executes_cross_arch_child`); `system`/`_spawnv`/`_execv` ride the same path |
| 17 | `patreon_auth` Python 3.10 + selenium + `chromedriver.exe` external helper | `game/build/patreon_auth/*.toc` |
| 18 | IME composition is inert | `imm32` 9/9 mapped, no state |
| 19 | `getprotobyname`, `getservbyname`, `getservbyport` | **closed** - `net.rs` protocol/service tables with guest `protoent`/`servent` builders in `api.rs` (`getprotobyname`/`getservbyname`/`getservbyport` ApiFns) |
| 20 | `MessageBoxA/W` is non-interactive (no dialog window) | kept by design - both A/W return `IDOK` consistently (`user32.rs` `message_box`); no dialog window is modelled |
| 21 | Console APIs, toolhelp process enumeration, `DeviceIoControl` | `librenpython` KERNEL32 imports |

---

## Appendix A - measured import counts per binary

Generated by parsing each PE with `pefile` (`parse_data_directories` for
import, delay-import and export). Counts are named import slots; the only
ordinal import in the whole tree is one slot in `game/chromedriver.exe`.

### `HokagesAdoptedSon.exe` (PE32+, 72 slots)

| module | slots |
|---|---:|
| KERNEL32.dll | 28 |
| api-ms-win-crt-runtime-l1-1-0.dll | 16 |
| api-ms-win-crt-stdio-l1-1-0.dll | 6 |
| api-ms-win-crt-heap-l1-1-0.dll | 5 |
| api-ms-win-crt-time-l1-1-0.dll | 4 |
| api-ms-win-crt-string-l1-1-0.dll | 3 |
| api-ms-win-crt-convert-l1-1-0.dll | 2 |
| api-ms-win-crt-environment-l1-1-0.dll | 2 |
| api-ms-win-crt-locale-l1-1-0.dll | 2 |
| api-ms-win-crt-private-l1-1-0.dll | 2 |
| api-ms-win-crt-math-l1-1-0.dll | 1 |
| USER32.dll | 1 |

KERNEL32 symbols: `DeleteCriticalSection, EnterCriticalSection, GetCurrentProcess,
GetCurrentProcessId, GetCurrentThreadId, GetLastError, GetProcAddress,
GetStartupInfoA, GetSystemTimeAsFileTime, GetTickCount, InitializeCriticalSection,
LeaveCriticalSection, LoadLibraryA, QueryPerformanceCounter, RtlAddFunctionTable,
RtlCaptureContext, RtlLookupFunctionEntry, RtlVirtualUnwind, SetDllDirectoryA,
SetUnhandledExceptionFilter, Sleep, TerminateProcess, TlsGetValue,
UnhandledExceptionFilter, VerSetConditionMask, VerifyVersionInfoW, VirtualProtect,
VirtualQuery`; USER32: `MessageBoxA`.

### `lib/windows-x86_64/librenpython.dll` (681 slots, 26 modules)

| module | slots |
|---|---:|
| libpython2.7.dll (guest) | 239 |
| KERNEL32.dll | 102 |
| USER32.dll | 100 |
| GDI32.dll | 31 |
| api-ms-win-crt-string-l1-1-0.dll | 28 |
| api-ms-win-crt-stdio-l1-1-0.dll | 26 |
| WINMM.dll | 21 |
| api-ms-win-crt-runtime-l1-1-0.dll | 20 |
| WS2_32.dll | 16 |
| api-ms-win-crt-math-l1-1-0.dll | 12 |
| api-ms-win-crt-convert-l1-1-0.dll | 11 |
| api-ms-win-crt-private-l1-1-0.dll | 10 |
| api-ms-win-crt-time-l1-1-0.dll | 10 |
| IMM32.dll | 9 |
| api-ms-win-crt-heap-l1-1-0.dll | 8 |
| SETUPAPI.dll | 6 |
| SHELL32.dll | 6 |
| api-ms-win-crt-filesystem-l1-1-0.dll | 5 |
| api-ms-win-crt-environment-l1-1-0.dll | 4 |
| ADVAPI32.dll / bcrypt.dll / ole32.dll / api-ms-win-crt-utility-l1-1-0.dll / VERSION.dll | 3 each |
| OLEAUT32.dll / api-ms-win-crt-locale-l1-1-0.dll | 1 each |

Exports (64): `event_queue, init_renpy, init_renpybidi,
initpygame_sdl2_{color,controller,display,draw,error,event,gfxdraw,image,joystick,
key,locals,mouse,power,pygame_time,rect,rwobject,scrap,surface,transform},
initrenpy_audio_renpysound, initrenpy_compat_dictviews,
initrenpy_display_{accelerator,matrix,render},
initrenpy_gl2_{gl2draw,gl2mesh,gl2mesh2,gl2mesh3,gl2model,gl2polygon,gl2shader,
gl2texture,live2dmodel}, initrenpy_gl_{gldraw,glenviron_shader,
glrtt_copy,glrtt_fbo,gltexture}, initrenpy_parsersupport, initrenpy_pydict,
initrenpy_style, initrenpy_styledata_style{,_activate_functions,_functions,
_hover_functions,_idle_functions,_insensitive_functions,
_selected_activate_functions,_selected_functions,_selected_hover_functions,
_selected_idle_functions,_selected_insensitive_functions}, initrenpy_styledata_styleclass,
initrenpy_styledata_stylesets, initrenpy_text_{ftfont,textsupport,texwrap},
initrenpy_uguu_{gl,uguu}, initsample_extension, launcher_main, renpython_main`.

### `lib/windows-x86_64/libpython2.7.dll` (385 slots, 22 modules)

| module | slots |
|---|---:|
| KERNEL32.dll | 128 |
| api-ms-win-crt-stdio-l1-1-0.dll | 51 |
| WS2_32.dll | 38 |
| api-ms-win-crt-string-l1-1-0.dll | 35 |
| api-ms-win-crt-runtime-l1-1-0.dll | 25 |
| ADVAPI32.dll | 24 |
| api-ms-win-crt-math-l1-1-0.dll | 13 |
| api-ms-win-crt-time-l1-1-0.dll | 11 |
| api-ms-win-crt-private-l1-1-0.dll | 9 |
| api-ms-win-crt-conio-l1-1-0.dll | 7 |
| api-ms-win-crt-{filesystem,heap}-l1-1-0.dll | 6 each |
| api-ms-win-crt-{convert,environment,process}-l1-1-0.dll | 5 each |
| USER32.dll / OLEAUT32.dll | 5 / 4 |
| SHELL32.dll / api-ms-win-crt-locale-l1-1-0.dll / api-ms-win-crt-utility-l1-1-0.dll | 2 each |
| ole32.dll / api-ms-win-crt-multibyte-l1-1-0.dll | 1 each |

Built-in extension modules (exports): `init_ast, init_bisect, init_codecs,
init_collections, init_csv, init_ctypes, init_elementtree, init_functools,
init_hashlib, init_heapq, init_io, init_locale, init_lsprof,
init_multibytecodec, init_random, init_socket, init_sockobject, init_sre,
init_ssl, init_struct, init_subprocess, init_symtable, init_weakref,
init_winreg, initarray, initaudioop, initbinascii, initbz2, initcPickle,
initcStringIO, initcmath, initdatetime, initerrno, initfuture_builtins,
initgc, initimageop, initimp, inititertools, initmath, initmmap, initmsvcrt,
initnt, initoperator, initparser, initpyexpat, initselect, initsignal,
initstrop, initthread, inittime, initunicodedata, initxxsubtype,
initzipimport, initzlib`.

### Other binaries

| binary | modules (slots) |
|---|---|
| `lib/windows-x86_64/libEGL.dll` | KERNEL32 90 |
| `lib/windows-x86_64/libGLESv2.dll` | KERNEL32 109, USER32 15, GDI32 5, dxgi 1; delay d3d9 5 |
| `lib/windows-x86_64/d3dcompiler_47.dll` | UCRT-private 109, KERNEL32 75, ADVAPI32 12, UCRT-string 6, UCRT-runtime 4, UCRT-math 3, UCRT-time 1, RPCRT4 1 |
| `lib/windows-x86_64/nvdrs.dll` | KERNEL32 24, UCRT-runtime 14, UCRT-stdio 5, UCRT-time 4, UCRT-heap 3, UCRT-string 3, UCRT-environment 2 |
| `lib/windows-x86_64/python.exe` / `pythonw.exe` | KERNEL32 23, UCRT 37, librenpython 1 (`renpython_main`) |
| `lib/windows-x86_64/zsync.exe` (i386) | msvcrt 84, KERNEL32 44, WS2_32 13 |
| `lib/windows-x86_64/zsyncmake.exe` (i386) | msvcrt 65, KERNEL32 35, WS2_32 13 |
| `game/chromedriver.exe` | 18 modules, 379 slots (`kernel32` 235, `ws2_32` 37, `advapi32` 26, `user32` 20, `ncrypt` 10, `crypt32` 9, `dbghelp`/`secur32` 7 each, `ole32`/`winhttp`/`shell32` 5 each, ...) |

---

## Appendix B - NexArch coverage per module

Method: for every imported symbol, check whether a case-insensitive string
literal with that name (leading `_`/`@N` decoration ignored, matching
`api::normalize_export`, `api.rs:1491`) occurs anywhere in
`cpu/crates/{windows,graphics,audio,input,nexarch-core,loader}/src/*.rs`.
This is a **name-level** check. It can under-count (a symbol served by an
enum variant or a match arm without a literal) and can over-count (a literal
in an error message). Spot checks of the P0/P1 symbols were done by hand; the
`libpython2.7 -> librenpython` Python C-API imports are excluded as guest-DLL
imports.

Aggregate (excluding guest-Python slots), literal scan re-run 2026-12-10
after the kernel32-tail, legacy-registry, `qsort`/`bsearch` and
`_beginthreadex` additions:

| binary | slots | name-covered (literal) | literal misses |
|---|---:|---:|---:|
| `HokagesAdoptedSon.exe` | 72 | 67 | 5 |
| `librenpython.dll` (x64) | 442 | 437 | 5 |
| `libpython2.7.dll` | 385 | 379 | 6 |
| `libEGL.dll` | 90 | 90 | 0 |
| `libGLESv2.dll` | 135 | 135 | 0 |
| `nvdrs.dll` | 55 | 51 | 4 |

Every remaining literal miss is a false positive of the scan's
one-underscore normalization, verified by hand: `__p__environ`/
`__p__wenviron` are served by the CRT data-symbol path in `api.rs`
(`p__environ` variants), `__initialize_lconv_for_unsigned_char` is
dispatched in `crtextra.rs`, and `__stdio_common_v*` are dispatched by
the `crtprintf.rs` family under their stripped names
(`stdio_common_vfprintf`, …). Effective coverage is therefore 100% for
every binary above; the counts will drift again as the tree changes, so
rerun Appendix C before trusting them.

Representative per-module rows (full missing lists are in the
`coverage.json` produced by the reproduction script):

| binary | module | covered/total | notable missing |
|---|---|---:|---|
| launcher | all modules | 67/72 literal (72 effective) | only the false-positive classes above |
| librenpython | KERNEL32 | 102/102 | - |
| librenpython | USER32 | 100/100 | - |
| librenpython | GDI32 | 31/31 | - |
| librenpython | WINMM / WS2_32 / IMM32 / SHELL32 / VERSION / ADVAPI32 / bcrypt / ole32 / oleaut32 | all covered | - |
| librenpython | SETUPAPI | 6/6 | - |
| librenpython | UCRT-runtime | 20/20 | - (`_beginthreadex`/`_endthreadex` added 2026-12-10) |
| librenpython | UCRT-stdio | 23/26 literal | `__stdio_common_v*` false positives (family dispatch) |
| librenpython | UCRT-utility | 3/3 | - (`qsort`/`bsearch` added 2026-12-10) |
| librenpython | UCRT-environment | 2/4 literal | `__p__environ`/`__p__wenviron` false positives (data-symbol path) |
| libpython2.7 | KERNEL32 | 128/128 | - |
| libpython2.7 | WS2_32 | 38/38 | - |
| libpython2.7 | ADVAPI32 | 24/24 | - (legacy `Reg*` forms + `GetUserNameA` added 2026-12-10) |
| libEGL | KERNEL32 | 90/90 | - (`RtlUnwindEx` intercepted) |
| libGLESv2 | KERNEL32 | 109/109 | - |
| libGLESv2 | USER32 / GDI32 / dxgi | all covered | - |
| libGLESv2 | delay d3d9 | 5/5 | - |

NexArch's own registered surface at the same timestamp (from the source
tables): `ApiFn` 284 variants (`api.rs`), `user32.rs` 177 exports (+4 DPI
exports from `k32misc.rs`), `gdi32.rs` 42, `k32extra.rs` 64, `k32misc.rs` 13
(version/date-time/DPI/thread-exit), `setupapi.rs` 9 (A/W), `d3dperf.rs` 7,
`winmm.rs` 51, `shell32.rs` 12, `crtmath.rs` 34, `crtprintf.rs` 23, `ole.rs`
COM table, `opengl.rs` 205 GL entries, `glcompat.rs` 198 `gl_sym`/`gl_cocos`
entries + 20 `wgl*`, D3D11 78 vtable methods, D3D9 method tables (+7 D3DPERF
exports from `d3dperf.rs`), D3D12 registration, XInput 3 modules,
bcrypt/crypt32/secur32 in `security.rs`/`crypt32.rs`. (+15 legacy
registry/`GetUserName` `ApiFn` variants, session `qsort`/`bsearch`
intercepts and `dispatch_crt` `_beginthreadex`/`_endthreadex` added
2026-12-10; the `ApiFn` count above predates them.)

---

## Appendix C - how to reproduce the measurement

Scratch directory:
`/data/data/com.rk.xededitor/tmp/opencode/renpy_map` (the preferred temp dir;
`/tmp` is not used).

1. **PE import tables** (requires `python3` + `pefile`):

```python
import pefile, os, json
root = "/home/Project/games/HokagesAdoptedSon-1.3-win"
out = {}
for dirpath, _, files in os.walk(root):
    for fn in files:
        if fn.lower().endswith((".exe", ".dll", ".pyd")):
            p = os.path.join(dirpath, fn)
            pe = pefile.PE(p, fast_load=True)
            pe.parse_data_directories(directories=[
                pefile.DIRECTORY_ENTRY['IMAGE_DIRECTORY_ENTRY_IMPORT'],
                pefile.DIRECTORY_ENTRY['IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT'],
                pefile.DIRECTORY_ENTRY['IMAGE_DIRECTORY_ENTRY_EXPORT']])
            out[os.path.relpath(p, root)] = {
                e.dll.decode(): [i.name.decode() if i.name else i.ordinal
                                 for i in e.imports]
                for e in getattr(pe, "DIRECTORY_ENTRY_IMPORT", [])}
            # delay imports (libGLESv2 -> d3d9.dll) are a separate directory
            for e in getattr(pe, "DIRECTORY_ENTRY_DELAY_IMPORT", []):
                out[os.path.relpath(p, root)]["DELAY " + e.dll.decode()] = [
                    i.name.decode() if i.name else i.ordinal for i in e.imports]
json.dump(out, open("pe_imports.json", "w"))
```

2. **Dynamic DLL strings**:

```sh
strings -n 4 lib/windows-x86_64/librenpython.dll \
  | grep -iE '\.dll$' | sort -u      # ASCII loads
strings -el -n 4 lib/windows-x86_64/librenpython.dll \
  | grep -iE '\.dll$' | sort -u      # UTF-16 loads (XInput, hid, d3d11)
```

3. **SDL components**:

```sh
strings -n 6 lib/windows-x86_64/librenpython.dll \
  | grep -oE 'SDL_[a-z0-9_]+\.c' | sort -u
```

4. **NexArch coverage**: extract every quoted string literal from
`cpu/crates/{windows,graphics,audio,input,nexarch-core,loader}/src/*.rs`,
normalise (lowercase, strip one leading `_`, strip `@N`), and intersect with
each PE's import list. Then spot-check every P0/P1 symbol with
`grep -rn '"Symbol"' cpu/crates`.

5. **GL requirement lists**:

```sh
grep -A80 'required_functions = \[' renpy/gl2/gl2functions.py
grep -A80 'required_functions = \[' renpy/gl/glfunctions.py
```

and compare against `grep -hoE '"(gl|wgl)[A-Za-z0-9_]+"'` in
`cpu/crates/windows/src/{glcompat,opengl,gl567}.rs`.

Caveat: the Rust tree is edited concurrently; rerun step 4 immediately before
trusting any status in this document.
