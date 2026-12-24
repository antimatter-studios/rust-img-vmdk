//! Reading a large compressed grain costs a bounded amount of memory,
//! whatever the grain's size, and a reader gives back what it allocated.
//!
//! The counting allocator below sees every allocation in this binary, from
//! every test running at the time. `HELD` and `PEAK` count them all, which
//! a bound of megabytes tolerates. The tests that ask for an exact balance
//! read `HELD_HERE`, which counts only the thread that asks.

use fs_core::layers::{Encoding, Extent, SalvageAdapter};
use fs_core::{BlockRead, FileDevice};
use img_vmdk::salvage::VmdkSalvage;
use img_vmdk::VmdkReader;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Bytes this thread has allocated and not freed. Const-initialised and
    /// without a destructor, so counting never allocates.
    static HELD_HERE: Cell<isize> = const { Cell::new(0) };
}

fn add(bytes: usize) {
    HELD_HERE.with(|h| h.set(h.get() + bytes as isize));
    let held = HELD.fetch_add(bytes, Ordering::SeqCst) + bytes;
    PEAK.fetch_max(held, Ordering::SeqCst);
}

// SAFETY: every call is the system allocator's, with a count beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
        HELD_HERE.with(|h| h.set(h.get() - layout.size() as isize));
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The device under a reader, remembering the longest read it was asked
/// for.
struct Longest {
    inner: FileDevice,
    longest: AtomicUsize,
}

