//! End-to-end tests built around hand-crafted monolithic-sparse VMDK
//! fixtures.
//!
//! Each fixture is laid down sector-by-sector. Layout:
//!
//! ```text
//!   sector 0       sparse extent header (512 bytes)
//!   sector 1       embedded descriptor text (1 sector)
//!   sector 2       primary grain directory (1 entry → padded sector)
//!   sectors 3..6   grain table 0 (512 entries × 4 bytes = 4 sectors)
//!   sectors 7..134 grain 0 data (128 sectors = 64 KiB)
//! ```
//!
//! Virtual capacity = 1 MiB = 2048 sectors. `grain_size` = 128 sectors
//! (64 KiB). With `num_gtes_per_gt` = 512 we need a single grain table
//! and a one-entry grain directory — enough to exercise both the
//! "allocated grain" and "unallocated grain → zero" paths.

use std::fs::File;
use std::sync::Arc;

use img_vmdk::header::{offsets, FLAG_ZEROED_GRAIN, GTE_ZEROED_GRAIN, HEADER_SIZE, MAGIC};
use img_vmdk::VmdkReader;

use crate::common;
use common::{patch, TempPath, WriteAt};

/// Self-deleting, so a panicking assertion leaves nothing behind.
fn tmp_path(name: &str) -> TempPath {
    TempPath::new(&format!("synth_{name}"))
}

const SECTOR: u64 = 512;

/// Layout constants shared by every fixture. Values chosen to make the
/// math obvious — single GT, grain 0 lands at a clean sector.
const CAPACITY_SECTORS: u64 = 2048; // 1 MiB
const GRAIN_SIZE: u64 = 128; // 64 KiB
const NUM_GTES_PER_GT: u32 = 512;
const DESC_OFF_SECTOR: u64 = 1;
const DESC_SIZE_SECTORS: u64 = 1;
const GD_OFF_SECTOR: u64 = 2;
const GT_OFF_SECTOR: u64 = 3; // sectors 3..6
const GRAIN0_OFF_SECTOR: u64 = 7; // first grain at sector 7

fn build_header() -> [u8; HEADER_SIZE] {
    let mut h = [0u8; HEADER_SIZE];
    h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&1u32.to_le_bytes()); // version
    h[8..12].copy_from_slice(&0u32.to_le_bytes()); // flags
    h[12..20].copy_from_slice(&CAPACITY_SECTORS.to_le_bytes());
    h[20..28].copy_from_slice(&GRAIN_SIZE.to_le_bytes());
    h[28..36].copy_from_slice(&DESC_OFF_SECTOR.to_le_bytes());
    h[36..44].copy_from_slice(&DESC_SIZE_SECTORS.to_le_bytes());
    h[44..48].copy_from_slice(&NUM_GTES_PER_GT.to_le_bytes());
    h[48..56].copy_from_slice(&0u64.to_le_bytes()); // rgd_offset (none)
    h[56..64].copy_from_slice(&GD_OFF_SECTOR.to_le_bytes());
    h[64..72].copy_from_slice(&GRAIN0_OFF_SECTOR.to_le_bytes()); // overhead
                                                                 // Standard VMDK end-of-line markers (cosmetic; reader doesn't care).
    h[73] = b'\n';
    h[74] = b' ';
    h[75] = b'\r';
    h[76] = b'\n';
    // compress_algorithm @ 77..79 = 0 (none).
    h
}

fn build_descriptor_sector() -> [u8; SECTOR as usize] {
    let text = "# Disk DescriptorFile\n\
                version=1\n\
                CID=fffffffe\n\
                parentCID=ffffffff\n\
                createType=\"monolithicSparse\"\n\
                \n\
                RW 2048 SPARSE \"synthetic.vmdk\"\n\
                \n\
                ddb.adapterType = \"ide\"\n\
                ddb.geometry.cylinders = \"2\"\n\
                ddb.geometry.heads = \"16\"\n\
                ddb.geometry.sectors = \"63\"\n";
    let mut s = [0u8; SECTOR as usize];
    s[..text.len()].copy_from_slice(text.as_bytes());
    s
}

