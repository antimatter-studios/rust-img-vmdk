//! Shared test scaffolding.
//!
//! # What this exists to stop
//!
//! Four test files each grew their own temp-path helper, and **two of
//! the four never deleted anything**: `synthetic.rs` and `write.rs`
//! returned a bare `PathBuf` and removed it at the end of the happy
//! path, so any assertion that panicked left a `.vmdk` behind in the
//! system temp directory. `corruption.rs` and `qemu_validation.rs` each
//! had a `TempPath` with a `Drop`, written twice.
//!
//! A `Drop` impl is the only version that survives a panic, which is
//! precisely the case a test fixture needs to survive: a test that
//! fails is the one most likely to leave rubbish behind, and the one
//! whose rubbish nobody notices because attention is on the failure.

#![allow(dead_code)]

pub mod unsynced;

use std::path::{Path, PathBuf};

/// A temp file path that removes itself, panic or not.
pub struct TempPath(pub PathBuf);

impl TempPath {
    /// A unique path in the system temp directory.
    ///
    /// Named after the test that made it, and carrying the process id,
    /// so a crashed run leaves an identifiable corpse rather than a
    /// collision with the next run.
    pub fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let mut p = std::env::temp_dir();
        p.push(format!("vmdk_{tag}_{}_{n}.vmdk", std::process::id()));
        TempPath(p)
    }
}

impl std::ops::Deref for TempPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Positional writes that work on every target.
///
/// `std::os::unix::fs::FileExt` does not exist on the Windows runner CI
/// also uses; seek-then-write is the portable equivalent, which is why
/// this takes `&mut self`.
pub trait WriteAt {
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> std::io::Result<()>;
}

impl WriteAt for std::fs::File {
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(buf)
    }
}

/// Overwrite `bytes` at byte `offset` in an already-built fixture.
///
/// Fixture builders take the parameters a *valid* image varies over.
/// The values that matter to a corruption or sentinel test are the ones
/// no builder would ever be asked for — a header flag word, a raw
/// grain-table entry — and threading each of those through a builder as
/// another argument makes the builder worse at its main job. Patching
/// the finished file says plainly which byte the test is about.
pub fn patch(path: &Path, offset: u64, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open fixture for patching");
    f.write_all_at(bytes, offset).expect("patch fixture");
    use std::io::Write;
    f.flush().expect("flush patched fixture");
}

// ---------------------------------------------------------------------------
// Images stay on disk
// ---------------------------------------------------------------------------
//
// A test that needs an image keeps it in a file and holds only the piece it
// is working on: a structure it reads, or a mebibyte of a comparison. On
// disk an image's bytes are the page cache, which the kernel gives back
// under pressure; in a `Vec` they are the test process's own for as long as
// the test runs, multiplied by every test libtest runs at once.
// tests/scripts/test-images-on-disk.sh refuses the patterns that held them.

/// How much of a file a comparison or a generated write holds at once.
pub const CHUNK: usize = 1 << 20;

/// The most [`read_region`] returns: a structure, never an image.
pub const READ_LIMIT: usize = 16 << 20;

/// The `len` bytes at `offset` in the file at `path`.
///
/// # Panics
///
/// Past [`READ_LIMIT`], or past the end of the file.
pub fn read_region(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    assert!(
        len <= READ_LIMIT,
        "read {len} bytes: a test reads structures, never an image"
    );
    let mut f =
        std::fs::File::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    f.seek(SeekFrom::Start(offset)).expect("seek the image");
    let mut buf = vec![0u8; len];
    f.read_exact(&mut buf)
        .unwrap_or_else(|e| panic!("read {len} bytes at {offset} of {}: {e}", path.display()));
    buf
}

/// The little-endian `u32` at `offset` in the file at `path`.
pub fn u32_at(path: &Path, offset: u64) -> u32 {
    u32::from_le_bytes(read_region(path, offset, 4).try_into().unwrap())
}

/// The little-endian `u64` at `offset` in the file at `path`.
pub fn u64_at(path: &Path, offset: u64) -> u64 {
    u64::from_le_bytes(read_region(path, offset, 8).try_into().unwrap())
}

/// The length of the file at `path`.
pub fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("stat {}: {e}", path.display()))
        .len()
}

/// A copy of the file at `path` as it is now, made by the file system
/// rather than through a buffer, and removed on drop.
pub fn snapshot(path: &Path) -> TempPath {
    let copy = TempPath::new("snapshot");
    std::fs::copy(path, &copy).unwrap_or_else(|e| panic!("copy {}: {e}", path.display()));
    copy
}

/// Append `bytes` to the end of the file at `path`.
pub fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .unwrap_or_else(|e| panic!("append to {}: {e}", path.display()));
}

/// Grow the file at `path` by `more` zero bytes, without writing them.
pub fn extend_by(path: &Path, more: u64) {
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let len = f.metadata().expect("stat the image").len();
    f.set_len(len + more)
        .unwrap_or_else(|e| panic!("extend {}: {e}", path.display()));
}

/// Write a file of `len` bytes whose byte `i` is the `i`-th value of
/// `next`, a [`CHUNK`] at a time. `next` is called once per byte, in
/// order, so a generator that carries state works.
pub fn write_generated(path: &Path, len: u64, mut next: impl FnMut(u64) -> u8) {
    use std::io::Write;
    let mut f = std::io::BufWriter::with_capacity(
        CHUNK,
        std::fs::File::create(path).unwrap_or_else(|e| panic!("create {}: {e}", path.display())),
    );
    let mut chunk = Vec::with_capacity(CHUNK);
    let mut at = 0u64;
    while at < len {
        chunk.clear();
        let want = (len - at).min(CHUNK as u64);
        chunk.extend((at..at + want).map(&mut next));
        f.write_all(&chunk).expect("write the generated file");
        at += want;
    }
    f.flush().expect("flush the generated file");
}

