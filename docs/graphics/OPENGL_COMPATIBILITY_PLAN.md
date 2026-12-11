# Plan: implement the target game's own OpenGL path on a CPU-only renderer

## Decision

NexArch is **not** implementing OpenGL as a GPU backend. We are implementing a **guest OpenGL compatibility surface** (`opengl32.dll`, WGL, `wglGetProcAddress`, GLSL, and Cocos2d-x expectations) and lowering every supported call to the existing CPU renderer (`nexarch-graphics` + `gfx-*`).

CPU-only constraints remain authoritative: no Vulkan, no OpenGL ES backend, no GPU, Android compositor is only the final display sink. The guest may use OpenGL; NexArch itself must not render through OpenGL.

## Scope

Target first game: `6th Month for You and Me [Final]/Game.exe` (Pixel Game Maker MV / Cocos2d-x style, PE32 Windows x86), with bundled `libcocos2d.dll`, `glew32.dll`, `opengl32` imports, `libvlc`, `mozjs-33`, `OpenAL`, etc. This plan covers only `opengl32.dll`, WGL, GLSL and `libcocos2d` rendering; `libvlc`/`mozjs` are tracked separately.

## Phase 0 — Target API triage (no code)

- Dump `Game.exe` and `libcocos2d.dll` PE imports/exports; record required `opengl32.dll`, `glew32.dll`, `wgl*`, `gl*` symbols.
- Capture `glGetString(GL_VERSION/GL_SHADING_LANGUAGE_VERSION/GL_EXTENSIONS)`, `glGetIntegerv`, `wglGetExtensionsStringARB`, `wglGetProcAddress` requests at runtime.
- Enumerate `libcocos2d` shader names and required uniforms/attributes.
- Produce an API matrix: supported / shimmed / unsupported, with diagnostics.
- **Gate:** zero silent stubs; every unresolved symbol is either implemented, shimmed, or returns a precise `NexError`/GL error.

## Phase 1 — `opengl32.dll` / WGL compatibility module

- Add `nexarch-windows` native module `opengl32.dll` registered with the loader; do not load a host OpenGL DLL.
- Implement `wglCreateContext`, `wglCreateContextAttribsARB`, `wglDeleteContext`, `wglMakeCurrent`, `wglGetCurrentContext`, `wglGetCurrentDC`, `wglShareLists`, `wglGetProcAddress`, `wglSwapBuffers`, `wglSwapIntervalEXT`, `wglGetExtensionsStringARB/EXT`, `SwapBuffers`, `ChoosePixelFormat`, `SetPixelFormat`, `DescribePixelFormat`, `GetPixelFormat`.
- Guest context object: state, current FBO, viewport, scissor, clear color/depth/stencil, matrices, bound objects, error stack, pixel format, share group.
- `wglGetProcAddress` returns tagged guest thunks resolvable by `Win32::dispatch`.
- `SwapBuffers` ends the current CPU frame and posts to `Surface`; no GPU.
- **Gate:** a minimal Win32 PE can create context, clear, draw one triangle, swap, destroy.

## Phase 2 — Core GL state and object model

- `GLenum`, `GLboolean`, `GLuint`, `GLsizei`, `GLint`, `GLfloat`, `GLdouble`, `GLsizeiptr`, `GLintptr`; `GL_TRUE/FALSE`.
- `glGetError`, `glGetString`, `glGetIntegerv`, `glGetFloatv`, `glGetDoublev`, `glGetBooleanv`, `glGetStringi`, `glIsEnabled`.
- Names/objects: `glGen*`, `glDelete*`, `glBind*`, `glIs*`, `glObjectLabel` (no-op trace), `glGenTextures`, `glGenBuffers`, `glGenVertexArrays`, `glGenFramebuffers`, `glGenRenderbuffers`, `glGenSamplers`, `glGenProgramPipelines`.
- Enable/disable state: `GL_DEPTH_TEST`, `GL_BLEND`, `GL_SCISSOR_TEST`, `GL_CULL_FACE`, `GL_STENCIL_TEST`, `GL_TEXTURE_2D`, `GL_ALPHA_TEST`, `GL_DITHER`, `GL_MULTISAMPLE`, `GL_SAMPLE_ALPHA_TO_COVERAGE`, `GL_FRAMEBUFFER_SRGB`.
- Blend func/equation, depth func/mask, stencil func/op, cull face, front face, polygon mode, scissor, line width, point size, color mask.
- `glClear`, `glClearColor`, `glClearDepth`, `glClearStencil`, `glClearDepthf`.
- `glViewport`, `glDepthRange`, `glDepthRangef`, `glPixelStorei`, `glReadPixels`, `glReadBuffer`, `glDrawBuffer`, `glFlush`, `glFinish`.
- **Gate:** state snapshot tests; no panic on bad enum/name/pointer.

