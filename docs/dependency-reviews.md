# Dependency reviews

Dated notes from past dependency updates, newest first, and what each Cargo feature costs. They record why a version was chosen. They are not kept up to date. The rules to follow today are in [CONTRIBUTING.md](../CONTRIBUTING.md#dependency-updates).

## 2026-12-27, Rune fe9b5cfd

The desktop app's Rune pin 45d57f46 (2026-12-13) → fe9b5cfd (2026-12-23), to
clear RUSTSEC-2026-0724 (zbus 5.19.0): Rune now has its own D-Bus and AT-SPI2
bridge, so zbus is gone from `gui/Cargo.lock` (886 → 692 packages, no new
crates.io release).

- **The desktop app needs Rust 1.99**: Cargo 1.98 cannot read Rune's manifests.
  The CLI's minimum is unchanged.
- **No `[patch.crates-io]` forks** any more; Rune's former default features are
  listed explicitly in `gui/Cargo.toml`.
- **`retained-paint` is off**: with it, app tests hit a debug assertion inside
  Rune. Every frame is painted in full.
- **No OpenGL backend**: Linux draws through Vulkan (`libvulkan1` in the `.deb`)
  or on the CPU (`rune-cpu-boot`, kept at opt-level 2 in `gui-release`).
- `aws-lc-rs` is still absent, and every new crate is more than 24 hours old.

## 2026-12-17, SQLx 0.9

SQLx 0.8.6 → 0.9.1 in both lockfiles. It removes the two exceptions of
`.cargo/audit.toml`: `rsa` is now 0.10.0 (RUSTSEC-2023-0071) and
`libsqlite3-sys` 0.39.1 bundles SQLite 3.54.1 (RUSTSEC-2026-0459).

- **Minimum Rust version: 1.91 → 1.94**, which SQLx 0.9 declares.
- **`mysql-rsa` is now opt-in** and DBCrust turns it on. Without it, a
  `caching_sha2_password` login without TLS fails at run time.
- **`describe` is gone** from the public features; the drivers use `prepare`
  and the statement's columns, with the same cleanup.
- **SQL built at run time** is wrapped in `AssertSqlSafe`. It marks the text as
  reviewed and changes nothing at run time.
- PostgreSQL `options` values are now escaped by SQLx. DBCrust only passes `on`
  and a number there.
- SQLx 0.8 panicked on PostgreSQL's `infinity` dates. 0.9 returns an error and
  the driver now prints `infinity` and `-infinity`.
- SQLx 0.9.1 fails on PostgreSQL's multiranges (its `pg_type` lookup does not
  know `typtype` `m`; 0.8 did). The driver reads such a result in the text
  format instead (`fetch_all_or_text`). Drop that once SQLx is fixed. Until
  then an *empty* result with a multirange column shows no column names.
- SQLx 0.9 ends PostgreSQL errors with `at line N`, a line of the server's C
  source. The PostgreSQL and Redshift drivers leave it out (`ReadableError`).
- MySQL connections no longer force `utf8mb4_unicode_ci`: literals compare with
  the server's default collation, as in the `mysql` client.
- `aws-lc-rs` is still absent, and every new crate is more than 24 hours old.

## 2026-12-17

Clears the Dependabot security alerts on `main`.

- **`serde_with` 3.14.1 → 3.21.0** (via `elasticsearch`) and **`rsa` 0.9.8 →
  0.9.10** (via `sqlx-mysql`), in both lockfiles. `serde_with` stays at the
  first fixed version: 3.25.0 would add two `jiff` versions and their helpers
  to the CLI lockfile, 14 more entries. New crate: `bs58`.
- **`rsa` < 0.10.0 (RUSTSEC-2023-0071) stays.** `rsa` 0.10.0 is out, but only
  SQLx 0.9 accepts it, and SQLx 0.9 needs Rust 1.94 while the workspace is on
  1.91. DBCrust only encrypts with a public key; the advisory is about private
  keys. The same migration removes the SQLite exception in `.cargo/audit.toml`.
