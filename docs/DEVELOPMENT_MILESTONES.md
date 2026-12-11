# NexArch Detailed Development Milestones

This roadmap turns the current host-tested backend into an Android-capable
Windows compatibility system. It is sequential: each milestone produces a
usable increment and a measurable gate before the next begins.

## Baseline and Current Gaps

The workspace currently has 341 passing host tests covering:

- x86/x86-64 decoding, register state, flags, and the IR executor;
- PE32/PE32+ parsing, mapping, imports, exports, relocations, and TLS;
- Windows virtual memory, heaps, handles, threads, synchronization, SEH, paths,
  and a limited Win32 API surface;
- D3D command translation, a minimal DXBC translator, textures, framebuffers,
  and the existing CPU renderer;
- audio mixing, input state, compatibility profiles, logging, JNI lifecycle,
  and session orchestration.

That baseline is not yet evidence that retail Windows games run. The main gaps
are:

1. **Execution depth:** the current path is an IR interpreter, not native
   AArch64 emission. Several instruction families, ABI details, exception
   paths, and thread interactions still need broader coverage.
2. **Windows depth:** the API surface is narrow, file and registry access are
   not yet a complete sandboxed runtime, and the Windows memory manager and CPU
   memory view are separate representations.
3. **Graphics depth:** D3D support is primarily a translated command subset,
   not a complete stateful device model. Shader and resource coverage is
   intentionally limited.
4. **Product depth:** Android artifacts, physical-device validation, user
   controls, compatibility reporting, soak testing, and release automation are
   incomplete.
5. **Evidence depth:** there is not yet a large conformance corpus, differential
   execution testing, deterministic replay, or measured compatibility database.

## Constraints That Apply to Every Milestone

- NexArch is a translation and compatibility layer, not a Windows VM.
- Guest x86/x86-64 instructions are never executed directly on ARM64.
- Rendering remains CPU-only. Vulkan, OpenGL ES, and GPU backends are out of
  scope; Android compositing is only the final display sink.
- The existing `gfx-*` renderer contracts remain authoritative. Compatibility
  work should reuse `gfx_core`, `gfx_3d`, `gfx_engine`, and related types rather
  than fork the renderer.
- Runtime data must not cause panics. Bounds checks, resource limits, and clear
  `NexError` results are required at guest and file-format boundaries.
- Host tests and integration tests must continue to run without an APK build.
  Android artifacts are built in CI.
- Every milestone must preserve the passing workspace test suite and add tests
  for the new behavior.

## Cross-Cutting Additions

These items begin in Milestone 1 and continue through all later milestones.

### Conformance and Regression Corpus

- Add small, deterministic PE32 and PE32+ fixtures for CPU, loader, Windows,
  and graphics behavior.
- Store expected register state, memory state, API results, and framebuffer
  hashes alongside each fixture.
- Add a corpus runner that can execute one case, a directory, or a tagged
  subset such as `cpu`, `loader`, `seh`, `d3d9`, or `android-smoke`.
- Record the NexArch revision and toolchain used to generate expected results.

### Deterministic Replay

- Add a trace format for executed blocks, API calls, input events, and graphics
  commands.
- Add replay support for host tests so a failing guest scenario can be reproduced
  without manually repeating UI actions.
- Keep tracing bounded and optional; it must not become a permanent frame-path
  allocation cost.

### Diagnostics and Capability Reporting

- Add structured diagnostics for unsupported instructions, APIs, shader
  opcodes, formats, and loader features.
- Report the guest address, module, symbol, and nearest supported alternative
  where available.
- Add a machine-readable capability report for CPU, Windows, D3D, audio, input,
  and renderer limits.
- Ensure reports do not include guest file contents, credentials, or unrelated
  host paths.

### Resource and Safety Checks

- Add explicit limits for instruction budget, allocation size, descriptor count,
  shader size, texture dimensions, trace length, and compatibility-report size.