## Phase 3 — Fixed-function compatibility (Cocos2d-x fallback)

- `glBegin`, `glEnd`, `glVertex2/3/4`, `glColor3/4`, `glTexCoord1/2/3/4`, `glNormal`, `glMultiTexCoord`.
- Matrix stack: `glMatrixMode`, `glLoadIdentity`, `glLoadMatrixf/d`, `glMultMatrix`, `glPushMatrix`, `glPopMatrix`, `glOrtho`, `glFrustum`, `glPerspective`, `glTranslatef/d`, `glRotatef/d`, `glScalef/d`, `glViewport`.
- `glColorMaterial`, `glLight*`, `glMaterial`, `glShadeModel`, `glTexEnv`, `glTexEnvi`, `glTexGen`, `glFog`, `glAlphaFunc`.
- Map `GL_MODELVIEW`, `GL_PROJECTION`, `GL_TEXTURE`, `GL_COLOR`, `GL_DEPTH`, `GL_STENCIL` as appropriate.
- **Gate:** Cocos2d-x 2.x / OpenGL 2.1 fixed pipeline scenes render on CPU; unsupported modes error precisely.

## Phase 4 — Buffers, VAOs and vertex formats

- `glBindVertexArray`, `glGenVertexArrays`, `glDeleteVertexArrays`.
- `glBindBuffer`, `glBufferData`, `glBufferSubData`, `glCopyBufferSubData`, `glMapBuffer`, `glMapBufferRange`, `glUnmapBuffer`, `glFlushMappedBufferRange`, `glGetBufferSubData`, `glBindBufferBase`, `glBindBufferRange`.
- `glVertexAttribPointer`, `glVertexAttribIPointer`, `glVertexAttribDivisor`, `glEnableVertexAttribArray`, `glDisableVertexAttribArray`, `glVertexAttrib*`, `glGetAttribLocation`, `glBindAttribLocation`.
- `glBindVertexBuffer`, `glVertexAttribFormat`, `glVertexAttribBinding`.
- Vertex formats: `GL_FLOAT`, `GL_HALF_FLOAT`, `GL_INT`, `GL_UNSIGNED_INT`, `GL_SHORT`, `GL_UNSIGNED_SHORT`, `GL_BYTE`, `GL_UNSIGNED_BYTE`, `GL_UNSIGNED_INT_2_10_10_10_REV`, `GL_UNSIGNED_INT_10F_11F_11F_REV`, normalized flag.
- Convert to `gfx_3d::Vertex` / `gfx_raster::Vtx`; preserve stride/offset; bounds-check all guest memory.
- **Gate:** one buffered + one immediate + one instanced triangle render identically on CPU.

## Phase 5 — Textures and samplers

