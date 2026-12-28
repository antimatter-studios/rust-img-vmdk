//! Read-only recovery of a VMDK sparse extent.
//!
//! The header establishes the extent geometry. A valid standalone descriptor
//! establishes that unallocated grains are holes. Grain maps are compared
//! entry by entry. Either usable copy can recover a damaged entry, and
//! disagreements leave unknown guest bytes. Parent and sibling files are
//! outside the scope of this single-source API.

use std::collections::{BTreeMap, BTreeSet};

use fs_core::layers::{
    Candidate, CandidateKind, CandidateState, Capabilities, Damage, DamageKind, DamageReport,
    Encoding, Extent, ExtentWalk, Feature, Integrity, Parent, ParentClaim, SalvageAdapter,
    SalvageError, ScanReport, Severity, Sink, Tree, TreeNode, WalkEnd, WalkExtent,
};
use fs_core::BlockRead;
use serde::{Deserialize, Serialize};

use crate::descriptor::{explicitly_standalone, Descriptor};
use crate::grain::{self, Fault, GrainCache, GrainRecord};
use crate::header::{SparseHeader, FLAG_REDUNDANT_GRAIN_TABLE, GTE_ZEROED_GRAIN, HEADER_SIZE};
use crate::reader::{
    deflate_bound, descriptor_agrees_with_header, Extents, MAX_STREAM_OPTIMIZED_GRAIN_SECTORS,
    SECTOR_SIZE,
};

const ENTRY: u64 = 4;
const MAX_DIRECTORY_WORDS: u64 = 1 << 24;
const MAX_DESCRIPTOR_BYTES: u64 = 1 << 20;
const MARKER_BYTES: u64 = 12;
const ZLIB: &str = "zlib";

