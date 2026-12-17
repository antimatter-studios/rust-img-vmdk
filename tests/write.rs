//! Write-path tests for the monolithicSparse VMDK driver.
//!
//! Mirrors `tests/synthetic.rs` for fixture construction (same layout
//! constants), then exercises the four interesting write shapes:
//!
//! 1. On-device round-trip (open via `open_on_device`, read back via the
//!    BlockRead bridge).
//! 2. Write-through into an already-allocated grain.
//! 3. Write into a sparse grain (allocates + updates GT entry).
//! 4. Multi-grain write spanning allocated + sparse grains.
//! 5. Write into a grain whose grain-table cluster isn't allocated yet
//!    (allocates the GT, updates the GD, allocates the grain, updates
//!    the GT entry).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use fs_core::{BlockDevice, BlockRead, FileDevice};
use img_vmdk::header::{
    offsets, FLAG_REDUNDANT_GRAIN_TABLE, FLAG_ZEROED_GRAIN, GTE_ZEROED_GRAIN, HEADER_SIZE, MAGIC,
};
use img_vmdk::VmdkReader;

use crate::common;
use common::{first_difference, patch, snapshot, TempPath, WriteAt};

/// Self-deleting, so a panicking assertion leaves nothing behind.
fn tmp_path(name: &str) -> TempPath {
    TempPath::new(&format!("write_{name}"))
}

const SECTOR: u64 = 512;

// Same layout constants the read-side fixture uses, so the two test
// files stay calibrated to each other.
const CAPACITY_SECTORS: u64 = 2048; // 1 MiB
const GRAIN_SIZE: u64 = 128; // 64 KiB
const NUM_GTES_PER_GT: u32 = 512;
const DESC_OFF_SECTOR: u64 = 1;
const DESC_SIZE_SECTORS: u64 = 1;
const GD_OFF_SECTOR: u64 = 2;
const GT_OFF_SECTOR: u64 = 3;
const GRAIN0_OFF_SECTOR: u64 = 7;

fn build_header() -> [u8; HEADER_SIZE] {
    let mut h = [0u8; HEADER_SIZE];
    h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&1u32.to_le_bytes());
    h[12..20].copy_from_slice(&CAPACITY_SECTORS.to_le_bytes());
    h[20..28].copy_from_slice(&GRAIN_SIZE.to_le_bytes());
    h[28..36].copy_from_slice(&DESC_OFF_SECTOR.to_le_bytes());
    h[36..44].copy_from_slice(&DESC_SIZE_SECTORS.to_le_bytes());
    h[44..48].copy_from_slice(&NUM_GTES_PER_GT.to_le_bytes());
    h[48..56].copy_from_slice(&0u64.to_le_bytes());
    h[56..64].copy_from_slice(&GD_OFF_SECTOR.to_le_bytes());
    h[64..72].copy_from_slice(&GRAIN0_OFF_SECTOR.to_le_bytes());
    h[73] = b'\n';
    h[74] = b' ';
    h[75] = b'\r';
    h[76] = b'\n';
    h
}

/// The descriptor names the extent's length, so it takes the capacity
/// the header beside it declares.
///
/// It used to be a constant "RW 2048" used by every fixture, including
/// the 64 MiB one, whose header says 131072. The reader dropped the
/// parsed descriptor on the floor, so nothing noticed that two of these
/// images contradicted themselves about how big they were — which is
/// the defect these fixtures now help test rather than an incidental
/// tidy-up.
fn build_descriptor_sector(capacity_sectors: u64) -> [u8; SECTOR as usize] {
    let text = format!(
        "# Disk DescriptorFile\n\
         version=1\n\
         CID=fffffffe\n\
         parentCID=ffffffff\n\
         createType=\"monolithicSparse\"\n\
         \n\
         RW {capacity_sectors} SPARSE \"synthetic.vmdk\"\n"
    );
    let mut s = [0u8; SECTOR as usize];
    s[..text.len()].copy_from_slice(text.as_bytes());
    s
}

