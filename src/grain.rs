//! Compressed grains, inflated through fixed buffers.
//!
//! A stream-optimized image declares its own grain size, up to 1 GiB, and a
//! grain's record is about as long again. Neither is held whole: the record
//! is read a chunk at a time and inflated a chunk at a time, and no byte of
//! a grain is served until the whole of its stream has been checked, so
//! damage past the bytes asked for still refuses the grain.
//!
//! The grain read last is kept for the reads after it. One of up to
//! [`HELD_GRAIN`] bytes is kept inflated. A larger one is inflated again as
//! far as each read needs, going on from where the last read stopped, and
//! the record read the second time must be the record that was checked.

use fs_core::layers::Extent;
use fs_core::BlockRead;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex};

/// Bytes of a record, and of its grain, in hand at once.
const CHUNK: usize = 64 * 1024;
/// The largest grain kept inflated between reads. Images in the wild use
/// 64 KiB grains.
pub(crate) const HELD_GRAIN: u64 = 4 << 20;

/// A grain's compressed record, and what it must inflate to.
#[derive(Clone, Copy)]
pub(crate) struct GrainRecord {
    /// The zlib stream's bytes in the source.
    pub stored: Extent,
    /// The grain's size: the stream may not inflate past it.
    pub capacity: u64,
    /// The bytes of the grain that are on the disk: the stream may not
    /// inflate to less.
    pub minimum: u64,
}

/// Why a record was not served.
#[derive(Debug)]
pub(crate) enum Fault {
    Device(fs_core::Error),
    /// Not a valid zlib stream.
    Zlib,
    /// The stream inflates past one grain, or the record ends before it does.
    Unfinished,
    /// The stream inflates to less than the grain must hold.
    Short,
    /// The source no longer holds the record that was checked.
    Changed,
    /// A buffer for the compressed grain could not be allocated.
    Allocate,
}

/// A fingerprint of each chunk of a record, taken as it is first read.
#[derive(Default)]
struct Prints {
    hasher: RandomState,
    chunks: Vec<u64>,
    /// Set once the record has been checked: from then on every chunk read
    /// must be one already seen.
    checked: bool,
}

impl Prints {
    fn see(&mut self, chunk: usize, bytes: &[u8]) -> Result<(), Fault> {
        let print = self.hasher.hash_one(bytes);
        match self.chunks.get(chunk) {
            Some(&seen) if seen == print => Ok(()),
            None if !self.checked => {
                self.chunks.try_reserve(1).map_err(|_| Fault::Allocate)?;
                self.chunks.push(print);
                Ok(())
            }
            _ => Err(Fault::Changed),
        }
    }
}

/// A record part of the way through being inflated.
struct Stream {
    inflate: flate2::Decompress,
    input: Vec<u8>,
    /// The part of `input` not yet inflated.
    start: usize,
    end: usize,
    /// Bytes of the record read from the source.
    read: u64,
    done: bool,
}

/// A zero-filled buffer of `len` bytes, falling back to a clean error
/// instead of aborting the process when memory is unavailable.
fn zeroed(len: usize) -> Result<Vec<u8>, Fault> {
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(len).map_err(|_| Fault::Allocate)?;
    buffer.resize(len, 0);
    Ok(buffer)
}

impl Stream {
    fn new() -> Result<Self, Fault> {
        Ok(Stream {
            inflate: flate2::Decompress::new(true),
            input: zeroed(CHUNK)?,
            start: 0,
            end: 0,
            read: 0,
            done: false,
        })
    }