/// The metadata record found on the source.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "structure")]
pub enum VmdkDetail {
    Header,
    StreamFooter,
    Descriptor {
        header: u64,
    },
    DirectoryEntry {
        header: u64,
        table: u64,
    },
    GrainEntry {
        directory_entry: u64,
        guest_offset: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mapping {
    Zero,
    Stored(Extent),
    Compressed(Extent),
}

#[derive(Debug)]
struct Run {
    guest: Extent,
    mapping: Mapping,
}

#[derive(Debug)]
struct Record {
    candidate: Candidate<VmdkDetail>,
    walk: ExtentWalk,
}

#[derive(Debug, Default)]
struct Inspection {
    records: BTreeMap<u64, Record>,
    findings: Vec<Damage>,
    unreadable: Vec<Extent>,
    record_range: Option<Extent>,
    size: Option<u64>,
    grain: u64,
    runs: Vec<Run>,
}

impl Inspection {
    fn damage(&mut self, kind: DamageKind, location: Extent, structure: &str, detail: &str) {
        self.findings.push(Damage {
            kind,
            location,
            structure: structure.into(),
            severity: Severity::Error,
            detail: detail.into(),
        });
    }

    fn unreadable(&mut self, location: Extent, structure: &str) {
        self.unreadable.push(location);
        self.damage(
            DamageKind::Unreadable,
            location,
            structure,
            "source read failed",
        );
    }

    fn wants_record(&self, at: u64) -> bool {
        self.record_range
            .is_some_and(|range| at >= range.offset && at < range.end().unwrap())
    }

    fn record(&mut self, location: Extent, detail: VmdkDetail, failed: bool, walk: ExtentWalk) {
        self.records
            .entry(location.offset)
            .or_insert_with(|| Record {
                candidate: Candidate {
                    location,
                    kind: CandidateKind::Structure,
                    state: CandidateState::Live,
                    integrity: if failed {
                        Integrity::Failed
                    } else {
                        Integrity::Unchecked
                    },
                    name: None,
                    size: Some(walk.claimed),
                    detail,
                },
                walk,
            });
    }

    fn metadata(&mut self, location: Extent, detail: VmdkDetail, failed: bool) {
        if self.wants_record(location.offset) {
            self.record(
                location,
                detail,
                failed,
                ExtentWalk::contiguous(vec![location], location.length, WalkEnd::Complete),
            );
        }
    }

    fn map(&mut self, guest: Extent, mapping: Mapping) {
        let length = match mapping {
            Mapping::Stored(region) => region.length,
            _ => guest.length,
        };
        let guest = Extent::new(guest.offset, length);
        if let Some(last) = self
            .runs
            .last_mut()
            .filter(|last| last.guest.end() == Some(guest.offset))
        {
            match (&mut last.mapping, mapping) {
                (Mapping::Zero, Mapping::Zero) => {
                    last.guest.length += length;
                    return;
                }
                (Mapping::Stored(previous), Mapping::Stored(next))
                    if previous.end() == Some(next.offset) =>
                {
                    previous.length += length;
                    last.guest.length += length;
                    return;
                }
                _ => {}
            }
        }
        self.runs.push(Run { guest, mapping });
    }
}

/// Sector reads preserve entries on both sides of an unreadable sector.
/// A tail ending mid-word cannot supply that word.
#[derive(Default)]
struct Words {
    offset: u64,
    values: Vec<u32>,
    bad_pages: Vec<bool>,
}

impl Words {
    fn get(&self, index: u64) -> Option<(Extent, u32)> {
        let index = usize::try_from(index).ok()?;
        let value = *self.values.get(index)?;
        if self.bad_pages[index / (SECTOR_SIZE / ENTRY) as usize] {
            return None;
        }
        Some((
            Extent::new(self.offset + index as u64 * ENTRY, ENTRY),
            value,
        ))
    }
}

fn read_words(
    source: &dyn BlockRead,
    out: &mut Inspection,
    offset: u64,
    count: u64,
    structure: &str,
) -> Words {
    let readable = count.min(source.size_bytes().saturating_sub(offset) / ENTRY);
    if readable < count {
        out.damage(
            DamageKind::Broken,
            Extent::new(offset + readable * ENTRY, (count - readable) * ENTRY),
            structure,
            "map ends past the source",
        );
    }
    let mut words = Words {
        offset,
        ..Words::default()
    };
    let mut page = [0u8; SECTOR_SIZE as usize];
    for first in (0..readable).step_by((SECTOR_SIZE / ENTRY) as usize) {
        let at = offset + first * ENTRY;
        let length = (readable - first).min(SECTOR_SIZE / ENTRY) * ENTRY;
        let bytes = &mut page[..length as usize];
        let bad = source.read_at(at, bytes).is_err();
        words.bad_pages.push(bad);
        if bad {
            out.unreadable(Extent::new(at, length), structure);
            words
                .values
                .resize(words.values.len() + (length / ENTRY) as usize, 0);
        } else {
            words.values.extend(
                bytes
                    .chunks_exact(ENTRY as usize)
                    .map(|word| u32::from_le_bytes(word.try_into().unwrap())),
            );
        }
    }
    words
}

fn read_header(
    source: &dyn BlockRead,
    out: &mut Inspection,
    at: u64,
    footer: bool,
) -> Option<SparseHeader> {
    let location = Extent::new(at, SECTOR_SIZE);
    let (structure, detail) = if footer {
        ("stream footer", VmdkDetail::StreamFooter)
    } else {
        ("sparse header", VmdkDetail::Header)
    };
    if location.end().is_none_or(|end| end > source.size_bytes()) {
        out.damage(
            DamageKind::Missing,
            location,
            structure,
            "sector is outside the source",
        );
        return None;
    }
    let mut bytes = [0; HEADER_SIZE];
    if source.read_at(at, &mut bytes).is_err() {
        out.unreadable(location, structure);
        return None;
    }
    let parsed = SparseHeader::parse(&bytes).and_then(|header| {
        if footer && (!header.is_stream_optimized() || header.gd_offset == u64::MAX) {
            return Err(crate::Error::Corrupt(
                "not a stream footer with a directory",
            ));
        }
        if header.capacity == 0 || header.capacity.checked_mul(SECTOR_SIZE).is_none() {
            return Err(crate::Error::Corrupt("virtual size is zero or overflows"));
        }
        if header.is_stream_optimized() && header.grain_size > MAX_STREAM_OPTIMIZED_GRAIN_SECTORS {
            return Err(crate::Error::Corrupt(
                "compressed grain exceeds the supported grain size",
            ));
        }
        Ok(header)
    });
    match parsed {
        Ok(header) => {
            out.metadata(location, detail, false);
            Some(header)
        }
        Err(error) => {
            let kind = if matches!(error, crate::Error::NotVmdk) {
                DamageKind::Signature
            } else {
                DamageKind::Malformed
            };
            out.damage(kind, location, structure, &error.to_string());
            if !footer || kind != DamageKind::Signature {
                out.metadata(location, detail, true);
            }
            None
        }
    }
}

fn sector_region(sector: u64, length: u64) -> Option<Extent> {
    let offset = sector.checked_mul(SECTOR_SIZE)?;
    offset.checked_add(length)?;
    (sector != 0 && length != 0).then_some(Extent::new(offset, length))
}

fn descriptor(
    source: &dyn BlockRead,
    out: &mut Inspection,
    header: &SparseHeader,
    header_at: u64,
    metadata: &mut Extents,
) -> bool {
    let region = header
        .descriptor_size
        .checked_mul(SECTOR_SIZE)
        .and_then(|length| sector_region(header.descriptor_offset, length));
    let Some(region) = region else {
        out.damage(
            DamageKind::Missing,
            Extent::new(header_at, SECTOR_SIZE),
            "descriptor",
            "no usable location in the sparse header",
        );
        return false;
    };
    let end = region.end().unwrap();
    let overlaps = metadata.overlaps(region.offset, end);
    if overlaps || end > source.size_bytes() || region.length > MAX_DESCRIPTOR_BYTES {
        out.damage(
            DamageKind::Malformed,
            region,
            "descriptor",
            "descriptor overlaps metadata, exceeds the supported length or is outside the source",
        );
        return false;
    }
    metadata.insert(region.offset, end);
    let mut bytes = vec![0; region.length as usize];
    if source.read_at(region.offset, &mut bytes).is_err() {
        let mut readable = true;
        for (index, page) in bytes.chunks_mut(SECTOR_SIZE as usize).enumerate() {
            let at = region.offset + index as u64 * SECTOR_SIZE;
            if source.read_at(at, page).is_err() {
                out.unreadable(Extent::new(at, SECTOR_SIZE), "descriptor");
                readable = false;
            }
        }
        if !readable {
            return false;
        }
    }

    let parsed = std::str::from_utf8(&bytes)
        .map_err(|_| crate::Error::Corrupt("descriptor is not UTF-8"))
        .and_then(|text| {
            let descriptor = Descriptor::parse(text)?;
            descriptor_agrees_with_header(&descriptor, header)?;
            if !explicitly_standalone(text) {
                return Err(crate::Error::Corrupt(
                    "descriptor does not establish that the extent has no parent",
                ));
            }
            Ok(())
        });
    if let Err(error) = &parsed {
        out.damage(
            DamageKind::Malformed,
            region,
            "descriptor",
            &error.to_string(),
        );
    }
    out.metadata(
        region,
        VmdkDetail::Descriptor { header: header_at },
        parsed.is_err(),
    );
    parsed.is_ok()
}

fn directory(
    source: &dyn BlockRead,
    out: &mut Inspection,
    sector: u64,
    count: u64,
    header_at: u64,
    metadata: &mut Extents,
) -> Words {
    let length = (count * ENTRY).next_multiple_of(SECTOR_SIZE);
    let Some(region) = sector_region(sector, length) else {
        out.damage(
            DamageKind::Missing,
            Extent::new(header_at, SECTOR_SIZE),
            "grain directory",
            "no usable location for this directory copy",
        );
        return Words::default();
    };
    let end = region.end().unwrap();
    if metadata.overlaps(region.offset, end) {
        out.damage(
            DamageKind::Malformed,
            region,
            "grain directory",
            "directory overlaps other metadata",
        );
        return Words::default();
    }
    metadata.insert(region.offset, end);
    read_words(
        source,
        out,
        region.offset,
        count.min(MAX_DIRECTORY_WORDS),
        "grain directory",
    )
}

struct GrainLayout<'a> {
    source: &'a dyn BlockRead,
    metadata: &'a Extents,
    floor: u64,
    grain: u64,
    compressed: bool,
    zero_marker: bool,
}

impl GrainLayout<'_> {
    fn resolve(&self, value: u32, guest: Extent) -> Option<Mapping> {
        if value == 0 || (value == GTE_ZEROED_GRAIN && self.zero_marker) {
            return Some(Mapping::Zero);
        }
        let start = u64::from(value) * SECTOR_SIZE;
        let limit = self.source.size_bytes();
        if start < self.floor || start >= limit {
            return None;
        }
        if !self.compressed {
            let length = guest.length.min(limit - start);
            return (!self.metadata.overlaps(start, start + length))
                .then_some(Mapping::Stored(Extent::new(start, length)));
        }
        let payload = start + MARKER_BYTES;
        if payload > limit || self.metadata.overlaps(start, payload) {
            return None;
        }
        let mut marker = [0u8; MARKER_BYTES as usize];
        self.source.read_at(start, &mut marker).ok()?;
        let lba = u64::from_le_bytes(marker[..8].try_into().unwrap());
        let length = u64::from(u32::from_le_bytes(marker[8..].try_into().unwrap()));
        if lba != guest.offset / SECTOR_SIZE
            || length == 0
            || length > deflate_bound(self.grain)
            || length > limit - payload
            || self.metadata.overlaps(start, payload + length)
        {
            return None;
        }
        let stored = Extent::new(payload, length);
        let record = record(self.source, stored, self.grain, guest.length).ok()?;
        grain::read_once(self.source, &record, 0, &mut []).ok()?;
        Some(Mapping::Compressed(stored))
    }
}

