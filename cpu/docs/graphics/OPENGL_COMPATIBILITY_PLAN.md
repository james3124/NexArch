# OpenGL / WGL Compatibility Plan — NexArch (CPU-only)

**Authoritative plan:** `NexArch/docs/graphics/OPENGL_COMPATIBILITY_PLAN.md`
(this file is the Phase 0 evidence + Phase 1 matrix deliverable for it).

**Status:** Phase 0 (evidence) and Phase 1 (native `opengl32.dll` + WGL/GDI
state surface) implemented. No host GPU, OpenGL, EGL, or Vulkan library is
loaded or linked at any point: every symbol below is a guest-visible state
machine in `crates/windows/src/opengl.rs`, registered through
`Win32::register_native_module` (see `crates/windows/src/api.rs`), exactly
like other host-provided native DLLs. Drawing/texture pixel work is recorded
as a call count only in Phase 1; pixels belong to later phases. The
Phase 9/10 glue (`glew32.dll` registration, Cocos dispatch, structured
diagnostics) lives in `crates/windows/src/glcompat.rs` and complements
this surface; it is called right after Phase 1 registration in
`Win32::new()` and only registers symbols Phase 1 lacks.

**Target guest:** `6th Month for You and Me [Final]` (Windows x86, cocos2d-x
based), as the reference title for the import evidence.

---

## Phase 0 — PE import evidence

Method: `x86_64-linux-gnu-objdump -p <file>` (PE import tables) plus
`strings -a` for runtime-resolved names (names passed to
`wglGetProcAddress` / looked up by GLEW do not appear as static imports).

| Binary | Bytes | Format | ImageBase | Link stamp (objdump) | Import DLLs |
|---|---:|---|---|---|---:|
| `Game.exe` | 8,658,432 | PE32 i386, GUI, exe | `0x00400000` | Mon Dec 21 01:20:57 2020 | 22 |
| `libcocos2d.dll` | 9,413,632 | PE32 i386, GUI, DLL | `0x10000000` | Mon Dec 21 01:17:51 2020 | 30 |
| `glew32.dll` (reference only) | 331,776 | PE32 i386, GUI, DLL | `0x62aa0000` | Fri Aug 26 22:19:49 2011 | — |

GL-relevant import counts (static PE imports):

| DLL | `Game.exe` | `libcocos2d.dll` | Notes |
|---|---:|---:|---|
| `OPENGL32.dll` | 39 (38 `gl*` + none `wgl*`) | 37 (36 `gl*` + `wglGetProcAddress`) | Game has **no static `wgl*` import at all** |
| `glew32.dll` | 89, all `__glew*` data | 79 (`glewInit`, `glewIsSupported`, `glewGetErrorString`, `__GLEW_ARB_*` data, rest `__glew*`) | `__glew*` are function-pointer *variables* filled by GLEW through `wglGetProcAddress` |
| `GDI32.dll` | — (not imported) | 22 | relevant subset below |
| `USER32.dll` | 1 (`wsprintfW`) | 72 | relevant: `GetDC`, `ReleaseDC` |

`glew32.dll` itself statically imports only `wglGetCurrentDC`,
`wglGetProcAddress`, and `glGetString` from `OPENGL32.dll` — everything else
GLEW exposes arrives through `wglGetProcAddress` at `glewInit` time.

### Direct `OPENGL32.dll` imports (union of both binaries)

`G` = imported by `Game.exe`, `C` = imported by `libcocos2d.dll`.
Phase 1 class: **state** = implemented guest state, **names** = name/object
registry only, **stub** = registered (imports resolve) but records the call
for Phase 2 pixel work, without touching pixels yet.