/// Build a 1 MiB sparse VMDK whose **only** allocated cluster is grain 0
/// (linked from a populated grain table). Every other grain inside that
/// GT is sparse; the GD has just the one entry pointing at GT 0 — there
/// are no other GT slots to consider in this fixture (gt_count == 1).
fn build_grain0_only(path: &std::path::Path, grain0_pattern: &[u8]) {
    let header = build_header();
    let descriptor = build_descriptor_sector(CAPACITY_SECTORS);

    let mut gd_sector = [0u8; SECTOR as usize];
    gd_sector[0..4].copy_from_slice(&(GT_OFF_SECTOR as u32).to_le_bytes());

    let mut gt_bytes = vec![0u8; (NUM_GTES_PER_GT as usize) * 4];
    gt_bytes[0..4].copy_from_slice(&(GRAIN0_OFF_SECTOR as u32).to_le_bytes());

    let grain_bytes_n = (GRAIN_SIZE * SECTOR) as usize;
    assert_eq!(grain0_pattern.len(), grain_bytes_n);

    let end_of_grain0 = (GRAIN0_OFF_SECTOR + GRAIN_SIZE) * SECTOR;

    let mut f = File::create(path).unwrap();
    f.set_len(end_of_grain0).unwrap();
    f.write_all_at(&header, 0).unwrap();
    f.write_all_at(&descriptor, DESC_OFF_SECTOR * SECTOR)
        .unwrap();
    f.write_all_at(&gd_sector, GD_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(&gt_bytes, GT_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(grain0_pattern, GRAIN0_OFF_SECTOR * SECTOR)
        .unwrap();
}

/// Build a fully-sparse VMDK whose GD has TWO slots, both pointing at
/// nothing (entries == 0), and capacity wide enough that virtual offset
/// belonging to GT slot 1 is reachable. Used for the
/// "GT-itself-unallocated" test: a write into grain owned by GT[0]
/// must allocate GT[0] before allocating the grain.
///
/// To force the GD to be 2 entries we double the capacity so the grain
/// count straddles two GTs (entries_per_gt = 512, grain_size = 128
/// sectors → one GT covers 512*128 = 65_536 sectors = 32 MiB). Set
/// capacity to 64 MiB = 131_072 sectors so we get exactly 2 GTs.
fn build_fully_sparse_two_gts(path: &std::path::Path) {
    const CAP: u64 = 131_072; // 64 MiB
    let mut h = [0u8; HEADER_SIZE];
    h[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&1u32.to_le_bytes());
    h[12..20].copy_from_slice(&CAP.to_le_bytes());
    h[20..28].copy_from_slice(&GRAIN_SIZE.to_le_bytes());
    h[28..36].copy_from_slice(&DESC_OFF_SECTOR.to_le_bytes());
    h[36..44].copy_from_slice(&DESC_SIZE_SECTORS.to_le_bytes());
    h[44..48].copy_from_slice(&NUM_GTES_PER_GT.to_le_bytes());
    h[56..64].copy_from_slice(&GD_OFF_SECTOR.to_le_bytes());
    h[64..72].copy_from_slice(&GRAIN0_OFF_SECTOR.to_le_bytes());
    h[73] = b'\n';
    h[74] = b' ';
    h[75] = b'\r';
    h[76] = b'\n';

    let descriptor = build_descriptor_sector(CAP);

    // GD with 2 entries, both zero. Pad to one sector.
    let gd_sector = [0u8; SECTOR as usize];

    // No GT, no grain data — file just needs to extend past the header
    // region so the alloc cursor sits somewhere sane.
    let initial_end = (GRAIN0_OFF_SECTOR) * SECTOR;
    let mut f = File::create(path).unwrap();
    f.set_len(initial_end).unwrap();
    f.write_all_at(&h, 0).unwrap();
    f.write_all_at(&descriptor, DESC_OFF_SECTOR * SECTOR)
        .unwrap();
    f.write_all_at(&gd_sector, GD_OFF_SECTOR * SECTOR).unwrap();
}

/// Layout for a fixture that carries a **redundant** grain directory,
/// the way every sparse VMDK qemu and VMware produce does.
///
/// The redundant copy comes first in the file, mirroring the order those
/// tools use: redundant directory, redundant table, primary directory,
/// primary table, then the grains.
const RGD_OFF_SECTOR: u64 = 2;
const RGT_OFF_SECTOR: u64 = 3; // sectors 3..6
const RGD_GD_OFF_SECTOR: u64 = 7;
const RGD_GT_OFF_SECTOR: u64 = 8; // sectors 8..11
const RGD_GRAIN0_OFF_SECTOR: u64 = 12;

/// Build a 1 MiB sparse VMDK with both grain directories present, no
/// grains allocated, and `flags` declaring the redundant copy live.
fn build_with_redundant_directory(path: &std::path::Path) {
    let mut h = build_header();
    h[8..12].copy_from_slice(&FLAG_REDUNDANT_GRAIN_TABLE.to_le_bytes());
    h[48..56].copy_from_slice(&RGD_OFF_SECTOR.to_le_bytes());
    h[56..64].copy_from_slice(&RGD_GD_OFF_SECTOR.to_le_bytes());
    h[64..72].copy_from_slice(&RGD_GRAIN0_OFF_SECTOR.to_le_bytes());

    let mut rgd_sector = [0u8; SECTOR as usize];
    rgd_sector[0..4].copy_from_slice(&(RGT_OFF_SECTOR as u32).to_le_bytes());
    let mut gd_sector = [0u8; SECTOR as usize];
    gd_sector[0..4].copy_from_slice(&(RGD_GT_OFF_SECTOR as u32).to_le_bytes());

    let gt_bytes = vec![0u8; (NUM_GTES_PER_GT as usize) * 4];

    let mut f = File::create(path).unwrap();
    f.set_len(RGD_GRAIN0_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(&h, 0).unwrap();
    f.write_all_at(
        &build_descriptor_sector(CAPACITY_SECTORS),
        DESC_OFF_SECTOR * SECTOR,
    )
    .unwrap();
    f.write_all_at(&rgd_sector, RGD_OFF_SECTOR * SECTOR)
        .unwrap();
    f.write_all_at(&gt_bytes, RGT_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(&gd_sector, RGD_GD_OFF_SECTOR * SECTOR)
        .unwrap();
    f.write_all_at(&gt_bytes, RGD_GT_OFF_SECTOR * SECTOR)
        .unwrap();
}

/// `flags` bit 1 is the format's statement that a redundant grain
/// directory exists. It was defined and never read: liveness was decided
/// by `rgd_offset != 0` alone, so a residual offset in an image whose
/// flags do not declare the directory was treated as live. See #66.
///
/// Refusing a writable open over a directory the image never declared
/// is the first half.
#[test]
fn an_undeclared_redundant_directory_does_not_refuse_open_rw() {
    let path = tmp_path("undeclared_rgd_past_eof");
    build_with_redundant_directory(&path);
    // Flags cleared: no redundant directory is declared. The offset left
    // behind points past EOF.
    patch(&path, 8, &0u32.to_le_bytes());
    patch(&path, 48, &10_000u64.to_le_bytes());

    VmdkReader::open(&path).expect("read-only open");
    VmdkReader::open_rw(&path)
        .expect("an image that declares no redundant directory must open for writing");
}

/// The second half: writes mirrored into a table the image does not
/// claim to have.
#[test]
fn an_undeclared_redundant_directory_is_not_written_to() {
    let path = tmp_path("undeclared_rgd_in_file");
    build_with_redundant_directory(&path);
    patch(&path, 8, &0u32.to_le_bytes());
    let before = read_grain_table(&path, RGT_OFF_SECTOR as u32);

    let r = VmdkReader::open_rw(&path).unwrap();
    r.write_at(GRAIN_SIZE * SECTOR, &[0x77u8; 512]).unwrap();
    r.flush().unwrap();
    drop(r);

    assert_ne!(
        read_grain_sector_value(&path, RGD_GT_OFF_SECTOR as u32, 1),
        0,
        "the primary table must record the write"
    );
    let after = read_grain_table(&path, RGT_OFF_SECTOR as u32);
    if let Some(i) = before.iter().zip(&after).position(|(a, b)| a != b) {
        panic!(
            "redundant table entry {i} went {} -> {} in an image whose flags declare no redundant directory",
            before[i], after[i]
        );
    }
    assert_eq!(
        read_directory_entry(&path, RGD_OFF_SECTOR, 0),
        RGT_OFF_SECTOR as u32,
        "the undeclared redundant directory must be left as found"
    );
    let mut buf = [0u8; 512];
    VmdkReader::open(&path)
        .unwrap()
        .read_at(GRAIN_SIZE * SECTOR, &mut buf)
        .unwrap();
    assert_eq!(buf, [0x77u8; 512]);
}

/// Read a whole grain table as sector numbers.
fn read_grain_table(path: &std::path::Path, gt_sector: u32) -> Vec<u32> {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start((gt_sector as u64) * SECTOR))
        .unwrap();
    let mut bytes = vec![0u8; (NUM_GTES_PER_GT as usize) * 4];
    f.read_exact(&mut bytes).unwrap();
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// Report the first grain-table entry on which two copies disagree.
/// `assert_eq!` on 512-entry tables prints both in full, which buries
/// the one number that differs.
fn assert_tables_agree(primary: &[u32], redundant: &[u32]) {
    assert_eq!(primary.len(), redundant.len(), "grain table lengths differ");
    if let Some(i) = primary.iter().zip(redundant).position(|(a, b)| a != b) {
        panic!(
            "grain table entry {i} is {} in the primary copy and {} in the redundant one",
            primary[i], redundant[i]
        );
    }
}

fn read_directory_entry(path: &std::path::Path, dir_sector: u64, idx: u64) -> u32 {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start(dir_sector * SECTOR + idx * 4))
        .unwrap();
    let mut bytes = [0u8; 4];
    f.read_exact(&mut bytes).unwrap();
    u32::from_le_bytes(bytes)
}

fn read_grain_sector_value(path: &std::path::Path, gt_sector: u32, gte_idx: u64) -> u32 {
    let mut f = File::open(path).unwrap();
    let off = (gt_sector as u64) * SECTOR + gte_idx * 4;
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut bytes = [0u8; 4];
    f.read_exact(&mut bytes).unwrap();
    u32::from_le_bytes(bytes)
}

fn read_gd_entry(path: &std::path::Path, idx: u64) -> u32 {
    let mut f = File::open(path).unwrap();
    let off = GD_OFF_SECTOR * SECTOR + idx * 4;
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut bytes = [0u8; 4];
    f.read_exact(&mut bytes).unwrap();
    u32::from_le_bytes(bytes)
}

// ---------------------------------------------------------------------------
// 1. on-device round-trip
// ---------------------------------------------------------------------------

#[test]
fn on_device_round_trip_reads_match_path_open() {
    let path = tmp_path("on_device");
    let pattern: Vec<u8> = (0u8..=255u8)
        .cycle()
        .take((GRAIN_SIZE * SECTOR) as usize)
        .collect();
    build_grain0_only(&path, &pattern);

    let dev = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn BlockDevice>;
    let r = VmdkReader::open_on_device(dev).unwrap();
    assert!(!r.is_writable());
    assert_eq!(r.virtual_size(), CAPACITY_SECTORS * SECTOR);

    let mut buf = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, pattern);

    // BlockRead bridge sees the same bytes.
    let mut buf2 = vec![0u8; 32];
    <VmdkReader as BlockRead>::read_at(&r, 100, &mut buf2).unwrap();
    assert_eq!(buf2, pattern[100..132]);

    // Read-only on-device: writes must error.
    let err = r.write_at(0, &[1u8; 8]);
    assert!(matches!(err, Err(img_vmdk::Error::ReadOnly)));
}

// ---------------------------------------------------------------------------
// 2. write-through into an allocated grain
// ---------------------------------------------------------------------------

#[test]
fn write_into_allocated_grain_is_writethrough() {
    let path = tmp_path("alloc_writethrough");
    let pattern: Vec<u8> = (0u8..=255u8)
        .cycle()
        .take((GRAIN_SIZE * SECTOR) as usize)
        .collect();
    build_grain0_only(&path, &pattern);

    let r = VmdkReader::open_rw(&path).unwrap();
    assert!(r.is_writable());

    let payload = [0xDEu8, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE];
    r.write_at(2000, &payload).unwrap();
    r.flush().unwrap();

    // Read back through the same reader.
    let mut readback = [0u8; 8];
    r.read_at(2000, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // And independently confirm the on-disk grain bytes mutated where
    // expected — grain 0 sits at sector 7, so virtual byte 2000 lands
    // at host byte 7*512 + 2000 = 5584.
    drop(r);
    let mut f = File::open(&path).unwrap();
    f.seek(SeekFrom::Start(7 * 512 + 2000)).unwrap();
    let mut on_disk = [0u8; 8];
    f.read_exact(&mut on_disk).unwrap();
    assert_eq!(on_disk, payload);

    // The GT entry for grain 0 must NOT have moved.
    assert_eq!(
        read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 0),
        GRAIN0_OFF_SECTOR as u32,
        "write-through must not relocate an allocated grain"
    );
}

// ---------------------------------------------------------------------------
// 3. write into a sparse grain (allocate + GT update)
// ---------------------------------------------------------------------------

#[test]
fn write_into_sparse_grain_allocates_and_updates_gt() {
    let path = tmp_path("sparse_alloc");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    // Grain 1 starts at virtual byte 64 KiB and is sparse in this fixture.
    let virt = GRAIN_SIZE * SECTOR; // 65_536
    let payload: Vec<u8> = (0..200u32).map(|i| (i & 0xff) as u8).collect();

    // Pre-write: GT entry for grain 1 must be 0.
    assert_eq!(read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 1), 0);

    let r = VmdkReader::open_rw(&path).unwrap();
    r.write_at(virt + 100, &payload).unwrap();
    r.flush().unwrap();

    // Read back the payload.
    let mut readback = vec![0u8; payload.len()];
    r.read_at(virt + 100, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // Bytes inside the same grain that we didn't write must read as zero
    // (the spec's "absent grain reads zero" carries over to a freshly
    // allocated grain — we zero-init on partial writes).
    let mut zeros = vec![0xFFu8; 100];
    r.read_at(virt, &mut zeros).unwrap();
    assert!(zeros.iter().all(|&b| b == 0), "head of grain must be zero");

    drop(r);

    // GT entry for grain 1 must now point at a newly allocated grain
    // past the end of grain 0.
    let new_grain_sector = read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 1);
    let end_of_grain0_sector = GRAIN0_OFF_SECTOR + GRAIN_SIZE;
    assert!(
        new_grain_sector as u64 >= end_of_grain0_sector,
        "new grain must land past existing data; got sector {new_grain_sector}"
    );
}

// ---------------------------------------------------------------------------
// 4. multi-grain write spanning allocated + sparse grains
// ---------------------------------------------------------------------------

#[test]
fn multi_grain_write_spans_allocated_and_sparse() {
    let path = tmp_path("multi_grain");
    let pattern: Vec<u8> = (0u8..=255u8)
        .cycle()
        .take((GRAIN_SIZE * SECTOR) as usize)
        .collect();
    build_grain0_only(&path, &pattern);

    let r = VmdkReader::open_rw(&path).unwrap();

    // Span the last 1024 bytes of grain 0 (allocated) and the first 1024
    // bytes of grain 1 (sparse → allocate). Total 2 KiB.
    let grain_bytes = (GRAIN_SIZE * SECTOR) as usize;
    let start = grain_bytes as u64 - 1024;
    let payload: Vec<u8> = (0u32..2048).map(|i| ((i ^ 0x5A) & 0xff) as u8).collect();
    r.write_at(start, &payload).unwrap();
    r.flush().unwrap();

    // Read back via the reader.
    let mut readback = vec![0u8; payload.len()];
    r.read_at(start, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // The remainder of grain 0 (the 1024 bytes BEFORE the write) must
    // still match the original pattern.
    let head_off: u64 = 0;
    let head_len = grain_bytes - 1024;
    let mut head = vec![0u8; head_len];
    r.read_at(head_off, &mut head).unwrap();
    assert_eq!(head, pattern[..head_len]);

    drop(r);

    // GT entry for grain 1 was sparse and is now populated. Grain 0's
    // entry is unchanged.
    assert_eq!(
        read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 0),
        GRAIN0_OFF_SECTOR as u32
    );
    let g1 = read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 1);
    assert!(g1 >= (GRAIN0_OFF_SECTOR + GRAIN_SIZE) as u32);
}