- `glTexImage1D/2D/3D`, `glTexSubImage*`, `glCopyTexImage*`, `glCopyTexSubImage*`, `glCompressedTexImage*`, `glCompressedTexSubImage*`, `glTexStorage1D/2D/3D`, `glTexImage2DMultisample`.
- `glBindTexture`, `glActiveTexture`, `glTexParameteri/f`, `glTexParameteriv`, `glGetTexParameter*`, `glGenerateMipmap`, `glTexImage2D` mip levels, `glPixelStorei`.
- `glGenSamplers`, `glBindSampler`, `glSamplerParameter*`.
- `glBindImageTexture` initially explicit unsupported unless a software path is added.
- Formats: `GL_RGBA8`, `GL_RGBA`, `GL_RGB8`, `GL_RGB`, `GL_RGBA4`, `GL_RGB565`, `GL_RGB5_A1`, `GL_LUMINANCE`, `GL_LUMINANCE_ALPHA`, `GL_ALPHA`, `GL_RED`, `GL_RG`, `GL_DEPTH_COMPONENT*`, `GL_DEPTH24_STENCIL8`, `GL_COMPRESSED_RGBA_S3TC_DXT1/3/5`, `GL_ETC1_RGB8_OES`, `GL_COMPRESSED_RGBA8_ETC2_EAC`, `GL_COMPRESSED_RGBA_ASTC_*` as capability-gated.
- Sampler: `GL_NEAREST`, `GL_LINEAR`, `GL_NEAREST_MIPMAP_NEAREST`, `GL_LINEAR_MIPMAP_NEAREST`, `GL_NEAREST_MIPMAP_LINEAR`, `GL_LINEAR_MIPMAP_LINEAR`, `GL_CLAMP`, `GL_CLAMP_TO_EDGE`, `GL_REPEAT`, `GL_MIRRORED_REPEAT`, `GL_TEXTURE_MIN/MAG_FILTER`, `GL_TEXTURE_WRAP_S/T/R`, `GL_TEXTURE_MAX_LEVEL`, `GL_TEXTURE_LOD_BIAS`.
- CPU texture processing reuses `gfx-tex`; unsupported compressed formats reject, never silently black.
- **Gate:** textured triangle golden image; mip/minfilter behavior tested.

## Phase 6 — Shader and GLSL compatibility

- `glCreateShader`, `glShaderSource`, `glCompileShader`, `glGetShaderiv`, `glGetShaderInfoLog`, `glDeleteShader`, `glIsShader`.
- `glCreateProgram`, `glAttachShader`, `glDetachShader`, `glLinkProgram`, `glValidateProgram`, `glUseProgram`, `glGetProgramiv`, `glGetProgramInfoLog`, `glGetActiveUniform`, `glGetActiveAttrib`, `glDeleteProgram`.
- `glGetUniformLocation`, `glUniform1i/f`, `glUniform2/3/4`, `glUniformMatrix2/3/4`, `glUniformMatrix2x3`, etc.; `glGetUniform*`.
- `glUniformBlockBinding`, `glGetUniformBlockIndex`, UBO binding; initially subset.
- **GLSL subset:** `#version 100/110/120/130/140/150/300 es`, `attribute`, `varying`, `in/out`, `uniform`, `sampler2D`, `texture2D`, `texture`, `mix`, `dot`, `normalize`, `clamp`, `smoothstep`, `step`, `pow`, `exp`, `log`, `sqrt`, `abs`, `min`, `max`, `fract`, `floor`, `ceil`, `mod`, `reflect`, `dFdx/dFdy` initially unsupported, `gl_FragColor`, `gl_FragCoord`, `gl_Position`, `gl_PointCoord`, `gl_FrontFacing`, precision qualifiers.
- Lower simple shaders to `gfx_shade::Variant`/`MaterialKey`; for anything outside subset, implement a software shader interpreter OR reject with precise diagnostics. No silent wrong rendering.
- **Cocos2d-x shaders:** `ccPositionTextureColor`, `ccPositionTexture`, `ccPositionColor`, `ccPositionColorFrag`, `ccPositionTextureA8Color`, `ccPositionTextureColorAlphaTest`, `ccPositionTexture_uColor`, `ccPositionTextureGray`, `ccPositionTextureGrayAlpha`, `ccPositionTextureColorNoMVP`, `ccShader_PositionTexture`, `CC_MVPMatrix`, `u_texture`, `u_texSize`, `u_color`, `u_opacity`, `u_ambientColor`, `u_diffuseColor`, `u_specularColor`, `u_lightColor`.
- **Gate:** built-in Cocos shaders render; unknown GLSL produces actionable error; no GPU shader compiler.

## Phase 7 — Framebuffers, renderbuffers and render targets

- `glGenFramebuffers`, `glBindFramebuffer`, `glDeleteFramebuffers`, `glCheckFramebufferStatus`, `glFramebufferTexture1D/2D/3D`, `glFramebufferTexture`, `glFramebufferRenderbuffer`, `glDrawBuffers`, `glDrawBuffer`, `glReadBuffer`, `glBlitFramebuffer`.
- `glGenRenderbuffers`, `glRenderbufferStorage`, `glRenderbufferStorageMultisample`, `glBindRenderbuffer`.
- Render targets reuse CPU framebuffers; depth/stencil implemented where `gfx-raster` supports; `glCopyTex*` reads CPU targets.
- **Gate:** render-to-texture then composite; FBO completeness errors are correct.

