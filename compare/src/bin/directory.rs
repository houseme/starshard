//! Concurrent publication of the same immutable slot directory using either
//! a shared lock or ArcSwap. Readers own an Arc across the entire lookup.
use arc_swap::ArcSwap;
use serde_json::json;
use std::sync::{
    Arc, Barrier, RwLock,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Instant;

struct Directory {
    generation: usize,
    slots: Vec<Option<Arc<AtomicUsize>>>,
}

enum Published {
    Locked(RwLock<Arc<Directory>>),
    Atomic(ArcSwap<Directory>),
}

impl Published {
    fn load(&self) -> Arc<Directory> {
        match self {
            Self::Locked(lock) => lock.read().unwrap().clone(),
            Self::Atomic(ptr) => ptr.load_full(),
        }
    }
    fn swap(&self, next: Arc<Directory>) -> Arc<Directory> {
        match self {
            Self::Locked(lock) => std::mem::replace(&mut *lock.write().unwrap(), next),
            Self::Atomic(ptr) => ptr.swap(next),
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let backend = args.next().expect("rwlock or arc-swap");
    let mut number = || {
        args.next()
            .expect("readers slots publications reads")
            .parse::<usize>()
            .unwrap()
    };
    let (readers, slots, steps, reads) = (number(), number(), number(), number());
    assert!(args.next().is_none() && readers > 0 && slots > 1 && steps > 0 && reads > 0);
    let live: Vec<_> = (0..slots).map(|_| Arc::new(AtomicUsize::new(0))).collect();
    let build = |generation| {
        Arc::new(Directory {
            generation,
            slots: live
                .iter()
                .enumerate()
                .map(|(i, shard)| (i != generation % slots).then(|| shard.clone()))
                .collect(),
        })
    };
    let initial = build(0);
    let retired = Arc::downgrade(&initial);
    let directory = match backend.as_str() {
        "rwlock" => Published::Locked(RwLock::new(initial)),
        "arc-swap" => Published::Atomic(ArcSwap::new(initial)),
        _ => panic!("expected rwlock or arc-swap"),
    };
    let barrier = Barrier::new(readers + 1);
    let mut publication = Vec::with_capacity(steps);
    let mut release = Vec::with_capacity(steps);
    let elapsed = std::thread::scope(|scope| {
        let mut workers = Vec::new();
        for worker in 0..readers {
            let (directory, barrier, live) = (&directory, &barrier, &live);
            workers.push(scope.spawn(move || {
                let first = directory.load();
                barrier.wait();
                barrier.wait();
                assert_eq!(first.generation, 0);
                assert!(first.slots[0].is_none());
                assert_eq!(first.slots[1].as_ref().unwrap().load(Ordering::Acquire), 1);
                drop(first);
                let mut last = 1;
                let start = Instant::now();
                for j in 0..reads {
                    let current = directory.load();
                    assert!(current.generation >= last);
                    last = current.generation;
                    let i = (j + worker) % slots;
                    let slot = &current.slots[i];
                    assert_eq!(slot.is_none(), i == last % slots);
                    if let Some(handle) = slot {
                        assert!(Arc::ptr_eq(handle, &live[i]));
                    }
                }
                start.elapsed().as_nanos()
            }));
        }
        barrier.wait();
        for generation in 1..=steps {
            let next = build(generation);
            let start = Instant::now();
            let old = directory.swap(next);
            publication.push(start.elapsed().as_nanos());
            assert_eq!(old.generation, generation - 1);
            let start = Instant::now();
            drop(old);
            release.push(start.elapsed().as_nanos());
            if generation == 1 {
                assert!(retired.upgrade().is_some());
                live[1].store(1, Ordering::Release);
                barrier.wait();
            }
        }
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .max()
            .unwrap()
    });
    assert!(retired.upgrade().is_none());
    assert_eq!(directory.load().generation, steps);
    drop(directory);
    assert!(live.iter().all(|handle| Arc::strong_count(handle) == 1));
    publication.sort_unstable();
    release.sort_unstable();
    let i = (steps * 99).div_ceil(100) - 1;
    println!(
        "{}",
        json!({"backend":backend,"readers":readers,"slots":slots,"publications":steps,
        "reads_per_worker":reads,"max_reader_ns":elapsed,"publish_p99_ns":publication[i],
        "publisher_drop_p99_ns":release[i],"retired":true})
    );
}
