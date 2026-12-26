//! Exercise ownership and ordering across direct, dense and sparse write groups.
use starshard::ShardedHashMap;
use std::sync::Arc;

const LAYOUTS: &[(usize, usize)] = &[
    (1, 0),
    (1, 257),
    (4096, 1),
    (4096, 64),
    (64, 63),
    (64, 64),
    (64, 65),
    (64, 511),
    (64, 512),
    (64, 513),
    (127, 1024),
];

struct Payload {
    stamp: usize,
    _live: Arc<()>,
}

impl Clone for Payload {
    fn clone(&self) -> Self {
        panic!("batch writes must move values, including under duplicate replacement");
    }
}

fn key(i: usize) -> String {
    format!("{i:0256}")
}

fn writes(width: usize, live: &Arc<()>) -> Vec<(String, Payload)> {
    // Three runs over the same key set, with a partial final run.
    let distinct = width.div_ceil(3);
    (0..width)
        .map(|i| {
            (
                key(i % distinct),
                Payload {
                    stamp: i,
                    _live: live.clone(),
                },
            )
        })
        .collect()
}

fn removals(distinct: usize) -> Vec<String> {
    (0..distinct)
        .rev()
        .flat_map(|i| [key(i + distinct), key(i), key(i)])
        .collect()
}

#[test]
fn grouped_writes_move_owned_values_and_drop_replacements_exactly_once() {
    for &(shards, width) in LAYOUTS {
        let live = Arc::new(());
        let distinct = width.div_ceil(3);
        let map = ShardedHashMap::new(shards);
        assert_eq!(map.batch_insert(writes(width, &live)), distinct);
        assert_eq!(map.batch_insert(writes(width, &live)), 0);
        assert_eq!(Arc::strong_count(&live), 1 + distinct);
        for i in width - distinct..width {
            assert_eq!(map.read_with(&key(i % distinct), |v| v.stamp), Some(i));
        }
        assert_eq!(map.batch_remove(removals(distinct)), distinct);
        assert!(map.is_empty());
        assert_eq!(Arc::strong_count(&live), 1);
    }
}

#[cfg(feature = "async")]
#[tokio::test]
async fn tokio_grouped_writes_handle_long_keys_and_skipped_cold_groups() {
    for &(shards, width) in LAYOUTS {
        let live = Arc::new(());
        let distinct = width.div_ceil(3);
        let map = starshard::AsyncShardedHashMap::new(shards);
        assert_eq!(map.batch_insert(writes(width, &live)).await, distinct);
        assert_eq!(map.batch_insert(writes(width, &live)).await, 0);
        assert_eq!(Arc::strong_count(&live), 1 + distinct);
        for i in width - distinct..width {
            assert_eq!(
                map.read_with(&key(i % distinct), |v| v.stamp).await,
                Some(i)
            );
        }
        assert_eq!(map.batch_remove(removals(distinct)).await, distinct);
        assert!(map.is_empty().await);
        assert_eq!(Arc::strong_count(&live), 1);
    }
}