| Symbol | G | C | Phase 1 class |
|---|:--:|:--:|---|
| `glAlphaFunc` | | ✓ | state |
| `glBindTexture` | ✓ | ✓ | names |
| `glBlendFunc` | ✓ | ✓ | state |
| `glClear` | ✓ | ✓ | state |
| `glClearColor` | ✓ | ✓ | state |
| `glClearDepth` | | ✓ | state |
| `glClearStencil` | ✓ | ✓ | state |
| `glColorMask` | ✓ | ✓ | state |
| `glCopyTexImage2D` | ✓ | | stub |
| `glCopyTexSubImage2D` | ✓ | | stub |
| `glCullFace` | ✓ | ✓ | state |
| `glDeleteTextures` | ✓ | ✓ | names |
| `glDepthFunc` | ✓ | ✓ | state |
| `glDepthMask` | ✓ | ✓ | state |
| `glDisable` | ✓ | ✓ | state |
| `glDrawArrays` | ✓ | ✓ | stub |
| `glDrawElements` | ✓ | ✓ | stub |
| `glEnable` | ✓ | ✓ | state |
| `glFinish` | ✓ | | stub |
| `glFlush` | ✓ | | stub |
| `glFrontFace` | ✓ | ✓ | state |
| `glGenTextures` | ✓ | ✓ | names |
| `glGetBooleanv` | | ✓ | state (query subset) |
| `glGetError` | ✓ | ✓ | state |
| `glGetFloatv` | | ✓ | state (query subset) |
| `glGetIntegerv` | | ✓ | state (query subset) |
| `glGetString` | ✓ | ✓ | state |
| `glGetTexParameterfv` | ✓ | | stub |
| `glHint` | ✓ | | state |
| `glIsEnabled` | ✓ | ✓ | state |
| `glIsTexture` | ✓ | | names |
| `glLineWidth` | ✓ | ✓ | state |
| `glPixelStorei` | ✓ | ✓ | state |
| `glPolygonOffset` | ✓ | | state |
| `glPolygonMode` | | ✓ | state |
| `glReadPixels` | ✓ | ✓ | stub |
| `glScissor` | ✓ | ✓ | state |
| `glStencilFunc` | ✓ | ✓ | state |
| `glStencilMask` | ✓ | ✓ | state |
| `glStencilOp` | ✓ | ✓ | state |
| `glTexImage2D` | ✓ | ✓ | stub |
| `glTexParameterf` | ✓ | | stub |
| `glTexParameteri` | ✓ | ✓ | stub |
| `glTexSubImage2D` | ✓ | ✓ | stub |
| `glViewport` | ✓ | ✓ | state |
| `wglGetProcAddress` | | ✓ | implemented |

### `GDI32.dll` / `USER32.dll` (libcocos2d) and runtime-resolved names

Cocos imports from `GDI32.dll`, among others: `ChoosePixelFormat`,
`SetPixelFormat`, `DescribePixelFormat`, `SwapBuffers` (plus font/bitmap
calls that are not graphics-API surface). It does **not** statically import
`GetPixelFormat`; Phase 1 implements it anyway (task surface).

`strings` in `libcocos2d.dll` shows these WGL entry points are resolved at
runtime (via `wglGetProcAddress`/GLEW), not statically imported — `Game.exe`
contains no `wgl*` strings at all:

`wglCreateContext`, `wglCreateContextAttribsARB`, `wglDeleteContext`,
`wglGetCurrentDC`, `wglGetExtensionsStringARB`,
`wglGetExtensionsStringEXT`, `wglGetPixelFormatAttribivARB`,
`wglMakeCurrent`, `wglShareLists`, `wglSwapIntervalEXT`
(and FBO entry points with and without the `EXT` suffix, e.g.
`glGenFramebuffers`/`glGenFramebuffersEXT`, `glBindFramebufferEXT`,
`glFramebufferTexture2DEXT`, `glGenerateMipmap(EXT)`).

### Phase 0 conclusions

1. The static-import surface is small and `gl*`-only (46 symbols union);
   context creation necessarily goes through runtime resolution
   (`wglGetProcAddress` + GLEW `__glew*` pointers), so Phase 1 must provide
   a working `wglGetProcAddress`, and Phase 2 must provide a `glew32.dll`
   guest module that materialises the `__glew*` variables cocos/Game import.
