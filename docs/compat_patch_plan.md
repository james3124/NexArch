# NexArch — Compatibility Reports & Hot Patch Packs

> **Status:** plan, 2026-12-11. Companion to `docs/kotlin_shell_plan.md`
> (the Shell), `docs/runtime_compat_mapping.md` (what the engine
> emulates), `docs/opcode_mapping.md` (CPU core). This document plans
> the feedback loop between a failing game on a user's device and a
> fixed engine, **without** requiring the user to download a whole
> new APK for every compatibility fix:
>
> 1. The engine hits something it doesn't implement — an unknown
>    opcode, an unsupported Win32 API, a missing DLL export, a loader
>    quirk.
> 2. The Shell turns that moment into a compact, structured
>    **compatibility report** and offers one tap: "File compatibility
>    report". The report goes to a dedicated GitHub repository used
>    as a public log (`NexArch-compat-logs`, issues only).
> 3. We fix it. Where the fix is data-shaped (an API stub, an opcode
>    skip recipe, a loader quirk), it ships as a signed
>    **compat patch pack** (`.nexarchpatch`) the user downloads once
>    and imports in-app. The game runs fixed — no APK update.
> 4. Where the fix needs real engine code, it lands in the next
>    engine release as usual, and the patch pack is marked
>    superseded.

**Temporary by design:** the logs repository and the patch packs are
an interim channel. Reports accumulate there as a searchable log;
each pack exists only until its fix is rolled into an engine build,
at which point the pack is retired (see §7).

---

## 1. Constraints this design must respect

Inherited from the Shell plan — non-negotiable here:

| Constraint | Source | Consequence |
|---|---|---|
| No `INTERNET` permission, offline-first (Principle 6) | Shell §1.5, Decision D8 | The app cannot POST to GitHub itself. Filing is a **handoff**: prefilled browser URL or share sheet (§3). |
| No telemetry, no accounts, diagnostics leave the device only by explicit user action | Shell §1.4, §16.4 | Every report is one explicit tap; nothing auto-sends, ever. |
| No game payload in any export | Shell §16.4 | Reports contain engine facts (opcodes, API names, counts), never game files or bulk log dumps. |
| UI or it didn't happen (Principle 7) | Shell §1.5 | Filing, patch import, patch management are all taps on screens. |
| Release APK is sideloaded/signed-margin | Shell §18.4 | No Play Core / split-install delivery exists. Patches cannot be native code (§5.1). |

## 2. What counts as a compatibility event

New first-class event kinds, alongside the §16.3 verdict taxonomy.
Each is recorded on the session row and is *fileable*:

| Event | Bridge source | Example |
|---|---|---|
| `UNKNOWN_OPCODE` | CPU core reports an unimplemented opcode (encoding, length, step count, RIP neighbourhood registers) | `0F 38 F2`, encountered 41 times before the guest hung |
| `UNSUPPORTED_API` | Win32 layer has no handler for a called API | `GetProcAddress` → `SomeMissingExport` in `kernel32` |
| `MISSING_EXPORT` | Loader resolves a DLL import the engine doesn't provide | `libmissing.dll!FooSoundInit` |
| `LOADER_REJECT` | PE rejected for a quirk we misjudge (subsystem, machine, bounds) | PE32+ with truncated resource dir |
| `GUEST_HANG_SUSPECT` | Stuck-watchdog verdict with the last API/opcode evidence attached | steps flat 5 s after `D3D11CreateDevice` |

Events are **aggregated per session** (kind + key, count, first/last
seen at step N): a game hitting an unknown opcode 40 000 times
produces one report line, not 40 000.

> **Engine-side recorder (landed 2026-12-14, MF0 of
> `missing_functions_plan.md`):** the aggregation above exists in the
> engine as `CompatEventLog` (`nexarch-common/src/compat.rs`), owned by
> the session and readable via `NexArch::compat_events()`. Wired
> sources: `GetProcAddress` misses → `UNSUPPORTED_API` (key
> `module!symbol`), unresolved static imports → `MISSING_EXPORT`, CPU
> unsupported encodings → `UNKNOWN_OPCODE` (key = faulting instruction
> bytes), PE load failures → `LOADER_REJECT` (key = module name). Both
> growth axes are bounded (distinct-key cap + key-length clamp; overflow
> is counted, never silent). Still open: `GUEST_HANG_SUSPECT` (watchdog
> verdict, Shell side), the §3.3 JSON/Markdown rendering, and the
> session→Shell export path that feeds the Diagnostics screen.

