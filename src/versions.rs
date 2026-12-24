//! A value that can be replaced behind `&self` while references to what it
//! held before stay valid.
//!
//! [`VmdkReader::header`](crate::VmdkReader::header) and
//! [`VmdkReader::descriptor`](crate::VmdkReader::descriptor) lend plain
//! references, and a resize replaces both behind a shared borrow. So a
//! replaced value has to live as long as the reader does, and no longer: it
//! is kept here and freed with the owner (#205).

use std::sync::OnceLock;

/// Every value set so far, oldest first. Each [`set`](Self::set) costs one
/// more value until the owner is dropped, so callers set only a value that
/// differs from the current one.
pub(crate) struct Versions<T> {
    value: T,
    later: OnceLock<Box<Versions<T>>>,
}

impl<T> Versions<T> {
    pub(crate) fn new(value: T) -> Self {
        Versions {
            value,
            later: OnceLock::new(),
        }
    }

    fn last(&self) -> &Self {
        let mut at = self;
        while let Some(later) = at.later.get() {
            at = later;
        }
        at
    }

    /// The value set last.
    pub(crate) fn current(&self) -> &T {
        &self.last().value
    }

    /// Make `value` the current one. References to earlier values stay valid.
    pub(crate) fn set(&self, value: T) {
        let mut added = Box::new(Versions::new(value));
        // Another thread may add behind the same last value first; then this
        // one goes behind that.
        while let Err(refused) = self.last().later.set(added) {
            added = refused;
        }
    }
}

/// One value at a time: the derived drop would recurse once per version.
impl<T> Drop for Versions<T> {
    fn drop(&mut self) {
        let mut next = self.later.take();
        while let Some(mut version) = next {
            next = version.later.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Versions;
    use std::sync::Arc;

    #[test]
    fn earlier_values_stay_readable_and_are_all_dropped_with_the_owner() {
        let counted = Arc::new(());
        let versions = Versions::new((0, Arc::clone(&counted)));
        let first = versions.current();
        // Enough that a recursive drop would overflow a test thread's stack.
        let mut last = Box::new(Versions::new((1, Arc::clone(&counted))));
        for n in 2..=200_000 {
            let earlier = Versions::new((n, Arc::clone(&counted)));
            assert!(earlier.later.set(last).is_ok());
            last = Box::new(earlier);
        }
        assert!(versions.later.set(last).is_ok());
        versions.set((7, Arc::clone(&counted)));
        assert_eq!(first.0, 0);
        assert_eq!(versions.current().0, 7);
        assert_eq!(Arc::strong_count(&counted), 200_003);
        drop(versions);
        assert_eq!(Arc::strong_count(&counted), 1);
    }
}
