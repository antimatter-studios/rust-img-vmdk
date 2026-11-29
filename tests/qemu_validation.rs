//! Cross-validation against `qemu-img` (VMDK monolithicSparse).
//!
//! Gated behind the `qemu-validation` feature so regular `cargo test`
//! does not require qemu-img on PATH. Run with:
//!
//!     cargo test --features qemu-validation --test qemu_validation
//!
//! Licensing posture: `qemu-img` is invoked as a separate OS process.
//! No QEMU source or binary is linked into this crate, and `qemu-img`
//! is never bundled into a release artifact.
//!
//! The reader/writer only handles `monolithicSparse`, so every qemu
//! fixture is created with `-o subformat=monolithicSparse`. Three
//! directions are cross-checked:
//!
//!   1. cross-read   — qemu produces a VMDK, our reader consumes it
//!      (empty + populated).
//!   2. cross-write  — our writer mutates a qemu-created VMDK; qemu-img
//!      check then validates structure and convert extracts the bytes.
//!   3. metadata     — qemu-img info reports the virtual size we read.

#![cfg(feature = "qemu-validation")]

use std::path::{Path, PathBuf};
use std::process::Command;

use fs_core::layers::Extent;
use fs_core::{BlockRead, FileDevice};
use img_vmdk::salvage::VmdkSalvage;
use img_vmdk::VmdkReader;

mod common;
use common::TempPath;

const QEMU_IMG: &str = "qemu-img";
const QEMU_IO: &str = "qemu-io";

fn run_qemu(args: &[&str]) -> std::process::Output {
    Command::new(QEMU_IMG)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke `{QEMU_IMG}` ({e}); install qemu-utils?"))
}

/// `qemu-io` ships in the same package as `qemu-img`. It is the only way
/// to get a *zeroed grain* into a fixture: `qemu-img convert` writes an
/// unallocated grain for a zero region, whereas an explicit zero write
/// into an image created with `zeroed_grain=on` writes the marker.
fn run_qemu_io(args: &[&str]) -> std::process::Output {
    Command::new(QEMU_IO)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke `{QEMU_IO}` ({e}); install qemu-utils?"))
}

fn assert_qemu_io(args: &[&str]) {
    let out = run_qemu_io(args);
    assert!(
        out.status.success(),
        "`qemu-io {}` failed:\n--- stdout ---\n{}\n--- stderr ---\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

fn assert_qemu(args: &[&str]) {
    let out = run_qemu(args);
    assert!(
        out.status.success(),
        "`qemu-img {}` failed:\n--- stdout ---\n{}\n--- stderr ---\n{}",
        args.join(" "),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

/// Self-deleting, so a panicking assertion leaves nothing behind. The
/// shared helper names a `.vmdk`; a raw image takes that path with its
/// extension swapped, keeping the same unique stem.
fn tmp(ext: &str, name: &str) -> TempPath {
    let mut p = TempPath::new(&format!("qemu_{name}"));
    let path = p.0.with_extension(ext);
    p.0 = path;
    p
}

fn vmdk_path(name: &str) -> TempPath {
    tmp("vmdk", name)
}
fn raw_path(name: &str) -> TempPath {
    tmp("raw", name)
}

fn qemu_create(path: &Path, size: &str) {
    assert_qemu(&[
        "create",
        "-f",
        "vmdk",
        "-o",
        "subformat=monolithicSparse",
        path.to_str().unwrap(),
        size,
    ]);
}

fn qemu_check(path: &Path) {
    assert_qemu(&["check", path.to_str().unwrap()]);
}

/// A temp *directory* that removes itself on drop.
///
/// The single-file `TempPath` is not enough for the subformats that are
/// more than one file: `monolithicFlat` writes a descriptor plus a
/// `-flat.vmdk`, and the `twoGbMaxExtent*` pair write a descriptor plus
/// numbered extents. Cleaning those up by name means knowing qemu's
/// naming scheme; a directory does not.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("vmdk_qemu_{}_{n}_{name}", std::process::id()));
        std::fs::create_dir_all(&p).expect("create fixture directory");
        TempDir(p)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Create an image in `subformat` and hand back the path qemu would
/// expect a caller to open — the descriptor file.
fn qemu_create_subformat(dir: &TempDir, subformat: &str, size: &str) -> PathBuf {
    let path = dir.join(&format!("{subformat}.vmdk"));
    assert_qemu(&[
        "create",
        "-f",
        "vmdk",
        "-o",
        &format!("subformat={subformat}"),
        path.to_str().unwrap(),
        size,
    ]);
    path
}

fn qemu_convert_raw_to_vmdk(raw: &Path, vmdk: &Path) {
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=monolithicSparse",
        raw.to_str().unwrap(),
        vmdk.to_str().unwrap(),
    ]);
}

fn qemu_convert_vmdk_to_raw(vmdk: &Path, raw: &Path) {
    assert_qemu(&[
        "convert",
        "-f",
        "vmdk",
        "-O",
        "raw",
        vmdk.to_str().unwrap(),
        raw.to_str().unwrap(),
    ]);
}

/// Build a VMDK whose grain tables can carry the zeroed-grain marker,
/// populate every grain from `raw`, then punch a zero region so one of
/// them becomes a marker rather than a pointer.
///
/// `zeroed_grain=on` sets bit 2 of the header's `flags` word; the
/// explicit `write -z` is what turns the grain's table entry into `1`.
fn qemu_image_with_a_zeroed_grain(vmdk: &Path, raw: &Path, hole_at: u64, hole_len: u64) {
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=monolithicSparse,zeroed_grain=on",
        raw.to_str().unwrap(),
        vmdk.to_str().unwrap(),
    ]);
    assert_qemu_io(&[
        "-f",
        "vmdk",
        "-c",
        &format!("write -z {hole_at} {hole_len}"),
        vmdk.to_str().unwrap(),
    ]);
}