/// Build a 1 MiB sparse VMDK. If `allocate_grain0` is true, grain 0 is
/// linked from the grain table and filled with `grain_pattern`. Otherwise
/// no grains are allocated (every read should return zero).
fn build_vmdk(path: &std::path::Path, allocate_grain0: bool, grain_pattern: &[u8]) {
    let header = build_header();
    let descriptor = build_descriptor_sector();

    // Grain directory: 1 entry pointing at GT 0.
    let mut gd_sector = [0u8; SECTOR as usize];
    let gt_sector_le = (GT_OFF_SECTOR as u32).to_le_bytes();
    gd_sector[0..4].copy_from_slice(&gt_sector_le);

    // Grain table: 512 entries × 4 bytes = 2048 bytes (4 sectors).
    let mut gt_bytes = vec![0u8; (NUM_GTES_PER_GT as usize) * 4];
    if allocate_grain0 {
        let g0_le = (GRAIN0_OFF_SECTOR as u32).to_le_bytes();
        gt_bytes[0..4].copy_from_slice(&g0_le);
    }

    // Grain data — 128 sectors = 65536 bytes.
    let grain_bytes = (GRAIN_SIZE * SECTOR) as usize;
    assert_eq!(grain_pattern.len(), grain_bytes);

    // Total file length: at minimum needs to cover end of grain 0.
    let end_of_grain0 = (GRAIN0_OFF_SECTOR + GRAIN_SIZE) * SECTOR;

    let mut f = File::create(path).unwrap();
    f.set_len(end_of_grain0).unwrap();
    f.write_all_at(&header, 0).unwrap();
    f.write_all_at(&descriptor, DESC_OFF_SECTOR * SECTOR)
        .unwrap();
    f.write_all_at(&gd_sector, GD_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(&gt_bytes, GT_OFF_SECTOR * SECTOR).unwrap();
    if allocate_grain0 {
        f.write_all_at(grain_pattern, GRAIN0_OFF_SECTOR * SECTOR)
            .unwrap();
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// An uncompressed (version 1) sparse extent whose descriptor says
/// `streamOptimized` is refused for reading and for writing: the header
/// and the descriptor disagree about the layout, and a write would be
/// made under whichever one the writer happened to check (#48).
#[test]
fn a_stream_optimized_descriptor_over_an_uncompressed_header_is_refused() {
    let path = tmp_path("desc-stream");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);
    assert!(VmdkReader::open_rw(&path).is_ok(), "control");
    let descriptor = build_descriptor_sector();
    let from = b"monolithicSparse\"";
    let at = descriptor
        .windows(from.len())
        .position(|w| w == from)
        .unwrap() as u64;
    common::patch(&path, DESC_OFF_SECTOR * SECTOR + at, b"streamOptimized\" ");
    match VmdkReader::open(&path) {
        Err(img_vmdk::Error::Corrupt(msg)) => assert!(msg.contains("createType"), "{msg}"),
        Err(other) => panic!("refused for the wrong reason: {other}"),
        Ok(_) => panic!("a streamOptimized descriptor opened over a version 1 header"),
    }
    assert!(
        VmdkReader::open_rw(&path).is_err(),
        "it must not open for writing either"
    );
}

#[test]
fn opens_and_reports_virtual_size() {
    let path = tmp_path("size");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);

    let r = VmdkReader::open(&path).unwrap();
    assert_eq!(r.virtual_size(), CAPACITY_SECTORS * SECTOR);
    assert_eq!(r.grain_size_bytes(), GRAIN_SIZE * SECTOR);
}

#[test]
fn allocated_grain_round_trip() {
    let path = tmp_path("alloc");
    let grain_bytes = (GRAIN_SIZE * SECTOR) as usize;
    let pattern: Vec<u8> = (0u8..=255u8).cycle().take(grain_bytes).collect();
    build_vmdk(&path, true, &pattern);

    let r = VmdkReader::open(&path).unwrap();

    // Read the entire grain back.
    let mut buf = vec![0u8; grain_bytes];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, pattern);

    // A short read crossing two sectors inside the grain.
    let mut buf2 = vec![0u8; 200];
    r.read_at(500, &mut buf2).unwrap();
    assert_eq!(&buf2[..], &pattern[500..700]);
}

