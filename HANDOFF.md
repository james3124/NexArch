# NexArch — Handoff (2026-12-13)

State preserved for the next session. Server restarts interrupt long
foreground commands often; prefer background runs / per-crate chunks.
Working tree survives restarts.

## 0. SECURITY / ACCESS — READ FIRST

- The user pasted a GitHub PAT in chat on 2026-12-13 and authorized
  "push". It was used transiently via environment only for the push
  below. **It MUST be revoked/rotated by the user** (pasted in chat =
  compromised). Never write any token into files, git config, or
  commits. Ask the user to confirm rotation.
- Remote: https://github.com/james3124/NexArch.git (branch `main`).

## 1. Where things stand

- Batch A (Kotlin shell guard-audit fixes + Rust bridge S-items +
  windows vtable/allocation subset): commit `437fef6`, pushed.
  **CI run 49018531463 FAILED**: rust job `cargo test --workspace`
  failed; android job skipped (`needs: rust`). fmt/clippy steps are
  `continue-on-error` in `.github/workflows/ci.yml` — not the cause.
- Root cause found locally: 3 `nexarch-core` tests
  (`gcc_metadata_resumes_at_landing_pad`,
  `multiframe_unwinds_to_catch_in_caller`,
  `cfi_restores_callee_saved_registers_in_caller`) failed because
  their LSDA fixtures encoded udata4 as `0x04`; with the corrected
  DW_EH_PE map (udata4 = `0x03`) they parse as udata8 and fail.
  Fixtures fixed in Batch B (this commit). Re-run: 0 FAILED.
- Batch B (commit `d3e7ef2`, 22 files + this handoff):
  windows-crate hardening + fixture fixes. Pushed 2026-12-13
  (the PAT pasted in chat was rejected by GitHub as revoked —
  push used cached git credentials; unauthenticated API works
  intermittently, artifact download needs auth).
- Kotlin fix commit `7c98031`: `rememberSnackbarHostState()`
  unresolved on Compose BOM 2024.09 → `remember { SnackbarHostState() }`
  (DiagnosticsScreen). This was the ONLY Gradle compile error.
- **CI run 49102273838 (7c98031): COMPLETED SUCCESS.** Rust job
  ✅ (full workspace `cargo test --all-targets` green), Android
  job ✅ (cargo-ndk build, 16KB alignment, Gradle
  testDebug+assembleDebug/Release/AndroidTest, APK alignment,
  artifact upload). Artifact: **`nexarch-apks-7c98031`**
  (17.8 MB, id 16670979504). DT_NEEDED verification of the
  bridge `.so` inside it is still pending an authenticated
  download (unauthenticated returns 401; link itself succeeded
  in CI against both stub libs).

## 2. Batch B contents (all in this commit)

Heap: `HeapDestroy` frees the guest arena reservation
(`heap_destroy` in api.rs); `HeapManager` recycles destroyed bases
(`free_bases` in heap.rs) instead of monotonic 256 MiB stride.

COM Release frees guest payload+shell: d3d9 `com_release`, d3d12
(with `list_ia` removal), d3d11 (data freed only for
Buffer/Texture1D/2D/3D — views/shaders don't own `data`; also drops
`parsed_shaders`/`shared_handles`/`stream_outputs`), dsound shell,
gdi32 `DeleteObject` frees bitmap `bits`.

GDI: `bitmap_size()` caps (dim ≤32768, ≤256 MiB, negative/top-down
height via abs) in compatible/DIBSection/DIBitmap/CreateBitmap.

SHFileOperation (shell32.rs): iterative two-phase `copy_directory`
with nested-symlink rejection (pre-scan) + self-copy guard
(canonical-prefix check, 100k entry cap); FILEOP_FLAGS honored
(FILESonly/NORECURSION→DE_DEST, read-only source-delete/dest
without FOF_NOCONFIRMATION→DE_ACCESS); x86 `fAnyOperationsAborted`
offset 18→20; `ExtractIconEx` stride = pointer size.

Network (api.rs/net policy): host sockets loopback-only.
`loopback_host_addr()` rewrites bind/listen/UDP-connect binds to
127.0.0.1 (guest-visible local addr preserved for external binds);
`socket_send_datagram` discards non-loopback targets (Ok(len),
offline transport, matching TCP connect policy).

