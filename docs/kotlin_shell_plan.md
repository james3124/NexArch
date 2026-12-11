# NexArch Shell — Kotlin Application Plan

> **Status:** plan, 2026-12-11. Companion documents:
> `docs/runtime_compat_mapping.md` (what the engine emulates),
> `docs/renpy_runtime_mapping.md` (Ren'Py titles), `docs/opcode_mapping.md`
> (CPU core). This document plans the Kotlin Android application that
> carries the engine to a phone or tablet: importing games, browsing
> files, configuring sessions, playing, and diagnosing problems.
>
> **Naming:** the application is called **NexArch Shell**. The word
> "frontend" is deliberately not used anywhere in this plan — the Shell
> is a product in its own right (a game library and player), not a thin
> skin over the engine. Internal package name: `dev.nexarch`.
>
> **Relationship to existing code:** the Shell evolves the current
> scaffold in `cpu/android` (`dev.nexarch.NexActivity` / `NexView`,
> backed by `crates/android-bridge`). Nothing in this plan throws the
> scaffold away; every phase either extends it or replaces a specific
> part of it with a named successor. The legacy `dev.cpugfx` surface
> (`MainActivity`, `GfxView`, `crates/gfx-android`) is treated as a
> retired graphics test harness to be deleted in Phase 0.

---

> **Revision 2026-12-11 (in-place playback):** the Shell does **not**
> copy game files into app-managed storage. A game is registered where
> it resides and played from that exact folder; guest saves and
> settings write back into the game folder, exactly as on a PC.
> Archives are extracted in place (beside the archive or into a
> user-chosen parent folder). Copying survives only as an optional
> *relocate* utility (Section 8.7). Sections 8, 10, and 14 are written
> around this model.

> **Implementation status (2026-12-11):** milestones M0–M7 are
> implemented in `cpu/android`:
>
> - M0 Compose host — `699e36f` "Shell M0: Compose host, dev.nexarch
>   identity, CI APK build"
> - M1 library — `9a9de9d` "Shell M1: Room library,
>   onboarding/permissions, browser, details (local)"
> - M2 import + JNI params + audio — `10f0b82` "Shell M2: import
>   wizard, SessionParams JNI, audio engine (local)"
> - M3 settings/profiles — `12d2868` "Shell M3: full settings
>   catalogue + per-game profiles (local)"
> - M4 diagnostics — `64e59a3` "Shell M4: diagnostics, session
>   history, HUD + watchdogs (local)"
> - M5 input — `23df23f` "Shell M5: input completion - touch
>   overlay/editor, gamepad, keyboard (local)"
> - M6 release hardening + M7 covers/re-link/relocate/release
>   workflow — `1f580db` "Shell M6+M7: release hardening, covers,
>   re-link/relocate, release workflow (local)", followed by
>   `55d8a21` "Shell: complete remaining plan items (local)" and
>   `0e48c12` "Shell: frame capture readback, IME text input,
>   resolution scale, plan sweep (local)".
>
> Kotlin compilation + JVM tests are verified by the GitHub CI
> `android` job: run `48898311249` (commit `9bdf814`, 2026-12-11) is
> green end-to-end — `testDebugUnitTest` (80 tests), `assembleDebug`,
> `assembleRelease` (unsigned, R8), `assembleDebugAndroidTest`,
> zipalign gate, and artifact `nexarch-apks-9bdf814` uploaded
> (debug 16.3 MB + release 6.6 MB, both containing
> `libnexarch_android_bridge.so`). One item remains external:
> on-device QA still has to be run and recorded per
> `docs/android_qa.md` — no device-QA pass is claimed here.
>
> **Completion sweep (2026-12-11, audit-driven):** a section-by-section
> audit of the implementation against this plan closed the remaining
> gaps in code: NavHost/onboarding/browser wiring arity breaks and
> dropped onboarding actions; `WAKE_LOCK` permission (the extraction
> service crashed without it); portrait/landscape manifest lock
> removal; archive duplicate-hash no longer deletes the extracted
> game and overwrite is re-checked at the *actual* destination with
> merge-preserve semantics; bounded `.rsrc`-only `PeIcon` reads;
> Room v3 (A.3 alignment: `folderLabel`, named indices, composite
> session index, FK `ON DELETE SET NULL`, manual 1→2→3 migrations);
> hash-gated re-link carrying profile+cover and a real
> choose-executable picker; LINK_ONLY assignment; sidecar recreation
> at startup; recents (§9.3); §15.1 volume knob + profile sensitivity;
> Rust A.1 strict BAD_PARAMS + `destroyMs` observability; JNI
> nullability honesty; AudioEngine pause-on-empty loop and bridge
> audio-stats plumbing (HUD amber, session-row recording, High-only
> suggestion); storage-vanished verdict; visible watchdog verdict
> cards with evidence; menu/editor input gating, Direct-mode
> second-pointer right-click, IME backspace fix, split-screen pause;
> bottom-sheet menu with Playing states (Starting/Paused chip);
> per-variant `cargoNdkDebug/Release`, `-PdebugSigning` fallback,
> zipalign CI gate, short-SHA artifacts; §4.8 fixtures
> (`pe/*.exe`, `archives/tiny_game.zip`) + `FixtureGamesTest`;
> Compose-test harness smoke (§19.2 wiring). CI verification of the
> sweep is recorded above; still external: the on-device QA pass
> (§19.4/H) — no APK was built locally for it.
> Known retained deviations: `crates/gfx-android` stays in the
> workspace as the bridge's Android surface implementation (it is
> out of the direct `cargoNdk -p` list; deleting it would break
> `nexarch-android-bridge`), unicode text glyphs remain for rail /
> touch-control icons (TalkBack labels added), and the
> HardcodedText-as-error lint migration of the remaining literal UI
> strings is unfinished mechanical work. The sweep's CI verification
> is recorded above (run `48898311249` green, APK artifact uploaded);
> the CI was red before the sweep for pre-existing reasons the sweep
> also fixed (missing imports, setter clashes, gesture-API misuse,
> BOM/test-config and signing-config issues, never-green unit tests).

## Table of contents

1. Product definition
2. Current state audit
3. Target architecture
4. Module and file map
5. Application structure and lifecycle
6. Visual design system
7. Screen specifications
8. Import pipeline (games from folders and archives)
9. File opening and the embedded file explorer
10. Library data model and on-device storage layout
11. Session host and the JNI contract
12. Input system (touch, gamepad, keyboard)
13. Audio path
14. Storage permissions and Android version behaviour
15. Settings catalogue
16. Diagnostics, logging, and crash reporting
17. Long-running work (extraction service, notifications)
18. Build, packaging, and CI
19. Testing strategy
20. Milestones and acceptance criteria
21. Risks and mitigations
22. Decisions log (all questions resolved)
23. Appendices

---

## 1. Product definition

### 1.1 One-sentence definition

NexArch Shell is an Android application that lets a user copy a
Windows game onto their device once, after which the game lives in a
managed library and can be launched, configured, paused, and
revisited like any other installed app — with the NexArch engine
doing all Windows translation underneath.

### 1.2 Who it is for

- An owner of an ARM64 Android phone or tablet who has Windows games
  (Ren'Py visual novels, indie D3D9/D3D11 titles, Unity builds, small
  Win32 utilities) and wants to play them without a PC.
- A developer evaluating NexArch compatibility who needs to drop in a
  build, run it, and read back clean diagnostics when it misbehaves.

### 1.3 What the Shell does

- Registers a game **where it resides**: an existing folder on device
  storage (folder picker), a single executable file (its folder is
  registered), or an archive (`.zip`) extracted in place — beside the
  archive or into a parent folder the user chooses. The payload is
  never copied into app-private storage. Registration detects engine
  kind and metadata and creates a library entry pointing at the
  residing folder.
- Keeps each game's files, configuration, saved diagnostics, and
  artwork together in one predictable on-device layout.
- Launches a game into a full-screen session with the guest surface,
  touch/gamepad/keyboard input forwarding, and audio playback.
- Offers per-game performance profiles and engine tunables without
  exposing the user to raw environment variables.
- Captures logs, frame statistics, and (where the engine reaches a
  presented frame) cover artwork automatically.
- Lets the user browse device storage and open a Windows executable
  directly — the "open file" path for one-off runs that should not
  necessarily become library entries.

### 1.4 What the Shell deliberately does not do

- It does not download games, patch games, or apply mods. Import is
  bring-your-own-files; the Shell never reaches the network for game
  content.
- It does not promise every Windows program works. Known engine
  limits (documented in `runtime_compat_mapping.md` §11) are surfaced
  honestly in diagnostics instead of being papered over.
- It does not emulate other platforms, and it has no accounts, no
  cloud saves, no social features, no telemetry.
- It does not run as a background service in normal play. The
  extraction service (Section 17) exists only while an import is in
  flight.

### 1.5 Design principles

1. **Files stay visible.** A game is a folder the user can find in a
   file manager. The Shell manages folders; it never hides them inside
   an opaque database blob.
2. **Play in place.** A game is played from the folder where it
   resides. The Shell registers that folder in the library; it never
   copies the payload into hidden app storage. Guest saves, settings,
   and screenshots write back into the game folder, exactly as on a
   PC. The accepted trade-off: if the user moves or deletes the
   folder, the entry breaks — the Shell detects this and offers a
   re-link flow (Section 8.9) instead of pretending otherwise.
   Copying exists only as an explicit *relocate* utility (Section 8.7).
3. **No dead ends.** Every failure path ends with a human-readable
   explanation, the relevant log excerpt, and a next action (retry,
   open diagnostics, change profile, remove import).
4. **The UI thread never touches the guest.** All translation runs on
   the engine's own threads; Kotlin handles surfaces, input events,
   and bookkeeping only (this is already true of `NexView` and stays
   true).
5. **Landscape-first, portrait-tolerant.** Games are landscape; the
   library must still be perfectly usable in portrait.
6. **Offline forever.** No network permission is requested at all.
   Every feature works in airplane mode.
7. **UI or it didn't happen.** Every user action — import, open,
   run, configure, re-link, diagnose, export — is a tap on a
   screen inside the app. No feature ever requires the user to
   type a command, edit a file by hand, or know a path by heart.
   A feature that can only be reached by typing is treated as a
   bug, because the first user who complains becomes a support
   burden the team cannot carry.

### 1.6 Success criteria for the Shell as a whole

- A user can go from a freshly installed APK to a playing game in
  under three minutes, with no documentation.
- Registering a folder is near-instant (scan only). Extracting a
  3 GB archive in place shows believable progress throughout and can
  be cancelled cleanly, leaving no partial entry (extraction stages
  into a sibling temporary folder and renames atomically, Section 8.5).
- Pausing or backgrounding mid-game never loses the session silently:
  the user returns to exactly the frame they left, or to a clear
  "session ended" explanation.
- When a game fails, diagnostics identify the failing import/display
  name, profile, and engine error code without the user opening
  logcat.

---

## 2. Current state audit

Everything below is the verified state of `cpu/android` today: what
exists, and what this plan keeps from it. Sections 3 onward specify
the target design in full.

### 2.1 What exists

| Item | Location | State |
|---|---|---|
| `NexActivity` | `app/src/main/java/dev/nexarch/NexActivity.kt` | Views-based shell: title, hardcoded 4-game `Spinner`, profile spinner (Low 20k / Medium 60k / High 120k steps per frame), Launch button, `FrameLayout` overlaying menu above `NexView`. |
| `NexView` | `app/src/main/java/dev/nexarch/NexView.kt` | `SurfaceView` + `Choreographer.FrameCallback`; owns session lifecycle, touch forwarding (`nativeTouch` action codes 0/1/2), audio drain stubs (`nativeReadAudio`, `nativeAudioAvailable`). |
| JNI bridge (current) | `crates/android-bridge/src/android.rs` | `Java_dev_nexarch_NexView_nativeCreate/Frame/Pause/Resume/Destroy/Touch/SetProfileCode/ReadAudio/AudioAvailable`. Session token returned by `nativeCreate` means "native render thread owns the window". |
| Legacy gfx harness | `dev.cpugfx.MainActivity`, `GfxView`, `crates/gfx-android` | Older standalone graphics test. Manifest does not launch it. Dead weight except as reference. |
| Gradle build | `app/build.gradle.kts` | AGP + Kotlin Android plugin; `namespace`/`applicationId` are still `dev.cpugfx` (mismatch with the live `dev.nexarch` activity); compileSdk/targetSdk 35, minSdk 26, arm64-v8a only; `cargoNdk` Exec task builds `nexarch-android-bridge` + `gfx-android` into `jniLibs` unless `-PskipCargo`. Release minification disabled. |
| Manifest | `AndroidManifest.xml` | Single activity `dev.nexarch.NexActivity`, fullscreen material theme, landscape-locked, `configChanges` handled manually. No permissions declared. Vulkan feature optional. |
| CI | `.github/workflows/ci.yml` android job | Installs NDK 27.2 + cargo-ndk, `cargo ndk build --release`, then `./gradlew assembleDebug`. Depends on the rust job. |

### 2.2 Implemented systems

The eight systems below are what this plan builds. Each entry gives
the design, the concrete components and data structures, the main
flows, and the edge cases that are handled — the section named at
the end of each entry carries the full specification.

#### 2.2.1 Game library

**Design.** The library is a Room database (`games` table,
Appendix A.3) exposed to the UI as immutable `StateFlow<List<Game>>`
through a single `LibraryRepository`. Every game is identified
three ways that must agree: a UUID primary key, its residing
folder (absolute real path), and the SHA-256 of its executable.
The residing folder is the ground truth — the row is a managed
view over a folder the user owns, and the per-game sidecar
`.nexarch/` inside that folder (`profile.json`, `cover.png`,
`logs/`) is the only thing the Shell ever writes besides guest
saves the game itself produces. Payload files are never copied,
moved, or hashed into app storage; hashing is read-only and only
for dedupe/re-link identity.

**Components.**

| Piece | Role |
|---|---|
| `GameEntity` / `GameDao` | Row + queries: observe-all (by last-played/title/size/added), by-id, by-exe-hash, search by title (`LIKE`, debounced in UI) |
| `domain/model/Game.kt` | Immutable domain object mapped from the entity; carries `state` and engine kind |
| `GameFileStore` | Owns the `.nexarch/` sidecar: atomic small-file writes (temp + rename), cover storage, log directory creation |
| `LibraryViewModel` | Search query, sort mode, removal flow; stat-sweep results folded into entity states |

**States and transitions.** `READY` (folder + exe present and
hash-checked at last sweep), `LINK_ONLY` (registered via SAF tree
without all-files access; playable while the resolved path
resolves), `BROKEN` (folder exists, chosen exe missing — details
screen offers "Choose executable…"), `MISSING` (folder itself gone
— details offers re-link). Transitions happen on: registration
(→Ready), library-load stat sweep, details-open recheck, and
failed launch. State is always paired with icon + text in UI,
never colour alone.

**Flows.**

- *Register (folder):* resolve path → bounded walk (depth ≤ 12,
  ≤ 50 000 entries) → engine detection + exe ranking → user
  confirms exe/title/profile in the wizard → dedupe by exe hash
  (collision offers "open existing" or "register anyway") →
  insert row + create sidecar with preset-seeded `profile.json`.
  Atomic at DB level; a crash between row and sidecar reconciles
  on next launch by recreating the sidecar from the row.
- *Register (archive):* extract in place into
  `<archive dir>/<stem>/` via a sibling staging folder with
  atomic rename (§8.5), then the folder flow above.
- *Remove:* "Remove entry only" deletes the row, touches nothing
  on disk. "Remove entry and files" is a guarded destructive path
  (§10.4): double confirm, path sanity (not a storage root,
  contains the registered exe, not an ancestor of another game).
- *Re-link:* picker → scan → exe-hash match ⇒ one-tap restore;
  mismatch ⇒ fresh registration carrying over profile + cover.

**Edge cases.** Two entries may share one folder with different
executables/profiles (allowed, badged). A folder deleted by hand
becomes `Missing`, never a crash. Walk caps protect against
pathological trees; beyond caps the scan warns and samples
root-biased for exe detection.

#### 2.2.2 Game loading parameters

**Design.** A launch is fully described before any native code
runs: one immutable `SessionParams` produced by `LaunchFactory`
from `Game` + `GameProfile` + global `Settings`. The bridge
receives the bundle as a frozen `key=value` string array
(Appendix A.1) in the same call that creates the session, so the
Rust side loads exactly the requested game — executable, working
directory, sandbox, arguments, environment, profile snapshot —
with no Rust-side defaults to stay in sync. Post-create setters
(`nativeSetStepBudget`, `nativeSetAudioEnabled`) handle live
changes only.

**The bundle.**

| Wire key | Source | Rule |
|---|---|---|
| `exe` | game row | absolute path = residing folder + `exeRelPath` |
| `workdir` | game row | residing folder; also the guest current directory |
| `sandbox` | derived | always equals `workdir` (in-place; Decision D5) |
| `title` | game row | user title; engine dialogue/fallback use |
| `profile.preset` | profile | 0 Low / 1 Medium / 2 High |
| `profile.steps` | profile | step budget snapshot at create |
| `res.scale` | profile | 0.25–1.0 surface scale |
| `arg.N` | profile args | ordered, `%EXE%`/`%DIR%` expanded by `LaunchFactory`; indexed so empty args survive |
| `env.NAME` | settings ⊕ profile env | profile wins on key collision; applied at create only |

**Flow.** Details/Play tap → `LaunchFactory.build()` (pure Kotlin,
unit-tested) → `SessionHandle.create(surface, params, w, h, hz)` →
`NexBridge.nativeCreate` → bridge parses params (missing
`exe`/`workdir`/`sandbox` ⇒ error 2, Appendix A.2), maps sandbox to
the engine's `C:\` root, loads the PE, returns the session token
(or 0 + `nativeLastError`). Ephemeral browser runs build the same
bundle from global defaults with no library row.

**Edge cases.** Relative exe paths are canonicalised before
sending (folder moves between composition and create surface as a
load error, never a wrong-game launch). Argument token expansion
happens once, in Kotlin, so Rust never interprets `%...%` syntax.
Environment keys are validated (`[A-Za-z_][A-Za-z0-9_]*`) at save
time in the profile editor, and re-validated defensively in
`LaunchFactory`.

#### 2.2.3 UI structure

**Design.** One `ComponentActivity` (`MainActivity`) hosts a
Compose `NavHost`; there is exactly one activity, one back stack,
and one session owner. Navigation graph and owners:

| Route | Args | ViewModel | Notes |
|---|---|---|---|
| `library` (start) | — | `LibraryViewModel` | grid/list, search, stat-sweep on load |
| `details/{gameId}` | gameId | `GameDetailsViewModel` | Play, profile summary, re-link/remove |
| `play/{gameId}` | gameId (or ephemeral payload ref) | `PlayViewModel` | `NexView` via `AndroidView`; back opens menu, never exits |
| `import` | optional source URI | `ImportViewModel` | 4-step wizard (§7.3), internal step state |
| `browse` | mode (run/pick), return target | `BrowseViewModel` | folder stack in SavedState |
| `settings` | — | `SettingsViewModel` | global groups (§7.7) |
| `settings/profile/{gameId}` | gameId or `default` | same | profile editor (§7.7) |
| `diagnostics/{gameId?}` | optional gameId | `DiagnosticsViewModel` | history, log viewer, export (§7.8) |
| `onboarding` | — | (stateless + Settings write) | first run only, then redirected to library |

