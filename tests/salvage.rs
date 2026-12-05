use std::path::Path;
use std::sync::Arc;

use fs_core::layers::conformance::salvage::{self, DamagedSource, Evidence, Overlay, SourceDriver};
use fs_core::layers::{DamageKind, Extent, SalvageAdapter, SalvageError};
use fs_core::{BlockRead, FileDevice};
use img_vmdk::header::offsets;
use img_vmdk::salvage::VmdkSalvage;
use img_vmdk::VmdkReader;

use crate::common;
use common::{TempPath, WriteAt};

const SECTOR: usize = 512;
const GRAIN: usize = 2 * SECTOR;
const ENTRIES: usize = 256;
const GRAINS: usize = 260;
const GD: usize = 2 * SECTOR;
const RGD: usize = 3 * SECTOR;
const GT: usize = 4 * SECTOR;
const RGT: usize = 8 * SECTOR;
const IMAGE_LEN: u64 = 20 * SECTOR as u64;

/// A source whose reads fail wherever they touch one of `regions`, as on
/// failing media. It forwards to a device over the image file and holds
/// none of the image's bytes.
struct Unreadable {
    base: Arc<dyn BlockRead>,
    regions: Vec<Extent>,
}

impl Unreadable {
    fn over(base: Arc<dyn BlockRead>, regions: impl IntoIterator<Item = usize>) -> Self {
        Self {
            base,
            regions: regions
                .into_iter()
                .map(|at| Extent::new(at as u64, SECTOR as u64))
                .collect(),
        }
    }
}

impl BlockRead for Unreadable {
    fn size_bytes(&self) -> u64 {
        self.base.size_bytes()
    }

    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let end = offset.saturating_add(output.len() as u64);
        if self
            .regions
            .iter()
            .any(|region| offset < region.end().unwrap() && region.offset < end)
        {
            return Err(fs_core::Error::Custom("unreadable fixture sector".into()));
        }
        self.base.read_at(offset, output)
    }
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

/// The healthy image, written to a file a structure at a time: the header
/// sector, the descriptor, both directories, both tables and four grains.
fn fixture() -> TempPath {
    let path = TempPath::new("salvage_fixture");
    let mut file = std::fs::File::create(&path).unwrap();
    file.set_len(IMAGE_LEN).unwrap();

    let mut header = [0; SECTOR];
    put32(&mut header, offsets::MAGIC, img_vmdk::MAGIC);
    put32(&mut header, offsets::VERSION, 1);
    put32(&mut header, offsets::FLAGS, 0x7);
    put64(&mut header, offsets::CAPACITY, 2 * GRAINS as u64);
    put64(&mut header, offsets::GRAIN_SIZE, 2);
    put64(&mut header, offsets::DESCRIPTOR_OFFSET, 1);
    put64(&mut header, offsets::DESCRIPTOR_SIZE, 1);
    put32(&mut header, offsets::NUM_GTES_PER_GT, ENTRIES as u32);
    put64(&mut header, offsets::RGD_OFFSET, 3);
    put64(&mut header, offsets::GD_OFFSET, 2);
    put64(&mut header, offsets::OVER_HEAD, 12);
    file.write_all_at(&header, 0).unwrap();

    let descriptor = b"version=1\nCID=12345678\nparentCID=ffffffff\ncreateType=\"monolithicSparse\"\nRW 520 SPARSE \"disk.vmdk\"\n";
    file.write_all_at(descriptor, SECTOR as u64).unwrap();
    for (directory, table) in [(GD, 4), (RGD, 8)] {
        let mut entries = [0; 8];
        put32(&mut entries, 0, table);
        put32(&mut entries, 4, table + 2);
        file.write_all_at(&entries, directory as u64).unwrap();
    }
    for table in [GT, RGT] {
        for (entry, sector) in [(0, 12), (128, 14), (ENTRIES, 16), (ENTRIES + 1, 1)] {
            file.write_all_at(&u32::to_le_bytes(sector), (table + entry * 4) as u64)
                .unwrap();
        }
    }
    for (sector, byte) in [(12, 0x12), (14, 0x34), (16, 0x56), (18, 0x78)] {
        file.write_all_at(&[byte; GRAIN], (sector * SECTOR) as u64)
            .unwrap();
    }
    path
}