Tokens (security.rs): real TOKEN_INFORMATION_CLASS numbers
(1 User, 2 Groups, 3 Privileges, 4 Owner, 5 PrimaryGroup,
6 DefaultDacl, 7 Source, 8 Type, 9 ImpersonationLevel,
12 SessionId, 20 Elevation); two-pass sizing (no guest allocation
on sizing queries — fixes per-call page leak); `CloseHandle`
drops token state + active impersonation (api.rs);
`InitializeAcl` length capped at u16::MAX.

Duplicated handles: `FileManager` and `RegistryStore` gained alias
maps with canonical resolution + promotion-on-canonical-close
(mirroring HandleTable); `HandleTable::canonical()` added;
`DuplicateHandle` registers aliases in files/registry and clones
token state. ReadFile/WriteFile/seek/size/Reg*ByHandle now work on
duplicates, and objects survive until last handle closes.

SRW/CS contention (api.rs): contended blocking acquires park on a
per-waiter synthetic manual-reset event (`park_on_lock_event`,
INFINITE WaitRequest — existing core machinery, no core changes);
ownership transfers FIFO on unlock (`grant_srw_waiters` /
`transfer_critical_section`) BEFORE the wake event fires, skipping
dead threads. TryAcquire/TryEnter semantics corrected. CS map
`(owner,count,spin)` unchanged. Known edges: owner-thread
termination while holding does not transfer (waiter may park
forever — matches real deadlock); one synthetic handle leaked per
contention episode.

Allocation caps: winmm WAVEHDR buffer ≤16 MiB
(`MMSYSERR_NOMEMORY`), PlaySound/MCI WAV ≤64 MiB, chunked silence
fill; ole BSTR/HSTRING ≤1M units (`MAX_GUEST_STRING_UNITS`),
`WindowsCreateString` length guard; crtprintf field width/prec
≤1M; crtextra `_memicmp` chunked (no alloc).

Overflow hardening: version.rs checked block-end + saturating
align/end; seh_guest checked chain offsets; glcompat
`glReadPixels` checked i32 coords; d3d9 GetBackBuffer checked
size ≤256 MiB (extracted `backbuffer_surface()` helper).

Layout fixes (verified against struct definitions):
x86 STARTUPINFO flags@44/handles@56 (was 48/60); winhttp
WINHTTP_PROXY_INFO fully zeroed (24/12 bytes); SSPI
InitializeSecurityContext: phNewContext=arg9, ptsExpiry=arg10
(u64), no touch of pOutput(arg8)/nonexistent arg11; d3d9 VB/IB
GetDesc no longer writes a 6th u32 past the 20-byte desc; d3d9
material reads D3DCOLORVALUE floats (Diffuse@0, Emissive@48),
GetMaterial writes 72-byte struct correctly; swapchain
GetBackBuffer delegates to device backbuffer surface (was always
D3DERR_NOTFOUND).

OLE PropVariantCopy vectors: complete element sizes
(BSTR/LPSTR/LPWSTR = pointer size, CLSID=16, BOOL/I2=2, etc.),
>16 MiB → E_OUTOFMEMORY (was silent truncation), BSTR vectors
deep-copied per element.

Test fixture fixes (encoding 0x04→0x03 for udata4): gcc_lsda.rs
tests, unwind.rs tests (2), nexarch-core session.rs tests (2 sites).

### Reviewer claims VERIFIED WRONG — deliberately NOT changed
- D3D12 FEATURE_LEVELS offsets (x64@16/x86@8 are correct).
- D3D11_SUBRESOURCE_DATA stride (16 x64 / 12 x86 are correct).
- IDirectSound device vtable order (already header order).
- LOGBRUSH lbColor@+4 (correct per wingdi.h) — untouched.

## 3. Verification status (observed locally, pre-commit)

- `cargo check -p nexarch-windows` ✅ (after one i32→u64 fix);
  host check of logging/gfx-core/common/gfx-android ✅ (Batch A);
  android-target check bridge+gfx-android ✅ (Batch A state;
  Batch B android recheck still PENDING — step 2 below).
- Tests PASS: nexarch-logging 5; windows lib targeted: dsound 6,
  rtti 6, eh_ 10, lsda 8 (incl. real-GCC fixture), d3d9 8,
  d3d11 26, d3d12 7, security 15, shell32 9, gdi32 4, winmm 10,
  ole 20, version 17, seh 3, sync 16, thread 26; integration
  wp2_3_files_registry 11; nexarch-core full (0 FAILED after
  fixture fix); nexarch-cpu 130+2.
- Windows lib FULL run earlier: 449 passed, 2 failed (unwind
  fixtures — since fixed; unwind filter re-run 12 passed).