- Add fuzz targets for the decoder, PE parser, DXBC parser, and command
  translators.
- Add sanitizer or allocation-instrumented host runs where the toolchain permits.
- Add sandbox tests proving guest file access cannot escape configured roots.

### Performance Evidence

- Add host benchmarks for decode, execute, compile, load, API dispatch, and
  graphics translation.
- Add counters for translation-cache hits, interpreter fallbacks, API calls,
  allocations, and texture uploads.
- Record results in a stable JSON schema so later milestones can compare runs.

---

# Milestone 1 — Complete Native Execution

**Outcome:** NexArch can execute a substantially broader set of real x86/x86-64
programs with correct architectural state, supported by native AArch64 blocks
and a safe interpreter fallback.

## 1.1 Current Limitation

The executor and IR recompiler pass their current tests, but they do not yet
provide the instruction coverage, ABI completeness, native code generation, or
conformance evidence required for nontrivial Windows executables.

## 1.2 Development Work Packages

### WP1.1 — Instruction and Flag Conformance

**Changes**

- Audit the decoder and executor against the integer, control-flow, string,
  system, and common SIMD instructions emitted by supported compilers.
- Add missing opcode families in small, testable groups rather than one large
  patch.
- Verify flag behavior for CF, PF, AF, ZF, SF, OF, and DF across widths 8, 16, 32,
  and 64 bits.
- Verify count masking, sign extension, zero extension, wrapping arithmetic,
  partial-register writes, and high-byte register rules.
- Add malformed and truncated encoding tests, including maximum-length
  instructions and excessive prefixes.
- Make unknown instructions preserve enough state for the interpreter fallback
  to continue from the same guest address.

**Additions**

- A table-driven instruction conformance suite.
- Differential tests comparing interpreter and IR results for the same input
  state.
- A decoder coverage report showing supported, unknown, and malformed opcode
  groups.

**Primary crates:** `nexarch-cpu`, `nexarch-common`.

### WP1.2 — ABI and Control-Flow Correctness

**Changes**

- Implement and test x86 and x64 calling conventions, including stack alignment,
  argument registers, caller/callee-saved registers, return values, and stack
  cleanup.
- Connect `call`, `ret`, indirect calls, tail-call-like sequences, and branch
  targets to correct translation-cache behavior.
- Ensure guest thread entry and exit restore the expected Windows thread state.
- Connect SEH and TLS callbacks to real guest control flow rather than only
  testing them as isolated data structures.
- Define behavior for stack faults, invalid branch targets, and exceptions raised
  inside API callbacks.

**Additions**

- ABI fixtures generated from small C/C++ programs for both x86 and x64.
- Tests for nested calls, callbacks, stack probes, `alloca`-style stack changes,
  and exception unwinding.
- A documented ABI state checklist used by native-block and interpreter paths.

**Primary crates:** `nexarch-cpu`, `nexarch-windows`, `nexarch-loader`.

### WP1.3 — Translation Cache and Self-Modifying Code

**Changes**

- Invalidate every cached block overlapping a guest write, not only a block whose
  key starts at the written address.
- Handle writes that cross block, page, and section boundaries.
- Ensure code-page protection changes invalidate affected translations.
- Make cache insertion, replacement, epoch advancement, and LRU behavior
  deterministic under test.
- Prevent unbounded growth from unique guest addresses and repeated epochs.

**Additions**

- Overlap-invalidation tests for writes at the start, middle, and end of blocks.
- Cache stress tests with repeated modify/execute cycles.
- Cache statistics exposed through session diagnostics.

**Primary crates:** `nexarch-cpu`, `nexarch-core`.

### WP1.4 — AArch64 IR Backend

**Changes**

- Define a native-code abstraction that owns executable guest memory, relocation
  information, and lifetime rules.
- Implement AArch64 lowering for integer arithmetic, comparisons, moves,
  memory operands, branches, calls, returns, and stack operations.