## Phase 8 — Drawing

- `glDrawArrays`, `glDrawElements`, `glDrawRangeElements`, `glDrawArraysInstanced`, `glDrawElementsInstanced`, `glMultiDrawArrays`, `glMultiDrawElements`, `glDrawElementsBaseVertex`, `glDrawElementsInstancedBaseVertex`.
- Modes `GL_POINTS`, `GL_LINES`, `GL_LINE_STRIP`, `GL_LINE_LOOP`, `GL_TRIANGLES`, `GL_TRIANGLE_STRIP`, `GL_TRIANGLE_FAN`, `GL_LINES_ADJACENCY`, `GL_TRIANGLES_ADJACENCY`; last two initially unsupported precisely.
- Index types `GL_UNSIGNED_BYTE`, `GL_UNSIGNED_SHORT`, `GL_UNSIGNED_INT`.
- Lower to `D3DCommand::DrawTriangles` / `gfx_3d::Scene`; preserve order, blend, depth, scissor.
- **Gate:** indexed/non-indexed/instanced draws golden-tested; no GPU.

## Phase 9 — `libcocos2d` integration

- Load game's `libcocos2d.dll` if present; provide `opengl32.dll`, `glew32.dll`, `opengl32` thunks; `wglGetProcAddress` resolution.
- Do not reimplement `libcocos2d` unless it cannot run; first satisfy its OpenGL calls.
- Cocos2d-x renderer state (`ccGL*`, `glActiveTexture`, `glBindTexture`, `glEnableVertexAttribArray`, `glVertexAttribPointer`, `glDrawElements`, `glBlendFunc`, `glBlendFuncSeparate`, `glDepthMask`, `glScissor`, `glViewport`, `glUseProgram`, `glUniform*`).
- `libcocos2d` audio uses `OpenAL32.dll`; JS uses `mozjs-33.dll`; media uses `libvlc*.dll` — track separate compatibility lists, not this plan's core.
- **Gate:** actual `Game.exe` reaches a Cocos title scene, no `UnresolvedImport("opengl32.dll!*")`, no `wglGetProcAddress` unsupported for required symbols, frames render on CPU.

## Phase 10 — Errors, diagnostics, tests

- `glGetError`, `glGetString`, `glGetShaderInfoLog`, `glGetProgramInfoLog`; structured `NexError::Unsupported` with symbol, enum, address, nearest supported alternative.
- No `unwrap` on guest bytes; bounds-check strings, buffers, texture sizes, shader lengths; cap shader size, texture dimensions, descriptor count, trace length.
- Fuzz `glShaderSource`, GLSL tokenizer, `wglGetProcAddress`, `gl*` pointers; malformed PE + OpenGL imports tests.
- Golden framebuffer hashes; state-differential tests; interpreter/GL vs CPU-renderer comparison.
- **CI:** `cargo test --workspace`, no APK locally; Android artifacts in CI only.

## Order

1. Phase 0 API triage on `Game.exe` + `libcocos2d.dll`.
2. Phase 1 WGL/`opengl32` skeleton + native module registration.
3. Phase 2 state/objects/errors.
4. Phase 4/5 buffers/textures + Phase 3 fixed-function.
5. Phase 6 GLSL + Cocos shaders.
6. Phase 8 draws + Phase 7 FBO.
7. Phase 9 actual `libcocos2d` smoke.
8. Phase 10 diagnostics/fuzz/golden.
9. Only then attempt the Pixel Game Maker MV `Game.exe` smoke test; track `libvlc`/`mozjs`/`OpenAL` gaps separately.

## Exit gate

A synthetic PE32 + minimal Cocos2d-x scene and then `Game.exe` can, without a Windows VM and without GPU/OpenGL rendering backend:

- create/share/destroy a WGL context;
- bind a `libcocos2d` renderer;
- compile its required shaders or reject with precise diagnostics;
- upload textures/buffers;
- issue `glDrawElements`;
- render to CPU framebuffer;
- `SwapBuffers` to Android `Surface`;
- produce a correct golden frame and actionable unsupported-API list.

---

## Phase 0/1 implementation results (2026-12-06)