## 3. Filing a report (CP0 — no permission change)

### 3.1 The two handoff paths

1. **Browser handoff (primary).** "File compatibility report" builds
   `https://github.com/<org>/NexArch-compat-logs/issues/new?...`
   with `title`, `labels`, and a `body` rendered from the report
   JSON (human-readable Markdown, §3.3), and opens it with
   `ACTION_VIEW`. The user's browser (with their GitHub login)
   submits it. Zero new permissions; works in airplane-mode
   *preparation* (the URL is ready when connectivity returns —
   actually the browser needs connectivity at submit time; the
   report also stays in Diagnostics for later filing).
2. **Share handoff.** `ACTION_SEND` of a `compat-report-<game>-<ts>.zip`
   (same bundle core as §16.4 exports + `compat.json`) for users who
   file from desktop/other tools.

An optional future path — direct GitHub API submission — would need
`INTERNET` plus a user-supplied token and is explicitly **not** in
v1 (Decisions D11/D12, §9). The payload format is identical either
way, so it can be added later without changing reports.

#### Why there is no token-free API path

GitHub offers **no anonymous issue creation**: every API route to
open an issue requires authentication. The honest options are:

- **Browser session as the credential (path 1 above)** — the only
  flow where no token ever touches the app. The user's existing
  GitHub login in their browser authorizes the submission.
- **OAuth device flow** (`github.com/login/device`) — the user
  approves once with a short code and never pastes a PAT, but the
  app still stores a rotating user token on-device. Approximates
  one-tap in-app filing at the cost of token lifecycle machinery;
  deferred, not v1.
- **Maintainer-token relay** — rejected: a signing credential
  shipped in or reachable from the APK is extractable, and a public
  anonymous relay is a spam magnet with nowhere to host it.

So "without requiring a token from GitHub" means path 1: delegate
authentication to the browser. Any future in-app send reintroduces
a credential by necessity, and then only as an explicit opt-in.

### 3.2 Dedupe before filing

Bodies carry a machine key in the title, e.g.
`[opcode] 0F38F2 · Ren'Py · librenpython3.dll`. Before opening the
browser, the Shell offers "Check for existing reports" which opens
the repo's issue search for that key (`.../issues?q=<key>`). If an
open issue exists, the user lands on it instead of duplicating, and
can comment with their session details. (Search needs connectivity
in the browser — same handoff model.)

### 3.3 Report payload

`compat.json` (and its Markdown rendering):

```json
{
  "kind": "UNKNOWN_OPCODE",
  "key": "0F38F2",
  "count": 41,
  "firstStep": 90210,
  "engine": { "build": "nexarch-0.3.1+git.abc1234", "shell": "0.1.0" },
  "game": { "title": "…", "engineKind": "RENPY", "exeSha256Prefix": "9f2c…" },
  "session": { "presented": true, "steps": 1200441, "apiCalls": 30122,
               "profile": "preset=Medium steps=60000 scale=1.0",
               "audioUnderruns": 0, "failureCode": null },
  "evidence": { "registers": { "rax": "0x0", "rip": "0x4012a0" },
                "lastApis": ["CreateFileW", "ReadFile"] },
  "device": { "model": "…", "android": "15 (API 35)", "abi": "arm64-v8a" },
  "patchesApplied": ["pack:compat-2026-12-11-core#3"]
}
```