- Add a hybrid dispatcher that executes native blocks when supported and falls
  back to the interpreter otherwise.
- Keep register allocation explicit and conservative before introducing more
  aggressive optimization.
- Ensure native and interpreter paths produce identical registers, flags, memory,
  and API-visible state.
- Add safe invalidation and lifetime management for generated code.

**Additions**

- `aarch64` emitter module with typed instruction operands.
- Native block metadata containing supported IR range, entry state, and external
  references.
- Hybrid execution metrics: native blocks, fallback blocks, emitted bytes, and
  invalidation count.
- Host-side AArch64 execution tests on the existing ARM64 host, plus structural
  tests that can run on non-ARM64 CI workers.

**Primary crates:** `nexarch-cpu`, `nexarch-common`.

### WP1.5 — Guest Threads and Execution State

**Changes**

- Give each guest thread an independent register file, stack, TLS view, and
  execution budget.
- Make context switching preserve all architectural state.
- Connect Windows thread creation, waits, termination, and suspension to the CPU
  scheduler.
- Define how API calls block or yield a guest thread without blocking the host
  renderer thread unnecessarily.

**Additions**

- A guest-thread execution context type.
- Deterministic scheduler tests with two or more guest threads.
- Tests for thread-local storage isolation and callback re-entry.

**Primary crates:** `nexarch-cpu`, `nexarch-windows`, `nexarch-core`.

## 1.3 Tests and Validation

- Run all existing workspace tests.
- Add decoder fuzzing with arbitrary bytes and maximum-length inputs.
- Add differential interpreter-versus-IR and interpreter-versus-native tests.
- Add PE fixtures that exercise calls, loops, stack frames, TLS, SEH, and threads.
- Add repeated self-modifying-code tests under cache pressure.
- Add benchmark comparisons for interpreter, IR, and hybrid execution.

## 1.4 Deliverables

- Expanded instruction and flag conformance suite.
- Correct x86/x64 ABI fixtures.
- Overlap-aware translation-cache invalidation.
- Native AArch64 emitter for the first supported IR subset.
- Hybrid native/interpreter execution policy.
- Guest-thread execution contexts.
- Execution capability and performance reports.

## 1.5 Exit Gate

A synthetic PE32+ program using stack frames, loops, external calls, TLS, SEH,
and at least two guest threads produces identical architectural state through:

1. the interpreter path;
2. the IR path;
3. the hybrid native path.

Unsupported instructions fall back safely, cache invalidation is correct, and no
guest thread can read or modify another thread's register or TLS state.

## 1.6 Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Native emitter bugs create subtle state corruption | High | Differential tests and conservative register allocation |
| Instruction scope grows without bound | Schedule | Prioritize compiler-emitted subsets and capability reporting |
| Cache invalidation becomes expensive | Performance | Measure overlap frequency and batch invalidations |
| Guest threading complicates API re-entry | Correctness | Introduce explicit execution contexts before expanding APIs |

---

# Milestone 2 — Windows Runtime and Loader Depth

**Outcome:** ordinary Windows applications and game launchers can load and use a
broader, sandboxed Windows runtime with predictable files, threads, processes,
and synchronization behavior.

## 2.1 Current Limitation

The current Windows layer has useful primitives, but API coverage is narrow,
loader behavior is incomplete for complex dependency graphs, and the Windows
memory manager is not yet the single source of truth for CPU-visible memory.

## 2.2 Development Work Packages

### WP2.1 — Unified Guest Memory

**Changes**

- Make `WindowsMemory` the authoritative committed-page and protection model.
- Replace the CPU session's copied linear image snapshot with a view over the
  same mapped regions.
- Ensure loader writes, CPU writes, API writes, and protection changes are
  immediately visible through every guest memory interface.
- Preserve page-granular commit, reserve, decommit, protect, and free semantics.
- Add guard-page and stack-overflow behavior for guest thread stacks.