// ---------------------------------------------------------------------------
// 5. write into a grain whose GT cluster isn't allocated
// ---------------------------------------------------------------------------

#[test]
fn write_into_grain_with_unallocated_gt_allocates_table_too() {
    let path = tmp_path("unallocated_gt");
    build_fully_sparse_two_gts(&path);

    // Pre-write: both GD entries are zero.
    assert_eq!(read_gd_entry(&path, 0), 0);
    assert_eq!(read_gd_entry(&path, 1), 0);

    // Pick a virtual offset inside GT slot 1: GT 0 covers
    // 512 * 64 KiB = 32 MiB of virtual address space. Anything past
    // that lands in GT 1.
    let virt: u64 = 32 * 1024 * 1024 + 4096; // 32 MiB + 4 KiB

    // open_rw needs the file to be writable. Use the public API.
    {
        let _ = OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("path must be writable");
    }
    let r = VmdkReader::open_rw(&path).unwrap();

    let payload = [0xABu8; 256];
    r.write_at(virt, &payload).unwrap();
    r.flush().unwrap();

    // Read back through the reader.
    let mut readback = [0u8; 256];
    r.read_at(virt, &mut readback).unwrap();
    assert_eq!(readback, payload);

    // A read inside GT 0's range still returns zeros — we only allocated
    // GT 1.
    let mut zeros = [0xFFu8; 64];
    r.read_at(0, &mut zeros).unwrap();
    assert!(zeros.iter().all(|&b| b == 0));

    drop(r);

    // GD slot 1 must now point at a real GT sector. GD slot 0 stays zero.
    assert_eq!(read_gd_entry(&path, 0), 0);
    let new_gt = read_gd_entry(&path, 1);
    assert!(new_gt > 0, "GT for slot 1 must be allocated");

    // The allocated GT's first entry should be 0; the entry for the
    // grain we wrote must point at a real grain sector.
    // virt = 32 MiB + 4 KiB → grain idx = (32 MiB + 4 KiB) / 64 KiB
    //   = (32*1024 + 4) / 64 = 524.something — wait, recompute:
    // grain_bytes = 64 KiB. virt = 33_558_528. virt / 64 KiB = 512.0625.
    // So this is grain index 512, gte_idx in GT 1 = 512 % 512 = 0.
    let new_grain_for_first_entry = read_grain_sector_value(&path, new_gt, 0);
    assert!(
        new_grain_for_first_entry > 0,
        "newly allocated GT entry [0] must point at the new grain"
    );
}

// ---------------------------------------------------------------------------
// 6. write into a grain carrying the zeroed-grain marker
// ---------------------------------------------------------------------------

