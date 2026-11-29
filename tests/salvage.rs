use std::sync::Arc;

use fs_core::layers::conformance::salvage::{self, Damaged, Driver, Evidence};
use fs_core::layers::{DamageKind, Extent, SalvageAdapter, SalvageError};
use fs_core::BlockRead;
use img_vmdk::header::offsets;
use img_vmdk::salvage::VmdkSalvage;
use img_vmdk::VmdkReader;

const SECTOR: usize = 512;
const GRAIN: usize = 2 * SECTOR;
const ENTRIES: usize = 256;
const GRAINS: usize = 260;
const GD: usize = 2 * SECTOR;
const RGD: usize = 3 * SECTOR;
const GT: usize = 4 * SECTOR;
const RGT: usize = 8 * SECTOR;

#[derive(Default)]
struct Image {
    bytes: Vec<u8>,
    unreadable: Vec<Extent>,
}

impl From<Vec<u8>> for Image {
    fn from(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            unreadable: Vec::new(),
        }
    }
}

impl BlockRead for Image {
    fn size_bytes(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let len = output.len() as u64;
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.size_bytes())
            .ok_or(fs_core::Error::OutOfBounds {
                offset,
                len,
                size: self.size_bytes(),
            })?;
        if self
            .unreadable
            .iter()
            .any(|region| offset < region.end().unwrap() && region.offset < end)
        {
            return Err(fs_core::Error::Custom("unreadable fixture sector".into()));
        }
        output.copy_from_slice(&self.bytes[offset as usize..end as usize]);
        Ok(())
    }
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn fixture() -> Vec<u8> {
    let mut image = vec![0; 20 * SECTOR];
    put32(&mut image, offsets::MAGIC, img_vmdk::MAGIC);
    put32(&mut image, offsets::VERSION, 1);
    put32(&mut image, offsets::FLAGS, 0x7);
    put64(&mut image, offsets::CAPACITY, 2 * GRAINS as u64);
    put64(&mut image, offsets::GRAIN_SIZE, 2);
    put64(&mut image, offsets::DESCRIPTOR_OFFSET, 1);
    put64(&mut image, offsets::DESCRIPTOR_SIZE, 1);
    put32(&mut image, offsets::NUM_GTES_PER_GT, ENTRIES as u32);
    put64(&mut image, offsets::RGD_OFFSET, 3);
    put64(&mut image, offsets::GD_OFFSET, 2);
    put64(&mut image, offsets::OVER_HEAD, 12);

    let descriptor = b"version=1\nCID=12345678\nparentCID=ffffffff\ncreateType=\"monolithicSparse\"\nRW 520 SPARSE \"disk.vmdk\"\n";
    image[SECTOR..SECTOR + descriptor.len()].copy_from_slice(descriptor);
    for (directory, table) in [(GD, 4), (RGD, 8)] {
        put32(&mut image, directory, table);
        put32(&mut image, directory + 4, table + 2);
    }
    for table in [GT, RGT] {
        put32(&mut image, table, 12);
        put32(&mut image, table + 128 * 4, 14);
        put32(&mut image, table + ENTRIES * 4, 16);
        put32(&mut image, table + ENTRIES * 4 + 4, 1);
    }
    for (sector, byte) in [(12, 0x12), (14, 0x34), (16, 0x56), (18, 0x78)] {
        image[sector * SECTOR..sector * SECTOR + GRAIN].fill(byte);
    }
    image
}

fn guest_range(index: usize, grains: usize) -> Extent {
    Extent::new((index * GRAIN) as u64, (grains * GRAIN) as u64)
}

fn guest_bytes() -> Vec<u8> {
    let mut guest = vec![0; GRAINS * GRAIN];
    for (index, byte) in [(0, 0x12), (128, 0x34), (256, 0x56)] {
        guest[index * GRAIN..(index + 1) * GRAIN].fill(byte);
    }
    guest
}

struct Vmdk;

impl Driver for Vmdk {
    type Adapter = VmdkSalvage;
    type StrictError = String;

    fn salvage(&self, _: &dyn BlockRead) -> VmdkSalvage {
        VmdkSalvage::new()
    }