**State pattern.** One immutable `StateFlow<UiState>` per screen
(loading / content / empty / error as data, not view visibility
toggles) plus a `SharedFlow<Effect>` for one-shot events
(snackbars, navigation). Play adds a telemetry flow polled at
250 ms (configurable) for HUD and session rows. Wizard step,
browse path, and search query live in `SavedStateHandle` so
rotation/process recreation restores place without restoring
work-in-flight (extraction lives in the service, §17).

**Session hosting.** The play destination owns `NexView` exactly
as the current prototype does: surface callbacks drive
create/resize/destroy, `Choreographer` drives `nativeFrame`,
touch forwards with action codes 0/1/2. Rotation uses the
manifest `configChanges` set plus `nativeResize` — the session is
not recreated for size changes. Activity pause/resume forwards to
`SessionHandle` (pause stops frames + audio; resume restarts
both). Back-stack rule: Play is `singleTop`; leaving it via the
menu destroys the session and writes the session row before
popping.

**Edge cases.** Deep links (`nexarch://play/{id}`) and
`ACTION_VIEW` intents land in `MainActivity.onNewIntent` and are
forwarded to the NavHost after composition settles. Portrait
library and landscape play coexist: orientation is a per-
destination *preference* (profile `allow_rotation`), applied on
entering/leaving Play, never a global lock.

#### 2.2.4 Settings storage

**Design.** Two tiers with one rule: globals seed, per-game
overrides. Tier 1 is DataStore Preferences behind
`SettingsRepository` exposing `Flow<Settings>` (one immutable
snapshot data class) plus typed setters. Tier 2 is the sidecar
`profile.json` per game (§10.3), created at registration from
engine-aware presets and edited per game. Resolution at launch:
`LaunchFactory` merges tier 2 over tier 1; stored values are
clamped to their ranges at read time (hand-edited files and app
downgrades degrade to clamped values + a diagnostics note, never
a crash or a silent full reset).

**Presets (the seeded tier-2 defaults).**

| Preset | Steps/frame | Resolution | Typical engines |
|---|---|---|---|
| Low | 20 000 | 0.75 | Cocos defaults, weak devices |
| Medium | 60 000 | 1.0 | Ren'Py, Unity, generic default |
| High | 120 000 | 1.0 | demanding D3D11 titles on flagship SoCs |

**`profile.json` shape** (schema-versioned, §10.5): `schema`,
`preset`, `step_budget`, `resolution_scale`, `input_mode`,
`touch_layout` (M5 editor JSON), `audio_enabled`, `args[]`,
`env{}` — example and full key catalogue in §15. Unknown-newer
schema ⇒ defaults + in-app notice. Writes are atomic
(temp+rename in the sidecar), so a kill mid-write leaves the last
good profile intact.

**Editors.** Settings screen groups (Library / Play / Input /
Audio / Diagnostics / Advanced / About) render from the §15.1
catalogue via one `SettingRow` component family (switch, slider
with numeric summary, list picker, text-lines editor for
args/env). Reset-to-defaults exists per group and per game,
always behind a confirm dialog.

#### 2.2.5 Permissions

**Design.** The grant model follows from in-place playback: the
engine opens game files by real path at native speed, so the
primary grant is **all-files access**
(`MANAGE_EXTERNAL_STORAGE`, Android 11+; `WRITE_EXTERNAL_STORAGE`
runtime grant below API 30). SAF is a *discovery* mechanism (pick
folders/archives) whose tree URIs are converted to real paths by
`Paths.resolveTreeUri`: volume `primary` →
`/storage/emulated/0/`, SD UUID volumes → `/storage/<uuid>/`,
then canonicalise + verify readable. Persistable tree-URI grants
are kept alongside the resolved path in the DB (`treeUri` column)
for re-resolution after media changes and for degraded mode.

**Grant state machine.** `UNKNOWN → RATIONALE_SHOWN → SYSTEM_SETTINGS
→ GRANTED | REFUSED`. Onboarding page 2 runs the first three
states; refusal lands in degraded mode (below) with the library
still fully usable. `Environment.isExternalStorageManager()` is
the single source of truth, re-checked on resume — revocation in
system settings is detected on next foreground, never assumed.

**Degraded mode (grant refused).** Designed subset, bannered in
library/browser: app-private extraction target for archives,
SAF-granted trees browsable/playable via resolved paths, writes
outside granted trees fail with a titled `SourceUnreachable`
(naming the missing grant), and a permanent Settings row offers
one-tap return to the system grant screen. No feature silently
no-ops; every limitation is visible and has a next action.

**Version behaviour.** Branching is isolated in `Paths`
(SDK < 30 permission path, 33+ notification request at first
import, 34+ foreground-service rules) — the version matrix is
§14.5. No `READ_MEDIA_*` permissions: with all-files access they
add denial surfaces without adding capability.

#### 2.2.6 Audio

**Design.** The bridge already exposes the producer side
(`nativeReadAudio`, `nativeAudioAvailable`); `AudioEngine`
implements the consumer: one streaming `AudioTrack` per play
session, a dedicated drain thread, and strict lifecycle coupling
to the session (created with it, torn down with it, silent within
one pause).

**Configuration.** `AudioAttributes(USAGE_GAME,
CONTENT_TYPE_MUSIC)`, `MODE_STREAM`, PCM16 at the mixer rate
reported by the bridge (default 44 100 Hz), channel count per
bridge config, buffer = `minBufferSize × 2` (~90 ms; halved by the
Low-latency class setting). Requests transient audio focus at
session start, abandons at destroy.

**Drain loop.** While audible: poll `nativeAudioAvailable()`;
when > 0, `nativeReadAudio` into a reused 8 192-sample buffer and
`AudioTrack.write(..., WRITE_BLOCKING)`; when empty, pause the
track (no busy-spin, no stale audio after underruns). Mute =
`nativeSetAudioEnabled(false)` (mixer drops work; consumer idles;
unmute is instant, no restart). Activity pause stops generation
at the source via `nativePause` and parks the consumer.

**Accounting.** Underruns/frames-read/frames-dropped are fetched
via `nativeAudioStats` into telemetry: HUD indicator, session
row, and the §16.3 "audio is stuttering at this quality" verdict
with a profile suggestion when sustained on High. Verification is
an instrumented tone-drain test (§13.3).

#### 2.2.7 Build identity

**Design.** One identity everywhere: Gradle `namespace` and
`applicationId` are both `dev.nexarch`, matching the live
activity's package, so manifest, R8 keeps, FileProvider authority
(`<applicationId>.fileprovider`), and JNI class paths
(`dev.nexarch.bridge.NexBridge`) all agree by construction. The
legacy `dev.cpugfx` Kotlin sources and the `gfx-android` crate
leave the Android build in M0; the native build produces exactly
one library, `libnexarch_android_bridge.so`, arm64-v8a only (the
engine has no 32-bit fallback — documented on the onboarding
About page and enforced by `abiFilters`).

**Build pipeline.** The `cargoNdk` Gradle Exec task (retained
from the current build) runs per AGP variant — debug profile for
`debug`, `--release` for `release` — with
`RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384` for 16 KB
page-size devices, output into `jniLibs`, skippable via
`-PskipCargo` for UI-only iteration. Dependencies are pinned in
a version catalog (Compose BOM, Room+KSP, DataStore,
Navigation, Coroutines). Release: R8 with the §18.4 keep block
(single-facade JNI keeps), `extractNativeLibs=false`, signing
injected from env/CI secrets (never committed), artifacts
uploaded by CI per commit. Full listings: §18, Appendix I.1.

#### 2.2.8 Diagnostics

**Design.** Four signals, one pipeline: bridge log ring
(`nativeDrainLog`), session telemetry (`nativeTelemetry`), Room
session rows, and the Shell's own event log converge in
`DiagnosticsStore` (sidecar `logs/` per game, rotated and
capped) and surface in exactly three places — the play screen
(HUD + failure cards), the diagnostics screen (history + log
viewer), and the export bundle (zip via SAF/share). The honesty
rule: a session that presented no frame is recorded and labelled
"Did not display" — success is never claimed beyond evidence.

**Pipeline.** `LogPump` (IO dispatcher coroutine) drains the ring
every 500 ms while a session is active into
`.nexarch/logs/<sessionId>.log` (current session) alongside
`last-session.log`; retention prunes by `log_keep_days`, oldest
first, never the current session or a fresh failure log. At
session end `PlayViewModel` writes the `PlaySessionEntity` row:
times, guest exit code, presented flag, frames, steps, API
calls, profile snapshot, failure code/file. The viewer tails
files in 64 KiB chunks with paging — unbounded logs never enter
memory.

**Verdicts (user-facing, §16.3).** Load failure (with PE
readout), guest-exited-immediately (with code), running-but-not-
drawn (10 s watchdog on zero presented frames), stuck (5 s of
zero step advance), sustained audio underruns, storage-vanished
mid-play. Each renders as a titled card with evidence attached
(log tail + telemetry snapshot) and a next action. Shell-process
crashes write tombstone files (§16.5) that the next launch
surfaces as one-time recovery + diagnostics link, and the export
bundle — sessions JSON, capped logs, profile copy, device info,
tombstones if any — is the single artifact a bug report needs.
No game payload ever enters an export.

### 2.3 Assets worth keeping verbatim

- `NexView`'s surface lifecycle and Choreographer loop — correct
  shape; the Shell wraps it rather than rewriting it.
- The `nativeCreate` session-token convention ("non-zero token means
  the native render thread owns the window") — the JNI contract in
  Section 11 builds on it.
- The profile concept (steps-per-frame budgets 20k/60k/120k) — becomes
  the per-game profile system in Sections 7.7 and 15.
- The `cargoNdk` Exec-task pattern — extended, not replaced.

---

## 3. Target architecture

### 3.1 Layers

The Shell has four layers. Dependencies point downward only; no layer
may call upward, and the engine (Rust) knows nothing about Android UI
concepts beyond the surface/audio/input contracts in Section 11.

```text
┌──────────────────────────────────────────────────────────────┐
│  UI (dev.nexarch.ui)                                         │
│  Compose screens, NexView host, HUD/overlays, theme          │
│  ViewModels expose immutable StateFlow<UiState>              │
└──────────────▲───────────────────────────────────────────────┘
               │ observes / intents
┌──────────────┴───────────────────────────────────────────────┐
│  Domain (dev.nexarch.domain)                                 │
│  Use cases: ImportGame, LaunchSession, ScanLibrary,          │
│  ParsePeMetadata, CaptureCover ...                           │
│  Pure Kotlin. Android types only at the edges (Uri, File).   │
└──────────────▲───────────────────────────────────────────────┘
               │ repositories / services
┌──────────────┴───────────────────────────────────────────────┐
│  Data (dev.nexarch.data)                                     │
│  Room library DB · DataStore settings · file stores ·        │
│  extraction service · diagnostics store · cover store        │
└──────────────▲───────────────────────────────────────────────┘
               │ JNI (dev.nexarch.bridge)
┌──────────────┴───────────────────────────────────────────────┐
│  Engine bridge (crates/android-bridge, Rust)                 │
│  Session lifecycle, surface ownership, audio drain,          │
│  input injection, diagnostics ring buffer                    │
└──────────────────────────────────────────────────────────────┘
               │
┌──────────────▼───────────────────────────────────────────────┐
│  Engine (existing Rust crates, unchanged interfaces)         │
│  nexarch-core · loader · windows · graphics · audio · input  │
└──────────────────────────────────────────────────────────────┘
```

Rules:

- **UI renders state, never owns work.** Screens consume
  `StateFlow` from ViewModels. No screen starts a thread, opens a
  file, or calls JNI directly except the play screen's `NexView`
  host (surface lifecycle only).
- **Domain is testable on the JVM.** Import planning, PE metadata
  parsing helpers, profile maths, and sorting/filtering are pure
  Kotlin with JUnit tests that run in milliseconds.
- **Data owns everything persistent.** Room for structured library
  data, DataStore for preferences, plain files for game payloads,
  covers, and logs. No screen touches any of them directly.
- **Bridge stays thin and boring.** JNI calls validate arguments,
  marshal strings, and forward to the engine. No policy lives in
  JNI; policy (profiles, sandbox roots, arguments) is composed in
  Kotlin and passed in as data (Section 11.3).

### 3.2 Concurrency model

| Thread | Owner | Responsibilities |
|---|---|---|
| Main (UI) | Android | Compose rendering, surface lifecycle callbacks, input event capture, navigation. Never blocks on I/O or JNI session calls that can wait. |
| Engine render thread | Rust (`android-bridge`) | Owns the `ANativeWindow`/surface, runs `nativeFrame` work, joins cleanly on destroy. Already exists; unchanged. |
| Audio consumer | Kotlin (`AudioEngine` service object) | `AudioTrack` in `MODE_STREAM`; loop draining `nativeReadAudio` into a ring; starts/stops with session. See Section 13. |
| IO dispatcher | Kotlin coroutines (`Dispatchers.IO`) | Imports, extraction, hashing, cover capture, log export, Room queries (Room manages its own executor). |
| Extraction service thread | Kotlin (foreground service) | Long copies/extractions with progress notifications; Section 17. |
| Default dispatcher | Kotlin coroutines | CPU-light transformations: PE parsing of small headers, sorting, filtering. |

Hard rules:

- `nativeDestroy` joins the engine thread; it is therefore never
  called from the main thread during surface teardown if that would
  risk an ANR — `NexView` keeps its current contract (destroy joins)
  and the play screen is structured so teardown happens while the
  activity is still responsive (surfaceDestroyed is prompt in
  practice; if profiling shows jank, destruction moves to a
  dedicated executor with a completion callback, Section 11.5).
- Coroutines everywhere in Kotlin-land; no `Thread().start()` ad hoc,
  no `AsyncTask`, no `Handler` chains except the existing
  Choreographer loop inside `NexView`.
- Cancellation is cooperative: extraction and hashing check
  `ensureActive()` per chunk (Section 8.6).

### 3.3 Single-activity structure

The Shell remains **one activity** (`NexActivity`), evolving in
place:

- `NexActivity` becomes a thin `ComponentActivity` host: installs
  the Compose content, owns the `NavHost`, applies edge-to-edge
  window insets, and forwards `onPause/onResume` window-focus events
  to the play screen's session controller (the same callbacks
  `NexView` uses today).
- The play screen is a destination in the same NavHost that hosts
  `NexView` via `AndroidView`. Keeping one activity avoids
  per-activity surface/session ownership bugs and keeps the back
  stack trivial: Library → Details → Play.
- Rotation/config changes: `NexView` already tolerates
  `orientation|screenSize|…` via manifest `configChanges`; Compose
  state survives via `ViewModel` + `rememberSaveable`. The portrait
  library and landscape play session therefore coexist without
  recreating the session (surface resize is handled by the bridge,
  Section 11.4).

Alternative considered and rejected: one activity per screen
(LibraryActivity, PlayerActivity). Rejected because session/surface
handoff between activities is the single most bug-prone transition
in Android game shells, and there is no benefit to splitting.

### 3.4 Navigation graph

```text
.library (start)
   ├── .details/{gameId}
   │      └── .play/{gameId}          (singleTop, session owns back)
   ├── .import                       (wizard, multi-step)
   ├── .browse                       (file explorer; "open with" target)
   ├── .settings
   │      └── .settings/profile/{gameId}
   ├── .diagnostics/{gameId?}
   └── .onboarding                   (first run only; then redirected)
```

Deep links (Section 23.4): `nexarch://play/{gameId}`,
`nexarch://import?uri=…`, plus `ACTION_VIEW` intent filters so file
managers can hand the Shell an `.exe` ("Open with NexArch").

### 3.5 State management

- One `ViewModel` per destination (`LibraryViewModel`,
  `DetailsViewModel`, `ImportViewModel`, `PlayViewModel`,
  `SettingsViewModel`, `BrowseViewModel`, `DiagnosticsViewModel`).
- Each exposes a single immutable `StateFlow<UiState>` plus a
  `SharedFlow<Effect>` for one-shot events (snackbars, navigation).
- `PlayViewModel` additionally exposes session telemetry
  (`StateFlow<SessionTelemetry>`: fps, steps/sec, audio underruns)
  fed by a 250 ms polling loop while a session is active — cheap,
  and it powers the HUD/diagnostics without any push plumbing in Rust.
- Saved state: `SavedStateHandle` for wizard step, browse path,
  search query; DataStore for durable preferences (Section 15).

### 3.6 Dependency injection

Manual composition root (`AppContainer` created in
`NexArchApplication.onCreate`) wiring repositories and use cases.
No Dagger/Hilt: the object graph is small (DB, stores, bridge
handle, import service), manual wiring is explicit, needs no KSP,
and keeps the debug build fast. If the graph outgrows ~15 objects,
revisit (Section 22, D6).

### 3.7 Package structure (target)

```text
dev.nexarch
├── NexArchApplication.kt          composition root, AppContainer
├── MainActivity.kt                (renamed host; NexActivity retired)
├── ui/
│   ├── theme/                     color, type, shapes, dimens
│   ├── components/                GameCard, ProgressBar, EmptyState...
│   ├── library/                   LibraryScreen + ViewModel
│   ├── details/                   GameDetailsScreen + ViewModel
│   ├── play/                      PlayScreen, HudOverlay, TouchControls
│   ├── import/                    ImportWizard + step screens
│   ├── browse/                    FileBrowserScreen + ViewModel
│   ├── settings/                  SettingsScreen, ProfileEditorScreen
│   ├── diagnostics/               DiagnosticsScreen + log viewer
│   └── onboarding/                first-run + permission primer
├── domain/
│   ├── model/                     Game, GameProfile, SessionInfo...
│   ├── import/                    ImportPlanner, PeInspector, Detector
│   ├── library/                   LibraryRepository (interface)
│   └── session/                   LaunchRequest factory, profiles
├── data/
│   ├── db/                        Room: entities, DAOs, migrations
│   ├── settings/                  DataStore preferences
│   ├── files/                     GameFiles, Covers, DiagnosticsStore
│   └── extract/                   ArchiveExtractor, CopyEngine
├── bridge/
│   ├── NexBridge.kt               JNI facade (all extern funs)
│   ├── SessionHandle.kt           lifecycle wrapper around NexView
│   └── AudioEngine.kt             AudioTrack consumer
└── service/
    └── ImportService.kt           foreground extraction service
```

`NexView` moves to `ui/play/` unchanged except for constructor
parameters (Section 11). `dev.cpugfx` files are deleted in Phase 0.

---

## 4. Module and file map

One Gradle app module (`:app`) until the library of Kotlin code
justifies splitting; packages above provide the seams. Every planned
file below gets built exactly once, in the milestone named in
Section 20. Line-count estimates are for the finished file including
tests where noted.

### 4.1 Application entry and composition

| File | Milestone | Contents |
|---|---|---|
| `NexArchApplication.kt` | M0 | `Application` subclass; builds `AppContainer` (database, settings store, file stores, bridge, import service handle); installs crash handler hook (Section 16.5). |
| `MainActivity.kt` | M0 | `ComponentActivity`: Compose host, `NavHost`, edge-to-edge, focus/immersive handling ported from current `NexActivity`, deep-link routing. Replaces `NexActivity` (deleted after parity checklist, Section 20 M0). |
| `AppContainer.kt` | M0 | Manual DI graph: `GameRepository`, `SettingsRepository`, `FileStores`, `DiagnosticsStore`, `ImportEngine`, `SessionController` factory. |
| `ui/theme/Color.kt` | M0 | Shell palette (deep slate + accent), light/dark schemes, surface-container tiers. |
| `ui/theme/Type.kt` | M0 | Typography scale mapped to Material 3 defaults; tabular numerals for telemetry. |
| `ui/theme/Theme.kt` | M0 | `NexArchTheme` composable; dynamic-colour opt-out (games look better with a fixed dark theme in play). |
| `ui/theme/Dimens.kt` | M0 | Spacing/grid constants: 8dp base grid, card corner radii, HUD safe areas. |