/// A grain-table entry of `1` announces "present and entirely zero". It
/// is a sentinel, not a sector number, and the sector it would name — 1 —
/// holds the embedded descriptor.
///
/// So a write into such a grain that mistakes the sentinel for a pointer
/// does not merely put the payload in the wrong place: it puts it on top
/// of the descriptor, and the image stops being a VMDK. The grain must be
/// allocated instead, exactly as an entry of `0` would be.
#[test]
fn write_into_a_zeroed_grain_allocates_rather_than_overwriting_the_descriptor() {
    let path = tmp_path("zg_write");
    let pattern: Vec<u8> = (0u8..=255u8)
        .cycle()
        .take((GRAIN_SIZE * SECTOR) as usize)
        .collect();
    build_grain0_only(&path, &pattern);
    patch(
        &path,
        offsets::FLAGS as u64,
        &FLAG_ZEROED_GRAIN.to_le_bytes(),
    );
    patch(
        &path,
        GT_OFF_SECTOR * SECTOR + 4,
        &GTE_ZEROED_GRAIN.to_le_bytes(),
    );

    // What the descriptor sector holds before the write.
    let descriptor_before = read_sector(&path, DESC_OFF_SECTOR);
    assert!(
        descriptor_before.starts_with(b"# Disk DescriptorFile"),
        "fixture precondition: sector 1 is the descriptor"
    );

    let payload = [0x5Au8; 4096];
    let r = VmdkReader::open_rw(&path).unwrap();
    r.write_at(GRAIN_SIZE * SECTOR, &payload).unwrap();
    r.flush().unwrap();

    let mut readback = [0u8; 4096];
    r.read_at(GRAIN_SIZE * SECTOR, &mut readback).unwrap();
    assert_eq!(readback, payload, "the write must be readable back");

    // The rest of the grain still reads as zero: allocating over a
    // zeroed-grain marker has to preserve what the marker promised.
    let mut tail = [0xFFu8; 512];
    r.read_at(GRAIN_SIZE * SECTOR + 4096, &mut tail).unwrap();
    assert!(tail.iter().all(|&b| b == 0));
    drop(r);

    let descriptor_after = read_sector(&path, DESC_OFF_SECTOR);
    assert_eq!(
        without_content_id(&descriptor_before),
        without_content_id(&descriptor_after),
        "the write landed on the embedded descriptor at sector 1"
    );
    // The one part of the descriptor a write is *supposed* to change.
    assert_ne!(
        content_id(&descriptor_before),
        content_id(&descriptor_after),
        "a write must change the content identifier"
    );

    // The grain-table entry must now name a real grain, past the metadata.
    let entry = read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 1);
    assert!(
        entry > GRAIN0_OFF_SECTOR as u32,
        "the marker must be replaced by a freshly allocated grain, got {entry}"
    );
}

/// A descriptor sector whose `CID=` line carries `cid` verbatim.
fn descriptor_sector_with_cid(cid: &str) -> [u8; SECTOR as usize] {
    let text = format!(
        "# Disk DescriptorFile\n\
         version=1\n\
         CID={cid}\n\
         parentCID=ffffffff\n\
         createType=\"monolithicSparse\"\n\
         \n\
         RW {CAPACITY_SECTORS} SPARSE \"synthetic.vmdk\"\n"
    );
    let mut s = [0u8; SECTOR as usize];
    s[..text.len()].copy_from_slice(text.as_bytes());
    s
}

/// The descriptor text up to its NUL padding.
fn descriptor_text(path: &std::path::Path) -> String {
    let region = read_sector(path, DESC_OFF_SECTOR);
    let end = region.iter().position(|&b| b == 0).unwrap_or(region.len());
    String::from_utf8(region[..end].to_vec()).expect("descriptor is UTF-8")
}

/// `qemu-img create` writes the CID as an unpadded `%x`, so about one
/// image in sixteen has fewer than eight digits. The bump wrote eight
/// bytes in place regardless, over the field's newline and into the
/// next line: `CID=792f8d9` became `CID=435a7054parentCID=ffffffff`,
/// silently destroying `parentCID`, and a short enough field ate into
/// `createType`. See #67.
///
/// A short field is a valid CID. It must be widened to eight digits with
/// every following line kept, byte for byte.
#[test]
fn a_short_content_id_is_widened_without_eating_the_next_line() {
    for cid in ["792f8d9", "abc", "a"] {
        let path = tmp_path(&format!("short_cid_{cid}"));
        let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
        build_grain0_only(&path, &pattern);
        patch(
            &path,
            DESC_OFF_SECTOR * SECTOR,
            &descriptor_sector_with_cid(cid),
        );
        let before = descriptor_text(&path);

        let r = VmdkReader::open_rw(&path).unwrap();
        r.write_at(0, &[0x5Au8; 512]).unwrap();
        r.flush().unwrap();
        drop(r);

        let after = descriptor_text(&path);
        let cid_line = after
            .lines()
            .find_map(|l| l.strip_prefix("CID="))
            .unwrap_or_else(|| panic!("CID={cid}: no CID line left in {after:?}"));
        assert!(
            cid_line.len() == 8 && cid_line.chars().all(|c| c.is_ascii_hexdigit()),
            "CID={cid}: the rewritten CID must be eight hex digits on its own line, got {cid_line:?}"
        );
        assert_ne!(
            cid_line, cid,
            "CID={cid}: the content identifier did not change"
        );
        let rest = |t: &str| -> Vec<String> {
            t.lines()
                .filter(|l| !l.starts_with("CID="))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            rest(&before),
            rest(&after),
            "CID={cid}: every other descriptor line must survive the rewrite"
        );
        VmdkReader::open(&path).expect("the rewritten descriptor must still open");
    }
}

/// A `CID=` line that is not one to eight hex digits cannot be rewritten
/// without guessing where the field ends, and a guess is what destroyed
/// the neighbouring lines. A writable open refuses it — before a caller
/// has committed to a write — and leaves the file untouched. A read-only
/// open does not care about the CID and still succeeds.
#[test]
fn a_malformed_content_id_refuses_a_writable_open() {
    for cid in ["xyz", "123456789", "", "12 34"] {
        let path = tmp_path(&format!("bad_cid_{}", cid.len()));
        let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
        build_grain0_only(&path, &pattern);
        patch(
            &path,
            DESC_OFF_SECTOR * SECTOR,
            &descriptor_sector_with_cid(cid),
        );
        let before = snapshot(&path);

        match VmdkReader::open_rw(&path) {
            Err(img_vmdk::Error::Corrupt(msg)) => assert!(
                msg.contains("CID"),
                "CID={cid:?}: the refusal must name the field, got {msg:?}"
            ),
            Err(other) => panic!("CID={cid:?}: expected Corrupt, got {other}"),
            Ok(_) => {
                panic!("CID={cid:?}: opened for writing an image whose CID cannot be rewritten")
            }
        }
        assert_eq!(
            first_difference(&before, &path),
            None,
            "CID={cid:?}: the file changed"
        );
        VmdkReader::open(&path).expect("a read-only open does not need the CID");
    }
}

/// A short CID in a descriptor region with no NUL padding left has no
/// room to widen into. Refused, rather than dropping the region's last
/// bytes.
#[test]
fn a_short_content_id_with_no_room_to_widen_refuses_a_writable_open() {
    let path = tmp_path("short_cid_full_region");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);
    let mut sector = descriptor_sector_with_cid("abc");
    let used = sector.iter().position(|&b| b == 0).unwrap();
    // Fill the padding with a comment line, so the region has no NULs.
    sector[used] = b'#';
    for b in &mut sector[used + 1..SECTOR as usize - 1] {
        *b = b'-';
    }
    sector[SECTOR as usize - 1] = b'\n';
    patch(&path, DESC_OFF_SECTOR * SECTOR, &sector);
    let before = snapshot(&path);

    assert!(
        matches!(VmdkReader::open_rw(&path), Err(img_vmdk::Error::Corrupt(_))),
        "a short CID with no room to widen must refuse the writable open"
    );
    assert_eq!(first_difference(&before, &path), None, "the file changed");
}

/// Where the eight hex digits of the descriptor's `CID=` value sit.
fn content_id_at(region: &[u8]) -> usize {
    let text = String::from_utf8_lossy(region);
    text.find("\nCID=")
        .expect("the fixture descriptor has a CID")
        + 5
}

fn content_id(region: &[u8]) -> Vec<u8> {
    let at = content_id_at(region);
    region[at..at + 8].to_vec()
}

/// The descriptor with its content identifier blanked, so two of them
/// can be compared for everything a write must *not* change.
fn without_content_id(region: &[u8]) -> Vec<u8> {
    let mut out = region.to_vec();
    let at = content_id_at(region);
    out[at..at + 8].fill(b'-');
    out
}