2. Pixel-format selection and presenting (`ChoosePixelFormat` …
   `SwapBuffers`) are **GDI32** symbols in this title, while context
   management is **OPENGL32/WGL**. Phase 1 therefore registers a `gdi32.dll`
   native module for the pixel-format/`SwapBuffers` exports and the same
   five names as aliases on `opengl32.dll` (the task's grouping), plus
   `GetDC`/`ReleaseDC` on the existing `user32.dll` module.
3. Presence of `wglCreateContextAttribsARB` strings means cocos requests
   versioned contexts (attrib list), so Phase 1 parses the attrib array
   (major/minor/profile/flags/layer plane) instead of ignoring it.

---

## Phase 1 — implemented surface (`crates/windows/src/opengl.rs`)

Registration: `Win32::new()` calls `opengl::register_opengl_modules`, which
registers `opengl32.dll` (base `0x7005_0000`) and `gdi32.dll`
(base `0x7006_0000`) through `Win32::register_native_module` with the same
fixed-base convention as the built-in system DLLs (so the dynamic
native-module base sequence is unchanged), and `GetDC`/`ReleaseDC` onto the
existing `user32.dll` entry through `register_native_export`.
`Win32::register_opengl32()` is the explicit host-side entry point and is
idempotent. Because registration happens in `Win32::new()`, the loader's
import resolution (`Win32::proc_address`) resolves `OPENGL32.dll`/`GDI32.dll`
imports with no `nexarch-core` change.

Normative export matrix (code mirror: `OPENGL32_EXPORT_MATRIX`,
`GDI32_EXPORTS` in `opengl.rs`; a unit test asserts the matrix has no
duplicates and no overlap with the unsupported list):

| Export(s) | Module | Phase 1 behaviour |
|---|---|---|
| `wglCreateContext`, `wglCreateContextAttribsARB` | opengl32 | creates a `GuestGlContext`; attribs parsed (version/profile/flags/share) |
| `wglDeleteContext` | opengl32 | destroys; refuses (FALSE) while current |
| `wglMakeCurrent`, `wglGetCurrentContext`, `wglGetCurrentDC` | opengl32 | single current context/DC pair (`NULL,NULL` detaches) |
| `wglShareLists` | opengl32 | joins the destination context to the source share group |
| `wglGetProcAddress` | opengl32 | returns the registered thunk address for implemented names (registering on demand); `0` + precise `GetLastError` otherwise |
| `wglSwapIntervalEXT`, `wglGetSwapIntervalEXT` | opengl32 | stores/returns the swap interval (default 1) |
| `wglGetExtensionsStringARB`, `wglGetExtensionsStringEXT` | opengl32 | guest string in allocated guest memory; `0` for a null DC |
| `ChoosePixelFormat`, `SetPixelFormat`, `DescribePixelFormat`, `GetPixelFormat`, `SwapBuffers` | gdi32 (canonical) + opengl32 alias | one RGBA8888 double-buffered format (index 1); see below |
| `GetDC`, `ReleaseDC` | user32 | deterministic synthetic DC per window handle |
| `glClear`, `glClearColor`, `glClearDepth(f)`, `glClearStencil`, `glViewport`, `glScissor` | opengl32 | recorded on the current context (see context object) |
| `glGetError`, `glGetString`, `glGetIntegerv`, `glGetFloatv`, `glGetBooleanv` (+ `glEnable`/`glDisable`/`glIsEnabled`) | opengl32 | sticky first-error model; query subset documented in code |
| misc state setters (`glBlendFunc`, `glColorMask`, `glDepth*`, `glStencil*`, `glCullFace`, `glFrontFace`, `glAlphaFunc`, `glPolygonMode`, `glLineWidth`, `glPolygonOffset`, `glHint`, `glPixelStorei`) | opengl32 | recorded in the context state map |
| `glGenTextures`, `glBindTexture`, `glDeleteTextures`, `glIsTexture` | opengl32 | texture name registry |
| `glGenFramebuffers`, `glBindFramebuffer`, `glDeleteFramebuffers`, `glIsFramebuffer`, `glCheckFramebufferStatus`, `glGenRenderbuffers`, `glBindRenderbuffer`, `glDeleteRenderbuffers`, `glIsRenderbuffer`, `glRenderbufferStorage`, `glFramebufferRenderbuffer`, `glFramebufferTexture2D` + `EXT` aliases | opengl32 | FBO/renderbuffer objects with attachment + completeness state |
| texture/draw pixel calls (`glTexImage2D`, `glTexSubImage2D`, `glTexParameteri`, `glTexParameterf`, `glGetTexParameterfv`, `glCopyTexImage2D`, `glCopyTexSubImage2D`, `glReadPixels`, `glDrawArrays`, `glDrawElements`, `glFlush`, `glFinish`) | opengl32 | **registered stubs**: call counted, no pixels yet (Phase 2+) |

Unresolved symbols are never silent: `wglGetProcAddress` returns 0 with
`ERROR_NOT_SUPPORTED` (50) for known Phase 2+ names Phase 1/glcompat do
not register (e.g. `wglGetPixelFormatAttribivARB`,
`wglGetPixelFormatAttribfvARB`, `wglChoosePixelFormatARB/EXT`,
`wglCreatePbufferARB`, `glGenerateMipmap(EXT)`,
`glFramebufferTexture1D/3D(EXT)`, `glGetFramebufferAttachmentParameteriv(EXT)`,
`glGetRenderbufferParameteriv(EXT)` — see `UNSUPPORTED_GL_EXPORTS`; note
`crate::glcompat` may additionally register some names such as
`glGetStringi` on its supplement pass, and `wglGetProcAddress` checks
that first). A `Win32::dispatch` miss on `opengl32.dll`/`glew32.dll`
records a structured diagnostic on `win32.gl` (symbol, module, nearest
supported alternative) and returns `None`; a bogus export on a known
non-GL module such as `gdi32.dll` gives `ERROR_PROC_NOT_FOUND` (127);
an unknown module gives `ERROR_MOD_NOT_FOUND` (126).

### Guest context object

`GuestGlContext` (per `HGLRC`): handle, DC, pixel-format index,
version/profile/flags, share group, viewport, scissor box, clear
color/depth/stencil, color/depth masks, depth func, blend factors, a
generic recorded-state map, enabled-cap set, sticky GL error, bound
draw/read framebuffer + renderbuffer, texture names and bindings,
per-context FBO/renderbuffer tables, last-clear snapshot, and frame/clear
counters. `OpenGlManager` (on `Win32` as `win32.opengl`) owns all contexts,
the current pair, DC→pixel-format/window maps, the swap interval, and the
interned guest strings.

**`SwapBuffers` ends the CPU frame.** A successful swap increments
`OpenGlManager::frames_presented` and the context's counter, records
`last_swap_dc`/`last_swap_context`, and clears `cleared_since_swap`. Host
code (the core session) can poll `win32.opengl.frames_presented()` to learn
that the guest finished a frame without any host blocking call. A swap for
a DC with no live context fails with `ERROR_INVALID_HANDLE`.

### Dispatch argument encoding

Guest calls arrive as `&[u64]` (the existing `Win32::dispatch` model).
Floating-point arguments are the raw IEEE-754 bits in the low bits of the
arg slot: `f32` for `glClearColor`/`glClearDepthf`/`glLineWidth`/…,
`f64` for the legacy `glClearDepth`. Booleans are 0/1. Host-side Rust APIs
on `OpenGlManager`/`GuestGlContext` take real `f32`/`f64` values.

### Pixel formats

Exactly one format exists in Phase 1: index 1, RGBA 8/8/8/8 + depth 24 +
stencil 8, double-buffered, draw-to-window, OpenGL-supporting.
`ChoosePixelFormat` returns 1 for any non-null DC (reading — but not yet
selecting between multiple formats from — the guest template),
`SetPixelFormat` accepts only index 1, `DescribePixelFormat` writes the
36-byte `PIXELFORMATDESCRIPTOR` layout, `GetPixelFormat` returns the
format set on that DC (0 if none).

---

## Later phases (outline, not implemented here)

- **Phase 2 — GLEW + runtime resolution:** a `glew32.dll` guest module
  exposing `glewInit`/`glewIsSupported`/`glewGetErrorString` and the
  `__glew*`/`__GLEW_*` data imports as guest addresses initialised from
  `wglGetProcAddress` results; `glGetStringi`; pixel-format attrib queries.
- **Phase 3 — pixels:** texture storage/upload, draw calls, `glReadPixels`,
  FBO completeness rules, feeding the CPU rasteriser (`gfx-*`) — still no
  host GPU API.
- **Phase 4 — profile behaviour:** core-profile validation of legacy calls
  (currently recorded leniently), `glGetStringi` extension indexing.

## Verification

```sh
cargo fmt
cargo test -p nexarch-windows
cargo test --workspace
```

Phase 1 tests (`crates/windows/tests/opengl_phase1.rs`) drive the PE-style
path: register → `GetDC` → `ChoosePixelFormat`/`SetPixelFormat` →
`wglCreateContext` → `wglMakeCurrent` → `glViewport`/`glClearColor`/
`glClear` → `SwapBuffers` (ends the CPU frame) → detach →
`wglDeleteContext`, plus attrib/context-sharing, FBO state,
`wglGetProcAddress`, and the precise unresolved-symbol errors above.