**Phase 0 gate met.** `Game.exe` (8,658,432 B, PE32 i386, ImageBase
`0x00400000`, 22 import DLLs) and `libcocos2d.dll`
(9,413,632 B, PE32 i386 DLL, ImageBase `0x10000000`, 30 import DLLs) were
dumped with `objdump -p` (+ `strings` for runtime names). Findings, with
the full symbol-by-symbol matrix in
`NexArch/cpu/docs/graphics/OPENGL_COMPATIBILITY_PLAN.md` and mirrored as
code constants (`OPENGL32_EXPORT_MATRIX`, `UNSUPPORTED_GL_EXPORTS` in
`crates/windows/src/opengl.rs`):

- Direct `OPENGL32.dll` imports: Game.exe 39 (all `gl*`, **zero `wgl*`**),
  libcocos2d 37 (36 `gl*` + `wglGetProcAddress`) — 46-symbol union.
- `glew32.dll` imports are `__glew*` data pointers (Game 89, cocos 79)
  plus `glewInit`/`glewIsSupported`/`glewGetErrorString` in cocos;
  `glew32.dll` itself imports only `wglGetCurrentDC`, `wglGetProcAddress`,
  `glGetString` from OPENGL32.
- Cocos runtime-resolved (string) WGL names: `wglCreateContext`,
  `wglCreateContextAttribsARB`, `wglDeleteContext`, `wglGetCurrentDC`,
  `wglGetExtensionsStringARB/EXT`, `wglGetPixelFormatAttribivARB`,
  `wglMakeCurrent`, `wglShareLists`, `wglSwapIntervalEXT`.
- Pixel formats + presenting are **GDI32** in this title
  (`ChoosePixelFormat`, `SetPixelFormat`, `DescribePixelFormat`,
  `SwapBuffers`; `GetPixelFormat` not imported, implemented anyway);
  `GetDC`/`ReleaseDC` are USER32. Cocos shader strings include
  `ccPositionTextureColor(_vert/_frag/_noMVP)`, `…AlphaTest`, `…A8Color`,
  `…_GrayScale`, `…_uColor`, `ccShader_LayerRadialGradient_frag`, ETC1
  variants, uniform `CC_MVPMatrix`.

**Phase 1 gate met at the dispatch level** (draw-one-triangle pixel work
is Phases 3/4/8, already in flight in `GlTranslator`/`glcompat`):
`crates/windows/src/opengl.rs` now contains both the Phase 3/8
`GlTranslator` and the Phase 1 native-module surface:
`OpenGlManager`/`GuestGlContext` (state, FBOs, viewport/scissor,
clear color/depth/stencil, per-mode matrices, bound objects, sticky
error, pixel format, share group), `opengl32.dll` registered via
`Win32::register_native_module` in `Win32::new()` (fixed base
`0x7005_0000`; `gdi32.dll` `0x7006_0000` canonical pixel-format/same-five
aliases also on opengl32; `GetDC`/`ReleaseDC` on user32), full WGL list
from the Phase 1 bullet, `wglGetProcAddress` returning registered thunk
addresses (registering on demand, callable via `call_address`), and
`SwapBuffers` ending the CPU frame (`frames_presented` counters +
`cleared_since_swap`). The Phase 9/10 glue in `crate::glcompat` owns
`glew32` registration, Cocos dispatch and structured diagnostics: GL dispatch
misses record a `StructuredDiagnostic` on `win32.gl` and return `None`
with a precise `GetLastError` (opengl32/glew32 via the diagnostic hook,
gdi32 bogus exports `ERROR_PROC_NOT_FOUND`, unknown modules
`ERROR_MOD_NOT_FOUND`); `wglGetProcAddress` returns 0 +
`ERROR_NOT_SUPPORTED` for known Phase 2+ names not registered by either
module. No `nexarch-core` change was needed: `Win32::new()` registers
everything, so loader import resolution finds `OPENGL32.dll` directly.

Tests: `crates/windows/tests/opengl_phase1.rs` (PE-style
create/clear/swap/destroy, attribs+share+`wglGetProcAddress`, FBO/texture
state, precise unresolved errors) plus Phase 1 unit tests in
`opengl.rs` (matrix consistency, pixel-format round-trip, attrib parsing,
context lifecycle/swap counter).
