# NexArch Shell — Android QA runbook (developer)

Manual device QA for the Kotlin Shell (`cpu/android`, `dev.nexarch`),
distilled from `docs/kotlin_shell_plan.md` §19.4, §19.5, Appendix H
(H.1–H.4) and the §20 milestone acceptance criteria. This is a
**developer** runbook: it contains `adb` commands that are not part of
the user experience. Record results in the log at the end of this file
(or link the filled copy from the PR description, per §19.4).

Compilation and JVM unit tests are CI's job — do not build a full APK
locally. This runbook covers what CI cannot: on-device behaviour.

## Prerequisites

**APK (pick one source; note which in the results log):**

- CI artifacts — every push/PR run of the `ci` workflow uploads
  `nexarch-apks-<sha>` (debug + release APKs; the android job also
  compiles `assembleDebugAndroidTest`). Download from the run's
  Artifacts section, or use a `release` workflow artifact
  (`nexarch-release-<sha>`, release APK only).
- GitHub Release — tagging `v*` publishes the release APK on the
  release page (signed when keystore secrets are configured,
  unsigned otherwise).

```sh
adb install app-debug.apk        # or the release APK
```

**Device notes:**

- ARM64 only (`arm64-v8a` native build). Physical device preferred;
  an arm64 emulator image works for UI scripts but not for the
  performance gates.
- `minSdk` 26 / `targetSdk` 35. The all-files grant flow is specified
  for API 30+ (§14.5); verify the M1 grant path on API 30 and API 35
  images where available.
- USB debugging enabled; `adb devices` shows the device.
- Copy the three reference games (Ren'Py ×2, Unity ×1 — the titles
  named in `docs/runtime_compat_mapping.md`) to
  `/storage/emulated/0/Games/` before starting §19.4/H.2.
- Keep the device awake/charging for the 60 s play checks; note
  thermal state if fps decays.

## 1. Reference-game script (§19.4, extended by Appendix H.2)

- [ ] Register each game in place via Library → Add game → folder
      picker → wizard. Verify engine badge (Ren'Py / Ren'Py / Unity),
      suggested exe is the launcher, title and size correct
      (size matches desktop `du` within 1% — H.2).
- [ ] Play each game 60 s at **Medium** profile. Record presented
      verdict + fps (+ steps/s) from the HUD for each (results log),
      and capture a screenshot of the running game via the HUD at
      ~30 s (evidence for the log). Never claim success beyond the
      presented verdict (§16.3).
- [ ] Background at 30 s, foreground: session continues, same frame.
- [ ] Open each game folder in an external file manager: confirm
      `.nexarch/profile.json` exists and registration alone added no
      other files (H.2).
- [ ] Move one folder (rename) externally → relaunch Shell → card
      shows `Missing` → re-link via details (§8.9, hash-match
      confirm) → `Ready` → play again.
- [ ] Rename the chosen exe inside a folder → details shows the
      `Broken` banner → "Choose executable…" → pick the renamed file
      → `Ready` (H.2).
- [ ] Export diagnostics for the Unity game (§16.4) → unzip on
      desktop: `sessions.json` parses, `logs/` within cap,
      `device.txt` correct, no `.exe`/game files in the bundle.
- [ ] Broken-exe negative check (M2 acceptance): a text file renamed
      `.exe` yields the titled load-failure card, not a black screen.

## 2. Onboarding script (Appendix H.1)

- [ ] Fresh install → page 1 → "Grant access" → system settings →
      enable all-files → Back → page 3 shown, grant recognised
      without restart.
- [ ] Re-run with skip: degraded banner on library; browser shows
      app-private storage only; no crash anywhere.
- [ ] Rotate the device on every onboarding page: page and grant
      status survive.
- [ ] Kill the process on page 2 (recents swipe) → relaunch →
      onboarding resumes at page 2, `onboarding_done` still false.

## 3. Play-session abuse cases (Appendix H.3)

- [ ] Background during play for 60 s → foreground: same frame, no
      audio burst of stale samples.
- [ ] Rotate mid-play (allow-rotation profile): session survives,
      surface resizes, no black frames beyond 2.
- [ ] Plug/unplug a USB gamepad mid-session (M5): input starts/stops
      without restart.
- [ ] Eject the SD card mid-session (SD-resident game): titled
      storage error card (§16.3), session row records the failure
      code, Shell stays responsive.
- [ ] System low-memory kill during archive extraction: relaunch →
      staging folder cleaned, no partial library entry, wizard
      source re-pickable.

## 4. Accessibility pass (Appendix H.4, M6 gate)

- [ ] TalkBack on: library cards announce title/engine/state; HUD
      buttons labelled; import progress announces percentage at
      deciles.
- [ ] Font scale 1.3×: no clipped card text; settings rows wrap.
- [ ] Switch access (if available on the reference device): play
      menu reachable without touch coordinates.

## 5. Instrumented tests (developer-only)

CI compiles the instrumented tests (`assembleDebugAndroidTest`) but
never runs them — they need a device, so this section is the gate.
All four §19.3 tests exist:

