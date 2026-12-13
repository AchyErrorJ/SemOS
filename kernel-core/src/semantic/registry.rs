//! Object Registry
//!
//! The registry provides SUID → SemanticObject lookup, the core addressing
//! mechanism of the Semantic OS. Unlike a filesystem:
//! - Objects are addressed by identity (SUID), not location (path)
//! - Lookup is O(1) via hash table
//! - Objects can be found by semantic similarity (future: vector search)

use alloc::vec::Vec;

use super::suid::SUID;
use super::object::{SemanticObject, SecurityTier};

/// Maximum objects in the registry. Storage grows on demand instead of
/// reserving this entire array in kernel BSS.
pub const MAX_OBJECTS: usize = 16384;

/// Registry entry (for hash table)
struct RegistryEntry {
    /// Object SUID (key)
    suid: SUID,
    /// Object data
    object: SemanticObject,
    /// Next entry in hash chain (collision handling)
    next: Option<usize>,
}

/// Hash table bucket
struct Bucket {
    /// First entry index in this bucket
    head: Option<usize>,
}

/// Object Registry - the central SUID → Object mapping
pub struct ObjectRegistry {
    /// Hash table buckets
    buckets: [Bucket; Self::NUM_BUCKETS],
    /// Object storage
    entries: Vec<Option<RegistryEntry>>,
    /// Number of objects
    count: usize,
}

impl ObjectRegistry {
    /// Number of hash buckets (power of 2 for fast modulo)
    const NUM_BUCKETS: usize = 256;

    /// Create a new empty registry
    pub const fn new() -> Self {
        const EMPTY_BUCKET: Bucket = Bucket { head: None };

        Self {
            buckets: [EMPTY_BUCKET; Self::NUM_BUCKETS],
            entries: Vec::new(),
            count: 0,
        }
    }

    /// Initialize the registry (must be called once at startup)
    pub fn init(&mut self) {
        for bucket in &mut self.buckets {
            bucket.head = None;
        }
        self.entries.clear();
        self.count = 0;
    }

    /// Hash a SUID to a bucket index
    fn hash(suid: &SUID) -> usize {
        // Simple hash: XOR high and low, then mask
        let hash = (suid.high ^ suid.low) as usize;
        hash & (Self::NUM_BUCKETS - 1)
    }

    /// Allocate an entry slot, growing the backing vector on demand.
    fn alloc_entry(&mut self) -> Option<usize> {
        if self.count >= MAX_OBJECTS {
            return None;
        }
        if let Some(idx) = self.entries.iter().position(Option::is_none) {
            return Some(idx);
        }
        if self.entries.try_reserve(1).is_err() {
            return None;
        }
        self.entries.push(None);
        Some(self.entries.len() - 1)
    }

    /// Insert an object into the registry
    pub fn insert(&mut self, object: SemanticObject) -> bool {
        let suid = object.suid;

        // Check if already exists
        if self.get(&suid).is_some() {
            crate::platform::log("[registry] duplicate SUID rejected\n");
            return false;
        }

        // Allocate entry
        let idx = match self.alloc_entry() {
            Some(i) => i,
            None => {
                crate::platform::log("[registry] capacity exhausted\n");
                return false;
            }
        };

        let bucket_idx = Self::hash(&suid);

        // SemFS journal (write-through): append BEFORE making the object
        // visible. On disk error the insert is aborted — durable and
        // visible are the same event. No-op until the journal is mounted
        // (and during mount replay).
        if !super::journal::on_insert(&object) {
            crate::platform::log("[registry] journal append failed\n");
            return false;
        }

        // Create entry
        let entry = RegistryEntry {
            suid,
            object,
            next: self.buckets[bucket_idx].head,
        };

        // Insert into hash chain
        self.entries[idx] = Some(entry);
        self.buckets[bucket_idx].head = Some(idx);
        self.count += 1;

        true
    }

    /// Look up an object by SUID
    pub fn get(&self, suid: &SUID) -> Option<&SemanticObject> {
        let bucket_idx = Self::hash(suid);
        let mut current = self.buckets[bucket_idx].head;

        while let Some(idx) = current {
            if let Some(entry) = &self.entries[idx] {
                if entry.suid == *suid {
                    return Some(&entry.object);
                }
                current = entry.next;
            } else {
                break;
            }
        }

        None
    }