- Remaining-crates local test was cancelled by server restarts
  (result unknown locally) — superseded by CI: full workspace
  test passed in runs 49102273838 (and the rust job of
  49098403492 for d3e7ef2). Android-target cargo check for
  Batch B state: ✅ (1m48s, warnings only).
- Kotlin: NOT compiled locally (no-local-APK-build rule). First
  compile happens in CI android job; if it fails, read the
  "surface gradle errors as annotations" step output via the
  check-runs annotations API (job logs need admin).

## 4. Immediate next steps (in order)

1. ~~Confirm remaining-crates test result~~ — done via CI
   (run 49102273838 success, see §1).
2. ~~Android-target cargo check~~ — done, passes.
3. ~~Poll CI~~ — done: run 49102273838 completed success.
4. Download artifact `nexarch-apks-7c98031` (needs GitHub auth;
   unauthenticated API returns 401 for downloads); verify
   bridge `.so`:
   `readelf -d` must show BOTH `libandroid.so` and
   `libnativewindow.so` in DT_NEEDED; `nm -D` version-bound
   ANativeWindow symbols. (Build uses `cargo ndk -P 26` —
   capital P; lowercase `-p` panics "unknown package: 26".)
5. `graphify update .` (repo AGENTS.md requirement; not yet run
   for Batch B) and commit the graph update.
6. On-device QA (user's physical device required; container has
   no adb/pm path): install artifact, run NTR Kazoku once, export
   diagnostics with game selected; inspect
   `logs/create-failure.txt`, `sessions.json`, session logs.
   Latest prior bundle:
   `/storage/emulated/0/Download/NTR_Kazoku_v1_2-diagnostics-20261212-160108.zip`
   (code=5 evidence was from the pre-direct-link build).
7. Update `docs/android_qa.md` results log +
   `docs/kotlin_shell_plan.md` status with device outcome. Only
   then claim the surface-create path fixed.

## 5. Key technical facts (do not re-derive)

- `ANativeWindow_fromSurface` ∈ `libandroid.so` (@@LIBANDROID);
  other six ANativeWindow symbols ∈ `libnativewindow.so`.
  Direct-link BOTH (Batch A commit 09f411d). Runtime dlopen was
  tried and device-verified insufficient.
- Bridge error codes: 1 load-failed, 2 bad-params, 3
  surface-invalid, 4 guest-exited-early, 5 internal.
- User device: INFINIX X6525, Android 13/API 33, arm64-v8a.
  Rust std for aarch64-linux-android is installed locally.
- Room: `exportSchema=false` (KSP2 Room 2.7.2 bug); manual
  migrations 1→2→3. App user-facing name is just "NexArch".
- Plans: `docs/kotlin_shell_plan.md` (M0–M7 done),
  `docs/compat_patch_plan.md`, `docs/missing_functions_plan.md`
  (tiers P0–P2, milestones MF0–MF4), `docs/runtime_compat_mapping.md`,
  `docs/opcode_mapping.md`.

## 6. Constraints (standing orders)

- No commit/push without explicit user permission (granted for
  Batch B push on 2026-12-13; new pushes need fresh permission).
- Edits via edit tools, not Python scripts.
- No local APK builds — CI only. Verify with CI/binary
  inspection/device diagnostics, not hypotheses. (Two reviewer
  layout claims this round were wrong; verify before applying.)
- Use subagents for broad code review; consolidate before fixing.

## 7. Deferred backlog (Batch C candidates)

- eh_frame x86 register mapping (assumes x64 numbering).
- CS/SRW ownership transfer on owner-thread termination.
- Per-waiter synthetic event handle cleanup after wake.
- iphlpapi GetAdaptersAddresses offsets (unverified — check
  against IP_ADAPTER_ADDRESSES layout before touching).
- files.rs: CREATE_ALWAYS truncate-on-readonly-open; no default
  size quota (sparse-file exhaustion); registry graft O(n²).
- GetProcAddress thunk growth; trace_log unbounded; user32
  message-queue cap + destroyed-window retention; opengl WGL
  context cap; setupapi process-global OPEN_SETS.
- HandleTable 8-bit generation wrap after 256 slot reuses.
- d3d11: swapchain backbuffer textures not released with
  swapchain; SSPI still returns SEC_E_UNSUPPORTED_FUNCTION.
- Full `cargo fmt` reformat (CI fmt is continue-on-error; local
  rustfmt version shows drift diffs in untouched files too).