### 4.2 Shared UI components

| File | Milestone | Contents |
|---|---|---|
| `ui/components/GameCard.kt` | M1 | Library tile: cover, title, engine badge (Ren'Py/Cocos/Unity/Win32), size, last-played; long-press menu (Play, Details, Profile, Remove). |
| `ui/components/EngineBadge.kt` | M1 | Small labelled chip mapping detector result to icon+text; never colour-only. |
| `ui/components/EmptyState.kt` | M1 | Illustration-free empty view: icon, headline, body, primary action (used by library, search, logs). |
| `ui/components/ProgressRow.kt` | M2 | determinate/indeterminate progress with label + cancel affordance (import, extraction, hashing). |
| `ui/components/ConfirmDialog.kt` | M1 | Shared destructive-action dialog (remove game, clear logs) with typed labelling. |
| `ui/components/SnackbarHost.kt` | M0 | App-level snackbar plumbing fed by `Effect` flows. |
| `ui/components/PathBar.kt` | M2 | Breadcrumb path display for the file explorer; tap-to-jump. |
| `ui/components/SettingRow.kt` | M3 | Title/summary/value row used by every settings surface; supports switch, slider, list-picker variants. |

### 4.3 Domain layer

| File | Milestone | Contents |
|---|---|---|
| `domain/model/Game.kt` | M1 | Immutable library entity: id, title, engine kind, exe path relative to the residing folder, residing folder (absolute path — the game is played in place, never copied), profile id, sizes, timestamps, cover ref, state (Ready/LinkOnly/Broken/Missing). |
| `domain/model/GameProfile.kt` | M3 | Per-game tunables: steps/frame budget, input mode, resolution scale, audio on/off, env overrides map. Global defaults factory (Section 15). |
| `domain/model/EngineKind.kt` | M1 | `REN'PY, COCOS, UNITY, GENERIC_WIN32, UNKNOWN` + detection confidence. Mirrors loader-side plans observed in the harness. |
| `domain/model/SessionInfo.kt` | M2 | Launch descriptor handed to the bridge: exe path, working dir, sandbox root, arguments, environment, profile snapshot. |
| `domain/import/PeInspector.kt` | M2 | Pure-Kotlin PE header parser: machine type (x86/x86-64), subsystem, version-info strings (ProductName/FileDescription), export presence. No Android types; operates on `ByteArray`/`InputStream`. Unit-tested against fixture headers generated in `src/test` resources. |
| `domain/import/EngineDetector.kt` | M2 | Heuristic classifier over a folder scan: Ren'Py (`lib/` + `librenpython*` + `*.rpy`/`*.rpyc`/`game/`), Cocos (`libcocos2d.dll`), Unity (`*_Data/` + `UnityPlayer.dll`), else generic. Outputs kind + suggested executable. |
| `domain/import/ImportPlanner.kt` | M2 | Turns a source (folder tree URI, archive file, single exe) into an `ImportPlan`: chosen exe, residing folder, total bytes (walked read-only), warnings (missing-DLL hints, ambiguous root-level exes), dedupe key (exe SHA-256 prefix). |
| `domain/import/ImportPlan.kt` | M2 | Plan DTO + validation errors as data (sealed `ImportProblem`: NoExecutable, MultipleExecutables, TooLarge, UnsupportedArchive...). |
| `domain/library/LibraryRepository.kt` | M1 | Interface: observe games, get by id, upsert, remove, touch last-played, search. Implemented in `data/`. |
| `domain/session/LaunchFactory.kt` | M2 | Builds a `SessionInfo` from `Game` + `GameProfile` + global settings; single place that knows bridge argument order. |
| `domain/session/ProfilePresets.kt` | M3 | Low/Medium/High step budgets (20k/60k/120k, matching today's spinner) + resolution/input defaults per engine kind. |

### 4.4 Data layer

| File | Milestone | Contents |
|---|---|---|
| `data/db/GameEntity.kt` | M1 | Room entity mirroring `domain/model/Game` + storage columns (absolute install path, tree-URI string for linked games, dedupe hash). |
| `data/db/GameDao.kt` | M1 | Queries: all ordered by lastPlayed/title, by id, by dedupe hash, search (`LIKE`). |
| `data/db/PlaySessionEntity.kt` | M2 | One row per launch: game id, started/ended, exit code, presented flag, steps, api calls, profile used. Powers diagnostics history. |
| `data/db/NexDatabase.kt` | M1 | Room database (versioned; migrations appended, never edited in place). |
| `data/settings/SettingsRepository.kt` | M3 | DataStore-backed preferences from the catalogue in Section 15; exposes `Flow<Settings>` + typed setters. |
| `data/settings/Settings.kt` | M3 | Immutable settings snapshot data class + defaults. |
| `data/files/GameFileStore.kt` | M2 | Sidecar store inside each game folder: `.nexarch/` holding `profile.json`, `cover.png`, `logs/` (created on first register/play; travels with the game). Payload files are never copied or moved by the store; sidecar writes are atomic (temp+rename) so a kill mid-write cannot corrupt them. |
| `data/files/CoverStore.kt` | M4 | Stores produced covers (Section 8.8): from PE icon rasterisation or first-frame capture; downscales to 512×512 PNG; validates decodability. |
| `data/files/DiagnosticsStore.kt` | M4 | Per-game and global log files (rotated, capped); export bundle zipper (Section 16.4). |
| `data/extract/ArchiveExtractor.kt` | M2 | Streaming zip extraction (no whole-archive buffering): path-traversal guard, per-entry progress, size accounting, cancel support. Supports `.zip` only in v1 (Section 22, D3). |
| `data/extract/RelocateEngine.kt` | M2 | Optional utility, **not** on the import path: move a game between folders/storages with progress, SHA-256 verify, and library re-link on completion. Default import never copies payload — it registers the residing folder (hashing for dedupe is read-only). |

### 4.5 Bridge layer

| File | Milestone | Contents |
|---|---|---|
| `bridge/NexBridge.kt` | M0→M2 | Kotlin `object` declaring every `external fun` (Section 11.2), `System.loadLibrary("nexarch_android_bridge")` in `init`. The only file allowed to declare JNI methods. |
| `bridge/SessionHandle.kt` | M2 | Owns the native session token lifecycle (create/pause/resume/destroy), serialises calls onto the bridge executor, maps native error codes to `SessionError`. |
| `bridge/AudioEngine.kt` | M2 | `AudioTrack` consumer: min-buffer sizing, frame loop draining `nativeReadAudio`, underrun counting for telemetry, mute/volume plumbing. |
| `ui/play/NexView.kt` | existing | Surface host (moved, lightly parameterised: initial size, refresh rate source). |

### 4.6 UI screens (detail in Section 7)

| File | Milestone | Contents |
|---|---|---|
| `ui/library/LibraryScreen.kt` | M1 | Grid/list of games, search, sort, add-game affordance. |
| `ui/library/LibraryViewModel.kt` | M1 | Observation, search/sort state, removal flow. |
| `ui/details/GameDetailsScreen.kt` | M2 | Cover hero, metadata, Play button, profile summary, diagnostics link, remove. |
| `ui/details/GameDetailsViewModel.kt` | M2 | Loads game + sessions; builds launch request. |
| `ui/play/PlayScreen.kt` | M2 | `NexView` host + HUD + overlay menu + touch controls + telemetry. |
| `ui/play/PlayViewModel.kt` | M2 | Session lifecycle, telemetry polling, pause/resume, exit handling. |
| `ui/play/HudOverlay.kt` | M4 | Self-hiding HUD: fps, steps/s, presented state, audio level (diagnostic mode only). |
| `ui/play/TouchControls.kt` | M2/M5 | Direct-touch cursor, relative-drag mode, tap zones; editor in M5. |
| `ui/import/ImportWizardScreen.kt` | M2 | Source choice → scan results → confirm → progress steps. |
| `ui/import/ImportViewModel.kt` | M2 | Drives planner + extraction service; exposes step state machine. |
| `ui/browse/FileBrowserScreen.kt` | M2 | Explorer over app storage + granted SAF trees; "Add as game" / "Run" actions on `.exe`. |
| `ui/browse/BrowseViewModel.kt` | M2 | Directory listing, navigation stack, exe detection per folder. |
| `ui/settings/SettingsScreen.kt` | M3 | Global preferences (Section 15 groups). |
| `ui/settings/ProfileEditorScreen.kt` | M3 | Per-game (or default) profile editing. |
| `ui/settings/SettingsViewModel.kt` | M3 | DataStore read/write, validation. |
| `ui/diagnostics/DiagnosticsScreen.kt` | M4 | Session history, log viewer, export/share, presented verdict display. |
| `ui/diagnostics/DiagnosticsViewModel.kt` | M4 | Log tailing (chunked reads, never whole-file), bundle export via SAF/`ACTION_SEND`. |
| `ui/onboarding/OnboardingScreen.kt` | M1 | First-run: welcome, storage explainer, pick library root, done. |

### 4.7 Services and miscellaneous

| File | Milestone | Contents |
|---|---|---|
| `service/ImportService.kt` | M2 | Foreground service wrapping `ArchiveExtractor` (in-place extraction) and, for relocate jobs, `RelocateEngine`, with progress notification + cancel action (Section 17). |
| `service/ImportNotification.kt` | M2 | Notification channel + progress formatting; grouped notifications for multi-part imports. |
| `util/Paths.kt` | M1 | Single source of truth for on-device paths (library root resolution across internal/external storage). |
| `util/Hashing.kt` | M2 | Streaming SHA-256 on IO dispatcher. |
| `util/PeIcon.kt` | M4 | Extracts/rasterises PE icon resources to `Bitmap` for covers (pure Kotlin PNG/ICO parser subset). |
| `util/Share.kt` | M4 | `ACTION_SEND`/`ACTION_SEND_MULTIPLE` helpers for logs/covers. |

### 4.8 Tests (see Section 19 for strategy)

```text
src/test/java/dev/nexarch/
├── domain/import/PeInspectorTest.kt
├── domain/import/EngineDetectorTest.kt
├── domain/import/ImportPlannerTest.kt
├── domain/session/LaunchFactoryTest.kt
├── domain/session/ProfilePresetsTest.kt
├── data/db/GameDaoTest.kt                  (Robolectric + in-memory Room)
├── data/extract/ArchiveExtractorTest.kt    (zip-slip, progress, cancel)
├── data/extract/CopyEngineTest.kt
└── ui/library/LibraryViewModelTest.kt
src/androidTest/java/dev/nexarch/
├── bridge/NexBridgeSmokeTest.kt            (instrumented, device-only)
└── ui/ImportFlowTest.kt                    (Compose UI test, fixture zip)
src/test/resources/fixtures/
├── pe/x86_minimal.exe                      (synthetic PE32 header fixture)
├── pe/x64_versioninfo.exe                  (synthetic PE32+ w/ version strings)
└── archives/tiny_game.zip                  (hand-built 3-file game)
```

---

---

## 5. Application structure and lifecycle

### 5.1 Process and component inventory

| Component | Type | Purpose |
|---|---|---|
| `MainActivity` | Activity (single) | Compose host, NavHost, window flags, deep links, intent intake (`ACTION_VIEW` for `.exe`). |
| `NexArchApplication` | Application | Builds `AppContainer`; installs process-level crash marker (Section 16.5). |
| `ImportService` | Foreground service (`dataSync` type) | Archive extraction in place and relocate jobs with progress (Section 17). |
| `NexView` | `SurfaceView` (in play destination) | Guest surface + session host; unchanged surface contract. |
| `AudioEngine` | Plain object owned by play session | `AudioTrack` consumer thread (Section 13). |

No other activities, no broadcast receivers in v1, no content
providers. File sharing out of the app uses `FileProvider` only for
diagnostic exports (Section 16.4).

### 5.2 Activity lifecycle mapping

`MainActivity` forwards lifecycle to the session exactly as the
current `NexActivity` does, because that behaviour is already
correct:

| Event | Library/details/settings | Play destination visible |
|---|---|---|
| `onResume` | nothing (DB observers push state) | `SessionHandle.resume()` → `nativeResume()` + frame loop restart |
| `onPause` | nothing | `SessionHandle.pause()` → `nativePause()` + frame loop stop (audio thread drains to silence, then stops) |
| window focus gained | nothing | re-apply immersive flags (ported from current code) |
| `surfaceCreated` | — | `nativeCreate(params)` (Section 11) |
| `surfaceChanged` (new size) | — | bridge resize path (Section 11.4); session is **not** recreated for pure size changes |
| `surfaceDestroyed` | — | stop frames, `nativeDestroy()` (joins engine thread), audio stop |
| `onDestroy` (finishing) | cancel collectors | destroy session if still alive; record session row (§10.2) |

### 5.3 Configuration changes and process death

- Screen rotation: activity declares the same `configChanges` set as
  today (`orientation|screenSize|screenLayout|keyboardHidden|uiMode`)
  so rotation never recreates the activity or the session; Compose
  adapts layout to the new window size, `NexView` receives
  `surfaceChanged` and the bridge resizes the guest surface.
- Process death during play: session is lost (the engine is
  in-process). The `PlaySessionEntity` row is written at session
  end; if the process dies first, a startup reconciliation
  (Section 10.2) closes the dangling row with `ended_at=null →
  crashed` so diagnostics stays honest.
- Process death during import: extraction stages into a sibling
  temp folder (Section 8.5); on next launch the importer deletes
  stale staging folders older than the process start and marks the
  half-registered game `Missing`/`Broken` for user review — never a
  silent half-entry.

### 5.4 Back behaviour

- Library: back exits (system default).
- Details: back returns to library (NavHost default).
- Import wizard: back asks "Discard import?" only while work is in
  flight; before any file operation it pops immediately.
- Browser: back walks up folders, then pops to the previous screen.
- Play: back opens the in-game overlay menu (Section 7.5) — a single
  back press must never destroy a session by accident. "Exit game"
  inside the menu is the only path that destroys the session.

### 5.5 Window behaviour

- Play: immersive sticky (system bars hidden, transiently revealed
  by swipe), `FLAG_KEEP_SCREEN_ON`, landscape preferred
  (`sensorLandscape` retained from today; per-game profile may allow
  user rotation, Section 15).
- Everywhere else: edge-to-edge with insets respected; portrait or
  landscape both supported; library grid column count adapts
  (Section 6.4).

---

## 6. Visual design system

### 6.1 Art direction

Dark, quiet, game-library-first. The Shell's chrome stays out of the
way of cover art and the guest surface; colour is used for state and
accent, never decoration. One accent (signal amber) signals
"running/primary action"; everything else is slate neutrals. This
matches the existing prototype's palette direction (`0xFF101418`
background, `0xFFE8EEF5` primary text in `NexActivity`).

### 6.2 Colour tokens

| Token | Dark scheme | Light scheme | Use |
|---|---|---|---|
| `background` | `#101418` | `#F4F6F9` | screen base |
| `surface` | `#171E26` | `#FFFFFF` | cards, sheets |
| `surfaceVariant` | `#1F2833` | `#E8EDF3` | chips, inputs |
| `onSurface` | `#E8EEF5` | `#131A22` | primary text |
| `onSurfaceVariant` | `#9FB0C0` | `#55636F` | secondary text |
| `accent` | `#FFB020` | `#B26A00` | primary actions, play button, progress |
| `error` | `#FF6B5E` | `#C2341F` | destructive, broken state |
| `ok` | `#3ECF8E` | `#177245` | ready/running indicators |

Games in `Ready` state show no badge clutter; `Broken`/`Missing`
states use `error` + icon + text (never colour alone, Section 6.6).

### 6.3 Typography

Material 3 type scale, system font (no bundled font downloads —
offline rule). Adjustments: `titleLarge` for screen titles,
`tabular-nums` feature for telemetry and sizes so HUD/diagnostics
values do not jitter. Minimum body size 14sp; settings summaries
12sp; nothing in the Shell renders below 11sp.

### 6.4 Layout grid

- 8dp spacing grid; screen padding 16dp (portrait) / 24dp
  (landscape); card corner radius 16dp; sheet radius 24dp.
- Library grid: `GridCells.Adaptive(minSize = 160.dp)` portrait,
  `200.dp` landscape — one rule serves phones and tablets.
- Max content width 840dp centred on large screens (library and
  settings never stretch edge-to-edge on a tablet).

### 6.5 Motion

- Screen transitions: 220ms fade + 8dp slide (NavHost defaults
  tuned, no shared-element animation in v1).
- Play enter/exit: surface fades in over 150ms; overlay menu slides
  from bottom (landscape phones) — never animations longer than
  300ms anywhere. `Settings.Global.ANIMATOR_DURATION_SCALE` is
  honoured automatically by Compose.

### 6.6 Accessibility

- Every icon-only control has `contentDescription`; state colours
  are always paired with icon+text.
- Touch targets ≥ 48dp in library/settings; HUD controls ≥ 56dp
  (play is one-handed, moving target).
- Font scaling to 1.3× must not clip library cards (cover art
  shrinks, text wins).
- TalkBack labels for: game card (title + engine + state), HUD
  buttons, import progress (“Extracting, 43 percent”), browser rows
  (name + kind + size).

### 6.7 Iconography

Vector drawables in `res/drawable` (no emoji-as-icons): library,
folder, file-exe, zip, play, pause, gear, diagnostics/activity,
search, sort, more-vert, back, close, check, warning, gamepad,
keyboard, touch. Engine badges (Section 4.2) use text labels with a
small generic glyph — Ren'Py/Cocos/Unity logos are trademarks and
are not shipped.

---

## 7. Screen specifications

Conventions for all screens: top app bar with title + overflow;
content lazy lists/grids; every async state has loading, empty, and
error renderings; snackbars for transient confirmations. State,
actions, and edge cases are specified per screen; Section 8–16 give
the machinery behind the actions.

### 7.1 Library (start destination)

**Purpose:** find and launch a game; the home screen.

**Layout (portrait):** top bar (title "NexArch Shell", search icon,
sort menu, overflow: Settings, Diagnostics, About). Below: search
field (expands in place), then adaptive grid of `GameCard`s
(cover 16:9, title 2-line ellipsised, engine badge + size +
last-played row). Bottom-right FAB: "Add game" → import wizard.

**Layout (landscape):** same, grid min-size larger; left rail
replaces top-bar overflow on widths ≥ 600dp (NavigationRail).

**States:**

- *Empty (no games):* `EmptyState` — "No games yet", body explains
  in-place registration ("Games stay where they are on your device;
  NexArch just adds them here"), primary button "Add a game",
  secondary "Browse files".
- *Loading:* skeleton cards (cover blocks shimmering) — never a
  spinner over a blank screen.
- *Populated:* grid bound to `LibraryViewModel` state (Section 3.5);
  pull-to-refresh rescans library roots for moved/deleted folders
  and updates `Missing` states (Section 8.9).

**Actions:**

- Tap card → details. Play button on card (small overlay triangle,
  appears on focus/hover-capable devices, always visible on touch)
  → launch directly.
- Long-press → menu: Play, Details, Edit profile, Diagnostics,
  Remove from library (unregisters; files untouched — Section 7.2).
- Search icon → search field filters by title (debounced 150 ms);
  clear button restores full grid. Zero results → `EmptyState`
  variant "No matches for …" with clear-search action.
- Sort menu: Last played (default), Title A–Z, Size, Recently added.
- Overflow: Settings, Diagnostics, File browser, About.

**Edge cases:** game folder deleted externally → card renders
`Missing` hatch + "Folder not found" (tap → details with re-link
CTA). Duplicate registration attempt (same exe hash) → snackbar
"Already in library" pointing at existing entry (Section 8.4).

### 7.2 Game details

**Purpose:** everything known about one game; the launch pad.

**Layout:** hero cover (16:9, full-bleed top, gradient scrim),
title, engine badge, metadata rows (Executable, Folder, Size on
disk, Engine, Profile, Last played, Sessions count), primary Play
button (full-width at bottom on portrait; inline on landscape),
secondary actions row: Edit profile, Diagnostics, Open folder
(external file-manager intent), Remove from library.

**States:** Ready (normal); Missing (hero greyed, Play disabled,
banner "The game folder can't be found" + Re-link button → folder
picker → re-scan → restore Ready); Broken (exe missing inside an
existing folder → banner + "Choose executable…" picker listing other
`.exe` files in the folder).

**Remove from library:** confirm dialog with two explicit choices —
"Remove entry only" (default; files and `.nexarch/` sidecar stay) and
"Remove entry and delete game files" (typed destructive path:
secondary confirm, deletes residing folder contents **only** the
registered game folder — guard rails in Section 10.4). Deleting
files the user pointed us at is supported but never the default.

**Profile summary:** shows active profile name + steps budget;
"Edit profile" navigates to Section 7.7 profile editor scoped to
this game.

### 7.3 Import wizard

**Purpose:** turn a residing folder, a single `.exe`, or a `.zip`
archive into a library entry — in place (Section 8).

**Steps (single NavHost destination with internal step state):**

1. **Choose source** — three large action rows:
   - "Game folder on this device" → SAF folder picker (OpenDocumentTree)
     or, when all-files access is granted, the in-app browser
     (Section 7.4) in pick-mode.
   - "ZIP archive" → document picker (`application/zip`) → extraction
     destination chooser: "Beside the archive" (default; requires
     write access to that folder) or "Choose folder…".
   - "Single executable" → `.exe` picker → registers its parent
     folder (the whole folder becomes the residing folder, since
     games are rarely one file).
2. **Scan results** — planner output (Section 8.3): detected engine,
   suggested executable (radio list when several `.exe` files exist;
   root-level executables ranked above `redist/`/`DirectX/` helpers),
   total size, warnings list (e.g. "UnityPlayer.dll not found —
   this may not start"). User can override the executable choice.
3. **Confirm** — summary: title (editable text field, prefilled from
   PE version info or folder name), residing folder path, profile
   preset (Low/Medium/High + engine default), Play after import
   checkbox (default on for folder source, off for archive until
   extraction finishes).
4. **Work** — progress view bound to `ImportService` state:
   registering (scan, near-instant) or extracting (per-entry
   progress + cancel). Completion → details screen (or straight
   into play if the checkbox was set).

**Failure rendering:** every `ImportProblem` (Section 4.3) maps to a
titled error card with explanation + "Choose different source"
action; nothing is written to the library on failure (Section 8.5
atomicity).

### 7.4 File browser ("open files")

**Purpose:** two jobs — (a) find and open a Windows executable
anywhere the user can reach, without necessarily registering it;
(b) source picker for import step 1 and re-link flows.

**Layout:** root shortcuts row (Internal storage, SD card(s),
Downloads, Recent `.exe` files), breadcrumb `PathBar`, list rows
(icon by kind: folder, `.exe`, `.zip`, dll greyed, other file),
each row: name, size/modified for files. Toolbar: search-in-folder,
sort (name/size/date), view toggle (list/grid), overflow (New
folder — only with all-files access; not in pick mode).

**Modes:**

- *Browse/run mode:* tapping a folder descends; tapping an `.exe`
  shows an action sheet: "Run now" (ephemeral session; profile =
  global defaults; nothing registered), "Add to library…" (wizard
  prefilled with this folder), "Details" (PE metadata readout:
  machine, subsystem, version strings — from `PeInspector`).
- *Pick mode:* launched from import/re-link; tapping a folder
  selects it as target (confirm bar appears: "Use this folder"),
  tapping files is disabled. Returns `NavResult`-style result to
  the caller destination.

**Storage reach:** with all-files access, browses real paths
directly (fast,Section 14). Without it, browses app-private storage
and SAF-granted trees only, with a banner explaining the limitation
and a button to open the access settings. SD cards appear as roots
when visible to the platform.

**Performance guards:** directory listing is capped (10 000 entries,
then "folder too large to list — use search"); `.exe` pre-scan
(header probe) runs on IO dispatcher with per-row async completion
so listing never blocks; hashing is never done in the browser
(only in import dedupe).

---

### 7.5 Play session

**Purpose:** the game, full-screen, with the minimum chrome needed to
pause, configure input, read telemetry, and leave safely.

**Layout:** `NexView` fills the window (letterboxed by the bridge to
the guest's aspect). Overlays, all auto-hiding after 2.5 s of no
touch (translucent scrims, 48dp+ targets):

- *Top-left:* pause/menu button (opens §7.6 menu).
- *Top-right (diagnostic mode only):* HUD toggle chip.
- *Bottom edge:* touch-control layer (Section 12) — visible when
  input mode is Touch; hidden in Gamepad/Keyboard modes.
- *HUD panel (diagnostics):* fps, steps/s, profile, presented
  indicator, audio state, session time (Section 16.3).

**Enter/exit:** entering fades the surface in and applies immersive
mode (Section 5.5); exiting via menu destroys the session, writes
the session row, and pops back to details. System back opens the
menu (Section 5.4) — never exits.

**States:** Starting (black surface + centred spinner + "Starting
<exe>…" until first frame callback), Running, Paused (activity
paused — surface frozen, "Paused" chip on resume), Ended (guest
exited: brief "Game exited" card with Play again / Back to details),
Failed (engine error: card with error code, "View diagnostics"
button, Back — failures are never shown as a silent black screen hang;
a watchdog (Section 16.3) surfaces "no frame for 10 s" with the same
card).

**Rotation:** `sensorLandscape` default per current manifest;
profile may set "Allow rotation" (Section 15) which switches the
activity to `user` orientation for the session only.

### 7.6 In-game menu and touch-controls editor

**Menu (sheet from bottom):** Resume, Restart session, Toggle HUD,
Input mode (Touch / Gamepad / Keyboard icons), Audio mute toggle,
Edit touch controls (M5), Diagnostics, Exit game (destructive-styled,
requires the tap to be deliberate: button turns "Tap again to exit"
for 3 s).

**Touch-controls editor (M5):** long-press any control to drag it;
pinch to scale; tap to cycle through control kinds (mouse cursor,
left-click button, right-click button, joystick zone, four-button
cluster, keyboard key picker); per-game layout saved in the sidecar
`profile.json`. Defaults ship for Ren'Py (tap + advance zones) and
generic Win32 (cursor + L/R buttons). This editor is the only
screen allowed to render above the live surface; it pauses the
frame loop while open.

### 7.7 Settings

**Purpose:** global preferences (Section 15 groups) and per-game
profiles.

**Global layout:** grouped list — Library (roots, rescan), Play
(default profile, resolution scale, step budget advanced sliders),
Input (default mode, gamepad enabled), Audio (enabled, volume,
latency class), Diagnostics (HUD default, log level, keep-days),
Advanced (environment overrides editor, verbose engine log toggle),
About (version, licences, engine build id).

**Profile editor (per game or "default for new games"):** preset
selector (Low/Medium/High/Custom), then only the knobs that matter:
steps-per-frame slider (1k–500k, logarithmic), resolution scale
(25–100%), input mode, audio on/off, launch arguments (one per
line, with `%EXE%`/`%DIR%` tokens expanded by `LaunchFactory`),
environment overrides (key=value lines). Changes write through to
DataStore (defaults) or sidecar `profile.json` (per game) and are
picked up on next launch; live-editing a running session's budget
is supported via the HUD menu in M3+ (bridge call, Section 11.2).

### 7.8 Diagnostics

**Purpose:** answer "what happened?" for any game.

**Layout:** header with game selector (defaults to last played);
session history list (date/time, duration, exit code, presented
●/✗, steps, profile — newest first, from `PlaySessionEntity`);
tap a session → detail sheet with its log tail (chunked reader,
Section 16.2), error codes decoded to text; toolbar actions:
**Export diagnostics bundle** (zip: logs + session rows + profile +
device info → SAF create-document or share sheet, Section 16.4),
**Clear logs** (confirm dialog, per game or all).

**Empty state:** "No sessions yet — launch a game and its history
will appear here."

### 7.9 Onboarding (first run)

**Purpose:** reach a playing game without documentation; also the
permissions primer (Section 14).

**Pages (3, swipeable, skippable):**

1. Welcome: what NexArch Shell is (one paragraph), "Games stay where
   they are on your device — NexArch plays them from their own
   folders."
2. Storage access: explains all-files access in plain language
   ("so NexArch can open games anywhere on this device and play
   them in place"), button "Grant access" → system settings intent;
   secondary "Not now" → degraded mode banner (Section 14.4) and
   onboarding continues.
3. Add your first game: buttons "Choose a game folder", "Browse
   files", "I'll add one later" → library (empty state visible).

Completion writes `onboarding_done` (Section 15). Reaching the
library with access granted triggers a one-time scan offer for
known library roots (Downloads) — listing `.exe` folders found,
each with "Add" — never auto-adding.

---

## 8. Import pipeline

"Import" in the Shell means **registering a residing folder as a
library game** (in-place model, Principle 2). The only file-writing
import path is archive extraction, and it writes *in place* — beside
the archive or into a folder the user picks — never into hidden app
storage. Dedupe hashing is read-only. Copying exists solely as the
explicit relocate utility (Section 8.7).

### 8.1 Sources

| Source | Entry point | Payload handling |
|---|---|---|
| Folder | SAF tree picker, or in-app browser pick-mode, or deep link |None — register in place after scan |
| Single `.exe` | document picker / browser "Add to library" | Register its parent folder in place |
| `.zip` archive | document picker / browser / `ACTION_VIEW` | Extract in place (Section 8.5) into `<archive dir>/<stem>/` by default, or a chosen parent as `<parent>/<stem>/`; then register the extracted folder |

Unsupported in v1: `.7z`/`.rar` (Section 22, D3), game installers
(`setup.exe` flows are just generic Win32 exes — they register like
any folder and the user runs the installer as a game session if they
wish; the Shell does not automate installs).

### 8.2 Registration flow (folder / single exe)

1. Resolve source to a real path (Section 14.3). Failure here ends
   the flow with `ImportProblem.SourceUnreachable` before any scan.
2. `ImportPlanner` walks the tree (bounded: depth ≤ 12, entries ≤
   50 000; beyond that, warn and continue with root-biased sampling
   for exe detection but full count flagged approximate).
3. `EngineDetector` classifies (Section 8.3); `PeInspector` reads
   every candidate `.exe` header (machine, subsystem, version info).
4. User confirms executable + title (wizard step 2–3, Section 7.3).
5. Dedupe check (Section 8.4). On conflict: offer "Open existing
   entry" / "Register anyway" (two entries, same exe — legitimate
   for different profiles; library allows it but badges the second).
6. Persist: Room row + sidecar `.nexarch/` in the game folder
   (`profile.json` from chosen preset, `logs/` dir created lazily).
   Registration is atomic at the DB level; a crash between DB row
   and sidecar write reconciles on next launch (sidecar re-created
   from DB profile; Section 10.3).

### 8.3 Engine detection

Heuristic, ordered, confidence-scored (never blocks registration —
worst case `GENERIC_WIN32`):

| Signal | Kind | Confidence |
|---|---|---|
| `librenpython*.dll` under `lib/<platform>/`, or `game/` + `*.rpyc` | Ren'Py | high |
| `libcocos2d.dll` at root or `lib/` | Cocos2d-x | high |
| `<name>_Data/` + `UnityPlayer.dll` | Unity | high |
| `python*.dll` + `.py` sources at root | Ren'Py (from-source) | medium |
| single root `.exe`, no signals | Generic Win32 | — |

Executable ranking: root-level `.exe` first; names matching folder
stem or version-info ProductName next; deprioritise
`unins*`, `setup*`, `redist/`, `DirectX/`, `vcredist*` (listed but
ranked last, with a hint "looks like an installer/helper").

### 8.4 Deduplication

Key: SHA-256 of the chosen executable (streamed, read-only, IO
dispatcher; progress shown for exes > 200 MB — hashing 200 MB costs
seconds, not minutes). Secondary key: canonical residing-folder
path. Collision handling per Section 8.2 step 5. Hash is stored on
the game row and reused by re-link (Section 8.9) and relocate
verification (Section 8.7).

### 8.5 Archive extraction (in place)

- Destination default: `<archive's folder>/<archive stem>/`.
  If that folder exists and is non-empty: wizard offers
  "Extract into it anyway (overwrite confirm)", "Choose another
  folder", "Cancel". Overwrite never deletes unknown files silently:
  colliding entries are overwritten only after explicit confirm.
- Staging: extract into `<dest>.nexarch-tmp/` sibling, then rename
  to `<dest>/` atomically on success. Cancel/crash ⇒ staging folder
  deleted on next launch (Section 5.3); a pre-existing non-empty
  `<dest>/` is never touched by a cancelled run.
- Safety: Zip-Slip guard (every entry canonicalised under staging
  root), symlink/hardlink entries rejected, absolute paths stripped,
  per-entry size sanity vs. archive header, total-size pre-check
  against free space ( `StatFs` ) with a clear error when short.
- Progress: entries done + bytes done/total via `ImportService`
  notification and wizard progress (Section 8.6). Extraction is
  resumable only manually (re-run overwrites staging).
- After extraction: flow continues at Section 8.2 step 2 (scan the
  extracted folder in place → register).

### 8.6 Progress and cancellation model

`ImportEngine` exposes `StateFlow<ImportState>`:
`Idle → Scanning(done,total) → AwaitingConfirm(plan) →
Extracting(doneEntries,totalEntries,bytesDone,bytesTotal) |
Registering → Done(gameId) | Failed(problem) | Cancelled`.
Registration (folder source) traverses Scanning→Registering in
well under a second for typical trees; the UI still renders both
steps so slow SD cards don't look frozen. Cancellation points:
walk loop, hash loop, extraction loop — checked per entry/chunk;
cancel during Registering's DB write is not offered (single-row
transaction, shorter than a frame).

### 8.7 Relocate utility (the only copy path)

From game details (overflow → "Move game…"): pick destination
folder/storage → `RelocateEngine` copies payload with progress +
SHA-256 verify of the executable → on success the library row's
residing path updates and the old folder is offered for deletion
(confirm). On any failure the entry keeps pointing at the intact
original. Exists for SD↔internal moves and for users who *want* a
managed copy; it is never part of import.

### 8.8 Metadata and artwork

Title, in priority order: PE version-info `ProductName` →
`FileDescription` → folder name (de-spaced) → exe stem. Stored on
the game row; user-edited title wins over re-detection forever
(flag `titleCustomised`). Engine kind and machine type from
Section 8.3/`PeInspector`. Size: walked total at registration,
refreshed on details open if stale > 7 days (background, IO).

Cover, in priority order (Section 4.4 `CoverStore`): existing
sidecar `cover.png` → PE icon rasterised (`PeIcon`, Section 4.7) →
first presented frame capture (Section 11.2 `nativeCaptureFrame`
PPM→PNG, offered after first successful present: "Use this frame
as cover?") → placeholder tile with engine glyph + initials.

### 8.9 Missing/moved folders and re-link

On library load (and pull-refresh), the Shell stats each residing
folder + exe. Missing ⇒ state `Missing` (Section 7.2 banner).
Re-link flow: folder picker → scan → if exe hash matches the stored
dedupe key, one-tap confirm re-links; if the user picks a different
folder, treat as new registration but carry over profile + cover.
This is the explicit cost of in-place playback (Principle 2) made
visible and cheap.

---

## 9. Opening files

### 9.1 "Open with NexArch" intent intake

`MainActivity` declares `ACTION_VIEW`/`ACTION_SEND` filters for
`application/x-msdownload` (`.exe`), `application/java-archive`
(not used — reserved), and `application/zip`. A user tapping an
`.exe` in a file manager gets "NexArch Shell" in the chooser;
selecting it routes to the import wizard prefilled at Section 7.3
step 1 (single-exe source), or — via long-press "Run" in the
browser (Section 7.4) — to an ephemeral session. Shared `.zip`
files behave as the archive source. Intents carrying
`content://` URIs are resolved to real paths when all-files access
is granted (Section 14.3); otherwise the user is prompted to grant
access or pick the file again through the browser.

### 9.2 Ephemeral runs ("Run now" without registering)

Browser act sheet → "Run now" builds a `SessionInfo` from global
defaults + the profile preset chosen inline, with sandbox root =
the exe's folder (guest writes land beside the game, like a PC run).
No library row, no sidecar (logs go to a global ephemeral log,
rotated). Ephemeral sessions appear in diagnostics history marked
`ephemeral=true` so an accidental run is still diagnosable, and
offer "Add to library" from the ended-session card.

### 9.3 Recents

The browser's "Recent `.exe`" root lists executables opened/run in
the last 90 days (from session rows + browser opens, capped at 50).
Each row offers Run / Add to library. Recents prune automatically
when their files vanish (checked lazily on display).

### 9.4 What opening files never does

- Never executes anything without an explicit tap (no scan-triggered
  auto-run, ever).
- Never modifies the opened folder for a mere metadata peek:
  `PeInspector` reads headers only. The `.nexarch/` sidecar is
  created only on registration or first play.
- Never follows `.lnk` shortcuts by executing their target silently:
  `.lnk` files display as unsupported with an explanation (parsing
  Windows shortcuts is out of scope for v1).

---

## 10. Library data model and on-device storage layout

### 10.1 Entities

**`GameEntity`** (Room table `games`): `id` (UUID string PK),
`title`, `titleCustomised`, `engineKind`, `engineConfidence`,
`exeRelPath` (relative to residing folder), `folderPath` (absolute
residing folder — the in-place anchor), `folderLabel` (last path
segment, for display when the full path is unwieldy),
`exeSha256`, `sizeBytes`, `sizeMeasuredAt`, `profileId` (FK or
`default`), `state` (`READY|LINK_ONLY|BROKEN|MISSING`),
`createdAt`, `lastPlayedAt`, `playCount`.

**`PlaySessionEntity`** (table `play_sessions`): `id`, `gameId`
(nullable for ephemeral), `startedAt`, `endedAt` (nullable =
crashed/killed, reconciled §5.3), `exitCode` (guest process exit
code when known), `presented`, `framesPresented`, `stepsExecuted`,
`apiCalls`, `profileSnapshot` (JSON), `failureCode` (nullable,
decoded in diagnostics §16), `ephemeral`.

**Profiles** are *not* a Room table: global defaults live in
DataStore (Section 15); per-game profiles live in the game folder's
sidecar `profile.json` (Section 10.3), mirrored into the game row's
`profileId` only as a preset name (Low/Medium/High/Custom). Single
source of truth per game is the sidecar; the DB keeps no profile
blob to go stale.

### 10.2 Session rows and reconciliation

Written at session end by `PlayViewModel` (all counters from bridge
telemetry, Section 11.2). Startup reconciliation: rows with
`endedAt IS NULL` older than process start are closed with
`failureCode = PROCESS_DIED`. Rows are never deleted automatically;
retention pruning (keep last 500/game) runs opportunistically
during library load.

### 10.3 On-device layout

```text
<residing game folder>/                 ← user's game, untouched payload
└── .nexarch/                           ← Shell sidecar (created on register/play)
    ├── profile.json                    ← per-game profile (Section 15)
    ├── cover.png                       ← artwork (Section 8.8)
    └── logs/
        ├── <sessionId>.log             ← per-session engine log (rotated)
        └── last-session.log            ← convenience tail source

<app-private files>/nexarch/
├── staging/                            ← stale extraction temps (Section 5.3)
├── ephemeral-logs/                     ← Section 9.2 runs
└── diagnostics-export/                 ← bundle staging (Section 16.4)

Room DB: filesDir/databases/nexarch.db
Preferences: DataStore file (framework-managed)
```

Why the sidecar lives *inside* the game folder: it travels with the
game (copy the folder to another device/storage and the profile,
cover, and logs come along), it makes "delete the game" a single
folder deletion with no orphaned app data, and it keeps app-private
storage near-empty. Cost: folders are visibly annotated — accepted,
and `.nexarch/` is dot-hidden on Unix-style listings anyway.

### 10.4 Deletion guard rails

"Remove entry and delete game files" (Section 7.2) deletes **only**
the registered residing folder, and only after: (a) double confirm
dialog, (b) path sanity — folder must not be a storage root, must
contain the registered exe (hash match when readable), must not be
an ancestor of another library game's folder, (c) the `.nexarch/`
sidecar is removed with it (same tree). Registration-only removal
touches nothing on disk except the DB row.

### 10.5 Migrations

Room schema version starts at 1 (M1). Rules: additive changes get
`Migration` objects + `MigrationTestHelper` tests (§19); destructive
migrations are forbidden — a column is deprecated and dropped only
two releases later. Sidecar `profile.json` carries its own
`schema` int; unknown-newer schema ⇒ read defaults + in-app notice,
never crash.

---

## 11. Session host and the JNI contract

This section specifies the loading parameters the current bridge
lacks, and everything Kotlin may ask the engine to do. `NexView`'s existing
shape (surface-owned session token, Choreographer frame loop,
touch forwarding codes) is retained; the contract grows around it.

### 11.1 Current bridge surface (verified)

`crates/android-bridge/src/android.rs` exports, for
`dev.nexarch.NexView`: `nativeCreate(surface, w, h, hz): Long`,
`nativeFrame(frameTimeNanos)`, `nativePause`, `nativeResume`,
`nativeDestroy`, `nativeTouch(action, pointerId, x, y)`,
`nativeSetProfileCode(code)`, `nativeReadAudio(samples): Int`,
`nativeAudioAvailable(): Int`. `NexBridge.kt` (Section 4.5) mirrors
exactly this today; the table below is the target contract.

### 11.2 Target native API

Lifecycle (called from `SessionHandle`, never from UI code directly):

| Function | Signature (Kotlin) | Semantics |
|---|---|---|
| `nativeCreate` | `(Surface, SessionParams, width, height, refreshHz): Long` | Creates session, loads exe with params (§11.3), starts engine render thread against the surface. Returns session token (0 = immediate failure; `nativeLastError` carries code). |
| `nativeFrame` | `(frameTimeNanos: Long)` | Advance guest by one display frame (existing). |
| `nativePause` / `nativeResume` | `()` | Existing semantics. |
| `nativeDestroy` | `()` | Destroys session; joins engine thread before returning (existing). |
| `nativeResize` | `(width, height, refreshHz)` | New: resize guest surface without recreating the session (rotation, foldables). No-op while paused, applied on resume. |

Loading/content (new):

| Function | Signature | Semantics |
|---|---|---|
| `nativeCaptureFrame` | `(maxW, maxH): ByteArray?` | Latest presented frame as PNG bytes (cover capture, §8.8); null if nothing presented yet. |
| `nativeLastError` | `(): Int` | Last bridge error code (decoded §16.3). |
| `nativeGuestExitCode` | `(): Int` | Guest `process_exit_code` semantics (§16.3); -1 = still running/unknown. |

Input (existing + extended):

| Function | Signature | Semantics |
|---|---|---|
| `nativeTouch` | `(action, pointerId, x, y)` | Existing 0=down/1=up/2=move codes. |
| `nativeKey` | `(scanCode, down: Boolean)` | New: physical/soft keyboard → guest key events (§12.3). |
| `nativeGamepad` | `(deviceId, axis*, buttons*)` | New in M5: batched gamepad state packet (§12.2). Packed `FloatArray`/ints to avoid per-event JNI chatter. |

Audio (existing + extended):

| Function | Signature | Semantics |
|---|---|---|
| `nativeReadAudio` | `(ShortArray): Int` | Existing drain. |
| `nativeAudioAvailable` | `(): Int` | Existing queue depth. |
| `nativeSetAudioEnabled` | `(enabled: Boolean)` | New: mixer gate for mute/background (§13). |
| `nativeAudioStats` | `(): LongArray` | New: `[underruns, framesRead, framesDropped]` for telemetry. |

Tuning/telemetry (new):

| Function | Signature | Semantics |
|---|---|---|
| `nativeSetProfileCode` | `(code: Int)` | Existing (0 Low/1 Med/2 High) — reinterpreted as preset selector synced with `ProfilePresets` (§4.3). |
| `nativeSetStepBudget` | `(stepsPerFrame: Int)` | New: custom budgets from profile editor (§7.7). |
| `nativeTelemetry` | `(): LongArray` | New: `[stepsExecuted, apiCalls, framesPresented, presentedFlag, sessionMs]` — backs HUD + session rows. |
| `nativeSetEnv` | `(key, value)` / `nativeClearEnv` | New: per-session environment overrides for the guest process view (profile editor §7.7). Applied at create time only. |
| `nativeDrainLog` | `(maxBytes: Int): String` | New: pops chunked engine log text for `DiagnosticsStore` (§16.2). Empty string when nothing pending. |

### 11.3 `SessionParams` bundle (the loading parameters)

Passed to `nativeCreate` as a small immutable Kotlin data class,
serialised across JNI as a `StringArray` (ordered keys, no JNI
object-graph pain) or a single JSON string — decided in M2
implementation (recommend: typed `StringArray` of `key=value`
pairs for schema stability; see Appendix A for the frozen key list):

- `exe` — absolute path of the executable inside the residing folder.
- `workdir` — residing folder (guest current directory).
- `sandbox` — identical to `workdir` in the in-place model: the
  engine's `C:\` maps to this folder (same convention as the desktop
  harness's `prepare_cocos_game` / sandbox-root setup). Guest writes
  therefore land beside the game.
- `args` — repeatable; launch arguments from the profile (§7.7),
  with `%EXE%`/`%DIR%` token expansion done in `LaunchFactory`.
- `env.<name>` — repeatable environment overrides.
- `profile` — preset code + custom step budget (mirrors the two
  setter natives; create-time snapshot, setters adjust live).
- `title` — display title for engine window/dialogue fallbacks.

Sandbox note: because playback is in place, there is no writable
overlay and no override — `sandbox` always equals the residing
folder (Decision D5, Section 22). Guest saves and settings land in
the real game folder, exactly as on a PC.

### 11.4 Surface resize and frame pacing

`NexView.surfaceChanged` currently recreates the session on size
change. Target behaviour: size changes go through `nativeResize`
(session survives rotation); recreate only when the `Surface`
object itself is replaced (surfaceDestroyed→Created cycle).
Frame pacing stays Choreographer-driven (`nativeFrame` per vsync,
refresh rate passed at create/resize) — the engine already treats
the long-running harness's step budget per frame; profile budgets
map 1:1 onto that model.

### 11.5 Threading and destroy-path safety

`nativeDestroy` joins the engine thread (existing contract from
`NexView.stopSession`). Call sites: `surfaceDestroyed` (framework
thread — prompt in practice), play-screen exit path (main thread,
runs while user watches the exit card — acceptable sub-second join),
and `SessionHandle` teardown on error. If profiling (M2 exit
criteria) shows main-thread jank, destruction moves to the bridge
executor with a `CompletableDeferred` completion signal and the UI
shows the exit card immediately. This is the only planned
deviation risk in the session host; it is instrumented from day one
via a `destroyMs` telemetry field.

### 11.6 Error model

Bridge errors are `Int` codes (Appendix A.2): `0` ok,
`1` load failure (bad exe/workdir), `2` bad params, `3` surface
invalid, `4` guest exited early, `5` internal. `SessionHandle`
maps codes to `SessionError` sealed types with user-facing text
(§16.3); raw codes always preserved in diagnostics. JNI methods
never throw across the boundary for engine failures — exceptions
are reserved for programming errors (null surface, wrong thread)
and crash loudly in debug builds only.

---

## 12. Input system

### 12.1 Touch → guest mouse

Modes (per-game profile, §7.7; default by engine kind):

- **Direct** (default Ren'Py/generic): touch point = guest cursor
  position (scaled surface→guest coordinates), down/up = click.
  Multi-touch: first pointer drives cursor; second simultaneous
  pointer = right-click (configurable).
- **Relative drag** (default Unity/action): finger drag moves cursor
  relatively (trackpad-style, sensitivity setting);
  tap = left-click, two-finger tap = right-click, long-press hold =
  mouse-down hold (for drag operations in engines/tools).
- **Touch controls overlay** (§7.6): on-screen buttons/joystick
  forwarding as mouse/key events; layouts per game.

Coordinate mapping is done in Kotlin before `nativeTouch` (guest
surface size known from bridge telemetry/config), keeping the
existing 0/1/2 action codes unchanged.

### 12.2 Gamepad

Physical controllers (Bluetooth/USB) via Android `InputDevice` +
`KeyEvent`/`MotionEvent` in the play activity, batched into
`nativeGamepad` packets at vsync cadence while any pad is connected
(M5). Standard mapping (A/B/X/Y, sticks, dpad) forwards to the
guest XInput surface the engine already implements host-side.
Pad connect/disconnect mid-session is supported (events just start
or stop arriving). On-screen gamepad emulation is explicitly out of
scope (touch controls cover that need).

### 12.3 Keyboard

- Physical/Bluetooth keyboards: `onKeyDown/onKeyUp` in the play
  activity → `nativeKey(scanCode, down)`; scan-code passthrough
  (guest sees PC scan codes).
- Soft keyboard: shown only from the menu ("Show keyboard") or when
  the guest requests text input (engine-side text-input requests
  surface as a bridge flag polled with telemetry in M5+; until then,
  manual toggle only). Soft keys are forwarded as key events, not
  committed text, matching how the engine's console/input shims
  consume keys today.

### 12.4 Focus and edge cases

Input forwarding is active only while: play destination visible,
session resumed, and no menu/editor overlay capturing touches
(editor §7.6 captures exclusively). Stylus pointers map as touch
pointer 0 with pressure ignored in v1. Multi-window/split-screen:
surface letterbox handling makes coordinates correct by
construction; split-screen play pauses the session (Android
lifecycle) rather than running in a tile smaller than 480p.

---

## 13. Audio path

The bridge's `nativeReadAudio` exists today with no Kotlin
consumer; this section wires it.

### 13.1 `AudioEngine` design

- Owned by the play session (created with `SessionHandle`, torn
  down on destroy). One `AudioTrack`:
  `AudioAttributes(USAGE_GAME, CONTENT_TYPE_MUSIC)`,
  `MODE_STREAM`, sample rate from bridge config (engine mixer rate;
  queried once at session start via telemetry, default 44100),
  mono-or-stereo as reported, `ENCODING_PCM_16BIT`.
- Consumer loop (dedicated thread, `.audio-engine` name — never the
  main thread): while session audible, pull
  `nativeAudioAvailable()`; when > 0, `nativeReadAudio(buf)` into a
  reused `ShortArray` (32 KiB chunks) and `track.write(...)` in
  blocking mode. When empty: `track.pause()` + flush-on-resume
  pattern to avoid busy-spin and stale-buffer playback after
  underruns.
- Buffer sizing: `minBufferSize × 2` target (~90 ms) — CPU
  rasterisation jitter makes larger buffers sound safer than on
  native games; latency class setting (Section 15) can halve it.

### 13.2 Policies

- **Mute:** profile toggle → `nativeSetAudioEnabled(false)` (mixer
  drops work, consumer idles) — no AudioTrack teardown, instant.
- **Backgrounding:** activity pause → `nativePause` stops guest
  audio generation at the source; consumer thread exits its loop
  and track pauses. No audio bleeds into other apps, ever.
- **Underruns:** counted via `nativeAudioStats`; ≥1 during a
  session flips the HUD audio indicator amber and is recorded on
  the session row. Sustained underruns auto-suggest (snackbar on
  exit) "Quality drops audio fidelity — Medium profile may run
  smoother" only when the profile is High.
- **Focus:** `AudioManager` focus request (transient duck) on
  session start; abandon on destroy. Phone-call ducking is
  therefore automatic and boring.

### 13.3 Verification (M2 exit criteria)

Instrumented smoke (Section 19): session with a fixture that
generates a 440 Hz tone via the guest audio path; assert samples
drain (framesRead > 0) and underrun counter stays 0 over 10 s on
the reference device.

---

---

## 14. Storage permissions and Android version behaviour

The in-place playback model decides this section:
the engine needs **real filesystem paths** with fast random access
(the Rust bridge opens game files with `std::fs`; routing every
open through SAF `content://` IPC would be slow and would require a
Kotlin shim layer that copies content anyway — the opposite of the
product definition). Therefore the Shell's primary grant is
**all-files access**, with SAF used as a discovery/picking mechanism
whose results are converted to real paths.

### 14.1 Manifest declarations

```xml
<uses-permission android:name="android.permission.MANAGE_EXTERNAL_STORAGE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_DATA_SYNC" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />
<uses-permission android:name="android.permission.VIBRATE" />
```

No `INTERNET` permission is declared, ever (Principle 6). No
`READ_MEDIA_*` permissions are declared — they are unnecessary once
all-files access is the model, and declaring them would only add
denial paths. `NexArchApplication` also sets
`android:requestLegacyExternalStorage` **only** if a future
back-port needs it; on targetSdk 35 it is ignored and is not
declared (Decision D1).

### 14.2 Grant acquisition flow (onboarding page 2, §7.9)

1. Check `Environment.isExternalStorageManager()`.
2. If false: primary button fires
   `Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION` with
   `package:` URI; rationale text shown beforehand in-app (the
   system screen itself has no rationale slot).
3. On return (`onResume`), re-check. Granted → continue onboarding
   (page 3) and set `storageAccessGranted` (Section 15).
4. Refused/skipped → degraded mode (Section 14.4) with banner;
   a persistent Settings row ("Storage access — tap to grant",
   Section 7.7) lets the user grant later without reinstalling.

### 14.3 Resolving real paths

Three intake routes, one resolver (`util/Paths.kt` +
`domain/import` source resolution):

| Route | Input | Resolution |
|---|---|---|
| All-files access granted | real path from the in-app browser or a remembered folder | Used as-is; canonicalised (`File.canonicalPath`) for storage in DB |
| SAF tree URI (picker) | `content://com.android.externalstorage.documents/tree/<volume>:<path>` | Parse volume id: `primary` → `/storage/emulated/0/`; UUID volumes (SD cards) → `/storage/<uuid>/`. Verify the resolved dir exists and is readable; if the volume is not mounted, error is `SourceUnreachable` with "SD card not mounted?" text |
| SAF document URI (single file, e.g. shared `.exe`) | `.../document/<volume>:<path>` | Same volume mapping; parent folder becomes the residing folder |

Persistable URI permissions (`takePersistableUriPermission`) are
taken for every SAF grant the Shell keeps (library roots, re-link
targets) even though real paths are the durable form — they let the
browser keep showing those trees in degraded mode (Section 14.4)
and survive volume-letter changes better than raw paths.
`folderPath` stored in DB is always the resolved real path; the
tree URI string is stored alongside (`treeUri` column) for
re-resolution after media changes.

### 14.4 Degraded mode (grant refused)

Fully functional subset, clearly bannered:

- Library works for games residing in app-private storage
  (extracted-to-app archives land in `files/nexarch/imports/` in
  this mode — the one place payload *is* app-managed, because the
  user refused the access that in-place needs; extraction target
  chooser hides "beside the archive" in this mode).
- Browser shows app-private + SAF-granted trees only.
- Import by SAF folder picker still registers **in place** for
  trees the user granted (paths resolved per Section 14.3) — play
  works because the bridge opens real paths the resolver produced;
  if a path stops resolving, the game goes `Missing` with re-link.
- Every write outside granted trees fails with `SourceUnreachable`
  text naming the missing grant — never a raw `SecurityException`
  toast/stack.

### 14.5 Version behaviour matrix

| Android | minSdk/targetSdk behaviour the Shell relies on |
|---|---|
| 8.0–9.0 (26–28) | `MANAGE_EXTERNAL_STORAGE` does not exist as such; runtime `WRITE_EXTERNAL_STORAGE` path is used instead (grant check branches on SDK ≥ 30). Scoped storage not enforced. |
| 10 (29) | Scoped storage opt-out available; Shell uses all-files path when granted (targetSdk unaffected). |
| 11–12 (30–31) | All-files access via settings intent (Section 14.2). SAF tree grants persistable. `POST_NOTIFICATIONS` not yet a runtime permission. |
| 13 (33) | `POST_NOTIFICATIONS` runtime request before starting `ImportService` (ask once, at first import — not at onboarding). |
| 14–15 (34–35) | Foreground-service `dataSync` type + timeout rules honoured (§17.3). Partial media access (`READ_MEDIA_VISUAL_USER_SELECTED`) is irrelevant — not declared. 16 KB page-size devices: engine `.so` built with 16 KB alignment (Section 18.4). |

`minSdk` stays 26 (existing); SDK-branched code lives solely in
`util/Paths.kt` (`hasAllFilesAccess()`, `resolveTreeUri(uri)`) so
the rest of the app is version-blind.

### 14.6 Library roots

Settings → Library lists watched roots (default: granted all-files
≠ root itself — roots are concrete folders: `Downloads`, user-picked
trees, SD-card game folders). Roots feed: browser shortcut row
(Section 7.4), first-run add suggestions (§7.9), and re-link search
hints (§8.9). Removing a root never unregisters games under it — it
only removes the shortcut (their entries go `Missing` only when the
folders themselves vanish).

---

## 15. Settings catalogue

Every persisted key in the Shell, exhaustively.
Storage: global keys in DataStore (`SettingsRepository`, §4.4);
per-game keys in sidecar `profile.json` (§10.3) seeded from the
matching global defaults at registration. "Bridge" column names the
Section 11.2 native that consumes the value (or "—" for Shell-only).

### 15.1 Global keys

| Key | Type | Default | Range / values | Bridge |
|---|---|---|---|---|
| `onboarding_done` | Boolean | false | — | — |
| `storage_access_granted` | Boolean | false | mirrors §14.2 check result cache | — |
| `library_roots` | StringSet (tree URIs + paths) | {} | user-managed (§14.6) | — |
| `default_profile_preset` | Enum | Medium | Low/Medium/High | `nativeSetProfileCode` |
| `default_step_budget` | Int | 60000 | 1 000–500 000 | `nativeSetStepBudget` |
| `resolution_scale` | Float | 1.0 | 0.25–1.0 step 0.05 | create-time params |
| `input_mode_default` | Enum | Direct | Direct/Relative/Overlay | — (Kotlin-side mapping, §12.1) |
| `gamepad_enabled` | Boolean | true | — | `nativeGamepad` feed gate |
| `audio_enabled` | Boolean | true | — | `nativeSetAudioEnabled` |
| `audio_latency_class` | Enum | Balanced | Low/Balanced | AudioTrack buffer sizing (§13.1) |
| `hud_default` | Boolean | false | — | — (PlayViewModel initial state) |
| `hud_refresh_ms` | Int | 250 | 100–1000 | telemetry poll cadence |
| `log_level` | Enum | Info | Error/Warn/Info/Debug/Trace | `nativeDrainLog` verbosity gate (bridge-side) |
| `log_keep_days` | Int | 30 | 1–365 | DiagnosticsStore pruning (§16.2) |
| `allow_rotation_in_play` | Boolean | false | — | activity orientation (§7.5) |
| `keep_screen_on` | Boolean | true | — | window flag (existing behaviour) |
| `env_overrides` | Map\<String,String\> | {} | key=value lines (§7.7) | `nativeSetEnv` at create |
| `confirm_before_delete_files` | Boolean | true | — | §10.4 guard (cannot be disabled below double-confirm; key exists to allow *adding* a third typed confirm — effectively fixed true in UI) |
| `check_library_on_launch` | Boolean | true | — | §8.9 stat sweep on library load |
| `auto_cover_from_first_frame` | Boolean | true | — | §8.8 capture prompt default |

### 15.2 Per-game profile keys (`profile.json`)

Same shape as the profile-relevant globals, with per-game defaults
derived from engine kind at registration (`ProfilePresets`, §4.3):

| Key | Type | Default (by engine) | Notes |
|---|---|---|---|
| `preset` | Enum | Medium (Unity: Medium; Ren'Py: Medium; Cocos: Low; Generic: Medium) | selector in §7.7 |
| `step_budget` | Int | preset value; Cocos Low=20000 | slider 1k–500k |
| `resolution_scale` | Float | 1.0 | |
| `input_mode` | Enum | Ren'Py: Direct; Unity: Relative; others: Direct | §12.1 |
| `touch_layout` | JSON | engine default layout (§7.6) | M5 editor output |
| `audio_enabled` | Boolean | true | |
| `args` | List\<String\> | [] | `%EXE%`/`%DIR%` expansion (§11.3) |
| `env` | Map | {} | |
| `allow_rotation` | Boolean | false | overrides global in play |
| `schema` | Int | 1 | §10.5 versioning |

### 15.3 Validation and UX rules

- Out-of-range persisted values (hand-edited `profile.json`,
  downgraded app) clamp to range at read time and log a diagnostics
  note — never crash, never silently reset unrelated keys.
- Slider-backed keys show live numeric summaries ("60 000 steps /
  frame") formatted with grouping separators.
- `env_overrides`/`args` editors reject empty keys and lines
  starting with `#` are comments (stripped on save, preserved
  nowhere — editor shows plain lines only).
- Reset-to-defaults exists per group in Settings and per game in
  the profile editor; both are confirm-dialog actions.

---

## 16. Diagnostics, logging, and crash reporting

Principle: a failed game must explain itself inside
the app, in the user's language, with evidence attached.

### 16.1 Signal sources

| Source | Content | Cadence |
|---|---|---|
| Bridge log ring (`nativeDrainLog`) | Engine/Win32-layer log lines with level + module tags | Drained by diagnostics pump (below) |
| Session telemetry (`nativeTelemetry`) | steps, api calls, frames presented, presented flag, fps derivation | 250 ms while playing (HUD) |
| Session rows (Room) | exit code, durations, failure code (§10.2) | At session end |
| Shell's own log | import/planner/extraction events, path resolution results | As events occur |
| Process death marker | previous run ended without clean shutdown | Next launch (§16.5) |

### 16.2 Log pipeline and storage

- A `LogPump` coroutine (started with the application, IO
  dispatcher) drains `nativeDrainLog(64 KiB)` every 500 ms while a
  session is active, 5 s while idle-but-session-alive, else stops.
  Lines are tagged `game=<id|ephemeral> session=<id>`.
- Storage: sidecar `.nexarch/logs/<sessionId>.log` during play;
  on session end, rotated into place and `last-session.log` updated
  (symlink replaced by copy on filesystems without symlink support
  in app dirs — sidecar lives in the game folder on shared storage,
  where symlinks *are* available; copy fallback keeps it portable).
  Ephemeral runs: `files/nexarch/ephemeral-logs/` (§10.3).
- Retention: per `log_keep_days` (§15.1); pruning deletes oldest
  session logs first, never the current session's, never a log
  attached to a `Failed` session younger than 7 days.
- The diagnostics viewer (§7.8) tails with chunked reads
  (64 KiB windows + "load earlier" paging) — a 200 MB log file must
  never enter memory whole.

### 16.3 Failure taxonomy and presented verdict

`SessionError` decoding (single mapping table, Appendix A.2):

| Condition | User text (summary) | Evidence attached |
|---|---|---|
| Load failure (bad exe path/machine) | "This executable can't be loaded (details)" | `PeInspector` readout + bridge code |
| Guest exited immediately | "The game exited right away (code N)" | session log tail |
| No frame presented (watchdog 10 s of zero presented frames while steps advance) | "The game is running but nothing has been drawn yet" | telemetry snapshot + log tail; suggests profile change |
| No steps advancing (watchdog: steps flat 5 s) | "The game appears stuck" | RIP-adjacent bridge state if available, log tail |
| Audio underruns sustained | "Audio is stuttering at this quality" | underrun count; profile suggestion (§13.2) |
| Surface lost / SD ejected mid-play | "Storage went away mid-game" | last IO error from bridge log |

The **presented verdict** (`presented=true/false`, §10.2) is the
first-class citizen: a session that ends unpresented is labelled
"Did not display" in history — the same honesty rule the desktop
harness follows (never claim success beyond what was printed).

### 16.4 Export bundle

One zip per export action (`DiagnosticsStore`): `<game>-<timestamp>-diagnostics.zip`
containing `sessions.json` (rows), `logs/` (that game's logs,
capped 10 MB total, oldest-tail kept), `profile.json` copy,
`device.txt` (model, Android version, ABI, storage volumes,
Shell version, engine build id), `README.txt` (how to read it +
where to file it). Delivered via SAF create-document (user picks
destination — usually cloud drive folder) or share sheet
(`FileProvider`, §5.1). Export never includes game payload files.

### 16.5 Crash-resilience of the Shell itself

- `NexArchApplication` sets `dirty_shutdown` flag at start, clears
  it on clean `onTrimMemory`-independent graceful path (activity
  destroy without process kill is *not* sufficient — flag cleared
  by a `finally`-style hook on process end is impossible on
  Android; instead: flag set at start, cleared every 30 s while
  foreground + on clean session end; a set flag at next start means
  "previous run died" ⇒ close dangling session rows (§5.3) and show
  a one-time snackbar with a diagnostics deep link).
- Uncaught exceptions in Kotlin are caught at thread level by a
  default handler that writes a tombstone file
  (`diagnostics/crash-<timestamp>.txt`: stack + recent Shell log
  tail) then rethrows — the app still dies, but evidence survives
  and §16.4 export includes it.

---

## 17. Long-running work: extraction service

### 17.1 When it runs

Only for: archive extraction (§8.5) and relocate copies (§8.7) —
operations that can take minutes on large games and must survive
the wizard screen being backgrounded. Folder registration never
uses the service (sub-second to seconds, cancellable in-process).

### 17.2 Contract

- `ImportService` (foreground, `dataSync`): started by
  `ImportViewModel` with a job parcel (source URI/path, destination,
  staging path). Owns `ArchiveExtractor`/`RelocateEngine` execution
  on a single-thread executor; posts progress to both a notification
  (channel `imports`, progress bar + cancel action) and a
  `StateFlow<ImportState>` the wizard observes.
- Notification cancel action sends `ACTION_CANCEL` → cooperative
  cancel flag checked per entry (§8.6); service stops, staging
  folder cleanup runs, wizard state = `Cancelled`.
- Completion posts a one-shot "Import complete — <title>" notification
  (tap → details) and stops the service. Failure posts the §16.3-style
  titled error with the same text as the in-app card.

### 17.3 Platform rules honoured

- Android 12+: FGS started from foreground (wizard visible) —
  always true here; never start from background.
- Android 14+: `dataSync` FGS declared with quota awareness —
  extraction jobs are sized-checked (bytes free, §8.5) and the
  service stops itself cleanly if the system ends it (staging
  cleanup path identical to cancel).
- Android 13+: `POST_NOTIFICATIONS` requested at first import
  (§14.5); if denied, progress shows in-app only and the service
  still runs (notification-less FGS is permitted but downgraded —
  import continues, banner explains).

### 17.4 Wake locks and thermals

A partial wake lock is held **only** while actively extracting
(released per-entry idle intervals > 5 s), because SD writes stall on
sleep more than they save battery. No wake lock during play —
Choreographer + audio already keep the device awake appropriately,
and `FLAG_KEEP_SCREEN_ON` (§5.5) is the play-time mechanism.

---

---

## 18. Build, packaging, and CI

Defines how the Shell is built and shipped, including the Phase-0
namespace cleanup (§18.1).

### 18.1 Phase-0 build cleanup (namespace drift fix)

Concrete changes, all in M0, in one commit:

1. `app/build.gradle.kts`: `namespace = "dev.nexarch"`,
   `defaultConfig.applicationId = "dev.nexarch"`. (Manifest references
   `dev.nexarch.NexActivity` already, so the app identity finally
   matches the live activity.)
2. Delete `app/src/main/java/dev/cpugfx/` (`MainActivity.kt`,
   `GfxView.kt`) and `crates/gfx-android` from the workspace's
   Android build graph; the `cargoNdk` Exec task builds only
   `-p nexarch-android-bridge`.
   **Amendment (completion sweep):** `crates/gfx-android` is retained
   as a workspace member because `nexarch-android-bridge` depends on
   its `AndroidSurface`/FFI implementation; it is removed from the
   direct `cargoNdk -p` build list (built transitively as a
   dependency), and the legacy `dev.cpugfx` Kotlin sources are
   deleted. Deleting the crate itself would break the bridge.
3. `MainActivity` (new host, §3.3) replaces `NexActivity` in the
   manifest in the same commit that deletes `NexActivity.kt`
   (parity checklist in M0 exit criteria) — never two launcher
   activities.
4. `strings.xml`: `app_name` → "NexArch Shell"; all user-visible
   strings move to resources from M0 onward (lint `HardcodedText`
   treated as error in debug builds).

### 18.2 Gradle structure and dependencies

Single `:app` module (Decision D4/D6). Version catalog
(`gradle/libs.versions.toml`) pins every dependency; no version
strings inside module files.

| Dependency | Purpose | Notes |
|---|---|---|
| `androidx.activity:activity-compose` | `ComponentActivity` + Compose hosting | M0 |
| `androidx.compose.bom` + `ui`, `ui-tooling-preview`, `material3` | UI toolkit | BOM-managed versions (M0) |
| `androidx.navigation:navigation-compose` | NavHost graph (§3.4) | M0 |
| `androidx.lifecycle:lifecycle-viewmodel-compose`, `lifecycle-runtime-ktx` | ViewModels + StateFlow collection | M0 |
| `androidx.room:room-runtime`, `room-ktx`, KSP `room-compiler` | Library DB (§10) | M1 |
| `androidx.datastore:datastore-preferences` | Settings (§15) | M3 |
| `org.jetbrains.kotlinx:kotlinx-coroutines-android` | Structured concurrency (§3.2) | M0 |
| `androidx.core:core-ktx` | `ContextCompat`, SAF helpers | M1 |
| `androidx.documentfile:documentfile` | `DocumentFile` tree walking (degraded mode, pickers) | M1 |

Kotlin 2.x with Compose compiler plugin; `jvmTarget 17` retained.
KSP (Room) replaces KAPT. Compose compiler reports/`metrics`
destination files enabled in debug only.

### 18.3 Native build integration

- Existing `cargoNdk` Exec task (verified in current
  `app/build.gradle.kts`) is retained with three changes:
  (a) builds only `nexarch-android-bridge`; (b) working dir is the
  workspace root (`cpu/`), output `android/app/src/main/jniLibs`;
  (c) honour `-PskipCargo` for hand-copied `.so` during fast UI
  iteration (already implemented — kept).
- Debug vs release: `cargoNdk` builds `--release` today for both
  AGP variants; from M0 it builds `--release` for the `release`
  AGP build type and debug profile (`cargo ndk … build` without
  `--release`, `[profile.dev]` trimmed: `debug = false` for size)
  for `debug`, selected by a `variant` property the Exec task reads
  from AGP (`tasks.withType` on `merge*JniLibFolders` prerequisites
  via `preBuild` as today, plus per-variant `cargoNdk<Variant>`
  tasks registered in the android-components DSL).
- The `nexarch-android-bridge` crate gains the Section 11.2 natives
  in M2; Kotlin signature changes and Rust changes land in the same
  commit, guarded by the instrumented smoke test (§19.3).

### 18.4 Packaging rules

- ABI: `arm64-v8a` only (existing `abiFilters`; the engine has no
  32-bit fallback — kept and documented in-app on x86 devices:
  install-time Play/GitHub gating by ABI is automatic).
- `extractNativeLibs=false` (AGP default): the bridge `.so` loads
  from the APK at install time — faster first launch, and required
  for 16 KB alignment to take effect on page-size-16K devices.
- 16 KB page size: the `cargoNdk` Exec env sets
  `RUSTFLAGS=-C link-arg=-Wl,-z,max-page-size=16384`; verified in M6
  by `readelf -lW libnexarch_android_bridge.so | grep LOAD` showing
  `Align 0x4000` on every segment, plus a `zipalign -v` check in CI.
- Release signing: keystore from CI secrets (never committed);
  local release builds use `~/.android/debug.keystore` only when
  `-PdebugSigning` is passed explicitly. Keystore path/passwords via
  `gradle.properties` env indirection (`signingStorePassword` from
  properties/env, never literals).
- R8 (from M6): `isMinifyEnabled=true` for release with these keeps
  (full `proguard-rules.pro`):

  ```proguard
  # JNI entry points are invoked by name from native code.
  -keepclassmembers class dev.nexarch.bridge.NexBridge {
      <methods>;
  }
  -keep class dev.nexarch.bridge.NexBridge { <init>(...); }
  # Room-generated code is referenced reflectively.
  -keep class androidx.room.** { *; }
  -dontwarn androidx.room.paging.**
  ```

  `nativeCreate` et al. are `object`/`class` members of the single
  `NexBridge` facade (§4.5) precisely so this one keep block covers
  the whole JNI surface. Verified in M6 by an R8 release smoke run
  (instrumented, §19.3) — a stripped `nativeCreate` must fail CI,
  not fail users.

### 18.5 CI changes (`.github/workflows/ci.yml` android job)

Existing job (NDK 27.2 + cargo-ndk → `cargo ndk build` →
`assembleDebug`) is extended, not replaced:

1. After `gradle assembleDebug`: `gradle testDebugUnitTest` (the
   §19.2 JVM suite) — unit failures fail the job.
2. `gradle assembleRelease` (unsigned until M6 signing lands;
   unsigned artifacts still upload for inspection).
3. Upload `app-debug.apk` and `app-release-unsigned.apk` as job
   artifacts (name includes commit short-sha).
4. Toolchain hygiene fix (observed in first CI runs): the
   `dtolnay/rust-toolchain` "stable" resolution currently lands on
   a `1.100.0-x86_64` toolchain *without* the `rustfmt`/`clippy`
   components installed, silently no-opping the fmt/clippy steps.
   The job gains an explicit step
   `rustup component add rustfmt clippy` after toolchain install so
   those steps actually run (they remain non-blocking per the M0
   ci.yml decision, but they must produce signal).
5. The manual `game-harness.yml` workflow is untouched by this
   plan; the Shell's own instrumented tests (§19.3) run on a
   self-hosted ARM64 device runner when available, and are marked
   as a separate optional job so they never block PRs.

---

## 19. Testing strategy

Evidence rule carried over from the engine side: suites run *all*
targets in CI (`--all-targets`), because the `opengl_phase1`
base-collision regression survived months of `--lib`-only local runs.
The Shell's testing mirrors that rule.

### 19.1 JVM unit tests (`src/test`, run by `testDebugUnitTest` in CI)

| Test file | Covers | Implements |
|---|---|---|
| `PeInspectorTest` | synthetic PE32/PE32+ fixtures (x86/x64, version strings present/absent, truncated headers) | §8.3 |
| `EngineDetectorTest` | Ren'Py/Cocos/Unity fixture trees (in-memory file lists) | §8.3 |
| `ImportPlannerTest` | exe ranking, ambiguous roots, dedupe-key computation inputs, `ImportProblem` mapping | §8.2 |
| `LaunchFactoryTest` | `%EXE%`/`%DIR%` expansion, args/env assembly, sandbox=workdir rule | §11.3 |
| `ProfilePresetsTest` | preset budgets, per-engine defaults, clamping (§15.3) | §15.2 |
| `SettingsRepositoryTest` | DataStore round-trip, out-of-range clamping, defaults migration | §15 |
| `GameDaoTest` (Robolectric) | CRUD, search, state transitions, session-row reconciliation (§5.3) | §10, §16 |
| `ArchiveExtractorTest` | zip-slip rejection, staging+rename atomicity, cancel cleanup, pre-existing-dest refusal | §8.5 |
| `RelocateEngineTest` | hash-verify failure keeps original linked | §8.7 |
| `LibraryViewModelTest` | StateFlow emissions for empty/populated/search states | §7.1 |
| `PathsTest` | SAF tree/document URI → real path mapping incl. SD UUID volumes, degraded-mode branches | §14.3 |

### 19.2 UI tests (Compose, Robolectric + instrumented subset)

- Library empty/populated/search-zero states render and act
  (tap → details navigation argument correct).
- Import wizard: source→scan→confirm step transitions with fake
  planner outputs; error card rendering per `ImportProblem` variant.
- Settings: every §15.1 row round-trips through its editor widget;
  profile editor writes sidecar `profile.json` (Robolectric temp dir).
- Onboarding: grant-skip path lands in degraded mode with banner;
  grant path (via injected `hasAllFilesAccess` stub) proceeds.

### 19.3 Instrumented tests (device/emulator arm64, non-blocking job §18.5.5)

| Test | Assertion |
|---|---|
| `NexBridgeSmokeTest` | `nativeCreate` with fixture exe (tiny Win32 PE from `tests/compatibility` fixtures) reaches first frame callback or clean coded error — never a hang/crash |
| `AudioEngineTest` | §13.3 tone-drain check on device |
| `ImportFlowTest` | `tiny_game.zip` fixture → import wizard → library row exists → folder on disk has `.nexarch/profile.json` |
| `ReleaseSmokeTest` (M6) | R8 release APK: bridge loads, session creates (guards §18.4 keep rules) |

### 19.4 Manual QA script (per milestone, recorded in PR description)

The three reference games from `runtime_compat_mapping.md`, copied
to the device under `/storage/emulated/0/Games/`:

1. Register each in place via folder picker; verify detection
   (Ren'Py ×2 trees, Unity ×1), titles, sizes.
2. Play 60 s each at Medium; record presented verdict + fps from HUD.
3. Background at 30 s, foreground; session continues.
4. Move one folder (rename) externally; relaunch Shell → `Missing`;
   re-link via §8.9 → Ready; play again.
5. Export diagnostics bundle (§16.4); unzip on desktop; verify
   contents list.

### 19.5 Performance gates (reference device, M6)

- Library cold start (500 games): first frame < 800 ms.
- Folder registration scan (10k files, SD card): < 5 s with progress.
- Import wizard hash of 500 MB exe: progress updates ≥ 2 Hz.
- Play: input-to-photon (touch → presented frame) within 2 frames
  at Medium on the reference device (manual spot-check via HUD
  timestamps; recorded, not CI-asserted).

---

## 20. Milestones and acceptance criteria

Sequencing only — every milestone's items are fully specified in
the sections named; nothing is "to be designed later".

### M0 — Scaffold and hygiene (§18.1, §3.3)

- [ ] §18.1 build cleanup: namespace/applicationId `dev.nexarch`;
      delete `dev.cpugfx` Kotlin + `gfx-android` from the Android
      build graph.
- [ ] `MainActivity` Compose host + NavHost skeleton (§3.3–3.4) with
      placeholder library (empty state) destination; theme (§6).
- [ ] `NexArchApplication` + `AppContainer` (§3.6); `NexBridge`
      facade declaring today's exact native set.
- [ ] Interim profile presets (20k/60k/120k constants, §4.3) wired
      to the existing `nativeSetProfileCode` so play still works
      end-to-end through the new host.
- Acceptance: `assembleDebug` green in CI; manual run reaches the
  skeleton library; old spinner flow demonstrably replaced;
  `NexActivity.kt` deleted with parity checklist signed off in the
  PR description (surface, immersive, keep-screen-on, touch codes).

### M1 — Library, storage, permissions (§7.1, §10, §14)

- [ ] Room DB + repositories (§10.1) behind `LibraryRepository`.
- [ ] Library screen (§7.1) + details screen (§7.2) over real data.
- [ ] Onboarding + all-files grant flow (§14.2), `Paths` resolver
      (§14.3), degraded mode (§14.4), browser read-only (§7.4).
- [ ] Thin registration: folder picker → scan-lite (exe presence +
      size) → DB row (§8.2 without dedupe/detection polish).
- Acceptance: grant flow works on API 30 and 35 emulators; library
  persists across process death; browser lists real storage paths;
  §7.2 Missing state reachable by renaming a folder.

### M2 — Import pipeline and first play (§8, §11, §13, §16)

- [ ] Full planner/detector/inspector (§8.2–8.4), import wizard
      (§7.3), `ImportService` + in-place extraction (§8.5, §17).
- [ ] JNI `SessionParams` (§11.2–11.3) in Rust + Kotlin same-commit;
      `LaunchFactory`, `SessionHandle`; play screen (§7.5) with
      `nativeResize` (§11.4) replacing session-recreate-on-rotate.
- [ ] `AudioEngine` wired (§13) incl. telemetry counters.
- [ ] `LogPump` basic drain → per-session log file (§16.2);
      failed-start card in play (§7.5 Failed state).
- Acceptance: `tiny_game.zip` import→play→first frame (§19.3);
  audio drains without underruns on reference device (§13.3);
  a deliberately broken exe (text file renamed `.exe`) yields the
  titled load-failure card, not a black screen.

### M3 — Settings and profiles (§15)

- [ ] DataStore + full §15.1 catalogue; §15.2 sidecars;
      settings + profile-editor screens (§7.7); live step-budget
      via `nativeSetStepBudget`.
- Acceptance: kill process mid-play → relaunch → every setting and
  per-game profile intact (automated §19.1 SettingsRepositoryTest
  + manual check); hand-corrupted `profile.json` clamps, app lives.

### M4 — Diagnostics (§16)

- [ ] Session history + viewer + export (§7.8, §16.4); HUD (§7.5);
      watchdog verdicts (§16.3); crash marker + tombstone (§16.5);
      retention pruning (§16.2).
- Acceptance: induced no-frame fixture shows "Did not display" +
  watchdog card; export zip opens on desktop with expected contents;
  §19.4 step 5 passes.

### M5 — Input completion (§12, §7.6)

- [ ] Relative-drag mode tuning (§12.1), touch-controls editor
      (§7.6, layouts in sidecar), gamepad `nativeGamepad` (§12.2),
      soft-keyboard toggle + guest text-input prompts (§12.3).
- Acceptance: Ren'Py fixture playable touch-only start→advance→save
  (save file appears in residing folder); USB pad drives the Unity
  fixture's menus; editor layout persists per game across restarts.

### M6 — Release hardening (§18.4)

- [ ] R8 + signing + 16 KB alignment verification; CI release job
      (§18.5); performance gates (§19.5); accessibility audit (§6.6).
- Acceptance: signed release APK installs and passes
  `ReleaseSmokeTest`; `readelf` alignment check green in CI;
  §19.5 gates recorded on reference device.

### M7 — Polish and distribution

- [ ] Cover capture prompt (§8.8), recents (§9.3), re-link polish
      (§8.9), relocate utility UI (§8.7/§7.2 overflow).
- [ ] GitHub Release workflow: signed APK attached per tag; README
      screenshots/GIFs; in-app About links (§7.7).
- Acceptance: §19.4 full manual script green on all three reference
  games; tagged release draft contains installable APK.

**Definition of done (every milestone):** JVM suite green in CI
(§19.1), touched screens have §19.2 coverage, no new raw Views
outside `NexView`/play, no new permission without a §14 entry, no
new setting without a §15 row.

---

## 21. Risks and mitigations

| Risk | Impact | Mitigation (where specified) |
|---|---|---|
| All-files access refused by OEMs/power users | Degraded mode only | §14.4 degraded mode is a designed path, not an error; SAF in-place still works for granted trees |
| Play Store policy on `MANAGE_EXTERNAL_STORAGE` | Cannot list on Play | Distribution is GitHub Releases APK (Decision D2); Play is out of scope by decision |
| SD card ejected/removal mid-play | Guest IO errors, possible save corruption in guest folder | §16.3 "storage went away" verdict; sidecar writes are atomic (§10.3); user guidance in details screen for SD-resident games |
| User moves/deletes game folder | `Missing` entries | §8.9 re-link by exe hash; library load stat-sweep (§15.1 `check_library_on_launch`) |
| 50k-file folder scans slow import | Wizard appears hung | Bounded walk + streamed progress (§8.2/§8.6); root-biased sampling beyond caps |
| Zip bombs / pathological archives | Disk fill, hangs | Entry-count + total-size sanity + free-space pre-check (§8.5); staged extraction, cancel anytime |
| `nativeDestroy` join janks UI | Exit-path ANR risk | Instrumented `destroyMs` (§11.5); pre-designed move to bridge executor if profiling trips |
| Thermal throttling on long sessions | fps decay | Profile budgets + resolution scale (§15); HUD makes decay visible; no background work during play except audio thread |
| SAF volume mapping edge cases (adopted storage, dual apps) | `SourceUnreachable` false negatives | Resolver verifies existence/readability and reports precisely (§14.3); all-files path unaffected |
| Sidecar `.nexarch/` visible in game folder | User confusion | Documented in onboarding §7.9 page 1 + details screen; dot-prefixed name; deletion semantics §10.4 |
| Guest writes race with user's file manager edits | Save corruption (user's own doing) | Documented PC-identical behaviour (§11.3); no locking claims |
| 16 KB page-size devices reject misaligned `.so` | Install/load failure on new devices | §18.4 alignment flag + CI `readelf`/zipalign gates (M6) |
| R8 strips JNI entry point | Release-only crash | Single-facade keep rules + `ReleaseSmokeTest` gate (§18.4, §19.3) |

---

## 22. Decisions log (all questions resolved)

| # | Decision | Rationale (one line) |
|---|---|---|
| D1 | All-files access is the primary storage grant; no `requestLegacyExternalStorage`, no `READ_MEDIA_*` | In-place playback needs real paths; media permissions add denial paths without adding capability (§14) |
| D2 | GitHub Releases APK is the distribution channel; Play Store out of scope | All-files access + emulator-class app face Play policy review; sideloading is the intended audience path (§18.4, §21) |
| D3 | Archives: `.zip` only | Streaming extraction with zero native dependencies; the `ArchiveExtractor` interface isolates a future 7z addition (§8.1) |
| D4 | Single-activity Compose app (no multi-activity split, no incremental Views migration) | Session/surface handoff safety (§3.3); the Views prototype is small enough to replace outright in M0 |
| D5 | Guest sandbox root is always the residing folder; no overlay, no override | In-place playback is the product definition (Principle 2); saves behave PC-identically (§11.3) |
| D6 | Manual DI via `AppContainer`; no Hilt/Dagger | Object graph is small; explicit wiring, no KSP beyond Room (§3.6) |
| D7 | `minSdk` stays 26, `targetSdk` 35 | Matches current scaffold; version branching isolated in `Paths` (§14.5) |
| D8 | No `INTERNET` permission, ever; diagnostics leave the device only by explicit user share/export | Offline principle (§1.5); §16.4 export is user-initiated |
| D9 | Library identity = residing folder path + exe SHA-256; identity survives renames only via re-link (§8.9), never via opaque internal IDs alone | Folders are the user's ground truth (Principle 1) |
| D10 | Per-game profile source of truth is the in-folder sidecar; DB stores no profile blob | Travels with the game, survives reinstall (§10.1/§10.3) |

---

## 23. Appendices

### A.1 `SessionParams` wire format (frozen for M2)

`nativeCreate` receives a `StringArray` of `key=value` entries
(values may contain `=`; split on first `=`). Keys:

```text
exe=<absolute path>            workdir=<residing folder>
sandbox=<residing folder>      title=<display title>
profile.preset=<0|1|2>         profile.steps=<int>
res.scale=<float>              arg.0=<arg0>  arg.1=<arg1> ...
env.<NAME>=<value>             (repeatable)
```

Indexed `arg.N` preserves order and empty-string arguments, which a
single space-joined string cannot. Unknown keys are ignored by the
bridge (forward-compatible); missing `exe`/`workdir`/`sandbox`
⇒ bridge error 2 (§A.2).

### A.2 Bridge error codes (frozen)

| Code | Name | Shell mapping (§16.3) |
|---|---|---|
| 0 | OK | — |
| 1 | LOAD_FAILED | "can't be loaded" card + PE readout |
| 2 | BAD_PARAMS | internal error card; diagnostics deep link prefilled |
| 3 | SURFACE_INVALID | transient — recreate session once, then error card |
| 4 | GUEST_EXITED_EARLY | "exited right away (code N)" |
| 5 | INTERNAL | generic failure card + full log attached |

### A.3 Room schema (v1)

```sql
CREATE TABLE games (
  id TEXT PRIMARY KEY, title TEXT NOT NULL, titleCustomised INTEGER NOT NULL,
  engineKind TEXT NOT NULL, engineConfidence REAL NOT NULL,
  exeRelPath TEXT NOT NULL, folderPath TEXT NOT NULL, folderLabel TEXT NOT NULL,
  treeUri TEXT, exeSha256 TEXT NOT NULL, sizeBytes INTEGER NOT NULL,
  sizeMeasuredAt INTEGER NOT NULL, presetName TEXT NOT NULL,
  state TEXT NOT NULL, createdAt INTEGER NOT NULL,
  lastPlayedAt INTEGER, playCount INTEGER NOT NULL DEFAULT 0);
CREATE INDEX idx_games_lastplayed ON games(lastPlayedAt DESC);
CREATE INDEX idx_games_exeSha ON games(exeSha256);
CREATE INDEX idx_games_folder ON games(folderPath);

CREATE TABLE play_sessions (
  id TEXT PRIMARY KEY, gameId TEXT REFERENCES games(id) ON DELETE SET NULL,
  startedAt INTEGER NOT NULL, endedAt INTEGER, exitCode INTEGER,
  presented INTEGER NOT NULL, framesPresented INTEGER NOT NULL,
  stepsExecuted INTEGER NOT NULL, apiCalls INTEGER NOT NULL,
  profileSnapshot TEXT NOT NULL, failureCode INTEGER, ephemeral INTEGER NOT NULL);
CREATE INDEX idx_sessions_game ON play_sessions(gameId, startedAt DESC);
```

### A.4 Manifest additions (full fragment)

```xml
<uses-permission android:name="android.permission.MANAGE_EXTERNAL_STORAGE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE" />
<uses-permission android:name="android.permission.FOREGROUND_SERVICE_DATA_SYNC" />
<uses-permission android:name="android.permission.POST_NOTIFICATIONS" />

<activity android:name="dev.nexarch.MainActivity" ... >
  <!-- existing LAUNCHER filter retained -->
  <intent-filter>
    <action android:name="android.intent.action.VIEW" />
    <category android:name="android.intent.category.DEFAULT" />
    <category android:name="android.intent.category.BROWSABLE" />
    <data android:mimeType="application/x-msdownload" />
    <data android:mimeType="application/zip" />
    <data android:scheme="content" />
    <data android:scheme="file" />
  </intent-filter>
</activity>

<service android:name="dev.nexarch.service.ImportService"
    android:foregroundServiceType="dataSync" android:exported="false" />

<provider android:name="androidx.core.content.FileProvider"
    android:authorities="${applicationId}.fileprovider" android:exported="false"
    android:grantUriPermissions="true">
  <meta-data android:name="android.support.FILE_PROVIDER_PATHS"
             android:resource="@xml/file_paths" />
</provider>
```

Deep links: `nexarch://play/{gameId}`, `nexarch://import`,
`nexarch://diagnostics/{gameId}` — routed in `MainActivity`
`onNewIntent` to the NavHost (singleTop), also serving §16.5
crash-marker recovery links.

### A.5 Glossary

| Term | Meaning |
|---|---|
| **Residing folder** | The folder on device storage where a game's files actually live; the Shell plays from it in place and never copies it |
| **Sidecar** | The `.nexarch/` folder inside a residing folder holding `profile.json`, `cover.png`, `logs/` (§10.3) |
| **Registration** | Creating a library entry for a residing folder (the Shell's word for "import" in the in-place model) |
| **Ephemeral run** | A session launched from the browser without registering (§9.2) |
| **Step budget** | Guest instructions executed per displayed frame (profile knob, §15) |
| **Presented** | The engine presented at least one frame to the surface (session verdict, §16.3) |
| **Re-link** | Re-pointing a `Missing` entry at a moved folder (§8.9) |
| **Relocate** | Optional explicit copy-move of a game folder with hash verification (§8.7) — the only copy path |

### A.6 Implementation checklist (final)

| # | Capability | Implemented in | Verified by |
|---|---|---|---|
| 1 | Persistent game library (Room) + in-place import | §7.1, §7.2, §8, §9, §10 | §19.1 planner/detector/DAO tests; §19.4 script |
| 2 | Session loading parameters (`SessionParams`) | §11.2, §11.3, §4.3 `LaunchFactory` | §19.1 `LaunchFactoryTest`; §19.3 bridge smoke |
| 3 | Compose UI structure + navigation | §3.3–3.5, §5, §6, §7 | §19.2 UI tests; M0 acceptance |
| 4 | Persisted settings + per-game profiles | §15, §10.3 sidecars | §19.1 settings tests; M3 acceptance |
| 5 | Storage permissions model | §14, §7.9 | §19.1 `PathsTest`; API 30/35 emulator checks (M1) |
| 6 | Audio playback consumer (`AudioEngine`) | §13, §11.2 audio natives | §19.3 `AudioEngineTest` |
| 7 | Unified `dev.nexarch` namespace | §18.1, §18.3–18.5 | CI android job green (M0); `ReleaseSmokeTest` (M6) |
| 8 | Diagnostics, logging, and export | §16, §7.8, §7.5 HUD | §19.4 steps 2–5; M4 acceptance |

### A.7 Appendix F — Reference code skeletons (normative shapes)

These listings are the exact shapes M0–M3 implement; signatures are
frozen by Appendix A.1/A.2, bodies follow the layering rules of §3.1.

**F.1 `bridge/NexBridge.kt`** — the only file declaring JNI methods:

```kotlin
package dev.nexarch.bridge

/** Single facade for every native call into nexarch-android-bridge.
 *  Nothing else in the app may declare `external fun`. */
object NexBridge {
    init {
        System.loadLibrary("nexarch_android_bridge")
    }

    // --- lifecycle -------------------------------------------------
    @JvmStatic external fun nativeCreate(
        surface: android.view.Surface,
        params: Array<String>,          // SessionParams wire format, A.1
        width: Int, height: Int, refreshHz: Float,
    ): Long                              // 0 = failed; see nativeLastError

    @JvmStatic external fun nativeFrame(frameTimeNanos: Long)
    @JvmStatic external fun nativePause()
    @JvmStatic external fun nativeResume()
    @JvmStatic external fun nativeDestroy()
    @JvmStatic external fun nativeResize(w: Int, h: Int, refreshHz: Float)

    // --- content / errors ------------------------------------------
    @JvmStatic external fun nativeCaptureFrame(maxW: Int, maxH: Int): ByteArray?
    @JvmStatic external fun nativeLastError(): Int          // codes: A.2
    @JvmStatic external fun nativeGuestExitCode(): Int      // -1 = running

    // --- input ------------------------------------------------------
    @JvmStatic external fun nativeTouch(action: Int, pointerId: Int, x: Float, y: Float)
    @JvmStatic external fun nativeKey(scanCode: Int, down: Boolean)
    @JvmStatic external fun nativeGamepad(packed: FloatArray)

    // --- audio ------------------------------------------------------
    @JvmStatic external fun nativeReadAudio(samples: ShortArray): Int
    @JvmStatic external fun nativeAudioAvailable(): Int
    @JvmStatic external fun nativeSetAudioEnabled(enabled: Boolean)
    @JvmStatic external fun nativeAudioStats(): LongArray   // [underruns, read, dropped]

    // --- tuning / telemetry -----------------------------------------
    @JvmStatic external fun nativeSetProfileCode(code: Int)
    @JvmStatic external fun nativeSetStepBudget(stepsPerFrame: Int)
    @JvmStatic external fun nativeTelemetry(): LongArray
        // [steps, apiCalls, framesPresented, presented(0/1), sessionMs]
    @JvmStatic external fun nativeDrainLog(maxBytes: Int): String
}
```

**F.2 `SessionParams` + `LaunchFactory` (domain/session):**

```kotlin
/** Everything the bridge needs to load a game. Built once per launch
 *  by LaunchFactory; serialised per Appendix A.1. */
data class SessionParams(
    val exe: String,                 // absolute path inside residing folder
    val workdir: String,             // residing folder
    val sandbox: String = workdir,   // always == workdir (Decision D5)
    val title: String,
    val args: List<String> = emptyList(),
    val env: Map<String, String> = emptyMap(),
    val presetCode: Int = 1,
    val stepBudget: Int = 60_000,
    val resolutionScale: Float = 1.0f,
) {
    fun toWire(): Array<String> =
        buildList {
            add("exe=$exe"); add("workdir=$workdir"); add("sandbox=$sandbox")
            add("title=$title")
            add("profile.preset=$presetCode"); add("profile.steps=$stepBudget")
            add("res.scale=$resolutionScale")
            args.forEachIndexed { i, a -> add("arg.$i=$a") }
            env.forEach { (k, v) -> add("env.$k=$v") }
        }.toTypedArray()
}

object LaunchFactory {
    fun build(game: Game, profile: GameProfile, settings: Settings): SessionParams {
        val dir = game.folderPath
        fun expand(raw: String) = raw
            .replace("%EXE%", "${dir}/${game.exeRelPath}")
            .replace("%DIR%", dir)
        return SessionParams(
            exe = "${dir}/${game.exeRelPath}",
            workdir = dir,
            title = game.title,
            args = profile.args.map(::expand),
            env = settings.envOverrides + profile.env,
            presetCode = profile.preset.code,
            stepBudget = profile.stepBudget,
            resolutionScale = profile.resolutionScale,
        )
    }
}
```

**F.3 Import state machine (`domain/import/ImportState.kt`):**

```kotlin
sealed interface ImportState {
    data object Idle : ImportState
    data class Scanning(val done: Int, val total: Int) : ImportState
    data class AwaitingConfirm(val plan: ImportPlan) : ImportState
    data class Extracting(
        val doneEntries: Int, val totalEntries: Int,
        val bytesDone: Long, val bytesTotal: Long,
    ) : ImportState
    data object Registering : ImportState
    data class Done(val gameId: String) : ImportState
    data class Failed(val problem: ImportProblem) : ImportState
    data object Cancelled : ImportState
}

sealed interface ImportProblem {
    data object SourceUnreachable : ImportProblem      // §8.1 step 1
    data object NoExecutable : ImportProblem
    data class MultipleExecutables(val candidates: List<String>) : ImportProblem
    data object UnsupportedArchive : ImportProblem      // non-zip archive
    data object NotEnoughSpace : ImportProblem
    data object DuplicateHash : ImportProblem           // §8.4
    data object ExtractionUnsafe : ImportProblem        // zip-slip etc.
}
```

**F.4 `GameEntity` (Room, `data/db/GameEntity.kt`):**

```kotlin
@Entity(
    tableName = "games",
    indices = [
        Index("exeSha256"), Index("folderPath"),
        Index("lastPlayedAt", name = "idx_games_lastplayed"),
    ],
)
data class GameEntity(
    @PrimaryKey val id: String,               // UUID
    val title: String,
    val titleCustomised: Boolean,
    val engineKind: String,                   // EngineKind.name
    val engineConfidence: Float,
    val exeRelPath: String,                   // relative to folderPath
    val folderPath: String,                   // absolute residing folder
    val folderLabel: String,
    val treeUri: String?,                     // SAF grant, §14.3
    val exeSha256: String,
    val sizeBytes: Long,
    val sizeMeasuredAt: Long,
    val presetName: String,                   // Low/Medium/High/Custom
    val state: String,                        // READY/LINK_ONLY/BROKEN/MISSING
    val createdAt: Long,
    val lastPlayedAt: Long?,
    val playCount: Int,
)
```

### A.8 Appendix G — Milestone task checklists (file-level)

**M0 — Scaffold and hygiene**

- [ ] `namespace`/`applicationId` → `dev.nexarch` (§18.1)
- [ ] Delete `dev/cpugfx/*.kt`; remove `gfx-android` from `cargoNdk` task
- [ ] `gradle/libs.versions.toml` created; all deps moved into it
- [ ] `NexArchApplication.kt` (composition root, crash marker §16.5)
- [ ] `AppContainer.kt` (DB placeholder graph)
- [ ] `MainActivity.kt`: `ComponentActivity`, edge-to-edge, immersive port
- [ ] `ui/theme/Color.kt`, `Type.kt`, `Theme.kt`, `Dimens.kt`
- [ ] NavHost skeleton: library (empty state), settings stub, play stub
- [ ] `NexBridge.kt` with current 9 natives; `NexView` moved to `ui/play/`
- [ ] Interim `ProfilePresets` (20k/60k/120k) + spinner-parity play path
- [ ] Delete `NexActivity.kt` + manifest swap (same commit)
- [ ] CI: `testDebugUnitTest` + APK artifacts (§18.5); rustup components step

**M1 — Library, storage, permissions**

- [ ] `GameEntity`, `GameDao`, `NexDatabase` (v1, Appendix A.3)
- [ ] `LibraryRepository` impl + `domain/model/Game.kt`
- [ ] `LibraryScreen` + `LibraryViewModel` (grid, search, sort, states §7.1)
- [ ] `GameDetailsScreen` skeleton (metadata rows, states, §7.2)
- [ ] `OnboardingScreen` (3 pages, §7.9) + `onboarding_done` key
- [ ] `Paths.kt`: `hasAllFilesAccess()`, `resolveTreeUri`, volume mapping
- [ ] `FileBrowserScreen` read-only browse mode + pick-mode plumbing (§7.4)
- [ ] Thin registration path (picker → scan-lite → DB row)
- [ ] Library stat-sweep → `MISSING` state (§8.9, `check_library_on_launch`)
- [ ] `PathsTest` + `GameDaoTest` (§19.1); Robolectric wired

**M2 — Import pipeline and first play**

- [ ] `PeInspector.kt` + fixtures (x86/x64/version-info/truncated)
- [ ] `EngineDetector.kt` + fixture trees
- [ ] `ImportPlanner.kt` + `ImportPlan`/`ImportProblem` (F.3)
- [ ] `Hashing.kt` (streaming SHA-256, progress ≥2 Hz on 500 MB)
- [ ] `ArchiveExtractor.kt` (staging, zip-slip guard, §8.5)
- [ ] `ImportService.kt` + notifications (§17), `ImportWizardScreen`
- [ ] Rust: `SessionParams` parse (A.1), `nativeResize`,
      `nativeCaptureFrame`, `nativeLastError`, `nativeGuestExitCode`,
      `nativeTelemetry`, `nativeDrainLog`, `nativeSetStepBudget`,
      `nativeSetAudioEnabled`, `nativeAudioStats`
- [ ] `LaunchFactory`, `SessionHandle` (serialised bridge executor)
- [ ] `PlayScreen` + `PlayViewModel` (§7.5 states incl. watchdog cards)
- [ ] `AudioEngine` (§13) + `AudioEngineTest`
- [ ] `LogPump` basic drain → sidecar session logs (§16.2)
- [ ] `NexBridgeSmokeTest`, `ImportFlowTest` (§19.3)

**M3 — Settings and profiles**

- [ ] `Settings.kt` + DataStore `SettingsRepository` (all §15.1 keys)
- [ ] `GameProfile` + `ProfilePresets` (per-engine defaults, §15.2)
- [ ] Sidecar `profile.json` read/write (atomic, schema-clamped §10.5)
- [ ] `SettingsScreen` (groups §7.7) + `SettingRow` component
- [ ] `ProfileEditorScreen` (preset, sliders, args/env editors)
- [ ] Live `nativeSetStepBudget` from HUD menu
- [ ] `SettingsRepositoryTest`, `ProfilePresetsTest`, `LaunchFactoryTest`

**M4 — Diagnostics**

- [ ] `PlaySessionEntity` writes + start-up reconciliation (§10.2)
- [ ] `DiagnosticsStore`: rotation, retention pruning (§16.2)
- [ ] `DiagnosticsScreen` + session detail + log viewer (chunked tail)
- [ ] Export bundle zip (§16.4) via SAF + share sheet (`FileProvider`)
- [ ] HUD overlay (§7.5) fed by `nativeTelemetry`
- [ ] Failure taxonomy cards (§16.3), watchdog timers
- [ ] Crash tombstone (§16.5) + previous-run-died snackbar

**M5 — Input completion**

- [ ] Relative-drag mode + sensitivity (§12.1)
- [ ] `TouchControls` overlay (cursor/buttons/zones) + editor (§7.6)
- [ ] Per-game `touch_layout` persistence (§15.2)
- [ ] `nativeGamepad` batching + pad connect/disconnect (§12.2)
- [ ] Soft-keyboard toggle; guest text-input flag polling (§12.3)
- [ ] Stylus-as-pointer-0 mapping; split-screen pause behaviour (§12.4)

**M6 — Release hardening**

- [ ] R8 enable + `proguard-rules.pro` (§18.4 verbatim)
- [ ] Signing config (env/keystore), unsigned→signed CI path
- [ ] 16 KB alignment: `RUSTFLAGS` in `cargoNdk`, `readelf` gate
- [ ] `ReleaseSmokeTest` in CI (§19.3)
- [ ] Performance gates (§19.5) measured + recorded
- [ ] Accessibility audit (§6.6): TalkBack pass, 1.3× font pass

**M7 — Polish and distribution**

- [ ] First-frame cover capture prompt (§8.8) + `CoverStore`/`PeIcon`
- [ ] Recents root (§9.3); re-link UX polish (§8.9)
- [ ] `RelocateEngine` + details-screen move flow (§8.7)
- [ ] GitHub Release workflow (tag → signed APK asset)
- [ ] README media (screenshots/GIF), About screen licences (§7.7)
- [ ] §19.4 full manual script on the three reference games

### A.9 Appendix H — Manual QA scripts (verbatim)

**H.1 Onboarding + first game (M1/M2 gate)**

1. Fresh install → onboarding page 1 → "Grant access" → system
   settings → enable all-files → Back → page 3 shown, grant
   recognised without restart.
2. Re-run with skip: degraded banner visible on library; browser
   shows app-private only; no crash anywhere.
3. Rotate device on every onboarding page: state (page, grant
   status) survives.
4. Kill process on page 2 (recents swipe) → relaunch → onboarding
   resumes at page 2, `onboarding_done` still false.

**H.2 Reference-game script (extends §19.4)**

1. Copy the three reference trees to `/storage/emulated/0/Games/`.
2. Add each via Library → Add game → folder → pick → wizard:
   verify engine badge (Ren'Py/Ren'Py/Unity), suggested exe is the
   launcher, size matches desktop `du` within 1%.
3. Play each 60 s at Medium: screenshots via HUD capture; record
   `presented`, fps, steps/s in the PR description.
4. Open each game's folder in an external file manager: confirm
   `.nexarch/profile.json` exists, no other files were added by
   registration alone.
5. Rename one folder externally → relaunch → that card shows
   `Missing`; re-link through details → same folder (new name) →
   hash match confirm → Ready; play again.
6. Rename the chosen exe inside the folder → details shows stylised
   `Broken` banner → "Choose executable…" → pick the renamed file →
   Ready.
7. Export diagnostics for the Unity game → unzip on desktop:
   `sessions.json` parses, `logs/` ≤ cap, `device.txt` correct,
   no `.exe`/game files inside the bundle.

**H.3 Play-session abuse cases**

1. Background during play for 60 s → foreground: same frame, no
   audio burst of stale samples.
2. Rotate mid-play (allow-rotation profile): session survives,
   surface resizes, no black frames > 2.
3. Plug/unplug USB gamepad mid-session (M5): input starts/stops
   without restart.
4. Eject SD card mid-session (SD-resident game): titled storage
   error card (§16.3), session row records failure code, Shell
   itself stays responsive.
5. System low-memory kill during extraction: relaunch → staging
   folder cleaned, no partial library entry, wizard source
   re-pickable.

**H.4 Accessibility pass (M6 gate)**

1. TalkBack on: library cards announce title/engine/state; HUD
   buttons labelled; import progress announces percentage at
   deciles.
2. Font scale 1.3×: no clipped card text; settings rows wrap.
3. Switch-access (if available on reference device): play menu
   reachable without touch coordinates.

### A.10 Appendix I — Build and service listings

**I.1 Target `app/build.gradle.kts`** (M0 state, §18.2–18.4 applied):

```kotlin
plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.ksp)
}

android {
    namespace = "dev.nexarch"
    compileSdk = 35

    defaultConfig {
        applicationId = "dev.nexarch"
        minSdk = 26
        targetSdk = 35
        versionCode = 1
        versionName = "0.1.0"
        ndk { abiFilters += listOf("arm64-v8a") }   // engine is aarch64-only
    }

    buildTypes {
        debug {
            // Debug pictures: unminified, debuggable .so.
        }
        release {
            isMinifyEnabled = true                  // M6; keep rules §18.4
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro",
            )
            signingConfig = signingConfigs.getByName("release")
        }
    }

    signingConfigs {
        create("release") {
            // Values injected from env/CI secrets; absent locally
            // falls back to debug signing only with -PdebugSigning.
            if (project.hasProperty("signingStoreFile")) {
                storeFile = file(project.property("signingStoreFile") as String)
                storePassword = project.property("signingStorePassword") as String
                keyAlias = project.property("signingKeyAlias") as String
                keyPassword = project.property("signingKeyPassword") as String
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions { jvmTarget = "17" }
    buildFeatures { compose = true }

    sourceSets["main"].jniLibs.srcDirs("src/main/jniLibs")
    packaging {
        jniLibs { useLegacyPackaging = false }      // extractNativeLibs=false
    }
}

// Build nexarch-android-bridge with cargo-ndk into jniLibs.
// Skip with -PskipCargo when the .so was copied in by hand.
if (!project.hasProperty("skipCargo")) {
    val repoRoot = rootProject.projectDir.parentFile
    fun cargoNdkTask(variant: String, release: Boolean) =
        tasks.register<Exec>("cargoNdk$variant") {
            group = "build"
            description = "Builds nexarch-android-bridge for arm64-v8a ($variant)"
            workingDir = repoRoot
            environment(
                "RUSTFLAGS",
                "-C link-arg=-Wl,-z,max-page-size=16384",   // §18.4
            )
            val cmd = mutableListOf(
                "cargo", "ndk", "-t", "arm64-v8a",
                "-o", "android/app/src/main/jniLibs",
                "build",
            )
            if (release) cmd += "--release"
            cmd += listOf("-p", "nexarch-android-bridge")
            commandLine(cmd)
        }
    val debugTask = cargoNdkTask("Debug", release = false)
    val releaseTask = cargoNdkTask("Release", release = true)
    tasks.named("preDebugBuild") { dependsOn(debugTask) }
    tasks.named("preReleaseBuild") { dependsOn(releaseTask) }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.navigation.compose)
    implementation(libs.androidx.compose.bom)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.compose.ui)
    implementation(libs.androidx.compose.material3)
    implementation(libs.androidx.room.runtime)
    implementation(libs.androidx.room.ktx)
    implementation(libs.androidx.datastore.preferences)
    implementation(libs.androidx.documentfile)
    implementation(libs.kotlinx.coroutines.android)
    ksp(libs.androidx.room.compiler)
    debugImplementation(libs.androidx.compose.ui.tooling)
}
```

**I.2 Rust bridge additions** (`crates/android-bridge/src/android.rs`, M2;
signatures normative, bodies follow §11.5–11.6):

```rust
/// Parse the A.1 wire format into a SessionParams struct.
/// Unknown keys ignored; missing exe/workdir/sandbox -> BAD_PARAMS (2).
fn parse_session_params(pairs: &[String]) -> Result<SessionParams, i32> { /* … */ }

#[no_mangle]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeResize(
    _env: JNIEnv<'_>, _class: JClass<'_>, w: jint, h: jint, hz: jfloat,
) {
    with_session(|s| s.resize(w.max(1) as u32, h.max(1) as u32, hz));
}

#[no_mangle]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeLastError(
    _env: JNIEnv<'_>, _class: JClass<'_>,
) -> jint {
    LAST_ERROR.with(|c| c.get())            // codes frozen in A.2
}

#[no_mangle]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeTelemetry(
    mut env: JNIEnv<'_>, _class: JClass<'_>,
) -> jintArray {
    let t = with_session(|s| s.telemetry()).unwrap_or_default();
    let arr = env.new_int_array(5).expect("telemetry array");
    let _ = env.set_int_array_region(arr, 0, &[
        t.steps as i32, t.api_calls as i32, t.frames_presented as i32,
        t.presented as i32, t.session_ms as i32,
    ]);
    arr.into_raw()
}

#[no_mangle]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeDrainLog(
    mut env: JNIEnv<'_>, _class: JClass<'_>, max_bytes: jint,
) -> jstring {
    let text = LOG_RING.with(|r| r.borrow_mut().drain(max_bytes.max(0) as usize));
    env.new_string(text).expect("log string").into_raw()
}

#[no_mangle]
pub extern "system" fn Java_dev_nexarch_bridge_NexBridge_nativeSetStepBudget(
    _env: JNIEnv<'_>, _class: JClass<'_>, steps: jint,
) {
    with_session(|s| s.set_step_budget(steps.max(1) as u64));
}
```

Note the JNI class path changes to `dev.nexarch.bridge.NexBridge`
with the §4.5 facade (M2 renames the existing
`Java_dev_nexarch_NexView_*` exports in the same commit as the
Kotlin move — old names are deleted, never aliased).

**I.3 `bridge/AudioEngine.kt` skeleton** (full policy in §13):

```kotlin
/** Drains nexarch mixer PCM into an AudioTrack. One instance per
 *  play session; started/stopped by SessionHandle. */
class AudioEngine(
    private val bridge: NexBridgeFacade,      // NexBridge object
    private val scope: CoroutineScope,
) {
    private var track: AudioTrack? = null
    private var job: Job? = null

    fun start(sampleRate: Int, channels: Int) {
        val minBuf = AudioTrack.getMinBufferSize(
            sampleRate,
            if (channels == 2) AudioFormat.CHANNEL_OUT_STEREO
            else AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        track = AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build())
            .setAudioFormat(AudioFormat.Builder()
                .setSampleRate(sampleRate)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setChannelMask(if (channels == 2)
                    AudioFormat.CHANNEL_OUT_STEREO
                    else AudioFormat.CHANNEL_OUT_MONO)
                .build())
            .setBufferSizeInBytes(minBuf * 4)   // ~90ms at 44.1k stereo
            .setTransferMode(AudioTrack.MODE_STREAM)
            .build()
        track?.play()
        job = scope.launch(Dispatchers.IO) { drainLoop() }
    }

    private suspend fun drainLoop() {
        val chunk = ShortArray(8192)
        while (isActive) {
            val avail = bridge.nativeAudioAvailable()
            if (avail <= 0) { delay(5); continue }
            val n = bridge.nativeReadAudio(chunk)
            if (n > 0) track?.write(chunk, 0, n, AudioTrack.WRITE_BLOCKING)
        }
    }

    fun stop() {
        job?.cancel(); job = null
        track?.pause(); track?.flush(); track?.release(); track = null
    }
}
```

**I.4 `service/ImportService.kt` skeleton** (contract in §17):

```kotlin
/** Foreground dataSync service for in-place archive extraction
 *  and relocate copies. Started only from the import wizard. */
class ImportService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var job: Job? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val spec = intent?.parcelable<ImportJobSpec>(EXTRA_SPEC) ?: stopSelf(startId)
        startForeground(NOTIF_ID, buildNotification(spec, 0, 0), ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        job = scope.launch {
            try {
                extractor.extract(spec) { done, total, bytes, bytesTotal ->
                    updateNotification(spec, done, total)
                    ImportBus.publish(ImportState.Extracting(done, total, bytes, bytesTotal))
                }
                finishOk(spec)
            } catch (e: CancellationException) {
                cleanupStaging(spec); finishCancelled(spec)
            } catch (e: ImportProblemException) {
                finishFailed(spec, e.problem)
            } finally {
                stopForeground(STOP_FOREGROUND_REMOVE); stopSelf(startId)
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() { job?.cancel(); scope.cancel() }
    override fun onBind(intent: Intent?): IBinder? = null
}
```

*End of plan. Implementation begins at M0 (§20).*