    fn strict(&self, source: &dyn BlockRead) -> Result<(), String> {
        // The strict reader needs an owned source. Preserve read faults
        // as well as bytes when taking the snapshot for it.
        let mut image = Image::from(vec![0; source.size_bytes() as usize]);
        for (index, page) in image.bytes.chunks_mut(SECTOR).enumerate() {
            let at = (index * SECTOR) as u64;
            if source.read_at(at, page).is_err() {
                image.unreadable.push(Extent::new(at, page.len() as u64));
            }
        }
        let reader =
            VmdkReader::open_on_device(Arc::new(image)).map_err(|error| error.to_string())?;
        let mut guest = vec![0; reader.virtual_size() as usize];
        reader
            .read_at(0, &mut guest)
            .map_err(|error| error.to_string())
    }

    fn healthy(&self) -> Vec<u8> {
        fixture()
    }

    fn damaged(&self) -> Vec<Damaged> {
        let mut descriptor = fixture();
        descriptor[SECTOR] = 0xff;
        let mut pointer = fixture();
        put32(&mut pointer, GT, u32::MAX);
        let mut lost_header = fixture();
        lost_header[0] ^= 1;
        vec![
            Damaged::new("invalid descriptor", descriptor, Evidence::FailedCandidate),
            Damaged::new("invalid grain pointer", pointer, Evidence::BrokenWalk),
            Damaged::new(
                "lost sparse header",
                lost_header,
                Evidence::Damage(DamageKind::Signature),
            ),
            Damaged::new(
                "primary directory read error",
                fixture(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(GD as u64, SECTOR as u64)),
            Damaged::new(
                "primary table sector read error",
                fixture(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(GT as u64, SECTOR as u64)),
        ]
    }
}

#[test]
fn damaged_vmdk_images_conform() {
    salvage::run(&Vmdk).assert_conforms();
}

fn read_whole(source: &dyn BlockRead) {
    let disk = VmdkSalvage::new().virtual_disk(source).unwrap();
    assert!(disk.unknown().is_empty());
    let mut guest = vec![0xa5; disk.size_bytes() as usize];
    disk.read_at(0, &mut guest).unwrap();
    assert_eq!(guest, guest_bytes());
}

#[test]
fn either_directory_and_either_table_can_recover_the_other() {
    for at in [GD, RGD, GT, RGT] {
        let mut image = Image::from(fixture());
        image.unreadable.push(Extent::new(at as u64, SECTOR as u64));
        read_whole(&image);
    }
    let mut image = fixture();
    put64(&mut image, offsets::GD_OFFSET, u64::MAX);
    read_whole(&Image::from(image));
}

#[test]
fn bad_entries_and_disagreements_leave_holes_in_the_map() {
    let mut image = fixture();
    // Both copies name a sector outside data for grain 0. Both have
    // plausible allocated sectors for grain 128, but they disagree.
    put32(&mut image, GT, 3);
    put32(&mut image, RGT, u32::MAX);
    put32(&mut image, RGT + 128 * 4, 18);
    let image = Image::from(image);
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
    let mut image = Image::from(fixture());
    for at in [GT, RGT] {
        image.unreadable.push(Extent::new(at as u64, SECTOR as u64));
    }
    let disk = VmdkSalvage::new().virtual_disk(&image).unwrap();
    assert_eq!(disk.unknown(), [guest_range(0, 128)]);
    let mut data = [0; GRAIN];
    disk.read_at(guest_range(128, 1).offset, &mut data).unwrap();
    assert_eq!(data, [0x34; GRAIN]);
}

#[test]
fn descriptor_damage_preserves_allocations_and_explicit_zeroes() {
    let mut image = fixture();
    image[SECTOR..2 * SECTOR].fill(0);
    let image = Image::from(image);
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
    let mut image = fixture();
    image.truncate(16 * SECTOR + 19);
    let image = Image::from(image);
    let disk = VmdkSalvage::new().virtual_disk(&image).unwrap();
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
    let image = Image::from(vec![0; 8 * SECTOR]);
    assert!(matches!(
        VmdkSalvage::new().virtual_disk(&image),
        Err(SalvageError::NoGeometry)
    ));
}
