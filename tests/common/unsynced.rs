//! A device whose saves are counted and not made.
//!
//! A forced save per round wears the disk and proves nothing to a test that reads
//! the file back through the same system. Same shape as rust-fs-core's
//! `test_support::Unsynced`.
// TEMPORARY COPY: remove when rust-fs-core has released test_support::Unsynced.

use fs_core::{BlockDevice, BlockRead, FileDevice, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// `uncleanShutdown` in the sparse extent header.
const UNCLEAN_SHUTDOWN: u64 = 72;

pub struct Unsynced {
    inner: FileDevice,
    unsaved: AtomicU64,
    asked: AtomicU64,
    closed_early: AtomicBool,
}

impl Unsynced {
    pub fn open(path: &std::path::Path) -> Result<Self> {
        Ok(Unsynced {
            inner: FileDevice::open_rw(path)?,
            unsaved: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            closed_early: AtomicBool::new(false),
        })
    }

    /// Changes no save was asked for since.
    pub fn unsaved(&self) -> u64 {
        self.unsaved.load(Ordering::SeqCst)
    }

    /// The image was marked closed cleanly with a change before it not saved.
    pub fn closed_early(&self) -> bool {
        self.closed_early.load(Ordering::SeqCst)
    }

    /// Saves the reader asked for.
    pub fn asked(&self) -> u64 {
        self.asked.load(Ordering::SeqCst)
    }
}

impl BlockRead for Unsynced {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

impl BlockDevice for Unsynced {
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        self.inner.write_at(offset, buf)?;
        let closes = offset == UNCLEAN_SHUTDOWN && buf == [0];
        if closes && self.unsaved() > 0 {
            self.closed_early.store(true, Ordering::SeqCst);
        }
        self.unsaved.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.unsaved.store(0, Ordering::SeqCst);
        Ok(())
    }
    fn is_writable(&self) -> bool {
        self.inner.is_writable()
    }
    fn set_len(&self, new_len: u64) -> Result<()> {
        self.inner.set_len(new_len)?;
        self.unsaved.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn can_grow(&self) -> bool {
        self.inner.can_grow()
    }
}