fn qemu_virtual_size(path: &Path) -> u64 {
    let out = run_qemu(&["info", "--output=json", path.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "qemu-img info failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim(),
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("info JSON parses");
    assert_eq!(v["format"], "vmdk");
    v["virtual-size"].as_u64().expect("virtual-size is u64")
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn qemu_img_is_callable() {
    let out = run_qemu(&["--version"]);
    assert!(out.status.success(), "qemu-img --version exited non-zero");
}

/// Direction 1 (structural): qemu's own monolithicSparse passes its own
/// check on this host.
#[test]
fn qemu_check_passes_on_empty_qemu_image() {
    let p = vmdk_path("empty");
    qemu_create(&p, "4M");
    qemu_check(&p);
}

/// A flat or split VMDK is a descriptor *file*: a few hundred bytes of
/// plain text naming the extents that hold the data. There is no `KDMV`
/// magic anywhere in it, so the sparse-header parse fails first and the
/// image is reported as not a VMDK at all.
///
/// That is false, and false in the direction that hurts. A caller
/// probing a file against several container readers takes "not a VMDK"
/// as permission to move on, and ends up telling the user their VMDK is
/// unrecognised — for a file whose first line reads
/// `# Disk DescriptorFile`. `Unsupported` naming the create type tells
/// them which conversion to run instead.
///
/// None of these are exotic: `monolithicFlat` is what
/// `qemu-img create -f vmdk` produces with no `-o subformat=`, and the
/// `twoGbMaxExtent*` pair is what anything targeting older VMware or
/// FAT32 media produces.
#[test]
fn a_flat_or_split_descriptor_names_its_create_type_rather_than_denying_it_is_a_vmdk() {
    for subformat in [
        "monolithicFlat",
        "twoGbMaxExtentSparse",
        "twoGbMaxExtentFlat",
    ] {
        let dir = TempDir::new(subformat);
        let path = qemu_create_subformat(&dir, subformat, "8M");
        // qemu reads the set it just wrote, so the fixture is sound.
        assert_eq!(qemu_virtual_size(&path), 8 * 1024 * 1024);

        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::Unsupported(msg)) => assert!(
                msg.contains(subformat),
                "the refusal must name the create type; for {subformat} it said {msg:?}"
            ),
            Err(other) => panic!("{subformat}: expected Unsupported, got {other}"),
            Ok(_) => panic!("{subformat}: opened a layout this crate cannot read"),
        }
    }
}

/// Which sparse-extent revisions this crate accepts is a question about
/// real files, not about the spec, so it is pinned against real files.
///
/// `qemu-img` writes version 1 for a plain monolithic sparse extent and
/// **2** for the same image when it carries the zeroed-grain marker —
/// which this crate reads, and has two tests above for. Accepting only
/// version 1, which is what the header field's own documentation would
/// suggest, would refuse images this very suite produces.
///
/// Version 3 is the stream-optimized revision and is refused. It was
/// already refused in practice, but by `compressAlgorithm` rather than
/// by the version — the one place the format states the same fact twice,
/// which leaves an image making only the first statement to walk
/// through.
#[test]
fn the_revisions_qemu_writes_are_the_revisions_we_accept() {
    let dir = TempDir::new("versions");
    let raw = dir.join("src.raw");
    std::fs::write(&raw, pattern(2 * 1024 * 1024)).unwrap();

    let plain = dir.join("plain.vmdk");
    qemu_convert_raw_to_vmdk(&raw, &plain);
    assert_eq!(VmdkReader::open(&plain).unwrap().header().version, 1);

    let zeroed = dir.join("zeroed.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=monolithicSparse,zeroed_grain=on",
        raw.to_str().unwrap(),
        zeroed.to_str().unwrap(),
    ]);
    let r = VmdkReader::open(&zeroed).expect("a zeroed-grain image is version 2 and readable");
    assert_eq!(r.header().version, 2);
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, pattern(4096));

    let stream = dir.join("stream.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=streamOptimized",
        raw.to_str().unwrap(),
        stream.to_str().unwrap(),
    ]);
    let r = VmdkReader::open(&stream).expect("a stream-optimized extent is version 3 and readable");
    assert_eq!(r.header().version, 3);
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, pattern(4096));
}

/// Bytes that are partly zero, so qemu leaves some grains unallocated, and
/// partly varied, so compressed grains differ in length.
fn stream_source() -> Vec<u8> {
    let mut data = vec![0u8; 2 * 1024 * 1024 + 12345];
    let mut x = 0x9E37_79B9u32;
    for (i, byte) in data.iter_mut().enumerate() {
        if (i / 65536) % 3 == 1 {
            continue;
        }
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *byte = if i % 97 < 40 {
            (x >> 24) as u8
        } else {
            (i % 251) as u8
        };
    }
    data
}