- **Docs site**: Astro 5 → 7.5.2, Starlight 0.34 → 0.43.3, sharp 0.33 → 0.35.6.
  It needs Node 22.23.4 or newer. The text, links and heading anchors of all
  pages were compared with the previous build. `bun audit` still reports three
  moderate `css-what` advisories (via `svgo`), which need an untrusted CSS
  selector at build time.
- **`uv.lock`** was still the lockfile of the old mkdocs site. Regenerated from
  `pyproject.toml`, it drops mkdocs, GitPython, requests, urllib3 and the rest.

## 2026-12-14

The desktop app's lockfile, on Rune `45d57f46` (`dev`, 2026-12-13):

- The five forks Rune needs are patched in the root `Cargo.toml` at the same
  revision, so the same allow-listed source string covers them.
- Turning on Rune's `x11`, `wayland-csd-frame`, `png` and `tooling` features
  added 14 registry crates and the forked `sctk-adwaita`.
- `gpu-allocator` 0.28.0 had resolved to `windows` 0.61.3 while the forked
  `wgpu-hal` uses 0.62.2, so the Windows build did not compile. Its lockfile
  entry now points at 0.62.2 (inside the range it declares), which also drops the
  unused 0.61 `windows-*` crates. CI does not build the desktop app for Windows.
- The tray and window lifecycle work added no crate. The GUI's direct `png`
  dependency is gone (Rune still brings it), and `rstest`, already locked, is a
  GUI dev-dependency.
- The cooldown guard passes against `main` (139 new external entries), and
  `aws-lc-rs` is not in the tree.
- `cargo audit` (cargo-audit 0.22.1, 1645 advisories) reports no
  vulnerability. It warns about `parquet` 58.4.1 (RUSTSEC-2026-0595) and
  `rustix` 1.1.4 (RUSTSEC-2026-0486) as unsound, eight unmaintained crates, and
  four yanked versions (`serde`, `serde_core`, `serde_derive` 1.0.229,
  `pin-project-lite` 0.2.16).

## 2026-11-06

`cargo audit` (cargo-audit 0.22.1, 1422 advisories) failed on `main` with
**9 vulnerabilities** published between 2026-10-16 and 2026-11-02, plus 12
unsoundness warnings and 2 yanked versions. Every one was fixed by a targeted
`cargo update -p CRATE --precise VERSION` inside the ranges the manifests already
allow. No manifest changed and no new crate entered the lockfile: there are 27
new registry versions, all of them more than 24 hours old, with matching
checksums, and none yanked.