    /// Look up an object by SUID (mutable)
    pub fn get_mut(&mut self, suid: &SUID) -> Option<&mut SemanticObject> {
        let bucket_idx = Self::hash(suid);
        let mut current = self.buckets[bucket_idx].head;

        while let Some(idx) = current {
            // Can't use if-let with mutable borrow, so use index
            if self.entries[idx].is_some() {
                let entry_suid = self.entries[idx].as_ref().unwrap().suid;
                if entry_suid == *suid {
                    return Some(&mut self.entries[idx].as_mut().unwrap().object);
                }
                current = self.entries[idx].as_ref().unwrap().next;
            } else {
                break;
            }
        }

        None
    }

    /// Remove an object by SUID
    pub fn remove(&mut self, suid: &SUID) -> Option<SemanticObject> {
        let bucket_idx = Self::hash(suid);
        let mut prev: Option<usize> = None;
        let mut current = self.buckets[bucket_idx].head;

        while let Some(idx) = current {
            if let Some(entry) = &self.entries[idx] {
                if entry.suid == *suid {
                    // SemFS journal (write-through): append the tombstone
                    // BEFORE any in-memory mutation. On disk error, abort
                    // the remove — the registry is untouched.
                    if !super::journal::on_remove(suid) {
                        return None;
                    }

                    // Found it - remove from chain
                    let next = entry.next;

                    if let Some(prev_idx) = prev {
                        if let Some(prev_entry) = &mut self.entries[prev_idx] {
                            prev_entry.next = next;
                        }
                    } else {
                        self.buckets[bucket_idx].head = next;
                    }

                    // Take the object and free the entry
                    let removed = self.entries[idx].take().map(|e| e.object);
                    self.count -= 1;
                    return removed;
                }
                prev = current;
                current = entry.next;
            } else {
                break;
            }
        }

        None
    }

    /// Check if an object exists
    pub fn contains(&self, suid: &SUID) -> bool {
        self.get(suid).is_some()
    }

    /// Get number of objects in registry
    pub fn len(&self) -> usize {
        self.count
    }

    /// Check if registry is empty
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Iterate over all objects (for debugging/scanning)
    pub fn iter(&self) -> impl Iterator<Item = &SemanticObject> {
        self.entries.iter().filter_map(|e| e.as_ref().map(|entry| &entry.object))
    }

    /// Find objects by tier
    pub fn find_by_tier(&self, tier: SecurityTier) -> impl Iterator<Item = &SemanticObject> {
        self.iter().filter(move |obj| obj.tier == tier)
    }

    /// Find objects linked to a given SUID
    pub fn find_linked_to(&self, target: SUID) -> impl Iterator<Item = &SemanticObject> + '_ {
        self.iter().filter(move |obj| {
            obj.get_links().iter().any(|link| {
                link.as_ref().map_or(false, |l| l.target == target)
            })
        })
    }
}

/// Global registry instance, behind the yield-on-contention kernel mutex.
/// The old `static mut` + `&'static mut` pattern raced whenever a syscall
/// handler with interrupts enabled (llm_ask / agent TUI / editor) was
/// preempted mid-borrow (2026-07-17 review, P1).
static GLOBAL_REGISTRY: crate::sync::Mutex<ObjectRegistry> =
    crate::sync::Mutex::new(ObjectRegistry::new());

/// Lock the global registry and return the guard. Derefs to
/// `ObjectRegistry`, so `registry.get(...)` call sites read unchanged.
/// Never hold the guard across a blocking call or a nested `dispatch()`.
#[track_caller]
pub fn global_registry() -> crate::sync::MutexGuard<'static, ObjectRegistry> {
    GLOBAL_REGISTRY.lock()
}

/// File:line of the call site currently holding the registry lock, if
/// locked. Wedge forensics — the DEMO 8 repro prints this before probing
/// so a leaked/contended guard names its owner over serial.
pub fn global_registry_holder() -> Option<(&'static str, u32)> {
    GLOBAL_REGISTRY.holder()
}

/// Initialize the global registry
pub fn init_global_registry() {
    GLOBAL_REGISTRY.lock().init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_beyond_the_legacy_fixed_capacity() {
        let mut registry = ObjectRegistry::new();
        for index in 0..1100u64 {
            let suid = SUID::new(index, index.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            assert!(registry.insert(SemanticObject::new(suid, SecurityTier::Public, 0)));
        }

        assert_eq!(registry.len(), 1100);
        let last = SUID::new(1099, 1099u64.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        assert!(registry.get(&last).is_some());
    }
}