/// Cross-read (stream-optimized, #48): the layout inside every OVA reads
/// back byte for byte -- whole, and in unaligned pieces that start and end
/// inside compressed grains -- and is refused for writing.
#[test]
fn our_reader_matches_a_qemu_stream_optimized_image() {
    let dir = TempDir::new("stream-read");
    let raw = dir.join("src.raw");
    let data = stream_source();
    std::fs::write(&raw, &data).unwrap();
    let stream = dir.join("stream.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=streamOptimized",
        raw.to_str().unwrap(),
        stream.to_str().unwrap(),
    ]);
    assert!(
        std::fs::metadata(&stream).unwrap().len() < data.len() as u64 / 2,
        "fixture: the grains must actually be compressed"
    );

    let r = VmdkReader::open(&stream).unwrap();
    assert!(r.header().is_stream_optimized());
    let mut whole = vec![0xAAu8; data.len()];
    r.read_at(0, &mut whole).unwrap();
    assert!(
        whole == data,
        "the whole stream-optimized disk read back differently"
    );
    for (at, len) in [
        (100, 5),
        (65_530, 20),
        (131_000, 70_000),
        (data.len() - 7, 7),
    ] {
        let mut piece = vec![0xAAu8; len];
        r.read_at(at as u64, &mut piece).unwrap();
        assert!(piece == data[at..at + len], "piece at {at}+{len}");
    }

    match VmdkReader::open_rw(&stream) {
        Err(img_vmdk::Error::Unsupported(msg)) => {
            assert!(msg.contains("stream-optimized"), "{msg}")
        }
        Err(other) => panic!("refused for the wrong reason: {other}"),
        Ok(_) => panic!("a stream-optimized image opened for writing"),
    }
}

/// A stream written in one pass puts its grain directory in a FOOTER: the
/// header says "at the end" (all ones), and a copy of the header with the
/// real offset sits before the end-of-stream marker. qemu writes the
/// offset in place, so the variant is built from its image.
#[test]
fn a_stream_optimized_image_with_its_directory_in_the_footer_reads_back() {
    let dir = TempDir::new("stream-footer");
    let raw = dir.join("src.raw");
    let data = stream_source();
    std::fs::write(&raw, &data).unwrap();
    let stream = dir.join("stream.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=streamOptimized",
        raw.to_str().unwrap(),
        stream.to_str().unwrap(),
    ]);
    let mut bytes = std::fs::read(&stream).unwrap();
    let header: Vec<u8> = bytes[..512].to_vec();
    bytes[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    // footer marker (size 0, type 3), footer header, end-of-stream marker
    let mut marker = vec![0u8; 512];
    marker[12..16].copy_from_slice(&3u32.to_le_bytes());
    bytes.extend_from_slice(&marker);
    bytes.extend_from_slice(&header);
    bytes.extend_from_slice(&[0u8; 512]);
    let footer = dir.join("footer.vmdk");
    std::fs::write(&footer, &bytes).unwrap();

    let r = VmdkReader::open(&footer).expect("the footer names the grain directory");
    let mut whole = vec![0u8; data.len()];
    r.read_at(0, &mut whole).unwrap();
    assert!(whole == data, "read through the footer's directory differs");

    // Exact same QEMU-produced grains, but the leading header is gone.
    bytes[..512].fill(0);
    std::fs::write(&footer, &bytes).unwrap();
    let source = FileDevice::open(&footer).unwrap();
    let disk = VmdkSalvage::new().virtual_disk(&source).unwrap();
    assert!(disk.unknown().is_empty(), "{:?}", disk.unknown());
    whole.fill(0xaa);
    disk.read_at(0, &mut whole).unwrap();
    assert_eq!(whole, data);
}

/// A grain-table entry that names something other than its own compressed
/// grain -- a metadata marker, or another grain's record -- is corrupt, not
/// data to inflate.
#[test]
fn a_grain_entry_naming_the_wrong_record_is_refused() {
    let dir = TempDir::new("stream-wrong");
    let raw = dir.join("src.raw");
    let data = stream_source();
    std::fs::write(&raw, &data).unwrap();
    let stream = dir.join("stream.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=streamOptimized",
        raw.to_str().unwrap(),
        stream.to_str().unwrap(),
    ]);
    let bytes = std::fs::read(&stream).unwrap();
    let gd = u64::from_le_bytes(bytes[56..64].try_into().unwrap()) as usize * 512;
    let gt = u32::from_le_bytes(bytes[gd..gd + 4].try_into().unwrap()) as usize * 512;
    let entry =
        |i: usize| u32::from_le_bytes(bytes[gt + 4 * i..gt + 4 * i + 4].try_into().unwrap());
    let (first, second) = (entry(0), entry(2));
    assert!(
        first != 0 && second != 0,
        "fixture: grains 0 and 2 are allocated"
    );

    let mut swapped = bytes.clone();
    swapped[gt..gt + 4].copy_from_slice(&second.to_le_bytes());
    let path = dir.join("swapped.vmdk");
    std::fs::write(&path, &swapped).unwrap();
    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    match r.read_at(0, &mut buf) {
        Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("different grain"), "{msg}"),
        other => panic!("grain 0 served grain 2's record: {other:?}"),
    }
}

/// A qemu stream-optimized image of [`stream_source`], and its bytes.
fn stream_image(dir: &TempDir) -> (Vec<u8>, Vec<u8>) {
    let raw = dir.join("src.raw");
    let data = stream_source();
    std::fs::write(&raw, &data).unwrap();
    let stream = dir.join("stream.vmdk");
    assert_qemu(&[
        "convert",
        "-f",
        "raw",
        "-O",
        "vmdk",
        "-o",
        "subformat=streamOptimized",
        raw.to_str().unwrap(),
        stream.to_str().unwrap(),
    ]);
    (data, std::fs::read(&stream).unwrap())
}

/// The byte offset of grain-table 0's entry `i`.
fn grain_entry_at(bytes: &[u8], i: usize) -> usize {
    let gd = u64::from_le_bytes(bytes[56..64].try_into().unwrap()) as usize * 512;
    u32::from_le_bytes(bytes[gd..gd + 4].try_into().unwrap()) as usize * 512 + 4 * i
}