#[test]
fn unallocated_grain_reads_zero() {
    let path = tmp_path("zero");
    let pattern = vec![0xFFu8; (GRAIN_SIZE * SECTOR) as usize];
    // Allocate grain 0 only — every other grain in the GT is null.
    build_vmdk(&path, true, &pattern);

    let r = VmdkReader::open(&path).unwrap();

    // Grain 1 starts at virtual byte 64 KiB and is unallocated.
    let mut buf = vec![0xAAu8; 4096];
    r.read_at(GRAIN_SIZE * SECTOR, &mut buf).unwrap();
    assert!(
        buf.iter().all(|&b| b == 0),
        "unallocated grain must read as zero"
    );
}

/// Byte offset of grain-table entry `gte`.
fn gte_offset(gte: usize) -> u64 {
    GT_OFF_SECTOR * SECTOR + (gte as u64) * 4
}

/// A grain-table entry of `1` is the format's **zeroed-grain marker** —
/// "this grain is present and entirely zero" — announced by bit 2 of the
/// header's `flags` word. It is a sentinel, not a sector number.
///
/// Read as a sector number it addresses host sector 1, which in a
/// monolithic sparse VMDK is where the embedded descriptor lives. So the
/// failure this pins is not a wrong error: it is the descriptor's own
/// ASCII returned as if it were guest data, with no error at all.
#[test]
fn zeroed_grain_marker_reads_as_zero_not_as_the_descriptor() {
    let path = tmp_path("zg_read");
    let pattern = vec![0xFFu8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);
    patch(
        &path,
        offsets::FLAGS as u64,
        &FLAG_ZEROED_GRAIN.to_le_bytes(),
    );
    patch(&path, gte_offset(1), &GTE_ZEROED_GRAIN.to_le_bytes());

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0xAAu8; 4096];
    r.read_at(GRAIN_SIZE * SECTOR, &mut buf).unwrap();
    assert!(
        buf.iter().all(|&b| b == 0),
        "a zeroed-grain marker must read as zeros; got {:?}",
        String::from_utf8_lossy(&buf[..64])
    );
}

/// The same sentinel value with the flag *clear* is not a sentinel: it
/// is a grain pointer at host sector 1, which lands inside the embedded
/// descriptor. There is no reading of that which produces guest data, so
/// the answer is an error rather than the bytes that happen to be there.
#[test]
fn a_grain_pointer_into_the_descriptor_is_refused() {
    let path = tmp_path("grain_in_desc");
    let pattern = vec![0xFFu8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);
    // flags left at 0 — no zeroed-grain marker in this image.
    patch(&path, gte_offset(1), &1u32.to_le_bytes());

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    let err = r
        .read_at(GRAIN_SIZE * SECTOR, &mut buf)
        .expect_err("a grain inside the descriptor must not read as data");
    assert!(
        format!("{err}").contains("metadata"),
        "expected a refusal naming the metadata region, got {err}"
    );
}

/// A grain table is metadata wherever it sits. The guard was a scalar
/// floor built from the descriptor, the directories and `over_head`, and
/// grain tables reached through the directory were not in it — so with
/// `over_head` short of the table, a grain pointer naming the table read
/// the table back as guest data. See #63.
#[test]
fn a_grain_pointer_into_a_grain_table_is_refused() {
    let path = tmp_path("grain_in_gt");
    let pattern = vec![0x5Au8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);
    // over_head stops at the grain directory; the table at sector 3 is
    // above the floor.
    patch(&path, 64, &3u64.to_le_bytes());
    patch(&path, gte_offset(1), &(GT_OFF_SECTOR as u32).to_le_bytes());

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    let err = r
        .read_at(GRAIN_SIZE * SECTOR, &mut buf)
        .expect_err("a grain inside a grain table must not read as data");
    assert!(
        format!("{err}").contains("metadata"),
        "expected a refusal naming the metadata region, got {err}"
    );
    // Grain 0 is still where it was and still reads.
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, vec![0x5Au8; 512]);
}