**Additions**

- A shared guest-memory adapter implementing `GuestMemory` over Windows regions.
- Cross-interface memory tests that write through one API and read through
  another.
- Memory-map diagnostics showing reserved, committed, and protected ranges.

**Primary crates:** `nexarch-windows`, `nexarch-core`, `nexarch-loader`.

### WP2.2 — Loader and Dependency Graph

**Changes**

- Complete import parsing for standard, delay-load, bound, and ordinal imports.
- Follow forwarder chains with cycle detection and a strict hop limit.
- Ensure overrides are registered under the requested module name, not only the
  host filename.
- Handle relocation and section-alignment edge cases from real toolchains.
- Validate resources, exception directories, debug directories, and import
  tables without trusting guest counts.
- Make module load order and failure cleanup deterministic.

**Additions**

- Dependency-graph reporting for loaded modules, unresolved symbols, and
  forwarder paths.
- Loader fixtures for nested dependencies, circular imports, missing DLLs,
  missing symbols, and relocated images.
- Module identity tests for case-insensitive names and overrides.

**Primary crates:** `nexarch-loader`, `nexarch-windows`.

### WP2.3 — Sandboxed File and Registry Runtime

**Changes**

- Add a Windows-style path layer that resolves drive letters, UNC-style paths,
  relative paths, and `..` without allowing sandbox escape.
- Implement file create/open/read/write/seek/close, attributes, and basic share
  semantics.
- Map Windows paths to Android-accessible roots such as app storage, external
  storage, or a user-selected document tree.
- Add registry APIs backed by a sandboxed key-value store with deterministic
  persistence.
- Define behavior for denied paths, read-only media, missing files, disk-full,
  and invalid handles.

**Additions**

- `files` module for handles, cursors, share modes, and path translation.
- `registry` module for keys, values, types, and persistence.
- Sandbox policy configuration with explicit allowed roots.
- File and registry integration tests using temporary host directories.
- Android Storage Access Framework adapter where user-selected locations are
  required.

**Primary crates:** `nexarch-windows`, `nexarch-android-bridge`.

### WP2.4 — Process, Thread, and Synchronization Runtime

**Changes**

- Complete thread creation, parameters, exit codes, handles, termination,
  suspension, resumption, and wait behavior.
- Implement TLS allocation, indexing, access, and destruction callbacks.
- Expand synchronization to waits across multiple handles, timeouts, abandoned
  mutexes, semaphore limits, and event semantics.
- Connect process environment, current directory, command line, module list, and
  exit-code propagation.
- Define host-thread scheduling so guest waits do not deadlock the render loop.

**Additions**

- Wait-chain diagnostics for blocked guest threads.
- Thread and synchronization stress tests.
- Process fixtures for child-like worker modules, environment inheritance, and
  clean shutdown.
- API tracing for thread and wait transitions.

**Primary crates:** `nexarch-windows`, `nexarch-core`, `nexarch-cpu`.

### WP2.5 — API Coverage and Error Semantics

**Changes**

- Organize API implementations by family rather than one large dispatch match.
- Standardize ANSI/Unicode conversion, pointer validation, handle validation,
  and `GetLastError` behavior.
- Add API capability tables so unsupported calls fail with a precise diagnostic.
- Cover common process, file, library, memory, thread, synchronization, time,
  locale, and error APIs required by the target fixtures.
- Keep native callback addresses tagged and non-executable unless a real guest
  thunk is installed.

**Additions**

- API family modules: `process`, `files`, `registry`, `library`, `memory`,
  `threading`, `sync`, `time`, and `string`.
- Per-API argument and result tests.
- A generated API coverage report grouped by module and family.

**Primary crates:** `nexarch-windows`, `nexarch-loader`.

## 2.3 Tests and Validation