/// The image at `path`, as a read-only device.
fn open(path: &Path) -> Arc<dyn BlockRead> {
    Arc::new(FileDevice::open(path).unwrap())
}

fn guest_range(index: usize, grains: usize) -> Extent {
    Extent::new((index * GRAIN) as u64, (grains * GRAIN) as u64)
}

/// The byte every byte of guest grain `index` holds.
fn guest_byte(index: usize) -> u8 {
    match index {
        0 => 0x12,
        128 => 0x34,
        256 => 0x56,
        _ => 0,
    }
}

/// Read every grain of `disk` and check it against [`guest_byte`], a grain
/// at a time.
fn read_whole_guest(disk: &dyn BlockRead) -> fs_core::Result<()> {
    assert_eq!(disk.size_bytes(), (GRAINS * GRAIN) as u64);
    let mut grain = [0xa5; GRAIN];
    for index in 0..GRAINS {
        grain.fill(0xa5);
        disk.read_at((index * GRAIN) as u64, &mut grain)?;
        assert_eq!(grain, [guest_byte(index); GRAIN], "guest grain {index}");
    }
    Ok(())
}

struct Vmdk {
    image: TempPath,
}

impl SourceDriver for Vmdk {
    type Adapter = VmdkSalvage;
    type StrictError = String;

    fn salvage(&self, _: &dyn BlockRead) -> VmdkSalvage {
        VmdkSalvage::new()
    }

    fn strict(&self, source: Arc<dyn BlockRead>) -> Result<(), String> {
        // The source is the kit's own view, read faults included, so the
        // strict reader mounts it as it is: no copy of the image.
        let reader = VmdkReader::open_on_device(source).map_err(|error| error.to_string())?;
        // The whole virtual disk, a grain at a time.
        let mut grain = [0; GRAIN];
        let mut at = 0;
        while at < reader.virtual_size() {
            let len = GRAIN.min((reader.virtual_size() - at) as usize);
            reader
                .read_at(at, &mut grain[..len])
                .map_err(|error| error.to_string())?;
            at += len as u64;
        }
        Ok(())
    }

    fn healthy(&self) -> Arc<dyn BlockRead> {
        open(&self.image)
    }