/// The other failure of a scalar floor: an `rgd_offset` inside the file
/// but after the grains lifted the floor above every grain, so a fully
/// readable image became unreadable. The image's flags declare no
/// redundant directory, and nothing on the read path consults one. See
/// #63.
#[test]
fn a_trailing_undeclared_rgd_offset_does_not_hide_the_grains() {
    let path = tmp_path("trailing_rgd");
    let pattern: Vec<u8> = (0..GRAIN_SIZE * SECTOR).map(|i| (i % 251) as u8).collect();
    build_vmdk(&path, true, &pattern);
    // The last sector of grain 0; the file is 135 sectors.
    patch(&path, 48, &134u64.to_le_bytes());

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    r.read_at(0, &mut buf)
        .expect("an undeclared redundant directory must not make grain 0 unreadable");
    assert_eq!(buf, pattern);
}

#[test]
fn whole_image_unallocated_reads_zero() {
    // No grains allocated at all — exercises the "gt_sector != 0 but
    // gt[gte] == 0" path AND happens to also exercise the per-grain
    // zero-fill loop.
    let path = tmp_path("all_zero");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, false, &pattern);

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = vec![0xCDu8; 8192];
    r.read_at(0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 0));
}

#[test]
fn read_past_end_errors() {
    let path = tmp_path("oob");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);

    let r = VmdkReader::open(&path).unwrap();
    let mut buf = [0u8; 16];
    let err = r
        .read_at(CAPACITY_SECTORS * SECTOR - 8, &mut buf)
        .unwrap_err();
    assert!(matches!(err, img_vmdk::Error::OutOfBounds { .. }));
}

#[test]
fn rejects_non_monolithic_sparse() {
    // Same layout but the descriptor says monolithicFlat. Should fail
    // open with Unsupported.
    let path = tmp_path("flat");
    let header = build_header();

    let mut desc = [0u8; SECTOR as usize];
    let text = "createType=\"monolithicFlat\"\nRW 2048 FLAT \"x.vmdk\" 0\n";
    desc[..text.len()].copy_from_slice(text.as_bytes());

    let mut f = File::create(&path).unwrap();
    f.set_len((GRAIN0_OFF_SECTOR + GRAIN_SIZE) * SECTOR)
        .unwrap();
    f.write_all_at(&header, 0).unwrap();
    f.write_all_at(&desc, DESC_OFF_SECTOR * SECTOR).unwrap();
    drop(f);

    match VmdkReader::open(&path) {
        Err(img_vmdk::Error::Unsupported(_)) => {}
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("expected Unsupported, got Ok"),
    }
}

// ---------------------------------------------------------------------------
// fs_core::BlockRead bridge sanity
// ---------------------------------------------------------------------------

#[test]
fn fs_core_blockread_size_matches_virtual() {
    let path = tmp_path("fs_core");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_vmdk(&path, true, &pattern);

    let r = VmdkReader::open(&path).unwrap();
    assert_eq!(
        <VmdkReader as fs_core::BlockRead>::size_bytes(&r),
        CAPACITY_SECTORS * SECTOR
    );
}

// ---------------------------------------------------------------------------
// Descriptor-only files: flat and split layouts
// ---------------------------------------------------------------------------

/// The descriptor file of a flat or split VMDK, as the reference tools
/// write it: a few hundred bytes of plain text, no sparse header, and
/// the extents named as separate files.
fn descriptor_file(create_type: &str, extent_line: &str) -> String {
    format!(
        "# Disk DescriptorFile\n\
         version=1\n\
         CID=fffffffe\n\
         parentCID=ffffffff\n\
         createType=\"{create_type}\"\n\
         \n\
         # Extent description\n\
         {extent_line}\n\
         \n\
         # The Disk Data Base\n\
         ddb.virtualHWVersion = \"4\"\n"
    )
}