/// The record at `stored`, if it can be a grain of `capacity` bytes holding
/// at least `minimum`.
fn record(
    source: &dyn BlockRead,
    stored: Extent,
    capacity: u64,
    minimum: u64,
) -> Result<GrainRecord, SalvageError> {
    if minimum > capacity
        || capacity > MAX_STREAM_OPTIMIZED_GRAIN_SECTORS * SECTOR_SIZE
        || stored.length == 0
        || stored.length > deflate_bound(capacity)
        || stored.end().is_none_or(|end| end > source.size_bytes())
    {
        return Err(SalvageError::Bounds);
    }
    Ok(GrainRecord {
        stored,
        capacity,
        minimum,
    })
}

fn grain_to_fs_error(fault: Fault) -> fs_core::Error {
    match fault {
        Fault::Device(error) => error,
        Fault::Zlib | Fault::Unfinished | Fault::Short | Fault::Changed => {
            fs_core::Error::Custom("invalid VMDK zlib grain".into())
        }
        Fault::Allocate => fs_core::Error::Custom("allocating a VMDK grain failed".into()),
    }
}

enum Table {
    Missing,
    Hole,
    Present { directory_entry: u64, words: Words },
}

#[derive(Clone, Copy)]
struct GrainEntry {
    record: Option<Extent>,
    value: u32,
    directory_entry: u64,
}