/// Two entries naming one record: after the first reads correctly, the
/// second is still checked against the marker, not served from the
/// inflated-grain cache.
#[test]
fn a_record_named_by_two_entries_is_refused_for_the_second_after_the_first_is_read() {
    let dir = TempDir::new("stream-shared");
    let (data, mut bytes) = stream_image(&dir);
    let (first, third) = (grain_entry_at(&bytes, 0), grain_entry_at(&bytes, 2));
    let record: [u8; 4] = bytes[first..first + 4].try_into().unwrap();
    bytes[third..third + 4].copy_from_slice(&record);
    let path = dir.join("shared.vmdk");
    std::fs::write(&path, &bytes).unwrap();
    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    r.read_at(0, &mut buf).unwrap();
    assert!(buf == data[..512], "grain 0 reads its own record");
    match r.read_at(2 * 65536, &mut buf) {
        Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("different grain"), "{msg}"),
        other => panic!("grain 2 was served grain 0's cached bytes: {other:?}"),
    }
}

/// A record length no zlib stream of one grain reaches is refused before
/// it is allocated. The file is extended so the length is inside it, and
/// the stream is still valid, so only the bound can refuse it.
#[test]
fn a_compressed_record_longer_than_any_grain_stream_is_refused() {
    let dir = TempDir::new("stream-long");
    let (data, mut bytes) = stream_image(&dir);
    let entry = grain_entry_at(&bytes, 0);
    let record = u32::from_le_bytes(bytes[entry..entry + 4].try_into().unwrap()) as usize * 512;
    let path = dir.join("long.vmdk");
    std::fs::write(&path, &bytes).unwrap();
    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    r.read_at(0, &mut buf).unwrap();
    assert!(buf == data[..512], "control: the unpatched record reads");

    let too_long = 2 * 65536u32;
    bytes[record + 8..record + 12].copy_from_slice(&too_long.to_le_bytes());
    bytes.resize(bytes.len() + 4 * 65536, 0);
    std::fs::write(&path, &bytes).unwrap();
    let r = VmdkReader::open(&path).unwrap();
    match r.read_at(0, &mut buf) {
        Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("longer than"), "{msg}"),
        other => panic!("a {too_long}-byte record for a 64 KiB grain was read: {other:?}"),
    }
}

/// A stream-optimized grain is inflated whole, so a grain size past
/// qemu's 1 GiB limit is refused at open rather than allocated on a read.
/// 1 GiB itself still opens.
#[test]
fn a_stream_optimized_grain_past_one_gib_is_refused_at_open() {
    let dir = TempDir::new("stream-grain");
    let (_, mut bytes) = stream_image(&dir);
    let path = dir.join("grain.vmdk");
    bytes[20..28].copy_from_slice(&0x20_0000u64.to_le_bytes());
    std::fs::write(&path, &bytes).unwrap();
    if let Err(img_vmdk::Error::Corrupt(msg)) = VmdkReader::open(&path) {
        assert!(
            !msg.contains("1 GiB"),
            "a 1 GiB grain is qemu's limit, not past it"
        );
    }
    for sectors in [0x20_0001u64, u64::MAX / 512] {
        bytes[20..28].copy_from_slice(&sectors.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("1 GiB"), "{msg}"),
            Err(other) => panic!("{sectors} sectors: refused for the wrong reason: {other}"),
            Ok(_) => panic!("a {sectors}-sector stream-optimized grain opened"),
        }
    }
}

/// A stream-optimized header under a `monolithicSparse` descriptor is
/// refused: the two disagree about the layout.
#[test]
fn a_stream_optimized_header_under_a_monolithic_sparse_descriptor_is_refused() {
    let dir = TempDir::new("stream-desc");
    let (_, mut bytes) = stream_image(&dir);
    let from = b"createType=\"streamOptimized\"";
    let to = b"createType=\"monolithicSparse\"";
    let at = bytes
        .windows(from.len())
        .position(|w| w == from)
        .expect("fixture: qemu's descriptor names streamOptimized");
    // One byte longer: shift the rest of the descriptor text along, into
    // the first of the NULs after it.
    let end = at + bytes[at..].iter().position(|&b| b == 0).unwrap();
    bytes.copy_within(at + from.len()..end, at + to.len());
    bytes[at..at + to.len()].copy_from_slice(to);
    let path = dir.join("mislabelled.vmdk");
    std::fs::write(&path, &bytes).unwrap();
    match VmdkReader::open(&path) {
        Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("createType"), "{msg}"),
        Err(other) => panic!("refused for the wrong reason: {other}"),
        Ok(_) => panic!("a mislabelled stream-optimized image opened"),
    }
}

/// The other half of the split-image story. The sidecar descriptor has
/// no `KDMV` magic and fails in the header; the *extent* beside it has
/// magic, gets past the header, and fails in the descriptor region —
/// which qemu and VMware both reserve and leave empty, because the
/// descriptor for a split disk lives in the sidecar.
///
/// The file is not corrupt. It is a healthy, complete extent, byte for
/// byte as qemu wrote it, and `Corrupt` and `Unsupported` mean opposite
/// things to a caller: one says "this file is damaged", inviting a
/// warning, a repair, or a refusal to trust the disk, and the other says
/// "use a different reader or convert it". A probe that walks a
/// directory, or a user picking the file that looks like it holds the
/// data, reaches an extent rather than the sidecar — the extents are the
/// large files.
#[test]
fn a_split_sparse_extent_is_unsupported_rather_than_corrupt() {
    let dir = TempDir::new("split-extent");
    let sidecar = qemu_create_subformat(&dir, "twoGbMaxExtentSparse", "8M");
    assert_eq!(qemu_virtual_size(&sidecar), 8 * 1024 * 1024);

    let extent = dir.join("twoGbMaxExtentSparse-s001.vmdk");
    assert!(
        extent.exists(),
        "fixture precondition: qemu wrote the extent"
    );

    match VmdkReader::open(&extent) {
        Err(img_vmdk::Error::Unsupported(msg)) => assert!(
            msg.contains("extent"),
            "the refusal must say this is one extent of a split image, got {msg:?}"
        ),
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("opened one extent of a split image as if it were the whole disk"),
    }
}

