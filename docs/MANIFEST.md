# Documentation Manifest

Official documentation downloaded for tasks in this repository, per the
AGENT GATELOCK documentation procedure. One entry per technology/version;
re-downloads update the existing entry instead of adding duplicates.

| Technology | Version (installed / project) | Official source URL (version-specific) | Format | Date downloaded | Local path | Size |
|---|---|---|---|---|---|---|
| Rust | 1.100.0 (rustc 1.100.0, 2026-11-09) / 1.100.0 (`cpu/rust-toolchain.toml`) | https://static.rust-lang.org/dist/rust-docs-1.100.0-aarch64-unknown-linux-gnu.tar.xz | Official archive/tarball (rust-docs component archive) | 2026-12-14 | `.gatelock/docs/rust-1.100.0/` | 24 MB archive; installer metadata present, full extraction not verified because `xz` is unavailable |
| Rust | 1.100.0 (rustc 1.100.0, 2026-11-09) / 1.100.0 (`cpu/rust-toolchain.toml`) | https://doc.rust-lang.org/1.100.0/std/primitive.u32.html | Individual pages (`u32`, `Result`, `Option`) | 2026-12-18 | `.gatelock/docs/rust-1.100.0/html/` | 1,893,839 bytes total |
| Rust | 1.88.0 (installed and project `cpu/rust-toolchain.toml`) | https://doc.rust-lang.org/1.88.0/std/primitive.u32.html | Individual pages (`u32`, `Result`, `Option`) | 2026-12-18 | `.gatelock/docs/rust-1.88.0/html/` | 1,561,981 bytes total |
| npm | 11.21.3 (installed npm 11.21.3) / no project target | https://registry.npmjs.org/npm/-/npm-11.21.3.tgz | Official archive/tarball | 2026-12-18 | `.gatelock/docs/npm-11.21.3/` | 3,023,371-byte archive; verified package version 11.21.3 and extracted `npm-install.html` |
| Wine reference source | 2ec53b8025b1e2575fa0a7e48c5e5626eedff337 / reference commit | https://raw.githubusercontent.com/wine-mirror/wine/2ec53b8025b1e2575fa0a7e48c5e5626eedff337/ | Individual source files (`ws2_32`, `winsock2.h`, `dinput.h`) | 2026-12-18 | `.gatelock/references/wine-2ec53b8025b1/` | 389,256 bytes total |
| Windows API | installed: not detected / project: current | https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessasuserw | Individual page | 2026-12-18 | `.gatelock/docs/windows-api/createprocessasuserw.html` | 82,001 bytes |
| Windows API | installed: not detected / project: current | https://learn.microsoft.com/en-us/windows/win32/seccrypto/alg-id | Individual page | 2026-12-18 | `.gatelock/docs/windows-api/alg-id.html` | 60,102 bytes |
| NIST FIPS 180-4 | 180-4 / reference standard | https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.180-4.pdf | Official PDF | 2026-12-18 | `.gatelock/docs/windows-api/NIST.FIPS.180-4.pdf` | 833,315 bytes |
| sha2 | 0.11.3 (project: no target; not selected because it requires Rust 1.88) | https://docs.rs/sha2/0.11.3/sha2/ | Individual crate documentation pages | 2026-12-18 | `.gatelock/docs/sha2-0.11.3/` | 296,891 bytes total |
| sha2 | 0.10.9 (selected for project Rust 1.85) | https://docs.rs/sha2/0.10.9/sha2/ | Individual crate documentation pages | 2026-12-18 | `.gatelock/docs/sha2-0.10.9/` | 86,860 bytes total |

Notes:

- Toolchain updated to Rust 1.88.0 on 2026-12-18; the default `rustc` remains
  1.100.0. The 1.88.0 documentation row matches the new project toolchain.
- `.gatelock/` holds downloaded documentation and reference source; this
  manifest is the record of what was downloaded.