/// A flat or split VMDK has no `KDMV` magic and is shorter than a sparse
/// header, so it used to fail as "not a VMDK" or "device shorter than
/// 512 bytes" — before `createType`, which is sitting in plain text on
/// line 5, was ever read.
///
/// Naming the create type is what tells a caller which conversion to
/// run. "Not a VMDK" tells them nothing, and tells them something false.
#[test]
fn a_descriptor_only_file_is_refused_by_its_create_type() {
    for (create_type, extent) in [
        ("monolithicFlat", "RW 2048 FLAT \"disk-flat.vmdk\" 0"),
        ("twoGbMaxExtentFlat", "RW 2048 FLAT \"disk-f001.vmdk\" 0"),
        ("twoGbMaxExtentSparse", "RW 2048 SPARSE \"disk-s001.vmdk\""),
        ("vmfs", "RW 2048 VMFS \"disk-flat.vmdk\""),
    ] {
        let path = tmp_path(create_type);
        std::fs::write(&path, descriptor_file(create_type, extent)).unwrap();

        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::Unsupported(msg)) => assert!(
                msg.contains(create_type),
                "the refusal must name the create type; for {create_type} it said {msg:?}"
            ),
            Err(other) => panic!("{create_type}: expected Unsupported, got {other}"),
            Ok(_) => panic!("{create_type}: opened a layout this crate cannot read"),
        }
    }
}

/// A descriptor file that declares `monolithicSparse` is a sidecar
/// pointing at an extent in another file — as out of reach as a flat
/// one, and refused as such rather than opened.
#[test]
fn a_sidecar_descriptor_for_a_sparse_extent_is_unsupported() {
    let path = tmp_path("sidecar_sparse");
    std::fs::write(
        &path,
        descriptor_file("monolithicSparse", "RW 2048 SPARSE \"disk-s001.vmdk\""),
    )
    .unwrap();

    match VmdkReader::open(&path) {
        Err(img_vmdk::Error::Unsupported(msg)) => assert!(
            msg.contains("separate file"),
            "the refusal must say where the data is, got {msg:?}"
        ),
        Err(other) => panic!("expected Unsupported, got {other}"),
        Ok(_) => panic!("opened a descriptor with no extent beside it"),
    }
}

/// A device that knows its size and fails every read, as a flaky or
/// failing disk does.
struct FailingReads(u64);
impl fs_core::BlockRead for FailingReads {
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> fs_core::Result<()> {
        Err(fs_core::Error::Io(std::io::Error::other(
            "simulated device read failure",
        )))
    }
    fn size_bytes(&self) -> u64 {
        self.0
    }
}

/// A failed read of a small file is an I/O error, not a verdict about
/// the bytes. It was reported as `NotVmdk` — "magic mismatch" — which
/// discards the error a caller needs to retry or report a failing disk,
/// and tells a caller probing several formats that nothing here is a
/// VMDK when nothing was determined at all. See #69.
#[test]
fn a_failed_read_of_a_descriptor_sized_file_is_an_io_error() {
    let size = descriptor_file("monolithicFlat", "RW 2048 FLAT \"disk-flat.vmdk\" 0").len();
    let dev: Arc<dyn fs_core::BlockRead> = Arc::new(FailingReads(size as u64));

    match VmdkReader::open_on_device(dev) {
        Err(img_vmdk::Error::Io(e)) => assert!(
            e.to_string().contains("simulated device read failure"),
            "the device's own error must survive, got {e}"
        ),
        Err(other) => panic!("expected the read failure as Io, got {other}"),
        Ok(_) => panic!("opened a device that cannot be read"),
    }
}

/// Widening the door for descriptor files must not turn the probe into
/// one that accepts anything. A short file that is not a descriptor, a
/// text file with no `createType`, and an empty file are all still "not
/// a VMDK".
#[test]
fn files_that_are_not_vmdks_still_say_so() {
    for (name, bytes) in [
        ("junk", vec![0x5Au8; 300]),
        ("empty", Vec::new()),
        (
            "prose",
            b"this is a text file, but not a disk descriptor\n".to_vec(),
        ),
        ("long_junk", vec![0xA5u8; 200 * 1024]),
    ] {
        let path = tmp_path(name);
        std::fs::write(&path, &bytes).unwrap();
        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::NotVmdk) => {}
            Err(other) => panic!("{name}: expected NotVmdk, got {other}"),
            Ok(_) => panic!("{name}: opened a file that is not a VMDK"),
        }
    }
}