/// A file that is neither a sparse extent nor a descriptor is still not
/// a VMDK. Widening the door for descriptor files must not turn the
/// probe into one that accepts anything.
#[test]
fn a_file_that_is_neither_a_sparse_extent_nor_a_descriptor_is_still_not_a_vmdk() {
    let dir = TempDir::new("not-a-vmdk");
    let path = dir.join("plain.bin");
    std::fs::write(&path, vec![0x5Au8; 4096]).unwrap();
    match VmdkReader::open(&path) {
        Err(img_vmdk::Error::NotVmdk) => {}
        Err(other) => panic!("expected NotVmdk, got {other}"),
        Ok(_) => panic!("expected NotVmdk, got Ok"),
    }
}

/// Cross-read (trivial): a blank qemu VMDK reads as zeros, and our
/// reader's virtual size and grain size match qemu's layout.
#[test]
fn our_reader_returns_zeros_and_geometry_for_empty_qemu_image() {
    let p = vmdk_path("zeros");
    qemu_create(&p, "4M");

    let r = VmdkReader::open(&p).unwrap();
    assert_eq!(r.virtual_size(), qemu_virtual_size(&p));
    assert_eq!(r.grain_size_bytes(), 64 * 1024); // qemu default grain

    let mut buf = vec![0u8; 65_536];
    r.read_at(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0), "empty VMDK must read zeros");
}

/// Cross-read (populated): convert a raw pattern into VMDK via qemu and
/// read it back with our reader. Exercises the GD/GT walk + grain read
/// against a real qemu sparse layout, including a multi-grain span.
#[test]
fn our_reader_matches_qemu_populated_pattern() {
    let raw = raw_path("pat-src");
    let vmdk = vmdk_path("pat-dst");

    // 300 KiB spans several 64 KiB grains.
    let data = pattern(300 * 1024);
    std::fs::write(&raw, &data).unwrap();
    qemu_convert_raw_to_vmdk(&raw, &vmdk);

    let r = VmdkReader::open(&vmdk).unwrap();
    let mut buf = vec![0u8; data.len()];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, data, "byte mismatch reading qemu-produced VMDK");
}

/// Compare surviving bytes with QEMU's raw conversion of the same image.
#[test]
fn salvage_recovers_qemus_redundant_grains_and_refuses_lost_grains() {
    const GRAIN: usize = 64 * 1024;
    let raw = raw_path("salvage-source");
    let reference = raw_path("salvage-reference");
    let vmdk = vmdk_path("salvage");
    std::fs::write(&raw, pattern(4 * GRAIN)).unwrap();
    qemu_convert_raw_to_vmdk(&raw, &vmdk);
    qemu_convert_vmdk_to_raw(&vmdk, &reference);
    let expected = std::fs::read(&reference).unwrap();

    let bytes = std::fs::read(&vmdk).unwrap();
    let header = img_vmdk::SparseHeader::parse(&bytes).unwrap();
    assert_eq!(header.grain_size, 128);
    assert!(header.has_redundant_grain_directory());
    let table = |sector: u64| {
        let offset = (512 * sector) as usize;
        let table = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        assert_ne!(table, 0);
        u64::from(table) * 512
    };
    let primary = table(header.gd_offset);
    let backup = table(header.rgd_offset);
    let bad = u32::MAX.to_le_bytes();
    common::patch(&vmdk, primary, &bad);
    common::patch(&vmdk, primary + 4, &bad);
    common::patch(&vmdk, backup + 4, &bad);

    let source = FileDevice::open(&vmdk).unwrap();
    let disk = VmdkSalvage::new().virtual_disk(&source).unwrap();
    assert_eq!(disk.unknown(), [Extent::new(GRAIN as u64, GRAIN as u64)]);
    let mut recovered = vec![0; GRAIN];
    disk.read_at(0, &mut recovered).unwrap();
    assert_eq!(recovered, expected[..GRAIN]);
    assert!(disk.read_at(GRAIN as u64, &mut recovered).is_err());
    disk.read_at((2 * GRAIN) as u64, &mut recovered).unwrap();
    assert_eq!(recovered, expected[2 * GRAIN..3 * GRAIN]);
}

/// Cross-read (zeroed grain): qemu punches a hole into an image created
/// with `zeroed_grain=on`, which puts the sentinel `1` in the grain
/// table. qemu reads that region as zeros; so must we.
///
/// Read as a host sector number instead, `1` addresses the embedded
/// descriptor — so the wrong answer here is not noise but the image's own
/// ASCII configuration text, returned with no error.
#[test]
fn our_reader_returns_zeros_for_a_grain_qemu_marked_zeroed() {
    let raw = raw_path("zg-src");
    let vmdk = vmdk_path("zg");
    const HOLE_AT: u64 = 1024 * 1024;
    const HOLE_LEN: u64 = 64 * 1024;

    let data = pattern(8 * 1024 * 1024);
    std::fs::write(&raw, &data).unwrap();
    qemu_image_with_a_zeroed_grain(&vmdk, &raw, HOLE_AT, HOLE_LEN);

    let r = VmdkReader::open(&vmdk).unwrap();
    let mut buf = vec![0xAAu8; HOLE_LEN as usize];
    r.read_at(HOLE_AT, &mut buf).unwrap();
    assert!(
        buf.iter().all(|&b| b == 0),
        "a zeroed grain must read as zeros; first 64 bytes were {:?}",
        String::from_utf8_lossy(&buf[..64])
    );

    // Whole-image agreement, which is what a stacked consumer sees.
    let converted = raw_path("zg-out");
    qemu_convert_vmdk_to_raw(&vmdk, &converted);
    let theirs = std::fs::read(&converted).unwrap();
    let mut ours = vec![0u8; theirs.len()];
    r.read_at(0, &mut ours).unwrap();
    let first_diff = ours.iter().zip(&theirs).position(|(a, b)| a != b);
    assert_eq!(
        first_diff, None,
        "our read disagrees with qemu-img convert at byte {first_diff:?}"
    );
}