- Run all existing workspace tests.
- Add file and registry sandbox escape tests.
- Add dependency-graph fixtures for imports, exports, forwarders, and overrides.
- Add multi-threaded wait, timeout, abandonment, and termination tests.
- Add tests proving Windows memory and CPU memory observe the same bytes.
- Add malformed PE fuzz cases with allocation and count limits.
- Add a small console-program fixture that reads a file, creates a thread, waits
  for it, writes output, and exits with a defined code.

## 2.4 Deliverables

- Unified guest memory model.
- Expanded loader and dependency diagnostics.
- Sandboxed file and registry subsystems.
- Process, thread, TLS, and synchronization runtime.
- Structured Win32 API families with consistent error semantics.
- API and loader capability reports.

## 2.5 Exit Gate

A small Windows console application and a synthetic multi-threaded DLL host can:

- load from a sandboxed path;
- resolve nested imports and forwarders;
- read and write files inside allowed roots;
- create and synchronize guest threads;
- access isolated TLS data;
- exit cleanly with the expected code.

Attempts to access paths outside the sandbox fail with a clear Windows-style
error and cannot read or modify host files.

## 2.6 Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| File path translation permits sandbox escape | Security | Canonicalize paths and test traversal, symlinks, and drive prefixes |
| Guest waits deadlock host execution | Availability | Explicit scheduler and wait-chain diagnostics |
| API surface expands faster than validation | Correctness | Add APIs with fixtures and capability entries in the same change |
| Unified memory changes performance | Performance | Benchmark region traversal and avoid byte-at-a-time overhead |

---

# Milestone 3 — D3D Compatibility and Renderer Integration

**Outcome:** NexArch can run stateful D3D9/D3D10/D3D11/D3D12 subsets with correct
resource and render-state behavior while keeping the existing CPU renderer.

## 3.1 Current Limitation

The graphics layer translates individual commands and a small DXBC subset. It
does not yet model a complete D3D device, resource lifecycle, state transitions,
or broad shader behavior.

## 3.2 Development Work Packages

### WP3.1 — Stateful D3D Device Model

**Changes**

- Introduce explicit device state for viewport, scissor, blend, depth, rasterizer,
  sampler, shader, vertex layout, index buffer, vertex buffers, render targets,
  and depth-stencil targets.
- Track dirty state and emit only the renderer changes required by a draw.
- Preserve command order across clears, state changes, resource updates, and
  draws.
- Define API-version differences instead of forcing all D3D generations through
  one incompatible model.
- Validate state combinations and reject unsupported combinations clearly.

**Additions**

- `device_state` module with typed state objects.
- State snapshot and diff utilities for tests and diagnostics.
- D3D version capability tables.
- State-transition tests for each supported render-state family.

**Primary crates:** `nexarch-graphics`, `nexarch-common`.

### WP3.2 — Buffers and Resources

**Changes**

- Implement vertex, index, constant, and staging buffer semantics.
- Add update, copy, map/unmap, and lifetime behavior for the supported subset.
- Connect buffer contents to `gfx_3d::Mesh` and renderer resource ownership.
- Implement texture creation, upload, mip selection, sampler state, and destroy.
- Add render-target and depth-stencil resources with resize and transition rules.
- Prevent stale or recycled handles from aliasing live resources.

**Additions**

- Resource handle metadata containing type, size, format, and generation.
- Resource lifecycle tests for create, update, bind, unbind, destroy, and reuse.
- Texture and buffer budget accounting.
- Unsupported-format diagnostics with fallback suggestions where valid.

**Primary crates:** `nexarch-graphics`, `gfx-tex`, `gfx-3d`, `gfx-engine` usage.

### WP3.3 — Shader Translation

**Changes**

- Expand DXBC parsing into a validated instruction stream with explicit operand
  and declaration handling.
- Support additional shader opcodes in prioritized groups based on fixture need.
- Map shader inputs, outputs, constants, samplers, and textures to renderer
  material state.
