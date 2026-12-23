//! Weak book-to-cover lookups. The shared image cache owns retained pixels.
//! Lookups that found no artwork are remembered too, so rebuilt cards draw
//! generated art at once instead of an empty frame.

use gpui::RenderImage;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Weak};

pub(super) struct CoverCache<K> {
    entries: HashMap<K, Weak<RenderImage>>,
    missing: HashSet<K>,
}

impl<K> Default for CoverCache<K> {
    fn default() -> Self {
        Self { entries: HashMap::new(), missing: HashSet::new() }
    }
}

impl<K: Eq + Hash> CoverCache<K> {
    pub(super) fn get(&mut self, key: &K) -> Option<Arc<RenderImage>> {
        let image = self.entries.get(key)?;
        if let Some(image) = image.upgrade() {
            return Some(image);
        }
        self.entries.remove(key);
        None
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn insert(&mut self, key: K, image: &Arc<RenderImage>) {
        // Prune metadata for images expired by shared pressure eviction.
        self.entries.retain(|_, image| image.strong_count() > 0);
        self.missing.remove(&key);
        self.entries.insert(key, Arc::downgrade(image));
    }

    pub(super) fn is_missing(&self, key: &K) -> bool {
        self.missing.contains(key)
    }

    pub(super) fn mark_missing(&mut self, key: K) {
        self.missing.insert(key);
    }

    pub(super) fn retain_missing(&mut self, keep: impl FnMut(&K) -> bool) {
        self.missing.retain(keep);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Frame, RgbaImage};

    fn image() -> Arc<RenderImage> {
        Arc::new(RenderImage::new(vec![Frame::new(RgbaImage::new(1, 1))]))
    }

    #[test]
    fn lookups_do_not_pin_pixels_and_expired_metadata_is_pruned() {
        let mut cache = CoverCache::default();
        let first = image();
        cache.insert(1, &first);
        assert_eq!(Arc::strong_count(&first), 1);
        assert!(Arc::ptr_eq(&cache.get(&1).unwrap(), &first));
        drop(first);
        assert!(cache.get(&1).is_none());
        assert!(cache.entries.is_empty());
        let stale = image();
        cache.insert(2, &stale);
        drop(stale);
        let next = image();
        cache.insert(3, &next);
        assert_eq!(cache.entries.len(), 1);
        assert!(Arc::ptr_eq(&cache.get(&3).unwrap(), &next));
    }

    #[test]
    fn replacement_and_invalidation_leave_external_owners_intact() {
        let mut cache = CoverCache::default();
        let low = image();
        let high = image();
        cache.insert(1, &low);
        cache.insert(1, &high);
        assert!(Arc::ptr_eq(&cache.get(&1).unwrap(), &high));
        cache.clear();
        assert!(cache.get(&1).is_none());
        assert_eq!(Arc::strong_count(&low), 1);
        assert_eq!(Arc::strong_count(&high), 1);
    }
}