/// Cross-write (zeroed grain): writing into a grain the table marks as
/// zeroed must allocate a grain, not write through to host sector 1.
///
/// The assertion that matters is the last one: writing over sector 1
/// destroys the embedded descriptor, after which `qemu-img` cannot open
/// the file at all.
#[test]
fn qemu_still_opens_an_image_after_we_write_into_a_zeroed_grain() {
    let raw = raw_path("zgw-src");
    let vmdk = vmdk_path("zgw");
    const HOLE_AT: u64 = 1024 * 1024;
    const HOLE_LEN: u64 = 64 * 1024;

    let data = pattern(8 * 1024 * 1024);
    std::fs::write(&raw, &data).unwrap();
    qemu_image_with_a_zeroed_grain(&vmdk, &raw, HOLE_AT, HOLE_LEN);

    let payload = vec![0x5Au8; 4096];
    let r = VmdkReader::open_rw(&vmdk).unwrap();
    r.write_at(HOLE_AT, &payload).unwrap();
    r.flush().unwrap();
    drop(r);

    // The image is still a VMDK.
    assert_eq!(qemu_virtual_size(&vmdk), data.len() as u64);
    qemu_check(&vmdk);

    // And qemu sees the bytes we wrote, with the rest of the punched
    // region still zero.
    let out_raw = raw_path("zgw-out");
    qemu_convert_vmdk_to_raw(&vmdk, &out_raw);
    let out = std::fs::read(&out_raw).unwrap();
    let at = HOLE_AT as usize;
    assert_eq!(&out[at..at + payload.len()], &payload[..]);
    assert!(
        out[at + payload.len()..at + HOLE_LEN as usize]
            .iter()
            .all(|&b| b == 0),
        "the untouched remainder of a zeroed grain must stay zero"
    );
    // The data outside the hole is untouched.
    assert_eq!(&out[..at], &data[..at]);
}

/// Both grain directories of an image, and the grain tables they name.
///
/// A sparse VMDK carries a second, redundant copy of the directory and
/// of every table, and announces it through bit 1 of the header's
/// `flags`. qemu and VMware both set that bit on every sparse extent
/// they produce, so this is the ordinary layout rather than an exotic
/// one.
struct Directories {
    /// Which directory slots hold a table, primary then redundant. The
    /// two directories name *different* tables by design, so their raw
    /// contents differ; what has to agree is which slots are populated.
    primary_allocated: Vec<bool>,
    redundant_allocated: Vec<bool>,
    /// The grain tables themselves, one entry list per directory slot.
    primary_gts: Vec<Vec<u32>>,
    redundant_gts: Vec<Vec<u32>>,
}

fn read_directories(path: &Path) -> Directories {
    let image = std::fs::read(path).unwrap();
    let u32_at = |off: usize| u32::from_le_bytes(image[off..off + 4].try_into().unwrap());
    let u64_at = |off: usize| u64::from_le_bytes(image[off..off + 8].try_into().unwrap());

    let capacity = u64_at(12);
    let grain_size = u64_at(20);
    let num_gtes_per_gt = u32_at(44) as u64;
    let rgd_offset = u64_at(48);
    let gd_offset = u64_at(56);
    assert!(
        u32_at(8) & 0x2 != 0 && rgd_offset != 0,
        "fixture precondition: the image must declare a redundant grain directory"
    );

    let gt_count = capacity.div_ceil(grain_size).div_ceil(num_gtes_per_gt) as usize;
    let sector = 512usize;

    let entries_at = |sector_no: usize, count: usize| -> Vec<u32> {
        let at = sector_no * sector;
        image[at..at + count * 4]
            .chunks_exact(4)
            .map(|e| u32::from_le_bytes(e.try_into().unwrap()))
            .collect()
    };
    let tables_of = |gd: &[u32]| -> Vec<Vec<u32>> {
        gd.iter()
            .map(|&s| {
                if s == 0 {
                    Vec::new()
                } else {
                    entries_at(s as usize, num_gtes_per_gt as usize)
                }
            })
            .collect()
    };

    let primary_gd = entries_at(gd_offset as usize, gt_count);
    let redundant_gd = entries_at(rgd_offset as usize, gt_count);
    Directories {
        primary_allocated: primary_gd.iter().map(|&s| s != 0).collect(),
        redundant_allocated: redundant_gd.iter().map(|&s| s != 0).collect(),
        primary_gts: tables_of(&primary_gd),
        redundant_gts: tables_of(&redundant_gd),
    }
}

/// Report the first grain-table entry on which the two copies disagree.
/// Comparing 512-entry tables with `assert_eq!` prints both in full,
/// which buries the one number that differs.
fn assert_tables_agree(d: &Directories, whose: &str) {
    assert_eq!(
        d.primary_allocated, d.redundant_allocated,
        "{whose}: one directory has a grain table where the other has none"
    );
    for (t, (p, r)) in d.primary_gts.iter().zip(&d.redundant_gts).enumerate() {
        if let Some(i) = p.iter().zip(r).position(|(a, b)| a != b) {
            panic!(
                "{whose}: grain table {t} entry {i} is {} in the primary copy \
                 and {} in the redundant one",
                p[i], r[i]
            );
        }
        assert_eq!(p.len(), r.len(), "{whose}: grain table {t} lengths differ");
    }
}