- Preserve shader-dependent behavior in the material key and cache identity.
- Reject unsupported control flow, declarations, and resource patterns loudly.
- Add shader cache diagnostics without caching unsupported translations as if
  they were valid.

**Additions**

- Shader capability matrix by D3D generation and opcode family.
- Shader conformance fixtures for unlit, textured, lit, vertex-color, and basic
  lighting paths.
- Shader translation benchmarks.
- Detailed unsupported-shader reports containing opcode and instruction offset.

**Primary crates:** `nexarch-graphics`, `gfx-shade`.

### WP3.4 — D3D9 and Modern API Coverage

**Changes**

- Implement D3D9 fixed-function-style state, transformed and lit vertex paths,
  texture stages, and render-state defaults.
- Implement D3D10/11 input layouts, draw calls, resource updates, and state
  transitions.
- Implement the supported D3D12 subset with explicit command-list ordering,
  descriptor/handle mapping, barriers, and resource transitions.
- Keep unsupported advanced features explicit rather than silently approximating
  them.

**Additions**

- Separate D3D9, D3D10/11, and D3D12 conformance suites.
- Minimal sample scenes for each supported API generation.
- Per-API supported/unsupported feature documentation.

**Primary crates:** `nexarch-graphics`, `nexarch-core`.

### WP3.5 — Renderer Integration and Performance

**Changes**

- Batch consecutive compatible draws while preserving state and resource order.
- Avoid rebuilding meshes or re-uploading textures when guest data is unchanged.
- Track texture residency and release guest resources under memory pressure.
- Measure raster, translation, upload, and present costs separately.
- Tune internal resolution and quality tiers only after correctness gates pass.

**Additions**

- Graphics frame trace with draw, state, resource, and shader events.
- Golden-image regression suite.
- Texture and buffer residency statistics.
- CPU-renderer performance benchmarks for 2D, simple 3D, and stress scenes.

**Primary crates:** `nexarch-graphics`, `nexarch-core`, existing `gfx-*` crates.

## 3.3 Tests and Validation

- Run all existing workspace and golden-image tests.
- Add state-differential tests for each D3D generation.
- Add framebuffer hash tests for clear, scissor, blend, depth, texture, mip,
  render-target, and resource-update sequences.
- Add malformed DXBC fuzz cases with size and instruction limits.
- Add resource destruction and handle-reuse tests.
- Add performance benchmarks before and after batching changes.

## 3.4 Deliverables

- Stateful D3D device model.
- Buffer, texture, render-target, and depth-resource support.
- Expanded shader translator and capability matrix.
- D3D9 and modern API conformance fixtures.
- Deterministic graphics regression suite.
- Graphics performance and residency telemetry.

## 3.5 Exit Gate

Representative 2D and simple 3D D3D9 and D3D11 fixtures render with deterministic
framebuffer output across:

- state changes;
- indexed and non-indexed draws;
- textures and mip levels;
- scissor, blend, and depth state;
- render-target switches;
- resource updates and destruction.

Unsupported shader or device features produce actionable diagnostics and never
silently render an incorrect frame.

## 3.6 Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| D3D state model becomes incompatible across versions | Correctness | Versioned state and separate conformance suites |
| Shader scope grows too broad | Schedule | Opcode groups driven by real fixture needs |
| Resource handles alias after reuse | Correctness | Generational handles and lifecycle tests |
| CPU rendering cannot meet game requirements | Performance | Capability reporting, quality tiers, and honest unsupported labels |

---

# Milestone 4 — Android Productization and Compatibility Validation

**Outcome:** the system is usable on physical ARM64 Android devices, with a
repeatable build, controls, diagnostics, compatibility workflow, and stability
evidence.

## 4.1 Current Limitation

The JNI and Android shell exist, but the project still needs a complete device
lifecycle, user-facing workflow, release build, physical-device validation, and
compatibility reporting.

## 4.2 Development Work Packages