/// A redundant grain-directory entry was written through unchecked, so
/// one naming sector 1 — the descriptor — had four bytes of a sector
/// number written over the descriptor by an ordinary guest write, and
/// the image stopped opening. See #64.
#[test]
fn a_redundant_directory_entry_naming_the_descriptor_is_refused() {
    let path = tmp_path("rgd_into_descriptor");
    build_with_redundant_directory(&path);
    patch(&path, RGD_OFF_SECTOR * SECTOR, &1u32.to_le_bytes());

    let result = VmdkReader::open_rw(&path).and_then(|r| r.write_at(0, &[0x33u8; 512]));
    let err = result.expect_err("a write that would publish into the descriptor must fail");
    assert!(format!("{err}").contains("metadata"), "got {err}");
    let descriptor = read_sector(&path, DESC_OFF_SECTOR);
    assert!(
        descriptor.starts_with(b"# Disk DescriptorFile\n"),
        "the descriptor was overwritten: {:?}",
        String::from_utf8_lossy(&descriptor[..24])
    );
    VmdkReader::open(&path).expect("the image must still open");
}

/// The bound on a redundant table is checked before that table is merged
/// from the primary, not only before an entry is mirrored into it. The
/// merge reads and rewrites the whole table, so a redundant entry naming
/// the descriptor would let it treat sectors 1-4 (descriptor, redundant
/// directory, redundant table) as a grain table and write primary entries
/// into whichever of their bytes are zero. Here primary entry 129 is set,
/// which lands on entry 1 of the redundant directory. Review finding on
/// #105.
#[test]
fn a_redundant_table_naming_metadata_is_refused_before_it_is_merged() {
    let path = tmp_path("rgd_merge_into_metadata");
    build_with_redundant_directory(&path);
    patch(&path, RGD_OFF_SECTOR * SECTOR, &1u32.to_le_bytes());
    patch(
        &path,
        RGD_GT_OFF_SECTOR * SECTOR + 129 * 4,
        &(RGD_GRAIN0_OFF_SECTOR as u32).to_le_bytes(),
    );
    let before: Vec<Vec<u8>> = (1..5).map(|s| read_sector(&path, s)).collect();

    let result = VmdkReader::open_rw(&path).and_then(|r| r.write_at(0, &[0x33u8; 512]));
    let err = result.expect_err("a write through a redundant table over metadata must fail");
    assert!(format!("{err}").contains("metadata"), "got {err}");
    for (i, want) in before.iter().enumerate() {
        let sector = i as u64 + 1;
        let got = read_sector(&path, sector);
        if sector == DESC_OFF_SECTOR {
            // Opening for write bumps the content id before the refusal.
            assert_eq!(without_content_id(&got), without_content_id(want));
        } else {
            assert_eq!(&got, want, "sector {sector} was rewritten by the merge");
        }
    }
}

/// Two directory entries naming one table make a write through either
/// index change the other's mapping. Here the redundant directory names
/// the primary's own table, so mirroring an entry writes it twice into
/// one table, and a table meant to lead the primary no longer can. A
/// writable open refuses it; reading still works. Review finding on #100.
#[test]
fn directory_entries_sharing_a_grain_table_refuse_open_rw() {
    let path = tmp_path("shared_gt");
    build_with_redundant_directory(&path);
    patch(
        &path,
        RGD_OFF_SECTOR * SECTOR,
        &(RGD_GT_OFF_SECTOR as u32).to_le_bytes(),
    );

    VmdkReader::open(&path).expect("a read-only open never writes a table");
    match VmdkReader::open_rw(&path) {
        Err(e) => assert!(format!("{e}").contains("grain tables overlap"), "got {e}"),
        Ok(_) => panic!("opened for writing an image whose directories share a grain table"),
    }
}

/// The sibling hole on the primary path: a grain-directory entry naming
/// metadata passed the end-of-file bound, and a write allocating a grain
/// in that "table" wrote its entry into whatever the table overlapped.
/// Here the entry names the grain directory's own sector. See #64.
#[test]
fn a_primary_directory_entry_naming_metadata_is_refused() {
    let path = tmp_path("gd_into_gd");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);
    patch(
        &path,
        GD_OFF_SECTOR * SECTOR,
        &(GD_OFF_SECTOR as u32).to_le_bytes(),
    );
    let before = read_sector(&path, GD_OFF_SECTOR);

    // Entry 1 of that "table" is byte 4 of the directory sector: zero,
    // so grain 1 looks sparse and a write allocates it.
    let r = VmdkReader::open_rw(&path).unwrap();
    let err = r
        .write_at(GRAIN_SIZE * SECTOR, &[0x44u8; 512])
        .expect_err("a table that overlaps the grain directory must not be written into");
    assert!(format!("{err}").contains("metadata"), "got {err}");
    drop(r);
    assert_eq!(
        read_sector(&path, GD_OFF_SECTOR),
        before,
        "the grain directory was overwritten through a bogus table"
    );
}

fn read_sector(path: &std::path::Path, sector: u64) -> Vec<u8> {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start(sector * SECTOR)).unwrap();
    let mut buf = vec![0u8; SECTOR as usize];
    f.read_exact(&mut buf).unwrap();
    buf
}

// ---------------------------------------------------------------------------
// 7. concurrent writers
// ---------------------------------------------------------------------------

/// `VmdkReader` takes `&self` for writes, is `Send + Sync`, and the C
/// ABI hands it out behind an `Arc` — so any thread holding the handle
/// can write. Several threads writing into the *same* not-yet-allocated
/// grain table must therefore all keep their data.
///
/// The failure this pins returns `Ok(())` to every writer and loses one
/// of them: two threads both read a grain-directory entry of 0, both
/// allocate a grain table, the second overwrites the first's directory
/// slot, and the first then publishes its grain pointer into a table the
/// directory no longer references. The bytes are on disk, in a grain
/// nothing links, and the offset reads back as zeros.
///
/// Reopening from scratch is what makes the assertion honest: a stale
/// in-memory grain-table cache can otherwise report the pointer that the
/// file does not actually carry.
#[test]
fn concurrent_writers_into_one_unallocated_grain_table_all_survive() {
    const WRITERS: u64 = 8;
    const ROUNDS: usize = 4;

    for round in 0..ROUNDS {
        let path = tmp_path(&format!("concurrent_{round}"));
        build_fully_sparse_two_gts(&path);

        let r = Arc::new(VmdkReader::open_rw(&path).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS as usize));
        let mut handles = Vec::new();
        for w in 0..WRITERS {
            let r = Arc::clone(&r);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                // Distinct grains, all inside grain table 0.
                let offset = w * GRAIN_SIZE * SECTOR;
                let payload = [0xA0u8 + w as u8; 512];
                barrier.wait();
                r.write_at(offset, &payload)
                    .expect("a concurrent write must not error");
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        r.flush().unwrap();
        drop(r);

        // Reopen: only what the file itself links counts.
        let r = VmdkReader::open(&path).unwrap();
        for w in 0..WRITERS {
            let mut got = [0u8; 512];
            r.read_at(w * GRAIN_SIZE * SECTOR, &mut got).unwrap();
            let want = 0xA0u8 + w as u8;
            assert!(
                got.iter().all(|&b| b == want),
                "round {round}: writer {w}'s data was accepted and then lost \
                 (wanted {want:#x} throughout, first byte back was {:#x})",
                got[0]
            );
        }
        drop(r);
    }
}

/// The same race one level down: several threads writing into distinct
/// parts of the *same* grain, whose grain table already exists. Each
/// sees an entry of 0, each allocates its own grain, and the last
/// `update_gt_entry` wins — orphaning the others' payloads while
/// returning `Ok(())` to all of them.
#[test]
fn concurrent_writers_into_one_sparse_grain_all_survive() {
    const WRITERS: u64 = 8;
    const ROUNDS: usize = 4;
    const CHUNK: u64 = 512;

    for round in 0..ROUNDS {
        let path = tmp_path(&format!("concurrent_grain_{round}"));
        let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
        // Grain 0 is allocated, so grain table 0 exists; grain 1 is
        // sparse and is what every writer lands in.
        build_grain0_only(&path, &pattern);

        let r = Arc::new(VmdkReader::open_rw(&path).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS as usize));
        let mut handles = Vec::new();
        for w in 0..WRITERS {
            let r = Arc::clone(&r);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let offset = GRAIN_SIZE * SECTOR + w * CHUNK;
                let payload = vec![0xB0u8 + w as u8; CHUNK as usize];
                barrier.wait();
                r.write_at(offset, &payload)
                    .expect("a concurrent write must not error");
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        r.flush().unwrap();
        drop(r);

        let r = VmdkReader::open(&path).unwrap();
        for w in 0..WRITERS {
            let mut got = vec![0u8; CHUNK as usize];
            r.read_at(GRAIN_SIZE * SECTOR + w * CHUNK, &mut got)
                .unwrap();
            let want = 0xB0u8 + w as u8;
            assert!(
                got.iter().all(|&b| b == want),
                "round {round}: writer {w}'s data was accepted and then lost \
                 (wanted {want:#x} throughout, first byte back was {:#x})",
                got[0]
            );
        }
        drop(r);
    }
}

