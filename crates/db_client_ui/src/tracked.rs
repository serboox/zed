use std::ops::{Deref, DerefMut};

/// A value that counts how often it may have changed. Every mutable borrow
/// moves the revision, so a cache built from it cannot miss a writer: there is
/// nothing for a writer to announce, and so nothing to forget.
#[derive(Debug, Default)]
pub struct Tracked<T> {
    value: T,
    revision: u64,
}

impl<T> Tracked<T> {
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.revision = self.revision.wrapping_add(1);
        &mut self.value
    }
}

#[cfg(test)]
impl<T: PartialEq> PartialEq<T> for Tracked<T> {
    fn eq(&self, other: &T) -> bool {
        self.value == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_mutable_borrow_moves_the_revision() {
        let mut tracked = Tracked::<Vec<usize>>::default();
        assert_eq!(tracked.iter().count(), 0);
        assert_eq!(tracked.revision(), 0);
        tracked.push(1);
        assert_eq!(tracked.revision(), 1);
        *tracked = vec![1];
        assert_eq!(tracked.revision(), 2);
        assert_eq!(tracked, vec![1]);
    }
}