impl BlockRead for Longest {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.longest.fetch_max(buf.len(), Ordering::SeqCst);
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

const MIB: usize = 1 << 20;
/// The one grain of the image: the whole disk.
const GRAIN: u64 = 64 * MIB as u64;
/// The most any of the reads may hold. The record and the grain, each some
/// 64 MiB, were both held before.
const BOUND: usize = 2 * MIB;
/// The sector the grain's marker is at.
const MARKER_SECTOR: u64 = 8;
const PAYLOAD: u64 = MARKER_SECTOR * 512 + 12;

/// The byte the disk holds at `at`: varied enough that the record is about
/// as long as the grain.
fn byte(at: u64) -> u8 {
    let mut mixed = at.wrapping_add(0x9E37_79B9_7F4A_7C15);
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (mixed >> 56) as u8
}

/// Write a stream-optimized image of one compressed grain, a chunk at a
/// time, and return its record's place.
fn write_image(path: &Path) -> Extent {
    let sectors = GRAIN / 512;
    let mut header = [0u8; 512];
    header[0..4].copy_from_slice(&0x564D_444Bu32.to_le_bytes());
    header[4..8].copy_from_slice(&3u32.to_le_bytes()); // version
    header[8..12].copy_from_slice(&0x0003_0001u32.to_le_bytes()); // flags
    header[12..20].copy_from_slice(&sectors.to_le_bytes()); // capacity
    header[20..28].copy_from_slice(&sectors.to_le_bytes()); // grain size
    header[28..36].copy_from_slice(&1u64.to_le_bytes()); // descriptor
    header[36..44].copy_from_slice(&1u64.to_le_bytes());
    header[44..48].copy_from_slice(&512u32.to_le_bytes()); // entries a table
    header[56..64].copy_from_slice(&2u64.to_le_bytes()); // grain directory
    header[64..72].copy_from_slice(&MARKER_SECTOR.to_le_bytes()); // overhead
    header[73..77].copy_from_slice(b"\n \r\n");
    header[77..79].copy_from_slice(&1u16.to_le_bytes()); // DEFLATE
    let descriptor = format!(
        "# Disk DescriptorFile\nversion=1\nCID=fffffffe\nparentCID=ffffffff\n\
         createType=\"streamOptimized\"\n\nRW {sectors} SPARSE \"one.vmdk\"\n"
    );

    let mut file = File::create(path).expect("create the image");
    let mut put = |at: u64, bytes: &[u8]| {
        file.seek(SeekFrom::Start(at)).expect("seek");
        file.write_all(bytes).expect("write");
    };
    put(0, &header);
    put(512, descriptor.as_bytes());
    put(2 * 512, &3u32.to_le_bytes()); // directory: one table, at sector 3
    put(3 * 512, &(MARKER_SECTOR as u32).to_le_bytes()); // table: grain 0
    put(PAYLOAD, &[]);

    let mut deflate = flate2::write::ZlibEncoder::new(&mut file, flate2::Compression::fast());
    let mut chunk = vec![0u8; MIB];
    for start in (0..GRAIN).step_by(MIB) {
        for (i, b) in chunk.iter_mut().enumerate() {
            *b = byte(start + i as u64);
        }
        deflate.write_all(&chunk).expect("compress the grain");
    }
    deflate.finish().expect("finish the stream");
    let end = file.stream_position().expect("the record's end");
    let length = end - PAYLOAD;
    file.seek(SeekFrom::Start(MARKER_SECTOR * 512 + 8))
        .expect("seek");
    file.write_all(&(length as u32).to_le_bytes())
        .expect("write the length");
    file.set_len(end.next_multiple_of(512)).expect("pad");
    Extent::new(PAYLOAD, length)
}

/// A file removed when the test ends, passing or not.
struct Removed(PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Flip a bit of the byte at `at` of the file at `path`.
fn flip(path: &Path, at: u64) {
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .expect("open the image");
    let mut byte = [0u8];
    file.seek(SeekFrom::Start(at)).expect("seek");
    file.read_exact(&mut byte).expect("read");
    file.seek(SeekFrom::Start(at)).expect("seek");
    file.write_all(&[byte[0] ^ 1]).expect("write");
}

/// Run `work`, holding no more than [`BOUND`] while it does.
fn bounded<T>(what: &str, work: impl FnOnce() -> T) -> T {
    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let out = work();
    let peak = PEAK.load(Ordering::SeqCst) - before;
    assert!(peak <= BOUND, "{what} held {peak} bytes");
    out
}

fn open(path: &Path) -> Arc<Longest> {
    Arc::new(Longest {
        inner: FileDevice::open(path).expect("open the image"),
        longest: AtomicUsize::new(0),
    })
}

#[test]
fn a_large_grain_is_read_and_salvaged_in_bounded_memory() {
    let name = format!("vmdk_bounded_grain_{}.vmdk", std::process::id());
    let image = Removed(std::env::temp_dir().join(name));
    let path = &image.0;
    let stored = write_image(path);
    assert!(stored.length > GRAIN / 2, "fixture: a long record");
    // Pieces at the start, in the middle, going back, and at the very end.
    let pieces = [0, GRAIN / 2 + 100, GRAIN / 2 + 612, 70_000, GRAIN - 512];
    let wanted = |from: u64| (from..from + 512).map(byte).collect::<Vec<_>>();

    let device = open(path);
    let reader = VmdkReader::open_on_device(device.clone()).expect("a sound image");
    for from in pieces {
        let mut piece = [0u8; 512];
        bounded("a positioned read", || reader.read_at(from, &mut piece)).expect("read");
        assert!(piece[..] == wanted(from), "the reader at {from}");
    }

    let source = open(path);
    let salvage = VmdkSalvage::new();
    let disk = bounded("the salvage walk", || salvage.virtual_disk(&*source)).expect("geometry");
    assert!(disk.unknown().is_empty(), "{:?}", disk.unknown());
    for from in pieces {
        let mut piece = [0u8; 512];
        bounded("a recovered read", || disk.read_at(from, &mut piece)).expect("read");
        assert!(piece[..] == wanted(from), "the recovered disk at {from}");
    }
    let encoding = Encoding {
        offset: GRAIN - 1024,
        length: 1024,
        ..Encoding::whole("zlib", GRAIN)
    };
    let mut piece = [0u8; 512];
    let count = bounded("an encoded read", || {
        salvage.read_encoded(&*source, stored, &encoding, 512, &mut piece)
    })
    .expect("read");
    assert_eq!(count, 512);
    assert!(piece[..] == wanted(GRAIN - 512));
    for device in [&device, &source] {
        let longest = device.longest.load(Ordering::SeqCst);
        assert!(longest <= 64 * 1024, "one read of {longest} bytes");
    }

    // Damage in the stream's closing checksum, far past the bytes asked
    // for, refuses the grain every way it is read.
    flip(path, stored.offset + stored.length - 1);
    let reader = VmdkReader::open_on_device(open(path)).expect("the metadata is sound");
    let mut piece = [0xAAu8; 512];
    let err = bounded("a refused read", || reader.read_at(0, &mut piece))
        .expect_err("a damaged grain")
        .to_string();
    assert!(err.contains("not a valid zlib stream"), "{err}");
    let source = open(path);
    let disk = bounded("a refusing walk", || salvage.virtual_disk(&*source)).expect("geometry");
    assert_eq!(disk.unknown(), [Extent::new(0, GRAIN)]);
    assert!(disk.read_at(0, &mut piece).is_err());
    bounded("a refused encoded read", || {
        salvage.read_encoded(&*source, stored, &encoding, 0, &mut piece)
    })
    .expect_err("a damaged grain");
}

/// How many more bytes this thread holds after `work` than before it.
fn left_behind(work: impl FnOnce()) -> isize {
    let before = HELD_HERE.with(Cell::get);
    work();
    HELD_HERE.with(Cell::get) - before
}

/// The nightly fuzz job's LeakSanitizer finding (#205), on the stable
/// toolchain: the inputs are the committed seeds it stopped on.
#[test]
fn opening_and_dropping_an_image_releases_everything() {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/image");
    for name in ["sparse.vmdk", "stream_optimized.vmdk"] {
        let path = corpus.join(name);
        let open_and_read = || {
            let device = Arc::new(FileDevice::open(&path).expect("open the seed"));
            let reader = VmdkReader::open_on_device(device).expect("a sound image");
            assert!(!reader.descriptor().extents.is_empty());
            assert_eq!(reader.header().grain_size, 128);
            let mut piece = [0u8; 512];
            reader.read_at(0, &mut piece).expect("read");
            assert_eq!(piece, [b'A'; 512]);
        };
        // Anything a process sets up once is set up here, uncounted.
        open_and_read();
        let left = left_behind(open_and_read);
        assert_eq!(left, 0, "{name}: a dropped reader left {left} bytes");
    }
}

/// A flush lowers `uncleanShutdown` in the header the reader holds. Doing
/// it many times must not cost more memory than doing it once (#205).
#[test]
fn repeated_flushes_keep_no_header_behind() {
    let path = crate::common::TempPath::new("repeated_flushes");
    let disk = VmdkReader::create(&path, 4 * MIB as u64).expect("create");
    let cycle = |byte: u8| {
        disk.write_at(0, &[byte; 512]).expect("write");
        disk.flush().expect("flush");
        assert_eq!(disk.header().unclean_shutdown, 0);
    };
    // The first allocates the grain and fills the caches.
    cycle(1);
    let left = left_behind(|| (2..34).for_each(cycle));
    assert_eq!(left, 0, "32 write-and-flush cycles left {left} bytes");
}