| Crate | Old → new | Advisories fixed |
|-------|-----------|------------------|
| `rustls-webpki` | 0.103.15 → 0.103.16 | RUSTSEC-2026-0382 (distrusted emSign intermediates accepted) |
| `webpki-roots` | 1.0.2 → 1.0.10 | RUSTSEC-2026-0381 (same emSign distrust) |
| `webpki-root-certs` | 1.0.7 → 1.0.10 | RUSTSEC-2026-0383 (same emSign distrust; AI client's platform verifier) |
| `ctutils` | 0.4.2 → 0.4.4 | RUSTSEC-2026-0385 (non-constant-time masks; via `digest` 0.11 → hmac/sha2/pbkdf2/md-5/sha1 in MongoDB and the AWS SDK) |
| `zstd` | 0.13.3 → 0.13.4 | RUSTSEC-2026-0391 |
| `zstd-safe` | 7.2.4 → 7.4.0 | RUSTSEC-2026-0398, -0403; unsound -0395 to -0397, -0399 to -0402, -0404 to -0406 |
| `zstd-sys` | 2.0.16 → 2.1.2 (zstd 1.5.7) | RUSTSEC-2026-0410 (wasm32 allocator shim) |
| `parquet` + all 14 `arrow*` crates | 58.1.0 → 58.4.1 | `arrow-data`: RUSTSEC-2026-0442 (unsound RunEndEncoded validation) |
| `thrift` (via `parquet` 58.4.1) | 0.17.0 → 0.23.0 | RUSTSEC-2026-0435 (unbounded allocation in `read_bytes`) |
| `tokio` | 1.53.1 → 1.53.3 | RUSTSEC-2026-0386 (unsound `AsyncFd` constructors) |
| `async-executor` | 1.14.0 → 1.14.1 | 1.14.0 yanked (GPUI / `zbus` stack) |
| `clipboard-win` | 5.4.1 → 5.4.2 | 5.4.1 yanked (`arboard`, Windows only) |

Notes on the choices:

- **Arrow/Parquet stay on 58.** `parquet` 58.4.1 already requires `thrift` 0.23
  and `arrow` 58.4.1, so the fix is a minor update. The arrow crates were moved
  together because arrow-rs releases them in lockstep. DataFusion stays at
  **53.1.0** (it requires `^58.0.0`), and DuckDB's `arrow ^58` shares the same
  crates. No DataFusion/Arrow major migration was needed. `thrift` 0.23 swaps
  `ordered-float` 2.10.1 for 3.9.2, and it was published by the Apache Thrift
  release manager (Jens-G), not the 0.17 publisher.
- **`zstd-sys` 2.1.2, not 2.0.17.** 2.0.17 has the same wasm shim fix in its
  source, but the advisory lists only `>= 2.1.2` as patched. `zstd-safe` 7.4.0
  accepts `^2.0.17`, so 2.1.2 fits under it. 2.1.2 ships byte-identical zstd
  1.5.7 C sources and the same default build (bundled, `cc`, hidden symbols).
  Its pre-generated bindings differ only in doc comments. Its new optional
  `cmake`/`vendored` features, and `bindgen` (no longer a default), are not
  enabled. `zstd` 0.14 / `zstd-safe` 8 would need `parquet` 60, which no
  DataFusion release uses yet.
- **License change:** `zstd` 0.13.4, `zstd-safe` 7.4.0 and `zstd-sys` 2.1.2 moved
  from MIT / MIT-or-Apache-2.0 to **BSD-3-Clause**, the bundled C library's
  license. It is permissive and compatible with DBCrust's MIT license.
- Smallest patched version everywhere: `tokio` 1.53.3 rather than 1.54.x,
  `ctutils` 0.4.4 (0.4.5 to 0.4.8 only add APIs and harden Thumb-1/RISC-V 32),
  and `clipboard-win` 5.4.2 (5.4.1's code with doc fixes; 5.4.3 changes the retry
  sleep).
- `cargo tree --locked --workspace --target all -i aws-lc-rs` stays empty. The
  ClickHouse `=0.15.1` pin and the vendored `tiberius` are untouched.

`cargo audit` passes again. The only exception is still RUSTSEC-2023-0071, and
**9 informational "unmaintained" warnings** remain, with no replacement crate
needed:

- `pin-utils` (RUSTSEC-2026-0441, new on 2026-11-02) reaches the CLI through
  `hyper` 1.7.0 and the opt-in AWS connectors through `aws-smithy-http`,
  `-runtime` and `-types`. `hyper` 1.9+ no longer uses it, but the AWS crates
  would keep it in the lockfile, so it was not bumped for this.
- `paste` (proc-macro) comes from DataFusion/`parquet`, genai and ClickHouse
  0.15.1 (pinned; through `polonius-the-crab` → `higher-kinded-types`), plus
  the desktop app (`gpui-component`, `metal`, and `image` → `exr` → `pulp`).
- `instant`, `rustls-pemfile`, `rustybuzz` and `ttf-parser` come only from the
  desktop app's GPUI Kit stack.
- `zvariant`, `zvariant_derive` and `zbus_names` come from GPUI's Linux
  accessibility and portal layer (`accesskit` → `atspi`, `ashpd`, `zbus`).

## 2026-10-17

- `duckdb`/`libduckdb-sys` **1.10506.1** (same DuckDB 1.5.6 engine) moved its
  build dependency to `zip` 9, so the stand-in `zip` 6.0.0 crate DBCrust had
  patched in is gone: `cargo audit` matched it against RUSTSEC-2026-0367/0368/0369
  (archive extraction in the real `zip` 6, code the stand-in never had). The bump
  adds `zip` 9.0.4, `nix`, `typed-path` and `zopfli` 0.8.3 (build-script only,
  `zopfli` held at 0.8.3 so `bumpalo`/`crc32fast`/`simd-adler32` stay put) and
  moves `libc` to 0.2.186, the minimum `nix` accepts.
- `cargo audit` passes with **8 informational warnings**, all "unmaintained":
  `instant`, `paste`, `rustls-pemfile`, `rustybuzz`, `ttf-parser` and, new on
  2026-10-16, `zvariant`, `zvariant_derive` and `zbus_names`. All but `paste`
  come only from the desktop app's GPUI Kit stack (the last three through its
  Linux accessibility layer, `accesskit` → `atspi`); `paste` (a proc-macro) also
  reaches the CLI through the ClickHouse and DataFusion drivers.

