//! One policy index per capacity domain. It never owns user keys or values.
//! Acquire data slots in ascending order before this mutex. No await or
//! removal listener may run while the index is locked.
use super::*;
use std::collections::BTreeSet;

type Rank = (u64, u64, u64);

#[derive(Clone, Copy)]
pub(super) struct Usage {
    pub slot: usize,
    pub hash: u64,
    pub hard: Instant,
    pub weight: usize,
    pub inserted: u64,
    pub accessed: u64,
    pub frequency: u64,
}

impl Usage {
    fn rank<K, V>(&self, options: &EvictionOptions<K, V>, id: u64) -> Rank {
        crate::eviction::policy_rank(
            options.policy(),
            options.reuse_window,
            self.inserted,
            self.accessed,
            self.frequency,
            id,
        )
    }
}

#[derive(Default)]
pub(super) struct Index {
    pub by_time: BTreeMap<Event, Usage>,
    ranked: BTreeSet<(Rank, Event)>,
    pub weight: u128,
    pub admission: Option<Sketch>,
    lru: Recency,
}

// Ordinary LRU needs only a total order. Keep a ring of live event IDs,
// with the oldest immediately after the newest. No key or value is cloned.
// FIFO, LFU and boosted LRU continue to use the ordered rank tree.
#[derive(Default)]
struct Recency {
    links: HashMap<u64, Link, FxBuildHasher>,
    newest: Option<u64>,
}

#[derive(Clone, Copy)]
struct Link {
    previous: u64,
    next: u64,
    deadline: Instant,
}

impl Recency {
    fn append(&mut self, (deadline, id): Event) {
        let (previous, next) = if let Some(last) = self.newest {
            let first = self.links[&last].next;
            self.links.get_mut(&last).unwrap().next = id;
            self.links.get_mut(&first).unwrap().previous = id;
            (last, first)
        } else {
            (id, id)
        };
        self.links.insert(
            id,
            Link {
                previous,
                next,
                deadline,
            },
        );
        self.newest = Some(id);
    }

    fn remove(&mut self, id: u64) {
        let link = self.links.remove(&id).expect("resident LRU event");
        if link.next == id {
            self.newest = None;
        } else {
            self.links.get_mut(&link.previous).unwrap().next = link.next;
            self.links.get_mut(&link.next).unwrap().previous = link.previous;
            if self.newest == Some(id) {
                self.newest = Some(link.previous);
            }
        }
    }

    fn touch(&mut self, id: u64) {
        if self.newest == Some(id) {
            return;
        }
        let tail = self.newest.expect("live LRU index");
        let link = self.links[&id];
        // Moving the oldest to the back only rotates the ring.
        if link.previous != tail {
            let first = self.links[&tail].next;
            self.links.get_mut(&link.previous).unwrap().next = link.next;
            self.links.get_mut(&link.next).unwrap().previous = link.previous;
            self.links.get_mut(&tail).unwrap().next = id;
            self.links.get_mut(&first).unwrap().previous = id;
            let node = self.links.get_mut(&id).unwrap();
            node.previous = tail;
            node.next = first;
        }
        self.newest = Some(id);
    }

    fn events(&self) -> impl Iterator<Item = Event> + '_ {
        let mut current = self.newest;
        (0..self.links.len()).map(move |_| {
            let id = self.links[&current.unwrap()].next;
            current = Some(id);
            (self.links[&id].deadline, id)
        })
    }
}

fn plain_lru<K, V>(options: &EvictionOptions<K, V>) -> bool {
    options.policy() == crate::CapacityPolicy::Lru && options.reuse_window == 0
}