impl Table {
    fn grain(&self, index: u64) -> Option<GrainEntry> {
        match self {
            Self::Missing => None,
            Self::Hole => Some(GrainEntry {
                record: None,
                value: 0,
                directory_entry: 0,
            }),
            Self::Present {
                directory_entry,
                words,
            } => words.get(index).map(|(location, value)| GrainEntry {
                record: Some(location),
                value,
                directory_entry: *directory_entry,
            }),
        }
    }
}

fn read_table(
    source: &dyn BlockRead,
    out: &mut Inspection,
    reference: Option<(Extent, u32)>,
    table: u64,
    header_at: u64,
    count: u64,
    usable: &BTreeMap<u64, u64>,
) -> Table {
    let Some((entry, sector)) = reference else {
        return Table::Missing;
    };
    if sector == 0 {
        return Table::Hole;
    }
    let start = u64::from(sector) * SECTOR_SIZE;
    let valid = usable.get(&start) == Some(&table);
    out.metadata(
        entry,
        VmdkDetail::DirectoryEntry {
            header: header_at,
            table,
        },
        !valid,
    );
    if !valid {
        out.damage(
            DamageKind::Malformed,
            entry,
            "grain directory entry",
            "table pointer is out of range or aliases other metadata",
        );
        return Table::Missing;
    }
    Table::Present {
        directory_entry: entry.offset,
        words: read_words(source, out, start, count, "grain table"),
    }
}