/// The redundant grain directory exists to be read when the primary is
/// damaged, so it has to say the same thing the primary does. A writer
/// that updates only the primary leaves the redundant copy claiming a
/// grain is absent when it is on disk — and a tool that falls back to it
/// then returns zeros for real data, from an image `qemu-img check`
/// calls clean, because `check` does not consult the redundant tables.
///
/// Doing the same write through qemu in the same test is what says the
/// shape we produce is the shape qemu produces, rather than merely
/// self-consistent.
#[test]
fn a_write_keeps_the_redundant_grain_directory_in_step() {
    let ours = vmdk_path("rgd-ours");
    let theirs = vmdk_path("rgd-theirs");
    qemu_create(&ours, "8M");
    std::fs::copy(&ours, &theirs).unwrap();

    const AT: u64 = 1024 * 1024;
    let payload = [0x33u8; 4096];

    let r = VmdkReader::open_rw(&ours).unwrap();
    r.write_at(AT, &payload).unwrap();
    r.flush().unwrap();
    drop(r);

    assert_qemu_io(&[
        "-f",
        "vmdk",
        "-c",
        &format!("write -P 0x33 {AT} {}", payload.len()),
        theirs.to_str().unwrap(),
    ]);

    assert_tables_agree(
        &read_directories(&theirs),
        "precondition (qemu's own write)",
    );
    assert_tables_agree(&read_directories(&ours), "after our write");

    qemu_check(&ours);
    let raw = raw_path("rgd-ours");
    qemu_convert_vmdk_to_raw(&ours, &raw);
    let out = std::fs::read(&raw).unwrap();
    assert_eq!(&out[AT as usize..AT as usize + payload.len()], &payload[..]);
}

/// Read the `CID=` value out of an image's embedded descriptor.
fn descriptor_cid(path: &Path) -> String {
    let image = std::fs::read(path).unwrap();
    let desc_off = u64::from_le_bytes(image[28..36].try_into().unwrap()) as usize * 512;
    let desc_len = u64::from_le_bytes(image[36..44].try_into().unwrap()) as usize * 512;
    let text = String::from_utf8_lossy(&image[desc_off..desc_off + desc_len]);
    text.lines()
        .find_map(|l| {
            l.trim()
                .trim_end_matches('\0')
                .strip_prefix("CID=")
                .map(str::to_owned)
        })
        .expect("the descriptor must carry a CID")
}

/// Every VMware descriptor carries a `CID`, and a child disk records its
/// parent's value in `parentCID`. It is a *content* identifier: it is
/// meant to change whenever the disk's contents change, so a child whose
/// `parentCID` no longer matches can be recognised as stale.
///
/// This crate refuses to open a child — a descriptor that names a parent
/// is `Unsupported` — but nothing stops it opening the **parent** of a
/// snapshot chain and writing to it. When that happened the CID stayed
/// exactly as it was found, so the child's `parentCID` still matched, the
/// chain was accepted as consistent, and the child's view of the disk
/// became a mixture of its own grains and a parent that no longer agreed
/// with them. That is precisely the failure the pair exists to catch.
#[test]
fn writing_to_an_image_changes_the_content_id_qemu_still_reads() {
    let p = vmdk_path("cid");
    qemu_create(&p, "8M");
    let before = descriptor_cid(&p);

    let r = VmdkReader::open_rw(&p).unwrap();
    r.write_at(1024 * 1024, &[0x2Au8; 4096]).unwrap();
    r.flush().unwrap();
    drop(r);

    let after = descriptor_cid(&p);
    assert_ne!(
        before, after,
        "the content identifier did not change, so a snapshot child still \
         believes its parent is the one it was taken from"
    );
    assert_eq!(after.len(), 8, "a CID is eight hex digits: {after:?}");
    assert!(after.chars().all(|c| c.is_ascii_hexdigit()));

    // The descriptor must still be a descriptor afterwards.
    assert_eq!(qemu_virtual_size(&p), 8 * 1024 * 1024);
    qemu_check(&p);
    let raw = raw_path("cid");
    qemu_convert_vmdk_to_raw(&p, &raw);
    let out = std::fs::read(&raw).unwrap();
    assert_eq!(&out[1024 * 1024..1024 * 1024 + 4096], &[0x2Au8; 4096]);

    // And reopening still works: the region is still valid UTF-8, still
    // parses, and still says monolithicSparse.
    VmdkReader::open(&p).expect("the rewritten descriptor must still parse");
}