Rules: paths are reduced to file *names* (no usernames/dirs), exe
identity is a 16-hex SHA-256 prefix (enough to group reports, not a
fingerprint of the user's copy), logs attach only as the session
*tails already capped by §16.4* when the user chooses the zip path.
URLs keep the body under ~7 000 chars (browser limits): JSON is
summarized, full JSON rides in the zip.

### 3.4 Surfaces

- Play verdict cards (§16.3): compatibility verdicts gain a
  **"File compatibility report"** button next to "View diagnostics".
- Diagnostics screen: per-session "File report" action when the
  session carries a compatibility event; empty state unchanged.
- Settings → Diagnostics: `compat_reports_enabled` (data key,
  default **on** for the *offer*, since filing is always an
  explicit tap; turning it off hides the buttons). No new
  permission either way.

## 4. The logs repository (temporary)

`NexArch-compat-logs` (sibling of the main repo):

- **Issues only.** No code, no branches needed. Issue template with
  the §3.3 fields; labels: `opcode`, `runtime-api`, `loader`,
  `hang`, plus engine-kind labels (`renpy`, `cocos`, `unity`,
  `win32`). Title key (§3.2) is the dedupe/search key.
- **Patch packs are published as Release assets there** (§5.4), one
  release per pack version, with the manifest in the release notes.
- **Lifecycle:** an issue closes when (a) its fix ships in an engine
  build, or (b) a patch pack supersedes it — in case (b) the pack's
  release notes link the issue, and the issue is closed with a
  pointer to the pack. When the last open issue for a key is
  resolved by an engine build, packs covering it are marked
  superseded (§7).
- **Sunset:** when compatibility work matures (or if the volume
  warrants integration into the main repo's issues), the logs repo
  is archived read-only. Nothing in the Shell hard-depends on its
  existence — report filing degrades to the share-zip path if the
  repo is gone.

## 5. Compat patch packs (CP1/CP2)

### 5.1 Why data packs, not code patches

A sideloaded APK cannot hot-swap its native code:

- Android (targetSdk 34+) blocks loading executable .so files from
  writable app storage (W^X); a downloaded native library simply
  will not load.
- The engine is Rust/native — there is no bytecode layer to patch
  (the guest is the only interpreted thing in the process).

So a patch pack is a **signed data bundle** the engine consults at
defined hook points. This covers the most common compatibility
fixes, which are overwhelmingly "return this value / skip this
instruction / ignore this import" shaped. Genuine engine bugs still
need a release — the pack says so in its manifest (`requiresEngine`
range) instead of pretending otherwise.

### 5.2 Pack format

A `.nexarchpatch` is a zip:

```text
manifest.json     pack id, version, issued, signer key id,
                  min/max Shell + engine build, scope
                  (global | per-game exeSha256 prefix), changelog,
                  supersedes (engine builds / issue keys)
api-stubs.json    [{dll, export, result, note}]        → Win32 layer
opcode-skips.json [{encoding, length, effect}]         → CPU core
loader.json       [{dll, exports:[…], action}]         → loader
profiles.json     [{exeSha256Prefix, preset, env}]     → Shell
signature.bin     Ed25519 over manifest.json + payloads
```

Hook semantics:

- **API stubs:** unimplemented `dll!export` returns `result`
  (integer/pointer-sized values, `ERROR_SUCCESS`-style mapping),
  optionally with documented side-effect notes. Unknown exports of
  a *present* DLL and imports of *absent* DLLs both resolve here.
- **Opcode skips:** an unimplemented encoding is skipped with
  `length` bytes consumed and `effect` ∈
  `zero-registers | set-rax:N | preserve-flags`. This makes
  probing/extension opcodes survivable, never silently wrong for
  compute (the manifest must say when an opcode genuinely computes
  — those stay engine-release fixes).
- **Loader quirks:** synthesize a stub DLL with the listed exports,
  or ignore a specific import. Subsystem/machine overrides per exe
  hash.
- **Profiles:** see §8.8-style per-game overrides shipped as data.

### 5.3 Import & activation (Shell-side, CP1)

New flow, mirroring the import wizard's shape ("UI or it didn't
happen"):

1. User downloads a `.nexarchpatch` (browser/release page) or
   receives it via share intent (`application/x-nexarchpatch`,
   `ACTION_VIEW` intake like §9.1).
2. **Import patch** screen: filename → manifest summary (pack id,
   version, scope, changelog, `requiresEngine` vs the installed
   engine build — mismatch is a hard stop with explanation) →
   **signature verification** (Ed25519, bundled release public key;
   failure = titled error card, nothing written).
3. Activate: stored under `filesDir/compat-patches/<pack-id>/`
   (extracted, verified payloads only), listed in
   Settings → Advanced → "Compatibility patches" with per-pack
   enable/disable, remove, and "applied to N sessions" counts.
4. At session create, `LaunchFactory` adds `patch.dir=<path>`
   (highest-priority enabled pack, or a merged staging dir when
   several packs are active — merge rules: later/higher version
   wins per key, logged). Session rows record `patchesApplied`
   (§3.3 payload) so diagnostics stay honest about what ran.

### 5.4 Publishing (maintainer side)

- Packs are built by a small CLI in this repo
  (`tools/packbuild`): takes the JSON payloads + changelog,
  stamps `requiresEngine` from the target engine build, signs with
  the maintainer key (private key never in git; CI secret).
- Uploaded as a GitHub Release asset on `NexArch-compat-logs`;
  release notes = manifest summary + linked issue keys.
- The Shell never fetches packs itself (offline rule): the user
  downloads from the release page (or gets the file any other way)
  and imports it. Out-of-band distribution is a feature: mirrored
  packs work identically.

### 5.5 Engine-side hooks (CP2, Rust prerequisites)

Ordered by value:

1. **Loader** (`crates/loader`): consult `patch.dir/loader.json`
   before failing on a missing DLL/export; synthesize stub modules.
2. **Win32 API layer** (`crates/windows`): stub fallback table from
   `api-stubs.json`, consulted before the "unimplemented" path,
   emitting `UNSUPPORTED_API` events only when no stub matches.
3. **CPU core** (`crates/cpu`): unknown-opcode path consults
   `opcode-skips.json` before trapping; emits one aggregated
   `UNKNOWN_OPCODE` event per encoding per session.
4. **Bridge** (`crates/android-bridge`): accept `patch.dir=` in the
   A.1 bundle (unknown keys are already ignored — forward
   compatible), pass through, surface event counters via telemetry
   (new indices, append-only) for §16.3 verdicts and §3 reports.

Each hook is inert when `patch.dir` is absent (stock behaviour),
which keeps the desktop harness unaffected.

## 6. End-to-end scenarios

**Unknown opcode (data-fixable).**
Game probes a `0F 38` extension the CPU doesn't implement → session
hangs 10 s → verdict card shows "File compatibility report" →
user files from the phone → issue `[opcode] 0F38F2` → we add a skip
recipe → pack `compat-2026-12-11-core#1` published → user downloads
(≈2 KB), imports, signature verifies, taps Play → game proceeds →
session row carries `patchesApplied`, presented ✓. Next engine
release implements the opcode properly; pack #2 marks #1
superseded; issue closed referencing the release.

**Missing export (data-fixable).**
Loader fails on `d3d11.dll!DXGIDisableVBlank` → load-failure card
with the PE readout *and* "File compatibility report" → stub added
to `api-stubs.json` in the next pack → import → game loads.

**Real engine bug (not data-fixable).**
Crashing mistranslation with register corruption → report filed →
fix is code → next APK release; pack manifest for interim packs
states `requiresEngine >= <next>` so nobody mistakes a pack for
the fix. The issue carries the diagnosis meanwhile.

## 7. Retirement & rollback

- Packs carry `supersededBy` (engine build id). On first launch
  after an engine update that supersedes an active pack, the
  Library/settings surface shows "Patch X is built into this
  engine version — remove it?" (one tap; non-destructive default).
- Disable/remove is instant and per-pack; sessions launched without
  a pack behave exactly as stock. A misbehaving pack is therefore
  a settings toggle away from gone, never a reinstall.
- `NexArch-compat-logs` itself is temporary (§4): archived when the
  programme ends. Packs already imported keep working offline.

## 8. Implementation milestones

### CP0 — Report capture + filing (Shell only, no engine change)

- [ ] Compatibility event aggregation in `PlayViewModel` telemetry
      loop (kind/key/count; fed by existing telemetry + new bridge
      counters when CP2 lands — until then, load-failure and
      watchdog verdicts carry the evidence that exists).
- [ ] `compat.json` builder (`DiagnosticsStore` sibling) + Markdown
      rendering; unit tests (aggregation, key format, redaction).
- [ ] Verdict-card + Diagnostics "File compatibility report"
      buttons → browser handoff + share-zip path.
- [ ] `compat_reports_enabled` setting (§15.1 addition), default on.
- [ ] `NexArch-compat-logs` repo: issue template, labels, README
      stating the temporary/no-payload rules.

Acceptance: induced load failure (text file renamed `.exe`) →
verdict card → browser opens a prefilled issue with the §3.3 body;
zip path produces a bundle that unzips with `compat.json` +
`sessions.json` and **no** game files.

### CP1 — Patch pack import & management (Shell + wire key)

- [ ] Pack format + `tools/packbuild` (signing, manifest stamping).
- [ ] Bridge A.1 `patch.dir=` key (Kotlin side; Rust pass-through
      inert until CP2) + `LaunchFactory` staging/merge.
- [ ] Import-patch flow (picker/intent → verify → preview →
      activate), Settings → Advanced patch list (enable/disable/
      remove/superseded notice).
- [ ] Session-row `patchesApplied` recording; diagnostics display.

Acceptance: tampered pack (one byte flipped) rejected by signature;
pack with wrong `requiresEngine` rejected with a titled explanation;
two packs with colliding stub keys merge highest-version-wins and
log the collision.

### CP2 — Engine hooks (Rust)

- [ ] Loader stub synthesis from `loader.json`.
- [ ] Win32 stub fallback from `api-stubs.json` (+ event emission).
- [ ] CPU opcode-skip table from `opcode-skips.json` (+ aggregated
      `UNKNOWN_OPCODE` telemetry).
- [ ] Bridge telemetry append for compat counters.

Acceptance: fixture PE importing a stubbed export loads and runs;
fixture hitting a skipped opcode completes its probe sequence;
with no `patch.dir`, behaviour is byte-identical to today
(bridge smoke + harness suites green).

### CP3 — Programme hardening

- [ ] Dedupe-key search shortcut (§3.2) in the filing flow UI.
- [ ] Pack superseded-by-engine detection on launch (§7).
- [ ] QA script (Appendix): file a report from a device, publish a
      pack, import it on a second device, play the fixed game,
      remove the pack, confirm stock behaviour returns.
- [ ] Decision point: keep logs repo separate or fold into main
      repo issues; archive accordingly.

## 9. Decisions log additions

| # | Decision | Rationale |
|---|---|---|
| D11 | Report filing is a browser/share handoff; no `INTERNET` permission, no stored GitHub token in v1. GitHub has no anonymous issue API, so token-free filing delegates auth to the user's browser session (§3.1) | Offline principle (D8); explicit user action per report; zero credential surface in the app |
| D12 | Patch packs are signed **data** bundles (stubs/skips/quirks), never code | Android blocks loading native code from writable storage; the engine is native Rust; data hooks cover the common fix shapes honestly |
| D13 | Compatibility events are aggregated per session by kind+key | One report per distinct gap, not per occurrence; keeps issues actionable |
| D14 | `NexArch-compat-logs` is a temporary, issues-only repo; packs publish there as release assets | Keeps the main repo clean while the programme runs; archived at sunset (§7) with no Shell hard-dependency |

## 10. Risks & mitigations

| Risk | Mitigation |
|---|---|
| Issue spam / duplicate floods from one popular game | Title dedupe key + search-first flow (§3.2); labels filter; maintainer can lock per-key threads |
| Report contains something identifying | §3.3 redaction rules (names only, hash prefixes, capped tails); unit-tested builder |
| Malicious patch pack | Ed25519 signature mandatory (§5.3); packs are data with bounded effects (§5.2); no code paths; disable/remove is instant |
| Patch masks a real engine bug | Opcode-skip effects are enumerated and conservative (§5.2); reports still file the underlying event; packs state engine ranges |
| URL-length truncation mangles a browser report | Body budget (§3.3); full JSON in the zip path; title key survives truncation |
| Logs repo abandoned mid-programme | Filing degrades to share-zip (§4); imported packs are offline files, unaffected |

## Appendix — QA script (CP3 gate)

1. Induced cases on device: broken `.exe` (load failure), and — once
   CP2 lands — a fixture PE importing a missing export and a fixture
   hitting an unimplemented opcode.
2. From each verdict card: file via browser (issue appears in
   `NexArch-compat-logs` with the §3.3 body) and via share-zip
   (bundle contents verified on desktop, no payload files).
3. Publish a test pack fixing the missing-export fixture; import on
   a second device; verify signature rejection with a tampered copy;
   play fixed; disable pack; confirm the original failure returns;
   remove pack; confirm clean state.
4. Airplane-mode pass: everything except the final browser submit
   works offline; the prepared report waits in Diagnostics.