fn recover_table(
    out: &mut Inspection,
    layout: &GrainLayout<'_>,
    first: u64,
    count: u64,
    copies: [Table; 2],
    standalone: bool,
) {
    let size = out.size.unwrap();
    if copies
        .iter()
        .all(|table| !matches!(table, Table::Present { .. }))
    {
        // A whole unallocated table is one claim.
        if standalone && copies.iter().any(|table| matches!(table, Table::Hole)) {
            let start = first * layout.grain;
            let end = (first + count).saturating_mul(layout.grain).min(size);
            out.map(Extent::new(start, end - start), Mapping::Zero);
        }
        return;
    }

    for index in 0..count {
        let start = (first + index) * layout.grain;
        let guest = Extent::new(start, layout.grain.min(size - start));
        let entries = copies.each_ref().map(|table| table.grain(index));
        let [primary, redundant] = entries.map(|entry| entry.map(|entry| entry.value));
        let physical = primary.and_then(|value| layout.resolve(value, guest));
        let backup = if primary == redundant {
            physical
        } else {
            redundant.and_then(|value| layout.resolve(value, guest))
        };
        let mappings = [physical, backup];
        // An explicit zero and an inherited grain are different claims if
        // the descriptor cannot establish a standalone extent.
        let disagrees = matches!(mappings, [Some(a), Some(b)] if a != b
            || (!standalone && (primary == Some(0)) != (redundant == Some(0))));
        let usable_mapping = |entry: Option<GrainEntry>, mapping: Option<Mapping>| {
            mapping.filter(|_| {
                !disagrees && (standalone || entry.is_some_and(|entry| entry.value != 0))
            })
        };
        if disagrees {
            let location = entries
                .iter()
                .flatten()
                .find_map(|entry| entry.record)
                .unwrap();
            out.damage(
                DamageKind::Mismatch,
                location,
                "grain table entry",
                "usable copies disagree about the guest grain",
            );
        }
        for (entry, mapping) in entries.into_iter().zip(mappings) {
            let Some(GrainEntry {
                record: Some(location),
                value,
                directory_entry,
            }) = entry
            else {
                continue;
            };
            if mapping.is_none() {
                out.damage(
                    DamageKind::Malformed,
                    location,
                    "grain table entry",
                    "grain pointer is outside data storage or names an invalid compressed record",
                );
            } else if matches!(mapping, Some(Mapping::Stored(stored)) if stored.length < guest.length)
            {
                out.damage(
                    DamageKind::Broken,
                    location,
                    "grain table entry",
                    "grain data ends past the source",
                );
            }
            if out.wants_record(location.offset) && (value != 0 || disagrees) {
                let known = usable_mapping(entry, mapping);
                out.record(
                    location,
                    VmdkDetail::GrainEntry {
                        directory_entry,
                        guest_offset: start,
                    },
                    disagrees || mapping.is_none(),
                    grain_walk(known, guest.length, layout.grain),
                );
            }
        }
        if let Some(mapping) = usable_mapping(entries[0], mappings[0])
            .or_else(|| usable_mapping(entries[1], mappings[1]))
        {
            out.map(guest, mapping);
        }
    }
}

fn grain_walk(mapping: Option<Mapping>, claimed: u64, grain: u64) -> ExtentWalk {
    match mapping {
        Some(Mapping::Stored(stored)) => {
            let end = if stored.length == claimed {
                WalkEnd::Complete
            } else {
                WalkEnd::OutOfRange
            };
            ExtentWalk::contiguous(vec![stored], claimed, end)
        }
        Some(Mapping::Zero) => ExtentWalk::contiguous(Vec::new(), claimed, WalkEnd::Complete),
        Some(Mapping::Compressed(stored)) => ExtentWalk {
            extents: vec![WalkExtent {
                offset: 0,
                source: stored,
                uninitialized: false,
                encoded: Some(Encoding {
                    length: claimed,
                    ..Encoding::whole(ZLIB, grain)
                }),
            }],
            claimed,
            end: WalkEnd::Complete,
        },
        None => ExtentWalk::contiguous(Vec::new(), claimed, WalkEnd::Broken),
    }
}