/// Where two files first differ, compared a [`CHUNK`] at a time: `None`
/// when they hold the same bytes. Files of different lengths differ at
/// the end of the shorter one, if nowhere before it.
pub fn first_difference(a: &Path, b: &Path) -> Option<u64> {
    let (len_a, len_b) = (file_len(a), file_len(b));
    let shorter = len_a.min(len_b);
    first_difference_in(a, b, 0, shorter).or((len_a != len_b).then_some(shorter))
}

/// Where the `len` bytes from `offset` first differ between two files,
/// compared a [`CHUNK`] at a time.
pub fn first_difference_in(a: &Path, b: &Path, offset: u64, len: u64) -> Option<u64> {
    first_read_difference(b, offset, len, |at, buf| {
        buf.copy_from_slice(&read_region(a, at, buf.len()));
        Ok::<(), std::convert::Infallible>(())
    })
}

/// Where `read`, given an offset and a buffer to fill, first disagrees with
/// the `len` bytes from `offset` in the file `expected`, compared a
/// [`CHUNK`] at a time. A failed read panics, naming where. The buffer is
/// filled with `0xAA` before each read, so a read that leaves bytes
/// unwritten does not pass on what the last one left.
pub fn first_read_difference<E: std::fmt::Debug>(
    expected: &Path,
    offset: u64,
    len: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<(), E>,
) -> Option<u64> {
    let mut got = vec![0u8; CHUNK];
    let mut at = offset;
    let end = offset + len;
    while at < end {
        let want = (end - at).min(CHUNK as u64) as usize;
        got[..want].fill(0xAA);
        read(at, &mut got[..want]).unwrap_or_else(|e| panic!("read {want} bytes at {at}: {e:?}"));
        let theirs = read_region(expected, at, want);
        if let Some(i) = got[..want].iter().zip(&theirs).position(|(x, y)| x != y) {
            return Some(at + i as u64);
        }
        at += want as u64;
    }
    None
}

/// Whether every one of the `len` bytes from `offset` in the file at `path`
/// is `byte`, read a [`CHUNK`] at a time.
pub fn region_is(path: &Path, offset: u64, len: u64, byte: u8) -> bool {
    let mut at = offset;
    let end = offset + len;
    while at < end {
        let want = (end - at).min(CHUNK as u64) as usize;
        if read_region(path, at, want).iter().any(|&b| b != byte) {
            return false;
        }
        at += want as u64;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture is removed even when the test that made it panics.
    ///
    /// This is the whole difference between `TempPath` and the bare
    /// `PathBuf` that `synthetic.rs` and `write.rs` used to return: a
    /// cleanup at the end of the happy path never runs on the failure
    /// path — and the failure path is exactly when a fixture is most
    /// likely to be left behind, and least likely to be noticed,
    /// because attention is on the failure.
    #[test]
    fn a_panicking_test_still_removes_its_fixture() {
        let left = panicking_probe_left_behind();
        assert!(
            left.is_none(),
            "a panicking test left its fixture behind: {left:?}"
        );
    }

    /// Make a fixture inside a closure that panics, and report whether
    /// **that exact file** outlived it.
    ///
    /// Exact, not a scan of the temp directory for the prefix. Several
    /// test binaries compile this module and share one temp directory,
    /// and a crashed run leaves its probe behind; a prefix scan failed
    /// every later run on that corpse (#46). Narrowing the scan to this
    /// pid is not enough either — pids are reused and the per-process
    /// counter restarts at zero, so a stale probe can carry this very
    /// name prefix. Only the path this call created answers the question.
    fn panicking_probe_left_behind() -> Option<PathBuf> {
        let created = std::sync::Mutex::new(None);
        let outcome = std::panic::catch_unwind(|| {
            let p = TempPath::new("drop_probe");
            *created.lock().unwrap() = Some(p.0.clone());
            std::fs::write(&p.0, b"x").expect("write fixture");
            assert!(p.0.exists(), "the fixture was created");
            panic!("deliberate");
        });
        assert!(outcome.is_err(), "the closure must have panicked");
        let path = created
            .into_inner()
            .unwrap()
            .expect("the closure recorded its fixture");
        path.exists().then_some(path)
    }

    /// Corpses in the temp directory — another process's, and one that
    /// carries this process's pid as a reused pid would — are not this
    /// test's fixture, and must not fail it.
    #[test]
    fn probes_left_by_other_runs_do_not_fail_the_drop_test() {
        // Both names are unique to this process, so binaries running
        // this test side by side never plant or remove each other's.
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let _foreign = TempPath(dir.join(format!("vmdk_drop_probe_0_{pid}.vmdk")));
        let _reused_pid = TempPath(dir.join(format!("vmdk_drop_probe_{pid}_4000000000.vmdk")));
        std::fs::write(&_foreign.0, b"x").expect("plant a foreign probe");
        std::fs::write(&_reused_pid.0, b"x").expect("plant a same-pid probe");

        let left = panicking_probe_left_behind();
        assert!(
            left.is_none(),
            "a corpse from another run was counted as this test's fixture: {left:?}"
        );
    }
}