    /// Inflate the next bytes of the grain into `output`, returning how
    /// many: none once the stream has ended.
    fn next(
        &mut self,
        source: &dyn BlockRead,
        record: &GrainRecord,
        prints: &mut Prints,
        output: &mut [u8],
    ) -> Result<usize, Fault> {
        while !self.done {
            let left = record.stored.length - self.read;
            if self.start == self.end && left > 0 {
                let count = left.min(CHUNK as u64) as usize;
                let chunk = &mut self.input[..count];
                source
                    .read_at(record.stored.offset + self.read, chunk)
                    .map_err(Fault::Device)?;
                prints.see((self.read / CHUNK as u64) as usize, chunk)?;
                self.read += count as u64;
                self.start = 0;
                self.end = count;
            }
            let (taken, given) = (self.inflate.total_in(), self.inflate.total_out());
            let status = self
                .inflate
                .decompress(
                    &self.input[self.start..self.end],
                    output,
                    flate2::FlushDecompress::None,
                )
                .map_err(|_| Fault::Zlib)?;
            let taken = (self.inflate.total_in() - taken) as usize;
            let given = (self.inflate.total_out() - given) as usize;
            self.start += taken;
            if self.inflate.total_out() > record.capacity {
                return Err(Fault::Unfinished);
            }
            self.done = status == flate2::Status::StreamEnd;
            if given > 0 {
                return Ok(given);
            }
            // Nothing in or out, with no more of the record to bring in.
            let more = self.start == self.end && self.read < record.stored.length;
            if !self.done && taken == 0 && !more {
                return Err(Fault::Unfinished);
            }
        }
        Ok(0)
    }
}

/// Copy into `out`, which begins at byte `from` of the grain, whatever it
/// shares with `bytes`, which begin at byte `at`.
fn copy_shared(at: u64, bytes: &[u8], from: u64, out: &mut [u8]) {
    let start = at.max(from);
    let end = (at + bytes.len() as u64).min(from + out.len() as u64);
    if start < end {
        out[(start - from) as usize..(end - from) as usize]
            .copy_from_slice(&bytes[(start - at) as usize..(end - at) as usize]);
    }
}

/// Inflate the whole of `record`, refusing it unless it is a sound grain,
/// and copy the grain's bytes at `from` into `out`. Bytes past what the
/// stream holds are zero, and so is all of `out` if the record is refused.
fn check(
    source: &dyn BlockRead,
    record: &GrainRecord,
    prints: &mut Prints,
    from: u64,
    out: &mut [u8],
) -> Result<(), Fault> {
    out.fill(0);
    let mut stream = Stream::new()?;
    let mut grain = zeroed(CHUNK)?;
    let mut at = 0u64;
    let outcome = loop {
        match stream.next(source, record, prints, &mut grain) {
            Ok(0) if at < record.minimum => break Err(Fault::Short),
            Ok(0) => break Ok(()),
            Ok(count) => {
                copy_shared(at, &grain[..count], from, out);
                at += count as u64;
            }
            Err(fault) => break Err(fault),
        }
    };
    match outcome {
        Ok(()) => prints.checked = true,
        Err(_) => out.fill(0),
    }
    outcome
}

/// Check `record` and copy the grain's bytes at `from` into `out`, keeping
/// nothing.
pub(crate) fn read_once(
    source: &dyn BlockRead,
    record: &GrainRecord,
    from: u64,
    out: &mut [u8],
) -> Result<(), Fault> {
    check(source, record, &mut Prints::default(), from, out)
}

/// A checked grain too large to keep, and how far into it the last read got.
struct Streamed {
    record: GrainRecord,
    prints: Prints,
    stream: Stream,
    /// The bytes of the grain inflated last, and where they begin.
    window: Vec<u8>,
    window_at: u64,
    window_len: usize,
}

impl Streamed {
    fn new(record: GrainRecord, prints: Prints) -> Result<Self, Fault> {
        Ok(Streamed {
            record,
            prints,
            stream: Stream::new()?,
            window: zeroed(CHUNK)?,
            window_at: 0,
            window_len: 0,
        })
    }

    fn read(&mut self, source: &dyn BlockRead, from: u64, out: &mut [u8]) -> Result<(), Fault> {
        out.fill(0);
        // The stream only goes forward.
        if from < self.window_at {
            self.stream = Stream::new()?;
            self.window_at = 0;
            self.window_len = 0;
        }
        loop {
            copy_shared(self.window_at, &self.window[..self.window_len], from, out);
            let reached = self.window_at + self.window_len as u64;
            if reached >= from + out.len() as u64 {
                return Ok(());
            }
            let count =
                self.stream
                    .next(source, &self.record, &mut self.prints, &mut self.window)?;
            if count == 0 {
                // The window keeps its place, for the reads after this one.
                return Ok(());
            }
            self.window_at = reached;
            self.window_len = count;
        }
    }
}