fn inspect(source: &dyn BlockRead, record_range: Option<Extent>) -> Inspection {
    let mut out = Inspection {
        record_range,
        ..Inspection::default()
    };
    let leading = read_header(source, &mut out, 0, false);
    let needs_footer = leading
        .as_ref()
        .is_some_and(|h| h.is_stream_optimized() && h.gd_offset == u64::MAX);
    let footer_at = source
        .size_bytes()
        .checked_sub(2 * SECTOR_SIZE)
        .filter(|at| *at >= SECTOR_SIZE);
    let footer = if leading.is_none() || needs_footer {
        footer_at.and_then(|at| read_header(source, &mut out, at, true))
    } else {
        None
    };
    let mut fixed = Extents::default();
    fixed.insert(0, SECTOR_SIZE);
    if let Some(at) = footer_at.filter(|_| footer.is_some()) {
        // Footer marker, footer header and end-of-stream marker.
        fixed.insert(at.saturating_sub(SECTOR_SIZE), source.size_bytes());
    }

    let (header, header_at, directory_header) = match (leading, footer) {
        (Some(mut front), Some(tail)) => {
            let at = footer_at.unwrap();
            if front.capacity == tail.capacity
                && front.grain_size == tail.grain_size
                && front.num_gtes_per_gt == tail.num_gtes_per_gt
                && front.flags == tail.flags
            {
                front.gd_offset = tail.gd_offset;
                front.rgd_offset = tail.rgd_offset;
                (front, 0, at)
            } else {
                out.damage(
                    DamageKind::Mismatch,
                    Extent::new(at, SECTOR_SIZE),
                    "stream footer",
                    "footer geometry disagrees with the leading header",
                );
                front.gd_offset = 0;
                (front, 0, 0)
            }
        }
        (Some(front), None) => (front, 0, 0),
        (None, Some(tail)) => {
            let at = footer_at.unwrap();
            (tail, at, at)
        }
        (None, None) => return out,
    };

    let size = header.capacity * SECTOR_SIZE;
    let grain = header.grain_size * SECTOR_SIZE;
    out.size = Some(size);
    out.grain = grain;
    let standalone = descriptor(source, &mut out, &header, header_at, &mut fixed);
    let grains = size.div_ceil(grain);
    let per_table = u64::from(header.num_gtes_per_gt);
    let count = grains.div_ceil(per_table);
    if count > MAX_DIRECTORY_WORDS {
        out.damage(
            DamageKind::Malformed,
            Extent::new(directory_header, SECTOR_SIZE),
            "grain directory",
            "only the supported prefix of this oversized directory can be scanned",
        );
    }
    let primary = directory(
        source,
        &mut out,
        header.gd_offset,
        count,
        directory_header,
        &mut fixed,
    );
    let redundant = if header.flags & FLAG_REDUNDANT_GRAIN_TABLE != 0 {
        directory(
            source,
            &mut out,
            header.rgd_offset,
            count,
            directory_header,
            &mut fixed,
        )
    } else {
        Words::default()
    };
    let scanned = primary.values.len().max(redundant.values.len()) as u64;

    // Collect table locations first, so every valid pointer excludes table
    // bytes even when the table is later in the directory. Two guest table
    // indices cannot independently claim the same physical table.
    let table_bytes = (per_table * ENTRY).next_multiple_of(SECTOR_SIZE);
    let mut usable = BTreeMap::new();
    let mut invalid = BTreeSet::new();
    for index in 0..scanned {
        for (_, sector) in [primary.get(index), redundant.get(index)]
            .into_iter()
            .flatten()
        {
            let Some(region) = sector_region(u64::from(sector), table_bytes) else {
                continue;
            };
            if region.offset >= source.size_bytes()
                || fixed.overlaps(region.offset, region.end().unwrap())
            {
                continue;
            }
            if usable
                .insert(region.offset, index)
                .is_some_and(|previous| previous != index)
            {
                invalid.insert(region.offset);
            }
        }
    }
    let mut previous = None;
    for &start in usable.keys() {
        if let Some(at) = previous.filter(|at| start - at < table_bytes) {
            invalid.extend([at, start]);
        }
        fixed.insert(start, start + table_bytes);
        previous = Some(start);
    }
    for at in invalid {
        usable.remove(&at);
    }

    let layout = GrainLayout {
        source,
        metadata: &fixed,
        grain,
        floor: header
            .over_head
            .saturating_mul(SECTOR_SIZE)
            .max(SECTOR_SIZE),
        compressed: header.is_stream_optimized(),
        zero_marker: header.uses_zeroed_grain_marker(),
    };
    for index in 0..scanned {
        let first = index * per_table;
        let count = per_table.min(grains - first);
        let copies = [primary.get(index), redundant.get(index)].map(|entry| {
            read_table(
                source,
                &mut out,
                entry,
                index,
                directory_header,
                count,
                &usable,
            )
        });
        recover_table(&mut out, &layout, first, count, copies, standalone);
    }
    out
}

/// Stateless adapter over a caller-supplied read view of a VMDK.
#[derive(Clone, Copy, Debug, Default)]
pub struct VmdkSalvage;

impl VmdkSalvage {
    /// Create a read-only salvage adapter.
    pub const fn new() -> Self {
        Self
    }