// ---------------------------------------------------------------------------
// 8. the redundant grain directory
// ---------------------------------------------------------------------------

/// A sparse VMDK carries a second copy of the grain directory and of
/// every grain table, and every image qemu or VMware produces declares
/// it live. It exists to be read when the primary is damaged, so a write
/// that updates only the primary leaves it claiming a grain is absent
/// when the data is on disk — and the recovery it exists for then
/// returns a hole.
///
/// Nothing catches that at the time: `qemu-img check` does not consult
/// the redundant tables, so the image passes.
#[test]
fn a_write_updates_both_copies_of_the_grain_table() {
    let path = tmp_path("redundant_dirs");
    build_with_redundant_directory(&path);

    let payload = [0x7Eu8; 4096];
    let r = VmdkReader::open_rw(&path).unwrap();
    // Grain 3 — sparse, in a grain table that already exists in both
    // directories.
    r.write_at(3 * GRAIN_SIZE * SECTOR, &payload).unwrap();
    r.flush().unwrap();
    drop(r);

    let primary = read_grain_table(&path, RGD_GT_OFF_SECTOR as u32);
    let redundant = read_grain_table(&path, RGT_OFF_SECTOR as u32);
    assert!(primary[3] != 0, "the primary table must name the new grain");
    assert_tables_agree(&primary, &redundant);

    // And the data is still readable, i.e. the mirror did not scribble
    // over the grain it was describing.
    let r = VmdkReader::open(&path).unwrap();
    let mut got = [0u8; 4096];
    r.read_at(3 * GRAIN_SIZE * SECTOR, &mut got).unwrap();
    assert_eq!(got, payload);
}

/// A grain table this crate allocates has to appear in *both*
/// directories. Publishing it into the primary alone leaves the
/// redundant directory with no table at all for that slot, which is
/// worse than a stale entry: every grain in it is invisible to a
/// fallback read, not just the one just written.
#[test]
fn an_allocated_grain_table_appears_in_both_directories() {
    let path = tmp_path("redundant_alloc_gt");
    build_with_redundant_directory(&path);
    // Empty both directory slots so the write has to allocate a table.
    let zeroed = [0u8; 4];
    let mut f = OpenOptions::new().write(true).open(&path).unwrap();
    f.write_all_at(&zeroed, RGD_OFF_SECTOR * SECTOR).unwrap();
    f.write_all_at(&zeroed, RGD_GD_OFF_SECTOR * SECTOR).unwrap();
    drop(f);

    let payload = [0x5Cu8; 512];
    let r = VmdkReader::open_rw(&path).unwrap();
    r.write_at(0, &payload).unwrap();
    r.flush().unwrap();
    drop(r);

    let primary_gt = read_directory_entry(&path, RGD_GD_OFF_SECTOR, 0);
    let redundant_gt = read_directory_entry(&path, RGD_OFF_SECTOR, 0);
    assert!(primary_gt != 0, "the primary directory must name a table");
    assert!(
        redundant_gt != 0,
        "the redundant directory has no grain table for a slot the primary does"
    );
    assert_ne!(
        primary_gt, redundant_gt,
        "the two copies must be distinct tables, not the same one twice"
    );
    assert_tables_agree(
        &read_grain_table(&path, primary_gt),
        &read_grain_table(&path, redundant_gt),
    );
}

/// The redundant directory is not consulted on the read path, so an
/// image whose redundant directory does not fit the file is perfectly
/// readable and opens read-only. Opening it for *writing* is what cannot
/// be honoured: the copy a recovery tool falls back to would be left
/// wrong, and nothing downstream would notice.
#[test]
fn an_unreachable_redundant_directory_reads_but_refuses_to_open_rw() {
    let path = tmp_path("redundant_past_eof");
    build_with_redundant_directory(&path);
    let mut f = OpenOptions::new().write(true).open(&path).unwrap();
    f.write_all_at(&1_000_000u64.to_le_bytes(), 48).unwrap();
    drop(f);

    VmdkReader::open(&path).expect("a read-only open does not need the redundant copy");
    let err = VmdkReader::open_rw(&path)
        .err()
        .expect("expected a refusal, got Ok");
    assert!(
        format!("{err}").contains("redundant grain directory"),
        "the refusal must name the redundant directory, got {err}"
    );
}

// ---------------------------------------------------------------------------
// Read-only sanity: open() rejects writes
// ---------------------------------------------------------------------------

#[test]
fn open_readonly_rejects_writes() {
    let path = tmp_path("ro_reject");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let r = VmdkReader::open(&path).unwrap();
    let err = r.write_at(0, &[1u8; 4]);
    assert!(matches!(err, Err(img_vmdk::Error::ReadOnly)));
}

// ---------------------------------------------------------------------------
// open_rw_on_device refuses an RO inner device
// ---------------------------------------------------------------------------

#[test]
fn open_rw_on_device_refuses_readonly_inner() {
    let path = tmp_path("ro_inner");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let dev = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn BlockDevice>;
    let err = VmdkReader::open_rw_on_device(dev);
    assert!(matches!(err, Err(img_vmdk::Error::ReadOnly)));
}

/// The same refusal, observed from where the header's promise is made:
/// the C symbol. `vmdk_open_rw_on_device` returns a pointer, so no
/// `FS_CORE_READ_ONLY` code can reach a C caller; NULL plus
/// `fs_core_last_error_message()` is the whole channel. That message
/// said "image was opened read-only", naming an object the caller never
/// opened, when the cause is the caller's own input device. See #85.
#[cfg(feature = "ffi")]
#[test]
fn the_c_rw_open_on_a_readonly_device_names_the_device() {
    let path = tmp_path("ro_inner_capi");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let dev = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn BlockDevice>;
    let inner = fs_core::ffi::FsCoreDevice::into_handle(dev);
    // Ownership passes to the call, success or failure.
    let out = unsafe { img_vmdk::capi::vmdk_open_rw_on_device(inner) };
    assert!(out.is_null(), "a read-only input device must be refused");

    let msg = unsafe { std::ffi::CStr::from_ptr(fs_core::ffi::fs_core_last_error_message()) }
        .to_string_lossy()
        .into_owned();
    assert!(
        msg.contains("device") && msg.contains("not writable"),
        "the message is the only channel, and must name the non-writable input device, got {msg:?}"
    );
    assert!(
        !msg.contains("opened read-only"),
        "no image was opened read-only here, got {msg:?}"
    );
}

// ---------------------------------------------------------------------------
// 9. the unclean-shutdown marker
// ---------------------------------------------------------------------------