### WP4.1 — Android Lifecycle and Surface Handling

**Changes**

- Complete surface creation, change, and destruction handling.
- Implement safe pause, resume, memory-pressure, and shutdown behavior.
- Prevent native frames from writing to a destroyed surface.
- Handle application backgrounding without losing guest state unexpectedly.
- Define recovery behavior for surface loss and process recreation.

**Additions**

- Lifecycle state machine with explicit allowed transitions.
- Android instrumentation tests for create, pause, resume, surface change, and
  destroy.
- Native crash triage notes and bounded log capture.

**Primary crates:** `nexarch-android-bridge`, `gfx-android`, Android app.

### WP4.2 — Input and User Controls

**Changes**

- Map touch, multi-touch, keyboard, mouse-like pointer, and controller input into
  guest-compatible state.
- Add configurable control mappings and sensitivity.
- Handle focus loss, pointer capture, and stuck-key prevention.
- Provide on-screen controls only where the selected profile requires them.

**Additions**

- Input profile schema and editor-friendly defaults.
- Controller mapping tests and device smoke tests.
- Input latency measurement.
- User interface for remapping and testing controls.

**Primary crates:** `nexarch-input`, `nexarch-android-bridge`, Android app.

### WP4.3 — Executable Selection and Storage

**Changes**

- Add executable selection through Android storage APIs.
- Copy or map guest files into a controlled app workspace.
- Present required DLLs, assets, and profile files as a coherent installation.
- Handle permissions, revoked access, missing files, and insufficient storage.
- Keep guest file access inside the Milestone 2 sandbox policy.

**Additions**

- Installation manifest describing executable, architecture, DLLs, assets, and
  selected profile.
- Storage cleanup and validation tools.
- User-facing errors for wrong architecture, missing dependencies, and corrupt
  files.

**Primary crates:** Android app, `nexarch-core`, `nexarch-windows`.

### WP4.4 — Compatibility Profiles and Reporting

**Changes**

- Expand the profile schema for required APIs, graphics features, settings,
  known issues, and performance tier.
- Match profiles by executable identity and architecture, not filename alone.
- Record unsupported instructions, APIs, shaders, and loader features encountered
  during a run.
- Separate measured compatibility from guessed or untested entries.

**Additions**

- Profile validation and schema versioning.
- Machine-readable compatibility reports.
- Report export through Android's share sheet without uploading automatically.
- A compatibility database workflow for adding verified results.

**Primary crates:** `nexarch-profiles`, `nexarch-logging`, `nexarch-core`, Android app.

### WP4.5 — Build, CI, and Release

**Changes**

- Pin NDK, Rust target, Gradle, JDK, and Android Gradle Plugin versions.
- Build debug and release Android artifacts in CI.
- Add host, integration, golden-image, Android smoke, and device-soak stages.
- Produce reproducible build metadata and versioned artifacts.
- Add release checks for unsupported ABIs, missing native libraries, oversized
  assets, and accidental debug logging.

**Additions**

- CI workflows for pull requests, nightly device tests, and releases.
- Android package signing guidance and secret-handling documentation.
- Build provenance and artifact checksums.
- Rollback and installation instructions.

**Primary areas:** `.github/workflows`, `cpu/android`, build documentation.

### WP4.6 — Device Performance and Stability

**Changes**

- Add physical-device benchmarks for startup, frame time, CPU use, RSS, texture
  residency, and thermal behavior.
- Run long-duration soak tests on representative low-, mid-, and high-tier ARM64
  devices.
- Measure static, 2D, and simple 3D scenes separately.
- Tune quality tiers using measured results rather than host assumptions.

**Additions**

- Device benchmark suite with JSON output.
- Soak-test scenarios for menus, 2D gameplay, 3D gameplay, loading, and pause/resume.
- Thermal and memory-pressure simulations.
- Performance regression thresholds tied to device tier.

**Primary areas:** `nexarch-core`, `nexarch-graphics`, Android app, CI device lab.