    /// Recover a virtual disk from the readable sparse map. Geometry comes
    /// from the leading header or a surviving stream-optimized footer.
    /// The source must remain unchanged while the disk is in use.
    pub fn virtual_disk<'a>(
        &self,
        source: &'a dyn BlockRead,
    ) -> Result<VirtualDisk<'a>, SalvageError> {
        let Inspection {
            size, grain, runs, ..
        } = inspect(source, None);
        let size = size.ok_or(SalvageError::NoGeometry)?;
        let mut unknown = Vec::new();
        let mut cursor = 0;
        for run in &runs {
            if run.guest.offset > cursor {
                unknown.push(Extent::new(cursor, run.guest.offset - cursor));
            }
            cursor = run.guest.end().unwrap();
        }
        if cursor < size {
            unknown.push(Extent::new(cursor, size - cursor));
        }
        Ok(VirtualDisk {
            source,
            size,
            grain,
            runs,
            unknown,
            inflated: Default::default(),
        })
    }
}

/// A read-only guest disk with unknown ranges where recovery could not
/// establish a mapping. Source errors while reading mapped data propagate.
pub struct VirtualDisk<'a> {
    source: &'a dyn BlockRead,
    size: u64,
    grain: u64,
    runs: Vec<Run>,
    unknown: Vec<Extent>,
    inflated: GrainCache<Extent>,
}

impl VirtualDisk<'_> {
    /// Sorted and merged byte ranges whose mapping could not be recovered.
    pub fn unknown(&self) -> &[Extent] {
        &self.unknown
    }
}

impl BlockRead for VirtualDisk<'_> {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, mut output: &mut [u8]) -> fs_core::Result<()> {
        let len = output.len() as u64;
        let end = offset
            .checked_add(len)
            .filter(|end| *end <= self.size)
            .ok_or(fs_core::Error::OutOfBounds {
                offset,
                len,
                size: self.size,
            })?;
        if output.is_empty() {
            return Ok(());
        }
        let first_unknown = self
            .unknown
            .partition_point(|range| range.end().unwrap() <= offset);
        if let Some(range) = self
            .unknown
            .get(first_unknown)
            .filter(|range| range.offset < end)
        {
            return Err(fs_core::Error::Custom(format!(
                "VMDK guest byte {} has an unknown mapping",
                range.offset.max(offset)
            )));
        }

        let first = self
            .runs
            .partition_point(|run| run.guest.end().unwrap() <= offset);
        let mut cursor = offset;
        for run in &self.runs[first..] {
            let count = (run.guest.end().unwrap().min(end) - cursor) as usize;
            let within = cursor - run.guest.offset;
            let (bytes, remaining) = output.split_at_mut(count);
            match run.mapping {
                Mapping::Zero => bytes.fill(0),
                Mapping::Stored(stored) => self.source.read_at(stored.offset + within, bytes)?,
                Mapping::Compressed(stored) => {
                    let served = self
                        .inflated
                        .serve(self.source, &stored, within, bytes)
                        .map_err(grain_to_fs_error)?;
                    if !served {
                        let record = record(self.source, stored, self.grain, run.guest.length)
                            .map_err(|error| match error {
                                SalvageError::Device(error) => error,
                                other => fs_core::Error::Custom(other.to_string()),
                            })?;
                        self.inflated
                            .load(self.source, stored, record, within, bytes)
                            .map_err(grain_to_fs_error)?;
                    }
                }
            }
            output = remaining;
            cursor += count as u64;
            if cursor == end {
                break;
            }
        }
        Ok(())
    }
}