/// A `createType` line is not what makes a file a VMDK descriptor.
/// `Unsupported` tells a caller probing several formats "this IS a VMDK,
/// stop looking", so an unrelated text file that happens to contain the
/// token took a real reader's place in the chain. See #70.
///
/// Both halves: the two inputs from the issue are `NotVmdk`, and real
/// descriptor files — with the banner, or without it but with `version`
/// and `CID` — are still refused by their create type.
#[test]
fn a_create_type_line_alone_does_not_make_a_descriptor_file() {
    for (name, text) in [
        (
            "config",
            "# my app config\nname = thing\ncreateType = \"monolithicFlat\"\n",
        ),
        ("bare", "createType=monolithicSparse\n"),
        (
            "no_extent",
            "# Disk DescriptorFile\nversion=1\nCID=fffffffe\ncreateType=\"monolithicFlat\"\n",
        ),
        (
            "banner_not_first",
            "# my app config\n# Disk DescriptorFile\ncreateType=\"monolithicFlat\"\n\
             RW 2048 FLAT \"disk-flat.vmdk\" 0\n",
        ),
    ] {
        let path = tmp_path(&format!("not_desc_{name}"));
        std::fs::write(&path, text).unwrap();
        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::NotVmdk) => {}
            Err(other) => panic!("{name}: expected NotVmdk, got {other}"),
            Ok(_) => panic!("{name}: opened a file that is not a VMDK"),
        }
    }

    for (name, text) in [
        (
            "no_banner",
            "version=1\nCID=fffffffe\nparentCID=ffffffff\n\
             createType=\"monolithicFlat\"\nRW 2048 FLAT \"disk-flat.vmdk\" 0\n",
        ),
        (
            "banner_only",
            "\n# Disk DescriptorFile\ncreateType=\"monolithicFlat\"\n\
             RW 2048 FLAT \"disk-flat.vmdk\" 0\n",
        ),
    ] {
        let path = tmp_path(&format!("desc_{name}"));
        std::fs::write(&path, text).unwrap();
        match VmdkReader::open(&path) {
            Err(img_vmdk::Error::Unsupported(msg)) => {
                assert!(msg.contains("monolithicFlat"), "{name}: got {msg:?}")
            }
            Err(other) => {
                panic!("{name}: a real descriptor file, expected Unsupported, got {other}")
            }
            Ok(_) => panic!("{name}: opened a flat descriptor"),
        }
    }
}

// ---------------------------------------------------------------------------
// What a read-only open asks of its device
// ---------------------------------------------------------------------------

/// A read-only open takes the read half, so the family's own
/// instruments can back one.
///
/// `open_on_device` used to demand `BlockDevice` — the read-*write*
/// trait — while nothing on the read path uses the write half. A caller
/// holding an `Arc<dyn BlockRead>`, which is what this family's
/// read-only path passes around, had to wrap it in `ReadOnlyDevice`
/// first, and the signature gave no hint that was what it wanted.
///
/// `CountingDevice` is the concrete case and the reason this test
/// counts rather than merely opening: it is `BlockRead` only, it is the
/// instrument every driver in this family is measured with, and it
/// could not be handed to this one. Compiling is most of the assertion
/// — the count is what makes the test say the reads really went
/// through the wrapper rather than around it.
#[test]
fn a_read_only_open_takes_a_read_only_device_and_can_be_counted() {
    let path = tmp_path("counted");
    build_vmdk(&path, true, &vec![0xC7u8; 65536]);

    let file: Arc<dyn fs_core::BlockRead> =
        Arc::new(fs_core::FileDevice::open(&path).expect("open the fixture"));
    let counter = Arc::new(fs_core::CountingDevice::new(file));

    // No ReadOnlyDevice in between: this is the point.
    let r = VmdkReader::open_on_device(counter.clone() as Arc<dyn fs_core::BlockRead>)
        .expect("a BlockRead is enough to read an image");
    assert!(
        !r.is_writable(),
        "a read-only open reported itself writable"
    );

    counter.reset();
    let mut buf = [0u8; 512];
    r.read_at(0, &mut buf).expect("read the first sector");
    assert_eq!(buf[..16], [0xC7; 16], "the grain did not come back");
    assert!(
        counter.reads() > 0,
        "the read did not go through the counting device"
    );
    assert!(
        counter.bytes() >= 512,
        "counted {} bytes for a 512-byte read",
        counter.bytes()
    );
}