enum Kept {
    Whole(Arc<Vec<u8>>),
    Streamed(Box<Streamed>),
}

/// The grain read last, under whatever name `K` its reader knows it by.
pub(crate) struct GrainCache<K>(Mutex<Option<(K, Kept)>>);

impl<K> Default for GrainCache<K> {
    fn default() -> Self {
        GrainCache(Mutex::new(None))
    }
}

impl<K: PartialEq> GrainCache<K> {
    /// Copy the bytes at `from` of grain `key` into `out`, if it is the one
    /// kept; `false` if it is not.
    pub fn serve(
        &self,
        source: &dyn BlockRead,
        key: &K,
        from: u64,
        out: &mut [u8],
    ) -> Result<bool, Fault> {
        let mut slot = self.0.lock().unwrap();
        match slot.as_mut() {
            Some((kept, Kept::Whole(grain))) if kept == key => {
                let grain = grain.clone();
                drop(slot);
                copy_shared(0, &grain, from, out);
                Ok(true)
            }
            Some((kept, Kept::Streamed(streamed))) if kept == key => {
                if let Err(fault) = streamed.read(source, from, out) {
                    *slot = None;
                    out.fill(0);
                    return Err(fault);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Check grain `key`'s `record`, copy its bytes at `from` into `out`,
    /// and keep it. `from + out.len()` is within the grain.
    pub fn load(
        &self,
        source: &dyn BlockRead,
        key: K,
        record: GrainRecord,
        from: u64,
        out: &mut [u8],
    ) -> Result<(), Fault> {
        let mut prints = Prints::default();
        let kept = if record.capacity <= HELD_GRAIN {
            let capacity = usize::try_from(record.capacity).map_err(|_| Fault::Allocate)?;
            let mut grain = zeroed(capacity)?;
            check(source, &record, &mut prints, 0, &mut grain)?;
            copy_shared(0, &grain, from, out);
            Kept::Whole(Arc::new(grain))
        } else {
            check(source, &record, &mut prints, from, out)?;
            Kept::Streamed(Box::new(Streamed::new(record, prints)?))
        };
        *self.0.lock().unwrap() = Some((key, kept));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const GRAIN: u64 = HELD_GRAIN + 3 * CHUNK as u64 + 512;

    /// The byte a test grain holds at `at`.
    fn byte(at: u64) -> u8 {
        (at.wrapping_mul(2_654_435_761) >> 13) as u8
    }

    /// A zlib stream of the first `len` bytes of [`byte`], and how often
    /// the source was read.
    struct Compressed {
        bytes: Mutex<Vec<u8>>,
        reads: AtomicU64,
    }

    impl Compressed {
        fn new(len: u64) -> Self {
            let mut deflate = flate2::Compress::new(flate2::Compression::fast(), true);
            let plain: Vec<u8> = (0..len).map(byte).collect();
            let mut bytes = Vec::with_capacity(len as usize + len as usize / 16 + 64);
            let status = deflate
                .compress_vec(&plain, &mut bytes, flate2::FlushCompress::Finish)
                .unwrap();
            assert_eq!(status, flate2::Status::StreamEnd);
            Compressed {
                bytes: Mutex::new(bytes),
                reads: AtomicU64::new(0),
            }
        }

        fn record(&self) -> GrainRecord {
            GrainRecord {
                stored: Extent::new(0, self.bytes.lock().unwrap().len() as u64),
                capacity: GRAIN,
                minimum: GRAIN,
            }
        }
    }

    impl BlockRead for Compressed {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            assert!(buf.len() <= CHUNK, "one read of {} bytes", buf.len());
            self.reads.fetch_add(1, Ordering::SeqCst);
            let bytes = self.bytes.lock().unwrap();
            buf.copy_from_slice(&bytes[offset as usize..offset as usize + buf.len()]);
            Ok(())
        }
        fn size_bytes(&self) -> u64 {
            self.bytes.lock().unwrap().len() as u64
        }
    }

    fn expected(from: u64, len: usize) -> Vec<u8> {
        (from..from + len as u64).map(byte).collect()
    }

    /// Reads of a grain too large to keep are exact wherever they fall:
    /// forward, within the last window, backward and at the very end.
    #[test]
    fn a_large_grain_reads_exactly_in_any_order() {
        let source = Compressed::new(GRAIN);
        let cache = GrainCache::<u8>::default();
        let mut first = vec![0u8; 100];
        assert!(!cache.serve(&source, &1, 5000, &mut first).unwrap());
        cache
            .load(&source, 1, source.record(), 5000, &mut first)
            .unwrap();
        assert_eq!(first, expected(5000, 100));
        for (from, len) in [
            (0, 512),
            (512, 512),
            (CHUNK as u64 - 7, 3 * CHUNK + 14),
            (4 * CHUNK as u64, 512),
            (GRAIN - 512, 512),
            (100, 1),
        ] {
            let mut got = vec![0xAAu8; len];
            assert!(cache.serve(&source, &1, from, &mut got).unwrap());
            assert!(got == expected(from, len), "{len} bytes at {from}");
        }
    }

    /// Reading on through a large grain inflates its record once more, not
    /// once for every read.
    #[test]
    fn reading_on_does_not_start_the_stream_again() {
        let source = Compressed::new(GRAIN);
        let chunks = source.size_bytes().div_ceil(CHUNK as u64);
        let cache = GrainCache::<u8>::default();
        let mut piece = vec![0u8; 4096];
        cache
            .load(&source, 1, source.record(), 0, &mut piece)
            .unwrap();
        for from in (4096..GRAIN - 4096).step_by(4096) {
            assert!(cache.serve(&source, &1, from, &mut piece).unwrap());
        }
        assert!(source.reads.load(Ordering::SeqCst) <= 2 * chunks);
    }

    /// A record that no longer holds what was checked is refused, and the
    /// grain is no longer kept.
    #[test]
    fn a_record_changed_after_it_was_checked_is_refused() {
        let source = Compressed::new(GRAIN);
        let cache = GrainCache::<u8>::default();
        let mut piece = vec![0u8; 512];
        cache
            .load(&source, 1, source.record(), 0, &mut piece)
            .unwrap();
        source.bytes.lock().unwrap()[10] ^= 1;
        assert!(matches!(
            cache.serve(&source, &1, 0, &mut piece),
            Err(Fault::Changed)
        ));
        assert_eq!(piece, vec![0u8; 512]);
        assert!(!cache.serve(&source, &1, 0, &mut piece).unwrap());
    }

    /// Damage far past the bytes asked for refuses the grain, whatever its
    /// size, and leaves the caller's buffer empty.
    #[test]
    fn damage_past_the_bytes_asked_for_refuses_the_grain() {
        for capacity in [HELD_GRAIN, GRAIN] {
            let source = Compressed::new(capacity);
            let record = GrainRecord {
                capacity,
                minimum: capacity,
                ..source.record()
            };
            let mut piece = vec![0xAAu8; 512];
            read_once(&source, &record, 0, &mut piece).unwrap();
            assert_eq!(piece, expected(0, 512));

            // The stream's closing checksum.
            let last = record.stored.length as usize - 1;
            source.bytes.lock().unwrap()[last] ^= 1;
            let cache = GrainCache::<u8>::default();
            assert!(matches!(
                cache.load(&source, 1, record, 0, &mut piece),
                Err(Fault::Zlib)
            ));
            source.bytes.lock().unwrap()[last] ^= 1;

            let cut = GrainRecord {
                stored: Extent::new(0, record.stored.length - 8),
                ..record
            };
            assert!(matches!(
                read_once(&source, &cut, 0, &mut piece),
                Err(Fault::Unfinished)
            ));
            assert_eq!(piece, vec![0u8; 512]);

            let small = GrainRecord {
                capacity: capacity - 1,
                minimum: 0,
                ..record
            };
            assert!(matches!(
                read_once(&source, &small, 0, &mut piece),
                Err(Fault::Unfinished)
            ));
            let hungry = GrainRecord {
                capacity: capacity + 1,
                minimum: capacity + 1,
                ..record
            };
            assert!(matches!(
                read_once(&source, &hungry, 0, &mut piece),
                Err(Fault::Short)
            ));
        }
    }
}
