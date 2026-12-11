## What

<!-- One paragraph. -->

## Why

<!-- Link the issue or plan phase: P0..P10. -->

## Gate

<!-- The numbers this must produce, copied from the phase gate. -->

## Checklist

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] no `unsafe` outside `gfx-simd` / `gfx-android` FFI
- [ ] no Vulkan / GLES / D3D / Metal dependency
- [ ] allocations per frame unchanged (steady state: 0)