/// A device that cannot be written cannot be opened read-write.
///
/// The other half of the split: `writable` is now the presence of a
/// write handle rather than a flag beside one, so this is the check
/// that the two constructors still lead to different types of thing.
#[test]
fn a_read_only_open_refuses_to_write() {
    let path = tmp_path("ro_refuses_write");
    build_vmdk(&path, true, &vec![0xC7u8; 65536]);

    let file: Arc<dyn fs_core::BlockRead> =
        Arc::new(fs_core::FileDevice::open(&path).expect("open the fixture"));
    let r = VmdkReader::open_on_device(file).expect("open read-only");
    match r.write_at(0, &[0u8; 512]) {
        Err(img_vmdk::Error::ReadOnly) => {}
        Ok(()) => panic!("a read-only open accepted a write"),
        Err(e) => panic!("a write to a read-only open gave {e:?}"),
    }
}

// ---------------------------------------------------------------------------
// Contiguous grains are one device read (#43)
// ---------------------------------------------------------------------------

/// Grains laid out back to back on the host are read in one device read,
/// and a gap -- an unallocated grain, or a grain that does not continue
/// the host range -- ends the run.
///
/// `read_at` issued one read per grain however the grains lay, so a
/// converted image, whose grains are contiguous, cost one `pread` per
/// 64 KiB. Layout here: grains 0-1 contiguous at sectors 7 and 135,
/// grain 2 unallocated, grains 3-4 at 263 and 391, and grain 5 at 647.
/// Grain 3 continues grain 1's HOST range across the unallocated grain,
/// and grain 5 is adjacent to grain 4 in the buffer but not on the host;
/// joining either would read the wrong bytes into place. Three runs, so
/// three reads; one per grain was five (measured on `main`).
#[test]
fn contiguous_grains_are_read_in_one_device_read() {
    let grain = (GRAIN_SIZE * SECTOR) as usize;
    let path = tmp_path("coalesced");
    build_vmdk(&path, true, &vec![0xA0u8; grain]);
    let layout: [(usize, u32); 5] = [(0, 7), (1, 135), (3, 263), (4, 391), (5, 647)];
    for (gte, sector) in layout {
        common::patch(&path, gte_offset(gte), &sector.to_le_bytes());
        common::patch(
            &path,
            u64::from(sector) * SECTOR,
            &vec![0xA0 + gte as u8; grain],
        );
    }

    let file: Arc<dyn fs_core::BlockRead> = Arc::new(fs_core::FileDevice::open(&path).unwrap());
    let counter = Arc::new(fs_core::CountingDevice::new(file));
    let r = VmdkReader::open_on_device(counter.clone() as Arc<dyn fs_core::BlockRead>).unwrap();

    // Starts and ends mid-grain, so the run's edges are partial grains.
    let (start, len) = (100usize, 6 * grain - 200);
    let mut buf = vec![0xFFu8; len];
    // Load the grain table first, so only the grains' reads are counted.
    r.read_at(0, &mut [0u8; 1]).unwrap();
    counter.reset();
    r.read_at(start as u64, &mut buf).unwrap();

    let mut want = Vec::with_capacity(6 * grain);
    for g in 0..6u8 {
        let fill = if g == 2 { 0 } else { 0xA0 + g };
        want.extend(std::iter::repeat_n(fill, grain));
    }
    assert!(
        buf == want[start..start + len],
        "the bytes read back were not the grains' (first mismatch at {:?})",
        buf.iter().zip(&want[start..]).position(|(a, b)| a != b)
    );
    assert_eq!(
        counter.reads(),
        3,
        "three host runs should be three device reads"
    );
}

/// `VmdkReader::create` writes a quoted extent filename; a path whose
/// file name has a space reads back whole, not truncated at the space.
#[test]
fn create_and_open_preserve_a_quoted_extent_filename_with_spaces() {
    let path =
        TempPath(std::env::temp_dir().join(format!("vmdk space {}.vmdk", std::process::id())));
    let r = VmdkReader::create(&path, 8 * 1024 * 1024).unwrap();
    let want = path.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(r.descriptor().extents[0].filename, want);
}
