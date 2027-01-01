# Changelog

Notable changes to `rust-img-vmdk` (published as `am-img-vmdk` until its last version), newest first. This is a `0.x` crate, so the
**minor** is the compatibility boundary: a minor bump may break API, a patch
never does.

Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.9.0] — 2027-01-01

### Added

- `VmdkReader::set_dirty` and `img.vmdk set dirty true|false` change only the header's `uncleanShutdown` byte, flush it, and leave the rest of the image as it was; unknown keys and malformed values are refused as usage errors, and `set backing` and `resize` still answer `not implemented`.

### Changed

- **VMDK builds against `rust-fs-core` 0.8.1.** The dependency moves to 0.8.1 so the image readers and filesystem drivers on the 0.8 series resolve one core.

### Fixed

- **Stream-optimized grain metadata is bounded by the image before it is read.**
  A tiny crafted image declaring a 1 GiB grain is refused at open with a clean
  error, and compressed-grain buffers allocate fallibly instead of aborting.
- **`img.vmdk read -o` stages through a private temporary file.** The output no
  longer follows or clobbers a predictable `.partial` path, and an output that
  aliases the source image is refused.

- **Dropping a `VmdkReader` releases its header and descriptor.** Since 0.8.0
  every successful open leaked both, and every flush after a write leaked
  another header (#205).

## [0.8.0] — 2026-12-22

### Added

- Releases carry the command-line tool for Windows, as `windows-x86_64` and `windows-arm64` zips.

- `VmdkReader::create` and `img.vmdk create` write an empty `monolithicSparse` image in the layout `qemu-img` reads, with the size rounded up to a whole sector and `--force` to replace an existing file.

- `VmdkReader::resize` and `img.vmdk resize` grow or shrink a `monolithicSparse` image, rounding the size up to a whole 512-byte sector and reporting the resulting `virtual_size` in the info envelope.
- Growing past the old grain directory coverage allocates the additional grain tables and directory entries, keeping the redundant directory and redundant grain tables in step with the primary.
- Shrinking an image whose removed tail has no allocated grains clears zeroed-grain markers, leaves the first `new_size` bytes identical and is accepted by `qemu-img`; shrinking over allocated grains is refused without changing the image.

### Changed

- `img.vmdk create` no longer answers `not implemented`; `set` still does.

- `img.vmdk resize` no longer answers `not implemented`; a zero or unrepresentable size is refused without changing the image, and a `streamOptimized` image or read-only file is refused untouched.
- Resize updates the descriptor extent within its declared region, raises `uncleanShutdown` and bumps `CID` as writes do, and keeps the data, table-entry, directory-entry order with redundant copies first.

- **The C ABI symbol check is rust-fs-core's, run in place** (#651). `chore staticlib` and CI call `../rust-fs-core/scripts/check-c-abi-symbols.sh`, so this repository keeps no copy of the script or its guard, and the workflow checkouts follow the rust-fs-core commit that carries it.

- **The C ABI is behind an `ffi` feature, off by default** (#191). `capi`
  and rust-fs-core's `ffi` module beneath it compile only with
  `features = ["ffi"]`, so a Rust crate that depends on this one no longer
  links a second copy of core's `fs_core_*` symbols. A consumer of the C
  ABI (the static library and `include/img_vmdk.h`) must now ask for
  `ffi`; `chore staticlib` does.

### Fixed

- On Windows, `img.vmdk write` refuses the image as its own input, as it already does elsewhere, instead of writing it.

- `Descriptor::parse` keeps a quoted extent filename containing spaces whole instead of truncating it at the first space.

## [0.7.0] — 2026-12-16

### Changed

- Breaking: the public block-device API now uses `rust-fs-core` 0.7.1, so VMDK shares one core version with the drivers on the 0.7 series and the next release is a breaking release.

## [0.6.0] — 2026-12-12

### Added

- Recover a read-only virtual disk from a damaged sparse VMDK using surviving descriptor and grain-map evidence. Unresolved ranges are reported and return read errors.

### Changed

- Builds against the published rust-fs-core 0.5.2 from crates.io instead of a git revision of it.

### Fixed

- Reading or salvaging a stream-optimized image no longer holds a whole compressed grain and its whole record in memory, which for a 1 GiB grain took about 2 GiB. Records are read and inflated 64 KiB at a time, only a grain of up to 4 MiB is kept inflated, and the same grains are refused, damage past the bytes asked for included.
- A grain larger than 4 MiB is now inflated again as far as each read needs: reading forward goes on from where the last read stopped, and reading backward within it starts the grain again.
- Piped writes are staged in a private temporary file before image writes begin. The command still refuses oversized input before it writes, and it streams the validated payload in fixed-size chunks. The staging volume needs free space for the pipe data.

## [0.5.1] — 2026-10-11

### Added

- **`docs/features.md`, a features page kept current by every pull request.**
  Each feature's state, the release it shipped in, its tracking issue and the
  test that checks it. The README's status checklist is a short summary
  pointing to it.

### Fixed

- **A checkout builds without rust-fs-core beside it.** `rust-fs-core` is a
  crates.io dependency again, at the version `Cargo.lock` records, in both
  `Cargo.toml` and `fuzz/Cargo.toml`. Building from a checkout or a release
  tag no longer fails with `failed to read ../rust-fs-core/Cargo.toml`. That
  build is the only way to get the tool on Windows. A `standalone` CI job
  builds the tool from a lone checkout on Linux and Windows. The README
  describes the build and the Windows `default-host` setting (#165).
- **A cold cache no longer fails a test tier on its line count.** The
  `test (release)` and `qemu-validation` jobs build their tests in a step
  before the budgeted one, so cargo's `Downloaded` and `Compiling` lines stay
  out of the budget. `tests/ci_profile.rs` refuses a budgeted `cargo test`
  that no earlier step builds (#161).

### Changed

- **The family's scripts run in place from rust-fs-core, and this repository
  keeps no copy.** `scripts/core.sh` and `scripts/tier.sh` are gone; CI and
  chores run `../rust-fs-core/scripts/NAME.sh` at the pinned version
  (rust-fs-core 0.3.2, #212).
- **A release's notes are its CHANGELOG section.** The release workflow
  takes the GitHub release's body from `scripts/core.sh release-notes` and
  refuses a tag the CHANGELOG does not describe, before anything is
  published (rust-fs-core#209). It depends on rust-fs-core 0.3.1.

## [0.5.0] — 2026-10-06

### Changed

- **Published as `rust-img-vmdk`, the repository's name.** The crate was `am-img-vmdk`
  until its last version, which stays on crates.io pointing here. A
  dependent changes one line in `Cargo.toml`; the import moves from `vmdk` to `img_vmdk`, and the C symbols are unchanged.
- **Depends on `rust-fs-core` 0.3.0**, the same library under its new name.

## [0.4.1] — 2026-10-06

### Renamed

- **The last version published as `am-img-vmdk`.** The crate is renamed to
  `rust-img-vmdk`, the repository's name; every later version is published under
  that name only, starting at 0.5.0. The description and the README say where
  the crate went. The import changes too: `use vmdk::...` becomes `use img_vmdk::...`.


### Changed

- **The release tarballs are packaged, attested and attached by
  rust-fs-core's `release-cli` workflow, not by a copy here** (#150).
  `release.yml`'s `package-cli` and `release-cli` jobs become one `cli` job
  calling `antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml`
  at v0.2.23, pinned by commit SHA; `scripts/package-cli.sh` and its test
  are gone, and `ci.yml` and `chore package:cli` package through
  `scripts/core.sh package-cli`. What ships is declared in `Cargo.toml`'s
  `[package.metadata.package-cli]` and the tarball's layout is unchanged.
  The attestations now name the shared workflow, so a tarball is verified
  with `--signer-workflow
  antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml`.
  am-fs-core moves to v0.2.23, the first release that carries it.

## [0.4.0] — 2026-09-30

### Added

- **`img.vmdk`, the command-line tool**, one multi-call binary named
  `rust-img-vmdk` behind a new `cli` feature (clap, MIT/Apache-2.0), so the
  static library gains no dependency. `img.vmdk <image> info`/`get [key]`
  reports the image as JSON (`--text` for people), and `read [--offset N]
  [--length N] [-o FILE]` streams the guest's raw bytes, compressed grains
  inflated, the whole virtual disk when no range is given. A flat, split or
  VMFS layout, and a child image, answer `not implemented` (exit 3) naming
  the create type, as do `create` (no creator in the library), `resize` and
  `set`. `write --offset N` writes stdin into a monolithicSparse image,
  refusing input that would run past the end of the virtual disk, and the
  image as its own input, before writing any of it; a streamOptimized image
  answers `not implemented`, its grains being compressed and append-only. `rust-img-vmdk doctor` checks
  that the `img.vmdk` on `PATH` is this one. `chore test:cli` tests the
  installed tool against `qemu-img`, and CI runs it on every pull request Man
  pages (section 1, one per name and per subcommand) and zsh, bash and fish
  completions are generated by the binary itself (`rust-img-vmdk generate
  man|completions SHARE`, with clap_mangen and clap_complete,
  MIT/Apache-2.0), so they cannot describe a flag it does not take.
- Releases carry a build-provenance attestation: the published `.crate` is
  attached to the GitHub release for its tag, checked first against the
  crates.io checksum, and verifiable with `gh attestation verify` (see the
  README, "Verifying a release").
- Releases attach the command-line tool as a tarball per platform
  (`darwin-arm64`, `linux-x86_64`), laid out as an install prefix
  (`bin/rust-img-vmdk`, `bin/img.vmdk` linked to it, man pages and
  completions under `share/`, `share/rust-img-vmdk/CAVEATS`, `LICENSE`) and
  attested with build provenance like the `.crate`. CI builds the tarball and
  checks its layout on every pull request.
- **The sparse header and text descriptor parsers are fuzzed, on two
  tiers.** VMDK is two parsers that fail differently — the binary header
  carries `grain_size`, `num_gtes_per_gt`, `gd_offset` and `capacity`,
  all used in arithmetic on the read path, and the descriptor is text
  with unbounded line lengths, extent counts that need not match the file
  and parent links. Neither had a fuzz target. `fuzz/` holds `image`,
  `header` and `descriptor` and runs nightly on a bounded budget;
  `tests/fuzz_decoders.rs` is the gate, 7,296 deterministic cases in a
  quarter of a second on the stable toolchain.

  The descriptor target uses `from_utf8` rather than a lossy conversion,
  because that is what the read path does: a descriptor that is not UTF-8
  is refused there, so mutating one into a lossily-repaired string would
  test a path no image can reach.

  `the_corpus_reads_back_what_qemu_img_wrote` makes the corpus an oracle
  rather than fuel — `A` at 0, `B` at 500,000, zeros in the hole between
  — on a machine with no `qemu-img` installed (#114).

- **`streamOptimized` images are read** (#48), the layout inside every
  OVA. A grain-table entry names a marker (the grain's virtual LBA and
  its compressed length) followed by a zlib stream, which is inflated,
  checked to be the grain the entry is for, and kept for the next read of
  the same grain. The grain directory comes from the header or, when the
  header says it is at the end, from the footer. Version 3 is accepted
  only with DEFLATE compression and compression only in version 3.
  Writing is refused. New dependency: `flate2`, on its pure-Rust backend.
- `SparseHeader::has_redundant_grain_directory`.
- `header::SUPPORTED_VERSIONS` and `header::MAGIC_VMFS_SPARSE`.
- The `FLAG_REDUNDANT_GRAIN_TABLE` constant.
- `SparseHeader::uses_zeroed_grain_marker`, plus the `FLAG_ZEROED_GRAIN`
  and `GTE_ZEROED_GRAIN` constants that name the two halves of the
  convention.

### Fixed

- **The public docs build, and CI runs rustdoc.** Nothing here built the docs,
  and `cargo build`, `cargo test` and `cargo clippy` all ignore intra-doc
  links, so a link to a private item or to something renamed away was
  invisible to every gate this repository has. Three errors on `main`:

  - `src/descriptor.rs` linked `[declares_parent]`, which is private — a link
    from a public page to a private item renders as plain text, promising
    documentation a reader cannot reach.
  - `src/reader.rs` wrote `gt[gte]` in prose, which rustdoc read as a link to
    an item named `gte`. It is code, so it is in backticks now.
  - `src/reader.rs`'s module doc gave `[Error::Unsupported]` an explicit target
    the shortcut already resolved.

  The gate is in the `fmt` job with `RUSTDOCFLAGS: -D warnings` — rustdoc's
  default is to warn and carry on, which is how a page ships with its links
  dead and no failure anywhere. The sibling `rust-img-qcow2` reached eight
  errors this way (qcow2#105), and fixing those surfaced seven more, because
  rustdoc stops at the first failing pass and the errors mask each other.

  That job needed `../rust-fs-core` checked out for the first time: `cargo doc`
  resolves the path dependency even though `cargo fmt` does not.

- **Grain pointers are checked against every metadata region, not a
  floor.** The guard was one scalar floor: grain tables above it could be
  read as guest data and overwritten by a write, and an `rgd_offset`
  after the grains lifted it over every grain. The floor is now
  `over_head`, and a grain must not overlap the header, descriptor,
  directories or any grain table a live directory names (including ones
  allocated this session).
- **Grain-table pointers are checked against the metadata before a
  write publishes into them.** A redundant directory entry was used with
  no bound at all, and a primary one only against end-of-file, so an
  entry naming the descriptor or a directory had a grain-table entry
  written over it by an ordinary write.
- **`flush` waits for writes in flight before lowering `uncleanShutdown`.**
  It took only the marker's own lock, so a flush concurrent with a write
  lowered the marker while the write was still running, and a crash then
  looked like a clean close. Writers still do not serialise with each
  other.
- **The redundant grain directory is live only when the header declares
  it.** `FLAG_REDUNDANT_GRAIN_TABLE` was defined and never read, so a
  residual `rgd_offset` in an image whose flags declare no redundant copy
  refused `open_rw` when it pointed past EOF, and otherwise had writes
  mirrored into it. Liveness now needs the flag and the offset.
- **A text file naming a `createType` is not a VMDK.** A small file was
  reported as an unsupported VMDK on the strength of that one line, which
  tells a caller probing several formats to stop looking. A descriptor
  file must now open with the `# Disk DescriptorFile` banner or carry
  `version` and `CID`, and name an extent; otherwise it is `NotVmdk`.
- **A failed read of a descriptor-sized file is an I/O error.** It was
  reported as `NotVmdk` ("magic mismatch"), discarding the device's error
  and telling a caller probing several formats to move on when nothing
  had been determined.
- **`vmdk_open_rw_on_device` no longer promises `FS_CORE_READ_ONLY`.** It
  returns a pointer and `fs_core.h` has no error-code accessor, so the
  code could never be observed. The header and doc now describe the
  channel that exists — NULL plus `fs_core_last_error_message()` — and
  that message names the non-writable backing device instead of saying
  "image was opened read-only". `Error::ReadOnly`'s own message now names
  both of its causes.
- **A short `CID` is widened, not overwritten past its end.** `qemu-img`
  writes the CID unpadded, so about one image in sixteen has fewer than
  eight digits, and the first write glued `parentCID` (or worse) onto the
  rewritten field. A one-to-eight-digit CID is now rewritten as eight
  digits with the rest of the descriptor moved into its NUL padding; a
  CID that cannot be rewritten exactly refuses `open_rw` with `Corrupt`
  instead of being guessed at. Read-only opens are unaffected.
- **An empty embedded descriptor no longer claims to be a split-disk
  extent.** An erased descriptor region is byte-identical to a split
  extent's, and a device has no filename to tell them apart, so the
  `Unsupported` message now names both readings instead of asserting
  "empty by design". The classification is unchanged.
- **A write changes the image's content identifier.** Every VMware
  descriptor carries a `CID` and a child disk records its parent's value
  in `parentCID`, so a child whose remembered value no longer matches can
  be recognised as stale. This crate refuses to open a child, and nothing
  stopped it opening the **parent** of a chain and writing to it — after
  which the two still agreed, the chain was accepted as consistent, and
  the child's view of the disk became a mixture of its own grains and a
  parent that no longer matched them. The identifier is now bumped once
  per session, before any data moves.
- **`uncleanShutdown` is set and cleared.** The byte was parsed and never
  written, so an image this crate crashed halfway through was
  byte-indistinguishable from one it closed cleanly. It is raised before
  a write and lowered by a clean `flush`.
- **A split-sparse extent is unsupported, not corrupt.** Each extent of a
  split disk carries a sparse header whose descriptor region is reserved
  and left empty, because the descriptor lives in the sidecar `.vmdk`.
  The parser saw a run of NULs, found no `createType`, and answered
  `Corrupt` about a healthy and complete file. The two verdicts mean
  opposite things to a caller — one invites a warning, a repair, or a
  refusal to trust the disk; the other says to use a different reader —
  so an empty descriptor region is now read as the positive signal it is.
  A region with *content* that fails to parse is still `Corrupt`.
- **A sparse-extent revision this crate cannot read is refused by its
  version.** The header's format revision was parsed and never compared
  to anything, so an image declaring any revision at all was read with
  version-1 semantics. Version 3 — the stream-optimized layout, with
  compressed grains, grain markers and a footer replacing the header —
  was refused only by a *second* field, `compressAlgorithm`, which leaves
  the refusal resting on the one place the format states the fact twice;
  an image making only the first statement walked through. Versions 1 and
  2 are both accepted: `qemu-img` writes 2 for a monolithic sparse extent
  carrying the zeroed-grain marker, which this crate reads.
- **An ESXi `vmfsSparse` extent is refused as `vmfsSparse`, not as "not a
  VMDK".** Its magic is `COWD` rather than `KDMV`, so it failed the magic
  test — the same wrong verdict the flat layouts used to get, by a
  different route. The descriptor parser has carried a stable
  `vmfsSparse` message all along that nothing could reach.
- **A one-sector write no longer allocates whatever `num_gtes_per_gt`
  asks for.** The read path bounds a grain table against the file before
  loading it; the write path *creates* one, so nothing preceded it, and
  it sized both the allocation and its zero-fill buffer straight from the
  header field. With `num_gtes_per_gt` patched to `0x0100_0000`, a
  512-byte write into a 69,120-byte image produced a 67,243,520-byte file
  and a 64 MiB zero buffer. The field is now capped at parse time, which
  covers both paths.
- **A flat or split VMDK is refused by its create type, not denied to be
  a VMDK.** The file a user is handed for `monolithicFlat`,
  `twoGbMaxExtentFlat` or `twoGbMaxExtentSparse` is a few hundred bytes
  of descriptor text with no `KDMV` magic anywhere in it, so the
  sparse-header parse failed first and reported "corrupt" or "not a
  VMDK". Both are false, and false in the direction that leads a probing
  caller to move on and tell the user their VMDK is unrecognised. `open`
  now reads the head of the file first and, when it is a descriptor,
  returns `Unsupported` naming the create type. Only a file that is
  neither a sparse extent nor a parseable descriptor is `NotVmdk`.
- **Writes keep the redundant grain directory in step with the primary.**
  A sparse VMDK carries a second copy of the grain directory and of every
  grain table — `rgd_offset`, announced by bit 1 of `flags`, and present
  on every image qemu and VMware produce. It was parsed and never used,
  so after a write the two copies disagreed: the primary said a grain was
  at sector N and the redundant copy still said it was absent. Nothing
  reported it, because `qemu-img check` does not consult the redundant
  tables — and the fallback read those tables exist for then returned a
  hole where the data was. A grain table this crate allocated was worse
  than stale: it was missing from the redundant directory entirely.
- **Concurrent writes no longer lose data while reporting success.**
  Every structure had its own lock and none was held across the
  test-then-allocate-then-publish sequence that allocation is, so two
  threads writing into the same absent grain table — or the same sparse
  grain — could both allocate, and the second could overwrite the
  first's published pointer. Both calls returned `Ok(())`; one writer's
  bytes were left in a grain nothing referenced, and the offset read
  back as zeros. Allocation is now serialised as a whole, while a write
  into a grain that already exists still runs unserialised.
- **The grain-table cache is keyed by the table, not the slot.** It
  recorded which directory *index* was cached, so an update meant for
  one table could be applied to a different table's cached contents.
- **A zeroed grain reads as zeros, not as the descriptor.** A grain-table
  entry of `1` is the format's zeroed-grain marker — "present and entirely
  zero" — announced by bit 2 of the header's `flags`. That flags word was
  parsed and never read, so the marker was followed as if it were host
  sector 1, which is where the embedded descriptor lives: a region the
  guest had zeroed came back as the image's own ASCII configuration text,
  with no error. Writing into such a grain landed the payload on the
  descriptor and left a file `qemu-img` could no longer open.
- **A grain pointer into the image's own metadata is refused.** The grain
  *table* pointer had been bounds-checked since it was written; the grain
  pointer was checked only by the read failing past EOF. A pointer that
  lands inside the header, the descriptor or a grain directory is now an
  error rather than plausible-looking bytes.

### Changed

- **`tests/changelog.rs` gains the release checks.** *(rust-img-qcow2#120)*
  This repository had the first, three-assertion version — written for
  #71, where `[Unreleased]` reached seven `### Fixed` headings and a review bot
  reported it five times before anyone acted. The sibling `rust-img-vhdx` grew
  it to six for rust-img-vhdx#63, and this brings the copies into line:

  - `[package].version` equals the newest `## [x.y.z]` section;
  - a released section carrying a breaking note bumped the **minor**;
  - every released section has a `[x.y.z]: <url>` definition;
  - the marker scan reads a break however it is spelled, and does not match
    near-misses — this one exists because the first version matched `BREAKING`
    case-sensitively and `rust-img-vhd` writes it lowercase, so the guard would
    have let a break ship as a patch (rust-img-vhdx#128);
  - the version parser reads a heading or skips it, never guesses.

  Nothing to fix here: all six pass on this changelog as it stands. The two
  repositories that lacked the guard were the two with duplicate headings, and
  both have been corrected (rust-img-vhd#108, rust-img-qcow2#121).

  **The pending release is a patch, and that is checked rather than assumed.**
  Diffing the public surface since `v0.3.5` turns up one signature change —
  `open_on_device` takes `Arc<dyn BlockRead>` where it took
  `Arc<dyn BlockDevice>` — which reads like a break and is not: trait upcasting
  coerces at the call site, so an expression a pre-change caller wrote still
  compiles. Verified by compiling exactly that expression rather than by
  reasoning about it. Everything else is an addition, and the new `GrainState`
  variants are on a private enum.


- **`fuzz/Cargo.toml` follows this crate's `am-fs-core` pin, and a test says
  so.** *(rust-img-qcow2#118)* The fuzz crate is a separate package with its own
  manifest and lockfile, so nothing about bumping the parent's dependency
  pointed at the child's: this one required `0.2.10` while the crate required
  `0.2.13`, and `fuzz.yml` already checked core out at `v0.2.13`.

  It was green throughout, which is the problem. `version = "0.2.10"` is a caret
  requirement that `0.2.13` satisfies, the `path` source is what cargo actually
  uses, and `cargo fuzz run` is not passed `--locked`, so the stale
  `fuzz/Cargo.lock` was rewritten in place on every run. The day core reaches
  `0.3.0` the parent resolves and the fuzz crate does not — and that surfaces
  in a nightly cron, naming a version requirement rather than the bump behind
  it.

  `the_fuzz_crate_requires_the_same_core_as_this_one` in
  `tests/fuzz_decoders.rs` compares the two manifests' `version` fields. It
  refuses a bare `path` dependency too, since one passes every other check in
  that file while saying nothing about which core it is for. Both failure modes
  were confirmed to fail before the fix went in.

  All four image crates had drifted, in three different ways.

- **The qemu cross-validation target is gated by its feature, and linted.**
  *(#113, #116)* `tests/qemu_validation.rs` opens with
  `#![cfg(feature = "qemu-validation")]` and `Cargo.toml` had no `[[test]]`
  entry for it, so `cargo test --locked --all-targets` — the debug matrix and
  the release job — built an empty binary, ran it, and printed

  ```text
       Running tests/qemu_validation.rs
  test result: ok. 0 passed; 0 failed; 0 ignored; ...
  ```

  a passing line under the cross-validation suite's own name for a run that
  validated nothing. `0 passed` and `26 passed` read the same to anyone
  scanning, and the executed-test floor cannot tell them apart either: it sums
  `passed` counts and a zero adds nothing.

  `required-features = ["qemu-validation"]` takes the target out of
  `--all-targets`, so the line is **absent** rather than green — measured, the
  debug tier's log no longer mentions `qemu_validation` at all.

  That leaves the `qemu-validation` job as the only place the file is compiled
  with its bodies present, so that job now lints it:
  `cargo clippy --locked --features qemu-validation --test qemu_validation --
  -D warnings`. The existing `clippy` step runs `--all-targets`, which reads as
  "everything" and is not — a `required-features` target is not built unless
  the feature is on — so `-D warnings` was enforced on every target in this
  repository except its only independent oracle.

  Two guards, so neither half can quietly go away again:
  `tests/feature_gated_targets.rs` parses `Cargo.toml` and holds every test
  target with a crate-level `#![cfg(feature = "...")]` to having a matching
  `required-features`, refusing any gate spelling it cannot read rather than
  skipping it; `the_pr_gate_still_cross_validates_against_qemu_img` in
  `tests/ci_profile.rs` gained a third assertion for the clippy step, with six
  cases of its own covering the spellings that do and do not lint it.

- **Allocation asks the device for room instead of writing past its end, and
  the `am-fs-core` pin moves to v0.2.13.** *(#89, #117, #121, #123)*
  Appending is the only way a monolithicSparse VMDK allocates, and it worked
  because a write past the end of a `FileDevice` grew the file underneath it.
  rust-fs-core#75 made that a refusal — rightly, since `size_bytes()` went on
  reporting the length taken at construction while the file grew
  (rust-fs-core#70) — and the pin sat six releases behind because of it.
  Measured: **12 failures** against core v0.2.13, 0 against v0.2.10, the
  largest count of the four image crates.

  `BlockDevice::set_len` (rust-fs-core#161) is called in **exactly one
  place**, `VmdkReader::allocate_sectors`. Three writes land at the tail — the
  full-grain zero-init and the payload in `allocate_and_write`, and the fresh
  table in `allocate_blank_grain_table` — and all three reach it through that
  function, which is the crate's declared allocation cursor. It is called
  under the cursor lock and **before** the cursor moves, so two allocators
  cannot be handed the same tail and a refusal leaves the cursor describing
  the device that is really there.

- **`VmdkReader::file_extent` is the device's own answer again.** It read
  `size_bytes().max(alloc_cursor * SECTOR_SIZE)`, because a `FileDevice`'s
  declared length stopped being the file's the first time a grain or a table
  was appended — its own doc comment said so. `set_len` moves the declared
  length with the file, so the `max()` compared a number against itself. Two
  answers to one question is how they come to differ; `file_extent` is the EOF
  bound in `redundant_gt_sector` and elsewhere, so this is a correctness
  simplification rather than a tidy-up.

- **`VmdkReader` answers `can_grow() == false` where it is exposed as a
  `BlockDevice`.** The image file grows constantly; the guest disk does not.
  Its length is the header's `capacity`, so changing it means rewriting the
  header and the grain directory sized from it — not writing past the end.
  Spelled out rather than left to the default, so the answer is a decision.

  `set_len` and `can_grow` are **defaulted** to a refusal on the trait, so a
  wrapping device that omits them turns a growable device into one that cannot
  allocate. `StallingDevice` and `CountingFlushes` in `tests/write.rs` forward
  both; without the second of those,
  `a_write_flushes_only_where_the_ordering_needs_it` fails on the first grain
  it allocates rather than on its flush count.

- **`ci.yml` checks `rust-fs-core` out once, and `FS_CORE_ROOT` is gone.**
  There were two checkouts at two refs — v0.2.10 for the library and v0.2.13
  for `scripts/output-budget.sh`, which the tiers run. Both are v0.2.13 now,
  so `tier.sh` finds the wrapper in `../rust-fs-core`, the sibling candidate
  it looks at second. `release.yml` and `fuzz.yml` move with it (#123).

- **The output-budget wrapper comes from `rust-fs-core`, and is no longer
  vendored here.** `scripts/output-budget.sh` was a copy of
  fs-linux-test-harness's, and a copy is a thing that drifts; it is deleted.
  `scripts/tier.sh` now resolves the canonical script at run time —
  `$FS_CORE_ROOT`, else `../rust-fs-core`, else the `am-fs-core` package
  `cargo metadata` resolves — verifies it answers `--version` with
  `rust-fs-core-output-budget 1`, copies it into `tmp/` for the run and
  removes it afterwards. Anything unresolved or unverified is fatal: there is
  no fallback to a local copy, because a silent fallback is how the copies
  diverged in the first place. No digest is pinned; a SHA-256 repeated across
  the family would have to be updated everywhere for any edit to the wrapper,
  which is the lockstep this removes. `tests/output_budget.rs` now guards the
  resolver — including its two refusals — rather than another repository's
  script. The verbose switch is `OUTPUT_BUDGET_VERBOSE`, not `FLTH_VERBOSE`
  (rust-fs-core#153).
- `open_rw` refuses an image whose redundant grain directory does not fit
  inside the file. A read-only open still succeeds, since reads never
  consult it.
- **One required check, `ci-ok`, stands for every job in `ci.yml`.**
  Branch protection named six job names by hand — `fmt`, the three
  `test / <os>` matrix legs, `test (release)` and `qemu-validation` — so
  adding a matrix leg produced a check that gated nothing, and renaming a
  job left a required name no job reports, which GitHub reads as
  permanently pending rather than failed. `ci-ok` runs with
  `if: always()`, `needs:` every other job in `ci.yml`, and fails when any
  of them failed, was cancelled or was skipped.
  `tests/ci_aggregate_gate.rs` holds `ci.yml` and `.github-guard` to each
  other (#111).

## [0.3.5] — 2026-09-06

### Fixed

- A grain size that multiplies out to zero is refused. The descriptor
  states a grain in sectors; zero, or a value that wraps when turned
  into bytes, made the first read divide by zero.

## [0.3.4] — 2026-09-04

### Changed

- **One grain walk.** The grain-table traversal existed in several copies; it
  is now written once.
- **The header field offsets have names**, and the tests read the same ones
  rather than repeating the numbers.

### Fixed

- Fixtures clean up after a panicking test instead of leaving temp images
  behind.

## [0.3.3] — 2026-08-29

### Fixed

- **An image that declares a parent is refused rather than read as if it had
  none.** A VMDK with a parent is only half the data; reading it standalone
  returns whatever the child happens to contain and silently invents the rest.

### Added

- `chore` tasks own this crate's build, and the code-review report is recorded
  in the repo.
- The github-guard hook set replaces the hand-rolled pre-commit hooks.

## [0.3.2] — 2026-06-21

### Changed

- The publish job clones its path-dependency siblings, pinned to a tag rather
  than tracking a branch, and publishing is gated on the disk-image validator
  cross-check. A release built from a floating dependency is not reproducible.

## [0.3.1] — 2026-06-09

### Changed

- Pinned toolchain moves from 1.94.1 to 1.95.0, in lockstep with the rest of
  the family. A straggler links two copies of `_rust_eh_personality` into any
  consumer that binds both.

## [0.3.0] — 2026-06-01

### Added

- Cross-validation against an external disk-image validator.
- Unit tests for header and descriptor parsing; reader corruption and
  write-persistence tests.

## [0.2.0] — 2026-05-12

### Added

- Device-backed reader and the `monolithicSparse` write path.
- Release-on-tag pipeline using trusted publishing, and CI (test, fmt, clippy).

### Changed

- `am-fs-core` dependency moves to 0.2.

[Unreleased]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.9.0...HEAD
[0.9.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.5...v0.4.0
[0.3.5]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/antimatter-studios/rust-img-vmdk/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/antimatter-studios/rust-img-vmdk/releases/tag/v0.2.0