impl SalvageAdapter for VmdkSalvage {
    type Detail = VmdkDetail;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            missing: vec![
                Feature::DeletedCandidates,
                Feature::DeletedExtents,
                Feature::ClusterSteps,
                Feature::GeometryHypotheses,
            ],
        }
    }

    fn find_candidates(
        &self,
        source: &dyn BlockRead,
        range: Extent,
        sink: &mut dyn Sink<Candidate<VmdkDetail>>,
    ) -> Result<ScanReport, SalvageError> {
        let end = range
            .end()
            .filter(|end| *end <= source.size_bytes())
            .ok_or(SalvageError::Bounds)?;
        if range.length == 0 {
            return Ok(ScanReport::default());
        }
        let inspection = inspect(source, Some(range));
        let mut report = ScanReport::default();
        for Record { candidate, .. } in inspection.records.into_values() {
            // Records have distinct starts, even when the two directories
            // refer to the same physical table for the same guest range.
            let next = candidate.location.offset + 1;
            report.candidates += 1;
            if sink.accept(candidate).is_break() {
                report.stopped_at = Some(next);
                break;
            }
        }
        report.unreadable = inspection
            .unreadable
            .into_iter()
            .filter_map(|span| {
                let start = span.offset.max(range.offset);
                let end = span
                    .end()
                    .unwrap()
                    .min(end)
                    .min(report.stopped_at.unwrap_or(end));
                (start < end).then(|| Extent::new(start, end - start))
            })
            .collect();
        report.unreadable.sort_unstable();
        report.unreadable.dedup();
        Ok(report)
    }

    fn walk_extents(
        &self,
        source: &dyn BlockRead,
        candidate: &Candidate<VmdkDetail>,
    ) -> Result<ExtentWalk, SalvageError> {
        if candidate.state == CandidateState::Deleted {
            return Err(SalvageError::Unsupported(Feature::DeletedExtents));
        }
        if candidate
            .location
            .end()
            .is_none_or(|end| end > source.size_bytes())
        {
            return Err(SalvageError::Bounds);
        }
        let mut inspection = inspect(source, Some(Extent::new(candidate.location.offset, 1)));
        if let Some(record) = inspection.records.remove(&candidate.location.offset) {
            if record.candidate == *candidate {
                return Ok(record.walk);
            }
        }
        Ok(ExtentWalk::contiguous(
            Vec::new(),
            candidate.size.unwrap_or(0),
            WalkEnd::Broken,
        ))
    }

    fn rebuild_tree(
        &self,
        _source: &dyn BlockRead,
        candidates: &[Candidate<VmdkDetail>],
    ) -> Result<Tree, SalvageError> {
        let present: BTreeSet<_> = candidates.iter().map(|c| self.candidate_id(c)).collect();
        let nodes = candidates
            .iter()
            .map(|candidate| {
                let parents = match candidate.detail {
                    VmdkDetail::Header | VmdkDetail::StreamFooter => {
                        vec![ParentClaim::live(Parent::Root)]
                    }
                    VmdkDetail::Descriptor { header }
                    | VmdkDetail::DirectoryEntry { header, .. } => parent_claim(&present, header),
                    VmdkDetail::GrainEntry {
                        directory_entry, ..
                    } => parent_claim(&present, directory_entry),
                };
                TreeNode {
                    candidate: self.candidate_id(candidate),
                    parents,
                }
            })
            .collect();
        Ok(Tree { nodes })
    }

    fn report_damage(
        &self,
        source: &dyn BlockRead,
        sink: &mut dyn Sink<Damage>,
    ) -> Result<DamageReport, SalvageError> {
        let mut report = DamageReport::default();
        for finding in inspect(source, None).findings {
            report.reported += 1;
            if sink.accept(finding).is_break() {
                report.stopped = true;
                break;
            }
        }
        Ok(report)
    }

    fn read_extent(
        &self,
        source: &dyn BlockRead,
        extent: Extent,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        if extent.end().is_none_or(|end| end > source.size_bytes()) || offset > extent.length {
            return Err(SalvageError::Bounds);
        }
        let count = (extent.length - offset).min(output.len() as u64) as usize;
        if count != 0 {
            source
                .read_at(extent.offset + offset, &mut output[..count])
                .map_err(SalvageError::Device)?;
        }
        Ok(count)
    }

    fn read_encoded(
        &self,
        source: &dyn BlockRead,
        stored: Extent,
        encoding: &Encoding,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        if encoding.codec != ZLIB {
            return Err(SalvageError::Unsupported(Feature::EncodedExtents));
        }
        let end = encoding
            .offset
            .checked_add(encoding.length)
            .filter(|end| *end <= encoding.decoded)
            .ok_or(SalvageError::Bounds)?;
        if offset > encoding.length || stored.end().is_none_or(|end| end > source.size_bytes()) {
            return Err(SalvageError::Bounds);
        }
        let count = (encoding.length - offset).min(output.len() as u64) as usize;
        if count != 0 {
            let record = record(source, stored, encoding.decoded, end)?;
            grain::read_once(
                source,
                &record,
                encoding.offset + offset,
                &mut output[..count],
            )
            .map_err(|fault| SalvageError::Device(grain_to_fs_error(fault)))?;
        }
        Ok(count)
    }
}

fn parent_claim(present: &BTreeSet<u64>, id: u64) -> Vec<ParentClaim> {
    if present.contains(&id) {
        vec![ParentClaim::live(Parent::Candidate(id))]
    } else {
        Vec::new()
    }
}