/// `uncleanShutdown` records that a writer had the image open and did
/// not close it properly. It was parsed into the header struct and never
/// set, never cleared, and never consulted — so an image this crate
/// crashed halfway through was byte-indistinguishable from one it closed
/// cleanly, and nothing downstream could even know to look. The module
/// doc already admits a crash mid-allocation may leak a grain.
///
/// It is raised on the first write rather than at open, so that opening
/// an image read-write and only reading from it does not modify the
/// file, and lowered on a clean `flush`, which is the caller saying its
/// writes are complete.
#[test]
fn the_unclean_shutdown_marker_stands_between_a_write_and_a_flush() {
    let path = tmp_path("unclean");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);
    assert_eq!(unclean_byte(&path), 0, "fixture precondition");

    let r = VmdkReader::open_rw(&path).unwrap();
    let mut probe = [0u8; 16];
    r.read_at(0, &mut probe).unwrap();
    assert_eq!(
        unclean_byte(&path),
        0,
        "opening read-write and only reading must not modify the image"
    );

    r.write_at(0, &[0x11u8; 512]).unwrap();
    assert_eq!(
        unclean_byte(&path),
        1,
        "a write with no flush behind it must leave the marker standing"
    );

    r.flush().unwrap();
    assert_eq!(
        unclean_byte(&path),
        0,
        "a clean flush must lower the marker"
    );

    // And it goes back up for the next write.
    r.write_at(1024, &[0x22u8; 512]).unwrap();
    assert_eq!(unclean_byte(&path), 1);
    r.flush().unwrap();
    assert_eq!(unclean_byte(&path), 0);
    drop(r);

    // The image is still readable, and the header still parses.
    let r = VmdkReader::open(&path).unwrap();
    assert_eq!(r.header().unclean_shutdown, 0);
    let mut got = [0u8; 512];
    r.read_at(0, &mut got).unwrap();
    assert_eq!(got, [0x11u8; 512]);
}

fn unclean_byte(path: &std::path::Path) -> u8 {
    let mut f = File::open(path).unwrap();
    f.seek(SeekFrom::Start(offsets::UNCLEAN_SHUTDOWN as u64))
        .unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0]
}

/// A device that parks the first grain-sized data write until released,
/// so a test can act while a `write_at` is in flight.
struct StallingDevice {
    inner: Arc<dyn BlockDevice>,
    armed: std::sync::atomic::AtomicBool,
    entered: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl BlockRead for StallingDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

impl BlockDevice for StallingDevice {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        use std::sync::atomic::Ordering;
        if offset >= GRAIN0_OFF_SECTOR * SECTOR && self.armed.swap(false, Ordering::SeqCst) {
            self.entered.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> fs_core::Result<()> {
        self.inner.flush()
    }
    fn is_writable(&self) -> bool {
        self.inner.is_writable()
    }
    // A PASS-THROUGH WRAPPER HAS TO PASS THESE THROUGH TOO. Both are
    // defaulted on the trait -- `set_len` to `Err(ReadOnly)`, `can_grow`
    // to `false` -- so a double that omits them is not transparent: it
    // turns a device that can allocate into one that cannot. This one
    // stalls a write; that is all it means to change.
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        self.inner.set_len(new_len)
    }
    fn can_grow(&self) -> bool {
        self.inner.can_grow()
    }
}

/// A flush lowers `uncleanShutdown`, which says "the writes are
/// complete". It took only the marker's own mutex, so a flush concurrent
/// with a write lowered the marker while the write was still running,
/// and a crash then left a half-written image byte-identical to a clean
/// one. A flush must wait for writes in flight. See #68.
#[test]
fn a_flush_does_not_lower_the_marker_under_a_write_in_flight() {
    let path = tmp_path("flush_race");
    let pattern = vec![0u8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let dev = Arc::new(StallingDevice {
        inner: Arc::new(FileDevice::open_rw(&path).unwrap()),
        armed: std::sync::atomic::AtomicBool::new(true),
        entered: entered_tx,
        release: std::sync::Mutex::new(release_rx),
    });
    let r = Arc::new(VmdkReader::open_rw_on_device(dev).unwrap());

    // Grain 0 is allocated, so this is a write-through that parks inside
    // the device with the marker already raised.
    let writer = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.write_at(0, &[0x42u8; 512]))
    };
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the write reached the device");
    assert_eq!(
        unclean_byte(&path),
        1,
        "the marker is up while the write runs"
    );

    let flusher = {
        let r = Arc::clone(&r);
        std::thread::spawn(move || r.flush())
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while !flusher.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(
        unclean_byte(&path),
        1,
        "a flush lowered the unclean marker while a write was still in flight"
    );
    assert!(
        !flusher.is_finished(),
        "a flush returned before the write in flight had finished"
    );

    release_tx.send(()).unwrap();
    writer.join().unwrap().expect("the write completes");
    flusher.join().unwrap().expect("the flush completes");
    assert_eq!(
        unclean_byte(&path),
        0,
        "the flush lowers the marker once the write is done"
    );

    let mut got = [0u8; 512];
    VmdkReader::open(&path)
        .unwrap()
        .read_at(0, &mut got)
        .unwrap();
    assert_eq!(got, [0x42u8; 512]);
}

/// A redundant grain table that exists but is incomplete is merged from
/// the primary before it is used, and nothing it holds is cleared (#65).
///
/// The redundant table was seeded only when its directory entry was
/// zero. An existing one was used as found, so an image written by this
/// crate at 0.3.5 or earlier -- redundant entry published, table never
/// populated -- got its first new entry mirrored into an otherwise empty
/// table, which then claimed that grain and denied every older one.
/// Measured on `main` for the writes below: `primary[0]=12`,
/// `redundant[0]=0` after the write, a 64 KiB hole to a recovery tool.
///
/// Not a copy: an entry only the redundant table holds is what it keeps
/// after a crash between its write and the primary's, and survives.
#[test]
fn an_incomplete_redundant_table_is_merged_from_the_primary_not_overwritten() {
    let path = tmp_path("stale_redundant_table");
    build_with_redundant_directory(&path);
    {
        let r = VmdkReader::open_rw(&path).unwrap();
        r.write_at(0, &[0x55u8; 512]).unwrap();
        r.flush().unwrap();
    }
    let grain0 = read_grain_sector_value(&path, RGD_GT_OFF_SECTOR as u32, 0);
    assert_ne!(grain0, 0, "fixture: the first write allocated grain 0");
    // The stale shape: the redundant table lost grain 0, and holds an
    // entry the primary has not got.
    let redundant_only: u32 = 0x4000;
    patch(&path, RGT_OFF_SECTOR * SECTOR, &0u32.to_le_bytes());
    patch(
        &path,
        RGT_OFF_SECTOR * SECTOR + 5 * 4,
        &redundant_only.to_le_bytes(),
    );

    {
        let r = VmdkReader::open_rw(&path).unwrap();
        r.write_at(GRAIN_SIZE * SECTOR, &[0x66u8; 512]).unwrap();
        r.flush().unwrap();
    }
    let primary = read_grain_table(&path, RGD_GT_OFF_SECTOR as u32);
    let redundant = read_grain_table(&path, RGT_OFF_SECTOR as u32);
    assert_eq!(
        redundant[0], grain0,
        "the redundant table still denies grain 0 the primary holds"
    );
    assert_eq!(redundant[1], primary[1], "the new entry was not mirrored");
    assert_eq!(
        redundant[5], redundant_only,
        "an entry only the redundant table held was cleared"
    );
    assert_eq!(primary[5], 0, "the merge runs one way only");
}

// ---------------------------------------------------------------------------
// Flushes are ordering barriers, not per-grain durability (#42)
// ---------------------------------------------------------------------------

/// Counts `flush` calls through to a file.
struct CountingFlushes {
    inner: FileDevice,
    flushes: std::sync::atomic::AtomicUsize,
}

impl BlockRead for CountingFlushes {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        BlockRead::size_bytes(&self.inner)
    }
}

impl BlockDevice for CountingFlushes {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        self.inner.write_at(offset, buf)
    }
    fn flush(&self) -> fs_core::Result<()> {
        self.flushes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.flush()
    }
    fn is_writable(&self) -> bool {
        self.inner.is_writable()
    }
    // Forwarded for the same reason as `StallingDevice`'s, and this one
    // was measurably needed: without it the allocation under test cannot
    // extend the file, and `a_write_flushes_only_where_the_ordering_needs_it`
    // fails on the first grain it allocates rather than on its flush count.
    //
    // AND `set_len` IS NOT A FLUSH. It is not counted -- the assertion is
    // about the barriers the crash-safety order needs, and an extension is
    // not one of them.
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        BlockDevice::set_len(&self.inner, new_len)
    }
    fn can_grow(&self) -> bool {
        BlockDevice::can_grow(&self.inner)
    }
}

