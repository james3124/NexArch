# Testing

- `cargo test --workspace --all-targets` runs decoder/executor, Windows API,
  PE loader, graphics translation, audio, input, profile and logging tests.
- Golden images for the CPU renderer live in `cpu/tests/golden/`.
- `cpu/crates/gfx-tools` provides `bench`, `golden` and `cook` binaries.
- Integration scenarios in `tests/integration/` describe end-to-end checks
  that combine loader, CPU translation and frame presentation.

No test requires Windows, an APK build, or a physical device.