### WP4.7 — User Experience and Documentation

**Changes**

- Add a minimal Android UI for selecting an executable, applying a profile,
  viewing diagnostics, and adjusting settings.
- Provide clear startup, loading, unsupported-feature, and failure states.
- Add installation, controls, troubleshooting, and compatibility documentation.
- Document how to collect and share a useful report.

**Additions**

- First-run workflow and profile selection.
- Diagnostics screen with copy/export actions.
- User guide, developer guide, and compatibility submission template.
- Known-limitations page generated from capability and profile data.

**Primary areas:** Android app, `docs/`, compatibility database.

## 4.3 Tests and Validation

- Run the complete host workspace suite.
- Run Android unit and instrumentation tests in CI.
- Install and launch a clean build on a physical ARM64 device.
- Exercise pause/resume, surface recreation, storage permission revocation, and
  low-memory callbacks.
- Run controller, keyboard, and touch smoke tests.
- Complete a 30-minute supported-demo soak with bounded RSS and no native crash.
- Verify reports can be exported without exposing unrelated host data.

## 4.4 Deliverables

- Reproducible debug and release Android packages.
- Complete surface and application lifecycle handling.
- Touch, keyboard, and controller support.
- Executable installation and storage workflow.
- Versioned compatibility profiles and reports.
- Device benchmark and soak-test suites.
- User and developer documentation.

## 4.5 Exit Gate

A clean CI build installs and launches on a physical ARM64 device. A supported
demo survives a 30-minute soak without crashes, ANRs, or unbounded RSS. Pause,
resume, surface loss, input, storage, and profile selection work. Unsupported
applications produce actionable compatibility reports, and performance results
are recorded by device tier.

## 4.6 Risks and Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Device-specific lifecycle bugs | Stability | Instrumentation tests and physical-device soak runs |
| Storage permissions complicate file access | Usability | Clear app-workspace and document-tree flows |
| Thermal throttling invalidates performance claims | Performance | Record device state and test by tier |
| Compatibility reports expose sensitive data | Privacy | Redaction, bounded logs, and explicit user export |
| Release toolchain drift | Reproducibility | Pinned versions and CI-built artifacts |

---

# Delivery Order and Dependencies

```text
Milestone 1: Native execution
    ├── enables reliable ABI, SEH, TLS, and guest-thread behavior
    └── produces the execution evidence needed for runtime work

Milestone 2: Windows runtime
    ├── depends on Milestone 1 execution contexts and ABI
    └── produces files, threads, and APIs needed by real applications

Milestone 3: D3D compatibility
    ├── depends on Milestone 2 resources and API dispatch
    └── produces deterministic rendering needed for game validation

Milestone 4: Android productization
    ├── depends on stable execution, runtime, and graphics behavior
    └── produces device evidence and a supportable user workflow
```

## Definition of Done for Every Work Package

A work package is complete only when:

1. The implementation handles invalid and boundary input without panicking.
2. Host tests cover the new behavior and failure paths.
3. Public contracts and capability documentation are updated.
4. Diagnostics identify unsupported behavior precisely.
5. Relevant benchmarks or counters are added if the change affects a hot path.
6. The full workspace test suite remains green.
7. No GPU backend, Windows VM, or direct guest-code execution is introduced.

## Success Measures by Milestone

| Milestone | Primary measure | Secondary measure |
|---|---|---|
| 1 | Interpreter, IR, and hybrid paths agree on conformance fixtures | Native coverage, fallback rate, steps/frame |
| 2 | Console and threaded DLL-host fixtures complete successfully | API coverage, loader success rate, sandbox tests |
| 3 | Deterministic 2D/3D D3D fixtures match expected framebuffers | Draw batching, texture residency, raster time |
| 4 | Physical-device install, launch, and 30-minute soak pass | Frame pacing, RSS, thermal behavior, report quality |