- `NexBridgeSmokeTest` — loads the native bridge and checks the
  no-session queries (telemetry array size 6 incl. `destroyMs`,
  readable last-error, audio stats size 3, guest exit −1). It does
  **not** start a guest session (that needs a Surface + fixture PE
  on a real device — record it manually in §1 instead).
- `AudioEngineTest` — start/stop without a session doesn't crash;
  the §13.3 tone-drain check needs a guest fixture generating audio
  (manual, §1).
- `ImportFlowTest` — fixture zip → extract → register → sidecar
  `profile.json` exists (drives extractor/planner/repository
  directly; the wizard UI path is covered by §1/§2 manual steps).
- `ReleaseSmokeTest` — same bridge-load assertions against the
  **release** APK (guards the §18.4 R8 keeps). Install the release
  APK, not debug, when running it.
- `ComposeSmokeTest` — Compose test-rule harness smoke (§19.2
  wiring; full screen-flow coverage is manual per §2–§4).

```sh
# from the CI artifacts of a ci run (or a local SDK-only build):
adb install app-debug.apk
adb install app-debug-androidTest.apk

adb shell am instrument -w -r \
  -e class dev.nexarch.bridge.NexBridgeSmokeTest \
  dev.nexarch.test/androidx.test.runner.AndroidJUnitRunner
```

Expected: `OK (3 tests)`. Any hang or crash here blocks everything
else in this runbook — file it before continuing. Run the remaining
classes the same way by swapping the `-e class` value
(`AudioEngineTest`, `ui.ImportFlowTest`, `bridge.ReleaseSmokeTest`
against the release APK, `ui.ComposeSmokeTest`).

## 6. Performance gates (§19.5, recorded per device)

Fill in one row per gate per device; leave a gate blank rather than
estimating. Pass = measured value meets the target on that device.

| Gate | Target (§19.5) | Device / Android | Measured | Pass? | Date |
|---|---|---|---|---|---|
| Library cold start, 500 games, first frame | < 800 ms | | | | |
| Folder registration scan, 10k files on SD card | < 5 s, with progress | | | | |
| Import-wizard hash of 500 MB exe | progress updates ≥ 2 Hz | | | | |
| Input-to-photon at Medium (touch → presented frame, HUD timestamps; manual spot-check, not CI-asserted) | ≤ 2 frames | | | | |

## 7. Milestone acceptance map (§20)

Where each milestone's acceptance is actually verified — CI/JVM
criteria are not repeated here.

| Milestone | On-device acceptance (this runbook) | CI / JVM side |
|---|---|---|
| M0 Compose host | Skeleton library reached; old spinner flow gone | `assembleDebug` green |
| M1 Library/permissions | Grant flow API 30 + 35; library survives process death; `Missing` by rename (§1) | Room/JVM tests |
| M2 Import + first play | §1 registration/play; broken-exe card | `tiny_game.zip` JVM import tests; audio tone-drain is §13.3 device check (no automated test yet, §5) |
| M3 Settings/profiles | Kill mid-play → relaunch: settings + profiles intact; corrupted `profile.json` clamps, app lives | `SettingsTest`, `GameProfileTest` |
| M4 Diagnostics | No-frame fixture shows "Did not display" + watchdog card; export zip contents (§1) | `DiagnosticsStoreTest` |
| M5 Input | Ren'Py touch-only start→advance→save (save lands in game folder); USB pad drives Unity menus; editor layout persists (§3 gamepad case) | `TouchLayoutTest` |
| M6 Release hardening | Signed release APK installs; §4 accessibility; §6 gates recorded | R8 build, 16 KB alignment check in CI |
| M7 Polish/distribution | §1 full script green on all three reference games | Tagged release publishes installable APK |

## 8. Results log

Append one row per QA run. Per-game columns: presented verdict
(`presented` = at least one frame reached the surface, §16.3) and
average fps from the HUD over the 60 s Medium-profile play check.

| Date | Device (model) | Android / API | APK source + commit | Ren'Py #1 presented / fps | Ren'Py #2 presented / fps | Unity presented / fps | Scripts run (§§ above) | Notes (failures, verdicts) |
|---|---|---|---|---|---|---|---|---|
| | | | | | | | | |
| | | | | | | | | |
| | | | | | | | | |
| 2026-12-11 | arm64 host device (container, `ro.product.cpu.abi=arm64-v8a`) | Android 13 (API 33) | CI artifact `nexarch-apks-9bdf814` (`9bdf814`) | — | — | — | §5 attempted, §1 not run | **Blocked by sandbox, not by the app:** no adb endpoint from the container (`adb devices` empty), and in-container `pm install` is denied — `system_server` cannot read the APK from container paths (SELinux categories), `/data/local/tmp` is not writable to the container uid, and `pm install-create` fails with `INTERACT_ACROSS_USERS_FULL` (`u0a411`). Reference games are also not present on this host. §1 + §5 need a host-side `adb install` (or manual install) on an arm64 device — see runbook §5 commands. CI side is green (run `48898311249`): compile, 80 JVM tests, R8, zipalign. |