impl Index {
    pub fn victims(&self) -> impl Iterator<Item = Event> + '_ {
        self.lru.events().chain(self.ranked.iter().map(|(_, e)| *e))
    }

    pub fn clear(&mut self) {
        self.by_time.clear();
        self.ranked.clear();
        self.weight = 0;
        self.lru = Recency::default();
        if let Some(sketch) = &mut self.admission {
            sketch.reset();
        }
    }

    pub fn metadata(&self) -> (usize, usize) {
        let records = self.by_time.len() * size_of::<(Event, Usage)>()
            + self.ranked.len() * size_of::<(Rank, Event)>()
            + self.lru.links.len() * size_of::<(u64, Link)>();
        let sketch = self
            .admission
            .as_ref()
            .map_or(0, |s| s.cells.len() + std::mem::size_of_val(&*s.recent));
        (records, sketch)
    }

    // A hit without renewal only changes rank. Leave the deadline tree
    // and weight alone, and avoid touching either tree for plain FIFO.
    pub fn touch<K, V>(
        &mut self,
        options: &EvictionOptions<K, V>,
        event: Event,
        sequence: &AtomicU64,
    ) {
        if plain_lru(options) {
            self.lru.touch(event.1);
            return;
        }
        let usage = self.by_time.get_mut(&event).expect("live deadline");
        let stamp = sequence.fetch_add(1, Ordering::Relaxed);
        let old = usage.rank(options, event.1);
        usage.accessed = stamp;
        usage.frequency = usage.frequency.saturating_add(1);
        let new = usage.rank(options, event.1);
        if new != old {
            self.ranked.remove(&(old, event));
            self.ranked.insert((new, event));
        }
    }

    // A refresh changes only the timer. An idle access also promotes.
    pub fn renew<K, V>(
        &mut self,
        options: &EvictionOptions<K, V>,
        old: Event,
        new: Event,
        access: bool,
        sequence: &AtomicU64,
    ) {
        debug_assert_eq!(old.1, new.1);
        if plain_lru(options) {
            let usage = self.by_time.remove(&old).expect("live timer");
            self.by_time.insert(new, usage);
            self.lru.links.get_mut(&old.1).unwrap().deadline = new.0;
            if access {
                self.lru.touch(old.1);
            }
        } else {
            let mut usage = self.remove(options, old);
            if access {
                usage.accessed = sequence.fetch_add(1, Ordering::Relaxed);
                usage.frequency = usage.frequency.saturating_add(1);
            }
            self.insert(options, new, usage);
        }
    }

    pub fn remove<K, V>(&mut self, options: &EvictionOptions<K, V>, event: Event) -> Usage {
        let usage = self
            .by_time
            .remove(&event)
            .expect("one policy record per deadline");
        if plain_lru(options) {
            self.lru.remove(event.1);
        } else {
            self.ranked.remove(&(usage.rank(options, event.1), event));
        }
        self.weight -= usage.weight as u128;
        usage
    }

    pub fn insert<K, V>(&mut self, options: &EvictionOptions<K, V>, event: Event, usage: Usage) {
        self.weight += usage.weight as u128;
        if plain_lru(options) {
            self.lru.append(event);
        } else {
            self.ranked.insert((usage.rank(options, event.1), event));
        }
        self.by_time.insert(event, usage);
    }
}

// Four independent rows of saturating counters. Age after a sample window
// so a previous working set cannot permanently exclude new residents.
pub(super) struct Sketch {
    cells: Box<[u8]>,
    width: usize,
    samples: usize,
    window: usize,
    recent: Box<[u64]>,
    repeats: usize,
}

impl Sketch {
    pub fn new(width: usize, capacity: usize, weighted: bool) -> Self {
        let width = width.clamp(16, 1 << 20).next_power_of_two();
        Self {
            cells: vec![0; 4 * width].into_boxed_slice(),
            width,
            samples: 0,
            recent: if weighted && width >= 256 {
                vec![0; width.div_ceil(64)].into_boxed_slice()
            } else {
                Box::default()
            },
            repeats: 0,
            window: capacity.saturating_mul(4).clamp(64, 10 * width),
        }
    }

    fn positions(&self, hash: u64) -> [usize; 4] {
        std::array::from_fn(|row| {
            let mut x = hash.wrapping_add((row as u64 + 1).wrapping_mul(0x9e3779b97f4a7c15));
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
            row * self.width + ((x ^ (x >> 31)) as usize & (self.width - 1))
        })
    }

    pub fn record(&mut self, hash: u64) {
        // An entry cap can age the counters before the larger rejection
        // sample fills. Do not carry stale rejections across that boundary.
        if !self.recent.is_empty()
            && (self.samples >= self.window || self.samples.is_multiple_of(self.width / 8))
        {
            self.recent.fill(0);
            self.repeats = 0;
        }
        if self.samples >= self.window {
            for c in &mut self.cells {
                *c >>= 1;
            }
            self.samples /= 2;
        }
        for i in self.positions(hash) {
            self.cells[i] = self.cells[i].saturating_add(1);
        }
        self.samples += 1;
    }

    // Two Bloom probes per committed rejection distinguish repeat demand
    // from a scan. Use one bit per column, only on weighted caches large
    // enough for a 32-sample window. False positives can age history early
    // but never bypass victim comparison or change the weight limit.
    pub fn rejected(&mut self, hash: u64) {
        if self.recent.is_empty() {
            return;
        }
        let [a, b, ..] = self.positions(hash);
        let mut repeated = true;
        for i in [a, b] {
            let pos = i & (self.width - 1);
            let bit = 1 << (pos % 64);
            let word = &mut self.recent[pos / 64];
            repeated &= *word & bit != 0;
            *word |= bit;
        }
        self.repeats += usize::from(repeated);
        if self.repeats >= (self.width / 64).max(8) {
            // Forget the old hot set, not the resident data.
            self.reset();
        }
    }

    fn reset(&mut self) {
        self.cells.fill(0);
        self.recent.fill(0);
        self.repeats = 0;
        self.samples = 0;
    }

    pub fn estimate(&self, hash: u64) -> u8 {
        self.positions(hash)
            .into_iter()
            .map(|i| self.cells[i])
            .min()
            .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_entry_cap_resets_rejections_even_with_a_wide_weighted_sketch() {
        let mut sketch = Sketch::new(4096, 8, true);
        for _ in 0..64 {
            sketch.record(1);
        }
        sketch.rejected(2);
        sketch.rejected(2);
        assert_eq!(sketch.repeats, 1);
        sketch.record(3);
        assert_eq!(sketch.estimate(1), 32);
        assert_eq!(sketch.repeats, 0);
        sketch.rejected(2);
        assert_eq!(sketch.repeats, 0);
    }
}