## 2026-09-08 (before the Rune rewrite, historical)

- Selected updates include PyO3 **0.29.2** (with binding migration), Ratatui
  **0.30.2**, usage-rs **6.8.0**, MongoDB **3.9.0**, DataFusion **53.1.0**, and
  Tauri **2.11.5**, plus compatible security fixes. All **160 new registry
  versions** passed the one-day age check; none were yanked.
- Fixed **14 vulnerability findings** affecting HTTP/2, Python bindings, XML,
  QUIC, archive validation, TLS certificate validation, and time parsing.
  Removed four unsoundness warnings and the yanked `spin` version as well.
- `cargo audit` passes with one documented exception: **RUSTSEC-2023-0071**
  (`rsa` via SQLx/MySQL). There is no patched release; this code path only
  encrypts credentials with a public key, not the vulnerable private-key
  operations. Reassess the exception when that dependency tree changes.
- **20 informational warnings remain**, predominantly inherited from Tauri's
  GTK3 dependencies, plus unmaintained `paste`, `fxhash`, and Unicode helpers.
  These include unsoundness advisories for `glib` and build-time `rand 0.7.3`.
  They are not silently suppressed or claimed fixed. `cargo deny check` is not
  a passing gate: the project has no license allowlist/deny configuration, and
  deny also reports the remaining advisories.
- No unused direct dependencies were found by `cargo machete --with-metadata`
  or workspace/all-feature `cargo udeps` on macOS. `prettytable-rs` is used under
  the library name `prettytable`. Platform-specific usage still needs review
  before any removal.
- Deferred `genai 0.7.0-beta.23` (published that day) and breaking updates such
  as SQLx 0.9, DataFusion 55, BSON 3, Reqwest 0.13, and keyring 4.

## Cost of the build features

Measured when each connector was added.

Cost of each feature, as unique crates added to the normal dependency tree (`cargo tree -p dbcrust --no-default-features --features <x> -e normal`), against 216 crates for the zero-engine build:

| Feature | Added crates | | Feature | Added crates |
|---------|-------------:|-|---------|-------------:|
| `files` | +107 | | `ai` | +34 |
| `mongodb` | +53 | | `explain-tui` | +22 |
| `mysql` | +46 | | `clickhouse` | +16 |
| `postgres` | +35 | | `elasticsearch` | +15 |
| `sqlite` | +21 | | `redis` | +12 |
| `docker`, `clipboard` | +7 each | | `mssql` | +17 |

`standard` is 272 crates against 487 for `bundled` (`redshift` and `libsql` add no crate: they share `sqlx` with `postgres` and `reqwest` with the HTTP engines); the dev-profile binary drops from about 327 MB (201 MB stripped) to 77 MB (49 MB stripped). DataFusion is by far the heaviest piece, which is why `files` is the first thing to drop.

`mssql` adds 7 crates to the lockfile (`tiberius`, `tiberius-macros`, `asynchronous-codec`, `connection-string`, `futures-timer`, `pretty-hex`, `secrecy`), roughly +1.2 MB of stripped release binary, and no C build: upstream `tiberius` 0.13.0 hard-codes the `aws-lc-rs` TLS provider (a cmake/C compile) and 0.12.3 sits on a rustls with three open RustSec advisories, so DBCrust vendors 0.13.0 with a small patch that selects `ring` like the rest of the tree (plus a one-line fix that lets it compile for the i686 wheels). `third_party/tiberius/DBCRUST_PATCH.md` records the original archive checksum, the exact diff, how to re-vendor on a release and the text of the upstream proposal; `cargo tree --locked -i aws-lc-rs` must keep reporting nothing.