/// A write issues only the device flushes its crash-safety order needs:
/// none for a write into grains that already exist, and one per
/// allocated grain -- between its data and the grain-table entry that
/// publishes it.
///
/// Every grain paid a flush after its write-through and another after
/// its grain-table entry, and on a `FileDevice` a flush is an fsync --
/// `F_FULLFSYNC` on macOS. Measured on `main` for the writes below: 1
/// flush for one grain written through, 30 for fifteen grains allocated.
/// The caller's own `flush` is what makes the last writes durable.
#[test]
fn a_write_flushes_only_where_the_ordering_needs_it() {
    let path = tmp_path("flush_barriers");
    let grain = (GRAIN_SIZE * SECTOR) as usize;
    build_grain0_only(&path, &vec![0x11u8; grain]);
    let dev = Arc::new(CountingFlushes {
        inner: FileDevice::open_rw(&path).unwrap(),
        flushes: std::sync::atomic::AtomicUsize::new(0),
    });
    let r = VmdkReader::open_rw_on_device(dev.clone()).unwrap();
    // The session's first write raises the unclean marker and bumps the
    // content id; those flushes are not what this counts.
    r.write_at(0, &[0x11]).unwrap();
    let count = || dev.flushes.swap(0, std::sync::atomic::Ordering::SeqCst);
    count();

    r.write_at(0, &vec![0x22u8; grain]).unwrap();
    assert_eq!(
        count(),
        0,
        "a write into an allocated grain flushed the device"
    );

    let sparse = 15 * grain;
    r.write_at(grain as u64, &vec![0x33u8; sparse]).unwrap();
    assert_eq!(
        count(),
        15,
        "fifteen allocated grains should cost one ordering flush each"
    );

    r.flush().unwrap();
    drop(r);
    let r = VmdkReader::open(&path).unwrap();
    let mut back = vec![0u8; 16 * grain];
    r.read_at(0, &mut back).unwrap();
    assert!(back[..grain].iter().all(|&b| b == 0x22));
    assert!(back[grain..].iter().all(|&b| b == 0x33));
}

// ---------------------------------------------------------------------------
// The file grows because it was asked to, not because a write ran off the end
// (#89, #117, #121)
// ---------------------------------------------------------------------------

/// AN ALLOCATION EXTENDS THE FILE, AND THE DEVICE KNOWS IT DID.
///
/// Allocating a grain appends it, and that used to work because a write past
/// the end of a `FileDevice` grew the file underneath it. rust-fs-core#75
/// made that a refusal — rightly, since `size_bytes()` went on reporting the
/// length taken at construction while the file grew (rust-fs-core#70) — so
/// `allocate_sectors` asks with `set_len` now.
///
/// Two claims, and the second is what let `file_extent` stop guessing:
///
/// 1. the file on disk really is longer afterwards, by at least the grain;
/// 2. the device's own `size_bytes()` says so, without being told.
///
/// Before the fix (2) was false by construction, which is why `file_extent`
/// carried `max(size_bytes(), alloc_cursor * SECTOR_SIZE)` — two answers to
/// one question, kept in step by hand.
#[test]
fn an_allocation_extends_the_file_and_the_device_reports_the_new_length() {
    let path = tmp_path("alloc_extends");
    let pattern = vec![0x5Au8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let before = std::fs::metadata(&*path).unwrap().len();
    let dev = Arc::new(FileDevice::open_rw(&*path).unwrap());
    assert!(
        BlockDevice::can_grow(&*dev),
        "the fixture's own FileDevice cannot grow, so this test proves nothing"
    );
    assert_eq!(
        BlockRead::size_bytes(&*dev),
        before,
        "the device disagreed with the file about its length before any write"
    );

    let r = VmdkReader::open_rw_on_device(dev.clone()).unwrap();
    // Grain 1 is sparse in this fixture, so this write allocates.
    let virt = GRAIN_SIZE * SECTOR;
    r.write_at(virt + 100, &[0xC3u8; 200]).unwrap();
    r.flush().unwrap();

    let grain_bytes = GRAIN_SIZE * SECTOR;
    let after = std::fs::metadata(&*path).unwrap().len();
    assert!(
        after >= before + grain_bytes,
        "a grain was allocated but the file grew by only {} bytes",
        after - before
    );
    assert_eq!(
        BlockRead::size_bytes(&*dev),
        after,
        "the device's declared size stopped tracking the file it is open on, \
         which is the disagreement `file_extent` used to work around"
    );

    // And the allocated grain reads back, which it cannot do if the file is
    // short of where the grain table now points.
    let mut got = [0u8; 200];
    r.read_at(virt + 100, &mut got).unwrap();
    assert_eq!(got, [0xC3u8; 200]);
}

/// A DEVICE THAT CANNOT GROW REFUSES THE ALLOCATION, RATHER THAN THE WRITE
/// FAILING SOMEWHERE INSIDE IT.
///
/// `set_len` is defaulted to `Err(ReadOnly)`, so this is every device that
/// has not opted in — including a wrapper that forgot to forward it.
/// `allocate_sectors` asks before it moves the cursor, so the refusal leaves
/// the cursor describing the device that is really there: nothing is
/// published, and the grain table still says the grain is sparse.
#[test]
fn an_allocation_on_a_device_that_cannot_grow_is_refused_and_publishes_nothing() {
    /// Writable, and pointedly not growable: `set_len` and `can_grow` are
    /// left at their defaults.
    struct NoGrowth(FileDevice);
    impl BlockRead for NoGrowth {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            self.0.read_at(offset, buf)
        }
        fn size_bytes(&self) -> u64 {
            BlockRead::size_bytes(&self.0)
        }
    }
    impl BlockDevice for NoGrowth {
        fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
            self.0.write_at(offset, buf)
        }
        fn flush(&self) -> fs_core::Result<()> {
            self.0.flush()
        }
        fn is_writable(&self) -> bool {
            true
        }
    }

    let path = tmp_path("no_growth");
    let pattern = vec![0x5Au8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);
    let before = std::fs::metadata(&*path).unwrap().len();

    let dev: Arc<dyn BlockDevice> = Arc::new(NoGrowth(FileDevice::open_rw(&*path).unwrap()));
    assert!(
        !dev.can_grow(),
        "the double reported that it can grow, so it is not the case under test"
    );

    let r = VmdkReader::open_rw_on_device(dev).unwrap();
    let virt = GRAIN_SIZE * SECTOR;
    r.write_at(virt + 100, &[0xC3u8; 200])
        .expect_err("a device that cannot grow accepted an allocating write");
    drop(r);

    assert_eq!(
        std::fs::metadata(&*path).unwrap().len(),
        before,
        "the refused allocation extended the file anyway"
    );
    assert_eq!(
        read_grain_sector_value(&path, GT_OFF_SECTOR as u32, 1),
        0,
        "the grain table names a grain the refused allocation never made"
    );
}

/// A VMDK EXPOSED AS A BLOCK DEVICE DOES NOT GROW THE DISK INSIDE IT.
///
/// The image file grows on every allocation; the guest disk does not. Its
/// length is the header's `capacity`, so changing it means rewriting the
/// header and the grain directory sized from it — not writing past the end.
/// `can_grow` would answer `false` by default, which is why it is asserted:
/// the default and the decision have to be the same answer on purpose.
#[test]
fn a_vmdk_does_not_offer_to_grow_the_disk_inside_it() {
    let path = tmp_path("no_virtual_growth");
    let pattern = vec![0x5Au8; (GRAIN_SIZE * SECTOR) as usize];
    build_grain0_only(&path, &pattern);

    let r = VmdkReader::open_rw(&*path).unwrap();
    assert!(
        !BlockDevice::can_grow(&r),
        "a VMDK offered to grow the guest disk"
    );
    let virtual_size = BlockRead::size_bytes(&r);
    assert!(
        BlockDevice::set_len(&r, virtual_size + GRAIN_SIZE * SECTOR).is_err(),
        "set_len on a VMDK reported success without the guest disk changing size"
    );
    assert_eq!(
        BlockRead::size_bytes(&r),
        virtual_size,
        "the guest disk's size moved"
    );
}