    fn damaged(&self, healthy: &Arc<dyn BlockRead>) -> Vec<DamagedSource> {
        let overlay = |offset: usize, bytes: &[u8]| -> Arc<dyn BlockRead> {
            Arc::new(Overlay::new(healthy.clone()).patch(offset as u64, bytes))
        };
        let magic = img_vmdk::MAGIC.to_le_bytes();
        vec![
            DamagedSource::new(
                "invalid descriptor",
                overlay(SECTOR, &[0xff]),
                Evidence::FailedCandidate,
            ),
            DamagedSource::new(
                "invalid grain pointer",
                overlay(GT, &u32::MAX.to_le_bytes()),
                Evidence::BrokenWalk,
            ),
            DamagedSource::new(
                "lost sparse header",
                overlay(0, &[magic[0] ^ 1]),
                Evidence::Damage(DamageKind::Signature),
            ),
            DamagedSource::new(
                "primary directory read error",
                healthy.clone(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(GD as u64, SECTOR as u64)),
            DamagedSource::new(
                "primary table sector read error",
                healthy.clone(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(GT as u64, SECTOR as u64)),
        ]
    }
}

#[test]
fn damaged_vmdk_images_conform() {
    salvage::run_sources(&Vmdk { image: fixture() }).assert_conforms();
}

fn read_whole(source: &dyn BlockRead) {
    let disk = VmdkSalvage::new().virtual_disk(source).unwrap();
    assert!(disk.unknown().is_empty());
    read_whole_guest(&disk).unwrap();
}

#[test]
fn either_directory_and_either_table_can_recover_the_other() {
    let image = fixture();
    for at in [GD, RGD, GT, RGT] {
        read_whole(&Unreadable::over(open(&image), [at]));
    }
    read_whole(
        &Overlay::new(open(&image)).patch(offsets::GD_OFFSET as u64, u64::MAX.to_le_bytes()),
    );
}

#[test]
fn bad_entries_and_disagreements_leave_holes_in_the_map() {
    let fixture = fixture();
    // Both copies name a sector outside data for grain 0. Both have
    // plausible allocated sectors for grain 128, but they disagree.
    let image = Overlay::new(open(&fixture))
        .patch(GT as u64, 3u32.to_le_bytes())
        .patch(RGT as u64, u32::MAX.to_le_bytes())
        .patch((RGT + 128 * 4) as u64, 18u32.to_le_bytes());
    let adapter = VmdkSalvage::new();
    let disk = adapter.virtual_disk(&image).unwrap();
    assert_eq!(disk.unknown(), [guest_range(0, 1), guest_range(128, 1)]);
    let mut cross = [0xa5; 2];
    assert!(disk.read_at((128 * GRAIN - 1) as u64, &mut cross).is_err());
    assert_eq!(cross, [0xa5; 2]);
    disk.read_at(guest_range(256, 1).offset, &mut cross)
        .unwrap();
    assert_eq!(cross, [0x56; 2]);

    let mut findings = Vec::new();
    adapter.report_damage(&image, &mut findings).unwrap();
    assert!(findings
        .iter()
        .any(|item| item.kind == DamageKind::Mismatch));
}

#[test]
fn both_lost_table_sectors_leave_only_their_guest_grains_unknown() {
    let fixture = fixture();
    let image = Unreadable::over(open(&fixture), [GT, RGT]);
    let disk = VmdkSalvage::new().virtual_disk(&image).unwrap();
    assert_eq!(disk.unknown(), [guest_range(0, 128)]);
    let mut data = [0; GRAIN];
    disk.read_at(guest_range(128, 1).offset, &mut data).unwrap();
    assert_eq!(data, [0x34; GRAIN]);
}

#[test]
fn descriptor_damage_preserves_allocations_and_explicit_zeroes() {
    let fixture = fixture();
    let image = Overlay::new(open(&fixture)).patch(SECTOR as u64, [0; SECTOR]);
    let disk = VmdkSalvage::new().virtual_disk(&image).unwrap();
    assert_eq!(
        disk.unknown(),
        [
            guest_range(1, 127),
            guest_range(129, 127),
            guest_range(258, 2)
        ]
    );
    let mut data = [0xa5; GRAIN];
    disk.read_at(guest_range(256, 1).offset, &mut data).unwrap();
    assert_eq!(data, [0x56; GRAIN]);
    disk.read_at(guest_range(257, 1).offset, &mut data).unwrap();
    assert_eq!(data, [0; GRAIN]);
}

#[test]
fn the_readable_prefix_of_a_truncated_grain_survives() {
    let fixture = fixture();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&fixture)
        .unwrap()
        .set_len((16 * SECTOR + 19) as u64)
        .unwrap();
    let image = open(&fixture);
    let disk = VmdkSalvage::new().virtual_disk(image.as_ref()).unwrap();
    assert_eq!(
        disk.unknown(),
        [Extent::new((256 * GRAIN + 19) as u64, (GRAIN - 19) as u64)]
    );
    let mut data = [0; 19];
    disk.read_at(guest_range(256, 1).offset, &mut data).unwrap();
    assert_eq!(data, [0x56; 19]);
}

#[test]
fn no_usable_header_means_no_geometry() {
    // Four KiB of zeros, on disk like every other image here.
    let zeros = TempPath::new("salvage_zeros");
    std::fs::File::create(&zeros)
        .unwrap()
        .set_len((8 * SECTOR) as u64)
        .unwrap();
    let image = open(&zeros);
    assert!(matches!(
        VmdkSalvage::new().virtual_disk(image.as_ref()),
        Err(SalvageError::NoGeometry)
    ));
}