/// `qemu-img create` writes the CID as an unpadded `%x`, so about one
/// image in sixteen carries fewer than eight digits — and the first write
/// used to overwrite that field's newline and glue `parentCID` onto it,
/// which made this job fail intermittently on unrelated PRs (#67, #87).
/// Forced here rather than left to chance: the qemu image's CID is
/// rewritten to seven digits, then written through this crate, and qemu
/// must still accept the image, read the bytes, and find `parentCID`.
#[test]
fn a_seven_digit_qemu_cid_survives_our_write() {
    let p = vmdk_path("cid7");
    qemu_create(&p, "8M");

    // Replace the CID line with a seven-digit one, keeping the region's
    // length: shift the rest left one byte and pad with a NUL.
    let mut image = std::fs::read(&p).unwrap();
    let desc_off = u64::from_le_bytes(image[28..36].try_into().unwrap()) as usize * 512;
    let desc_len = u64::from_le_bytes(image[36..44].try_into().unwrap()) as usize * 512;
    let region = &image[desc_off..desc_off + desc_len];
    let text_end = region.iter().position(|&b| b == 0).unwrap_or(region.len());
    let text = std::str::from_utf8(&region[..text_end]).unwrap().to_owned();
    let line_start = text.find("\nCID=").expect("qemu writes a CID line") + 1;
    let line_end = line_start + text[line_start..].find('\n').unwrap();
    let forced = format!("{}CID=792f8d9{}", &text[..line_start], &text[line_end..]);
    let mut new_region = forced.into_bytes();
    new_region.resize(desc_len, 0);
    image[desc_off..desc_off + desc_len].copy_from_slice(&new_region);
    std::fs::write(&p, &image).unwrap();
    assert_eq!(
        descriptor_cid(&p),
        "792f8d9",
        "the fixture must start with a short CID"
    );
    qemu_check(&p);

    let r = VmdkReader::open_rw(&p).unwrap();
    r.write_at(1024 * 1024, &[0x3Cu8; 4096]).unwrap();
    r.flush().unwrap();
    drop(r);

    let after = descriptor_cid(&p);
    assert!(
        after.len() == 8 && after.chars().all(|c| c.is_ascii_hexdigit()),
        "a CID is eight hex digits on its own line: {after:?}"
    );
    let image = std::fs::read(&p).unwrap();
    let region = String::from_utf8_lossy(&image[desc_off..desc_off + desc_len]).into_owned();
    assert!(
        region.lines().any(|l| l == "parentCID=ffffffff"),
        "parentCID must survive the CID rewrite as its own line: {region:?}"
    );
    assert!(region.contains("createType=\"monolithicSparse\""));

    assert_eq!(qemu_virtual_size(&p), 8 * 1024 * 1024);
    qemu_check(&p);
    let raw = raw_path("cid7");
    qemu_convert_vmdk_to_raw(&p, &raw);
    let out = std::fs::read(&raw).unwrap();
    assert_eq!(&out[1024 * 1024..1024 * 1024 + 4096], &[0x3Cu8; 4096]);
    VmdkReader::open(&p).expect("the rewritten descriptor must still parse");
}

/// An open that writes nothing must not change the content identifier.
/// The CID says the contents changed; bumping it on every open would
/// make a child stale for having been looked at.
#[test]
fn opening_an_image_without_writing_leaves_the_content_id_alone() {
    let p = vmdk_path("cid-ro");
    qemu_create(&p, "8M");
    let before = descriptor_cid(&p);

    let r = VmdkReader::open_rw(&p).unwrap();
    let mut buf = [0u8; 512];
    r.read_at(0, &mut buf).unwrap();
    r.flush().unwrap();
    drop(r);

    assert_eq!(before, descriptor_cid(&p));
}

/// Cross-write (structural): our writer mutates a qemu-created VMDK,
/// then qemu-img check validates the grain directory / grain tables.
#[test]
fn qemu_check_passes_on_image_we_wrote_to() {
    let p = vmdk_path("we-wrote-check");
    qemu_create(&p, "4M");

    let r = VmdkReader::open_rw(&p).unwrap();
    // Write into a sparse grain so the writer must allocate a grain and
    // update the grain table.
    r.write_at(128 * 1024, b"vmdk written by our crate")
        .unwrap();
    r.flush().unwrap();
    drop(r);

    qemu_check(&p);
}

/// Cross-write (content): the strongest single check — write via our
/// crate, have qemu convert to raw, and verify the bytes survived.
#[test]
fn qemu_extracts_bytes_we_wrote() {
    let vmdk = vmdk_path("we-wrote-convert");
    let raw = raw_path("we-wrote-convert");
    qemu_create(&vmdk, "4M");

    let payload = b"bytes-qemu-must-see-back-0123456789";
    let off = 70_000; // mid-grain, unaligned
    let r = VmdkReader::open_rw(&vmdk).unwrap();
    r.write_at(off, payload).unwrap();
    r.flush().unwrap();
    drop(r);

    qemu_check(&vmdk);
    qemu_convert_vmdk_to_raw(&vmdk, &raw);
    let out = std::fs::read(&raw).unwrap();
    assert_eq!(&out[off as usize..off as usize + payload.len()], payload);
}

/// A qemu image with the redundant-grain-table flag cleared declares no
/// redundant directory, though its `rgd_offset` still names the old one.
/// Writing through this crate must leave that residue untouched, and
/// qemu must still accept the image and read the bytes back (#66).
#[test]
fn an_undeclared_redundant_directory_is_left_alone_and_qemu_reads_our_write() {
    let vmdk = vmdk_path("rgd-undeclared");
    let raw = raw_path("rgd-undeclared");
    qemu_create(&vmdk, "4M");

    let mut image = std::fs::read(&vmdk).unwrap();
    let flags = u32::from_le_bytes(image[8..12].try_into().unwrap());
    assert!(
        flags & 0x2 != 0,
        "fixture precondition: qemu declares the redundant directory"
    );
    image[8..12].copy_from_slice(&(flags & !0x2).to_le_bytes());
    std::fs::write(&vmdk, &image).unwrap();
    let rgd = u64::from_le_bytes(image[48..56].try_into().unwrap()) as usize * 512;
    let gd = u64::from_le_bytes(image[56..64].try_into().unwrap()) as usize * 512;
    assert!(
        rgd != 0 && rgd < gd,
        "fixture precondition: qemu lays the redundant copy first"
    );
    let residue_before = image[rgd..gd].to_vec();

    let payload = b"written-with-no-redundant-directory";
    let off = 1024 * 1024 + 3;
    let r = VmdkReader::open_rw(&vmdk).unwrap();
    r.write_at(off, payload).unwrap();
    r.flush().unwrap();
    drop(r);

    let image = std::fs::read(&vmdk).unwrap();
    assert!(
        image[rgd..gd] == residue_before[..],
        "the undeclared redundant directory and its tables were written to"
    );
    qemu_check(&vmdk);
    qemu_convert_vmdk_to_raw(&vmdk, &raw);
    let out = std::fs::read(&raw).unwrap();
    assert_eq!(&out[off as usize..off as usize + payload.len()], payload);
}