`influxdb` adds no registry crate to the lockfile: the HTTP client is hand-written on the `reqwest` 0.12 the other HTTP drivers use, and the Flux CSV is read with `csv-core`, already locked through DataFusion's `csv`. The `influxdb` crate was rejected because it wraps reqwest 0.13 with the aws-lc provider and speaks neither Flux nor v3. Its cost in the normal dependency tree is 2 crates (the driver and `csv-core`).

`s3`, `dynamodb`, `cloudwatch` (and the `aws` umbrella) are the **opt-in** AWS connectors. They are not in `bundled`, so release binaries, wheels and the desktop app do not contain it, and it needs **Rust 1.94.1 or newer** because the AWS SDK crates declare that `rust-version` (the workspace stays on 1.91). The new crates, `dbcrust-aws` (shared credentials/region/HTTP foundation), `dbcrust-driver-s3`, `dbcrust-driver-dynamodb` and `dbcrust-driver-cloudwatch`, declare `rust-version = "1.94.1"` in their own manifests; the CI job `aws` pins that exact toolchain and checks them with the root crate. `cargo install --features aws` on an older compiler stops with cargo's "requires rustc 1.94.1" message; a default build never compiles an AWS crate (CI checks `cargo tree -p dbcrust` for `aws-*`).

It adds **31 crates to the lockfile** (23 `aws-*`/`aws-smithy-*`, plus `base64-simd`, `bytes-utils`, `crc-fast`, `outref`, `regex-lite`, `urlencoding`, `vsimd`, `xmlparser`) and bumps `itoa`, `ryu` and `tokio-util` to versions the SDK requires (34 new `Cargo.lock` entries in all; the normal dependency tree of `bundled` goes from 524 to 558 nodes, the two DBCrust crates included). Of the 34 lock entries, 29 are the shared AWS base (`aws-config`, the credential chain, SSO, STS and the ring HTTP client) and 5 are S3 itself (`aws-sdk-s3`, `aws-smithy-checksums`, `aws-smithy-eventstream`, `crc-fast`, the `tokio-util` bump); DynamoDB and CloudWatch Logs add **one registry crate each** on the same base (`aws-sdk-dynamodb` 1.130.0, `aws-sdk-cloudwatchlogs` 1.156.0; they share the locked `aws-smithy-*`, `aws-types`, `aws-runtime`, `aws-smithy-eventstream` and `tokio-util` with `aws-sdk-s3`, so no existing entry moved). Normal dependency tree of the `bundled` build (524 nodes, the DBCrust crates included): `s3` → 558 (+34), `dynamodb` → 554 (+30), `cloudwatch` → 555 (+31), all three (`aws`) → 562 (+38: S3's +34 and two SDK crates and two DBCrust driver crates). The dev-profile `dbcrust` binary goes from 338.2 MB to 360.0 MB with `--features s3` (+21.7 MB), 359.1 MB with `dynamodb` (+20.8), 358.0 MB with `cloudwatch` (+19.8) and **367.3 MB with `--features aws` (+29.0 MB, +7.3 MB over S3 alone)**; after `strip -x` 283.7 MB → 301.2 MB (`s3`) and 307.1 MB (`aws`, +23.4 MB, +5.9 MB over S3 alone). There is no C build: everything is pure Rust, and compile time is dominated by the generated SDK crates.

TLS is **rustls on ring only**. The SDK's defaults enable `aws-smithy-runtime/default-https-client`, which pulls `aws-lc-rs` (a C/cmake build); every AWS crate here is built with `default-features = false`, `aws-smithy-http-client` with its `rustls-ring` feature only, and `dbcrust-aws` builds that HTTP client and injects it into every SDK configuration. `cargo tree --locked --workspace --target all -i aws-lc-rs` (and `aws-lc-sys`, `openssl`, `native-tls`) must keep reporting nothing, with and without `--features aws`; CI checks it. The legacy hyper 0.14 / rustls 0.21 client (`legacy-https-client`) must not be enabled either. The SDK's `test-util` (replay clients) is not used: it adds about fifteen test-only crates to the lockfile, so the AWS connector tests run the real SDK against an in-process HTTP server instead (S3's REST, DynamoDB's JSON 1.0, CloudWatch Logs' JSON 1.1).

`duckdb` is the one connector that compiles a **C++ engine**: `libduckdb-sys` builds DuckDB's amalgamation (plus the Parquet and JSON extensions, which DuckLake and the file functions need) with the `cc` crate, so a C++17 compiler is required. Measured on a loaded 12-core machine:

| | |
|---|---|
| Cold dev build of the DuckDB crates (no debuginfo) | 4 min 12 s wall, 917 s of user CPU (about 15 CPU-minutes); the figures of the release probe were 2 min 40 s wall / 18 CPU-minutes. Mr Boxington cannot cache the engine's build script, so repeat builds in a shared target directory can redo it: use a dedicated `CARGO_TARGET_DIR` (the CI workflow does) |
| Dev binary, `standard` → `standard,duckdb` | 58.0 MiB → 165.2 MiB unstripped (+107 MiB), 54.3 MiB → 131.1 MiB stripped (+77 MiB): the dev profile compiles the C++ unoptimized. The release probe measured **+19 MB** stripped (+22.5 MB with Parquet and JSON) |
| Crates in the normal tree | `bundled` 490 → 496 (`duckdb`, `libduckdb-sys`, `dbcrust-driver-duckdb`, `cast`, `fallible-iterator`, `fallible-streaming-iterator`); `standard` 272 → 300, because `standard` carries no Arrow |
| Lockfile | +19 registry packages: `duckdb`, `libduckdb-sys`, `cast` and the two `fallible-*`; a second `crossterm` (two versions: one for Windows), `rustix` and `linux-raw-sys` (through `comfy-table`, which `duckdb` enables with its terminal feature); and the build-script-only `ureq`, `ureq-proto`, `utf8-zero`, `tar`, `filetime`, `xattr`, `zip`, `nix`, `typed-path`, `zopfli` (used by the non-bundled download mode) |

Until 1.10506.1, `libduckdb-sys` depended on `zip = "^6"`, whose releases are all yanked, and DBCrust patched in a stand-in crate; 1.10506.1 moved to `zip` 9 and the stand-in is gone. `cargo tree --locked --workspace -i aws-lc-rs` must keep reporting nothing with the connector in the tree, and DuckDB is excluded from the 32-bit Python check and from the release binaries and wheels (`bundled` does not contain it).

`oracle` (the Oracle connector) is **opt-in** too: not in `bundled` or `standard`, so release binaries, wheels and the desktop app do not contain it, and it refuses to compile on 32-bit targets. It uses Oracle's thin client, `oracledb` **26.0.0-beta.7** (a pre-release published by Oracle), vendored in `third_party/oracledb` with a small patch: `rustls` on `ring` (upstream selects `aws-lc-rs`) and a `break_handle()` so that Ctrl-C and timeouts interrupt a call and keep the session. `third_party/oracledb/DBCRUST_PATCH.md` records the archive checksum, the diff and the re-vendoring steps. The ODPI-C based `oracle` crate was not chosen: it needs Oracle Instant Client at run time; the driver keeps a backend trait so it can be added for older servers.

It adds 26 registry entries to the root lockfile: 12 crates that were not there (`block-padding`, `cbc`, `jiff`, `jiff-core`, `jiff-static`, `jiff-tzdb`, `jiff-tzdb-platform`, `pkcs5`, `portable-atomic-util`, `salsa20`, `scrypt`, `wasite`), newer release lines of `aead`, `aes`, `aes-gcm`, `cipher`, `ctr`, `ghash`, `inout`, `polyval`, `universal-hash` and `wasi` next to the ones already locked, and four moves the client requires: `base64ct` 1.8.0 → 1.8.3, `sha2` 0.11.0 → 0.11.3, `webpki-roots` 1.0.10 → 1.0.12 and `windows-link` 0.2.0 → 0.2.1. `gui/Cargo.lock` follows, because the desktop app can be built with the feature. `cargo tree --locked --workspace --target all -i aws-lc-rs` keeps reporting nothing with the connector in the tree.
