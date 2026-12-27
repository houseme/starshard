//! Application-driven scaling. Keep one controller per map and tick it at the
//! application's sampling interval. No monitor runs in the background.
//!
//! ```
//! use starshard::{ShardedHashMap, autoscale::{AutoScaler, ScaleSample}};
//! use std::time::Instant;
//!
//! let map = ShardedHashMap::<u64, u64>::new(32);
//! let mut scaler = AutoScaler::new(map.clone(), Default::default())?;
//! let report = scaler.tick(ScaleSample {
//!     now: Instant::now(), memory_bytes: 0, single_hot_key: false,
//! })?;
//! assert!(report.worker.is_none()); // advice only by default
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use crate::{
    MAX_SHARDS, RebalanceError, RebalanceHandle, RebalanceOptions, RebalanceTelemetry,
    ShardedHashMap,
};
use std::hash::{BuildHasher, Hash};
use std::time::{Duration, Instant};

/// Limits on *new* resizes. An existing layout outside these bounds is never
/// forced back into range solely because the controller was attached.
#[derive(Clone, Debug)]
pub struct AutoScaleConfig {
    /// Smallest shrink target, at least one.
    pub min_shards: usize,
    /// Largest growth target, at most [`MAX_SHARDS`].
    pub max_shards: usize,
    /// Grow when mean entries per configured slot exceeds this value.
    pub grow_above: usize,
    /// Shrink below this mean. At most half of `grow_above` to avoid oscillation.
    pub shrink_below: usize,
    /// Number of successive matching recommendations needed before acting.
    pub consecutive_samples: usize,
    /// Suppress new resizes after observing a completed generation.
    pub cooldown: Duration,
    /// Admission threshold for observed memory, the new directory and the
    /// copy estimate set by [`AutoScaler::set_copy_bytes_per_entry`].
    /// This does not bound allocations during migration.
    pub memory_limit_bytes: Option<usize>,
    /// Entry and time budgets for the supervised worker.
    pub rebalance: RebalanceOptions,
}

impl Default for AutoScaleConfig {
    fn default() -> Self {
        Self {
            min_shards: 16,
            max_shards: 4096,
            grow_above: 100,
            shrink_below: 10,
            consecutive_samples: 3,
            cooldown: Duration::from_secs(60),
            memory_limit_bytes: None,
            rebalance: RebalanceOptions::default(),
        }
    }
}

/// Invalid shard bounds, hysteresis or observation count.
#[derive(Debug)]
pub struct InvalidScaleConfig(&'static str);

impl std::fmt::Display for InvalidScaleConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InvalidScaleConfig {}

/// One observation from the application. Use the same clock and memory scope
/// on every tick.
#[derive(Clone, Copy, Debug)]
pub struct ScaleSample {
    /// Strictly increasing observation time.
    pub now: Instant,
    /// Current bytes in use, e.g. process RSS, including the existing directory.
    pub memory_bytes: usize,
    /// True when application-level request samples identify one dominant key.
    /// Occupancy alone cannot detect access frequency.
    pub single_hot_key: bool,
}

/// Explanation of a scaling decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(::serde::Serialize))]
pub enum ScaleDecision {
    /// Within the load band or already at a configured bound.
    Stable,
    /// A single hot key was reported, or one shard holds at least 75% of
    /// the sampled entries on a potential multi-shard growth.
    Hotspot,
    /// Estimated directory allocation would exceed the memory threshold.
    MemoryLimit,
    /// A migration or worker owns the layout, or it changed during sampling.
    Busy,
    /// The last observed resize completed too recently.
    Cooldown,
    /// Timestamp repeated or moved backwards.
    Stale,
    /// More matching samples are required.
    Pending,
    /// Recommend or initiate an online resize.
    Resize {
        /// Requested destination slot count.
        target: usize,
    },
}

/// Decision and optional worker ownership for this tick.
#[must_use = "dropping a started worker requests cancellation"]
pub struct ScaleReport<H> {
    /// Decision made from the latest observation.
    pub decision: ScaleDecision,
    /// Present only for a started resize. Keep the handle and join it.
    pub worker: Option<H>,
}

/// Controller holding a map handle and its own observation history.
/// The controller owns no worker. To take over, disable it, cancel and join any
/// returned handle, then use the map's manual migration APIs.
pub struct AutoScaler<M> {
    map: M,
    config: AutoScaleConfig,
    enabled: bool,
    last_sample: Option<Instant>,
    generation: u64,
    last_resize: Option<Instant>,
    pending_target: usize,
    streak: usize,
    copy_bytes_per_entry: usize,
    mode: crate::RebalanceMode,
}

impl<M> AutoScaler<M> {
    /// Bind a controller in advice-only mode, usually to a clone of the map.
    pub fn new(map: M, config: AutoScaleConfig) -> Result<Self, InvalidScaleConfig> {
        if config.min_shards == 0
            || config.min_shards > config.max_shards
            || config.max_shards > MAX_SHARDS
        {
            return Err(InvalidScaleConfig(
                "require 1 <= min_shards <= max_shards <= MAX_SHARDS",
            ));
        }
        if config.grow_above == 0 || config.shrink_below > config.grow_above / 2 {
            return Err(InvalidScaleConfig(
                "require positive grow_above and shrink_below <= grow_above / 2",
            ));
        }
        if config.consecutive_samples == 0 {
            return Err(InvalidScaleConfig("consecutive_samples must be positive"));
        }
        Ok(Self {
            map,
            config,
            enabled: false,
            last_sample: None,
            generation: 0,
            last_resize: None,
            pending_target: 0,
            streak: 0,
            copy_bytes_per_entry: 0,
            mode: Default::default(),
        })
    }

    /// Allow or prevent future worker starts. Switching modes requires fresh
    /// samples and leaves existing workers under their callers' control.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.streak = 0;
            self.enabled = enabled;
        }
    }

    /// Select the routing strategy for future workers. An existing worker
    /// keeps its original strategy.
    pub fn set_rebalance_mode(&mut self, mode: crate::RebalanceMode) {
        self.mode = mode;
    }

    /// Reserve estimated per-entry copying headroom in the admission check
    /// against `memory_limit_bytes`. Zero (default) budgets only the directory.
    /// This does not allocate memory or enforce a hard RSS ceiling.
    pub fn set_copy_bytes_per_entry(&mut self, bytes: usize) {
        if bytes != self.copy_bytes_per_entry {
            self.copy_bytes_per_entry = bytes;
            self.streak = 0;
        }
    }

    // Only a viable growth recommendation needs a scan for shard skew.
    fn plan(
        &mut self,
        sample: ScaleSample,
        layout: &RebalanceTelemetry,
        slots: usize,
        entries: usize,
    ) -> ScaleDecision {
        let now = sample.now;
        if self.last_sample.is_some_and(|last| now <= last) {
            return ScaleDecision::Stale;
        }
        self.last_sample = Some(now);
        let previous = std::mem::take(&mut self.streak);
        if layout.worker_running || (layout.total_shards != 0 && !layout.complete) {
            return ScaleDecision::Busy;
        }
        // Only remember idle generations, including a manual migration that
        // was already in progress when this controller was attached.
        let changed = layout.generation != self.generation;
        if changed {
            self.generation = layout.generation;
            self.last_resize = Some(now);
        }
        let cfg = &self.config;
        if self
            .last_resize
            .is_some_and(|start| now.duration_since(start) < cfg.cooldown)
        {
            return ScaleDecision::Cooldown;
        }
        if sample.single_hot_key {
            return ScaleDecision::Hotspot;
        }
        let target = if slots < cfg.max_shards && entries > cfg.grow_above.saturating_mul(slots) {
            slots * 2
        } else if slots > cfg.min_shards && entries < cfg.shrink_below.saturating_mul(slots) {
            slots.div_ceil(2)
        } else {
            return ScaleDecision::Stable;
        };
        let target = target.clamp(cfg.min_shards, cfg.max_shards);
        if let Some(limit) = cfg.memory_limit_bytes {
            let copies = entries.saturating_mul(self.copy_bytes_per_entry);
            if limit
                .saturating_sub(sample.memory_bytes)
                .saturating_sub(copies)
                < target * size_of::<usize>()
            {
                return ScaleDecision::MemoryLimit;
            }
        }
        if !changed && self.pending_target == target {
            self.streak = previous;
        }
        ScaleDecision::Resize { target }
    }

    fn confirm(&mut self, target: usize, generation: u64, hotspot: bool) -> ScaleDecision {
        if self.generation != generation {
            self.streak = 0;
            return ScaleDecision::Busy;
        }
        if hotspot {
            self.streak = 0;
            return ScaleDecision::Hotspot;
        }
        self.streak = self.streak.saturating_add(1);
        self.pending_target = target;
        if self.streak < self.config.consecutive_samples {
            ScaleDecision::Pending
        } else {
            ScaleDecision::Resize { target }
        }
    }
}

impl<K, V, S> AutoScaler<ShardedHashMap<K, V, S>>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
{
    /// Sample approximate atomic occupancy and optionally start a supervised worker.
    /// Only potential growth scans the active shards for skew. Pending writes
    /// may be absent from a sample. Use consecutive samples to filter noise.
    pub fn tick(
        &mut self,
        sample: ScaleSample,
    ) -> Result<ScaleReport<RebalanceHandle>, RebalanceError> {
        let layout = self.map.rebalance_telemetry();
        let slots = self.map.shard_count();
        let entries = self.map.len();
        let mut decision = self.plan(sample, &layout, slots, entries);
        if let ScaleDecision::Resize { target } = decision {
            let hotspot = target > slots
                && slots > 1
                && self.map.shard_stats().max_load >= entries - entries / 4;
            decision = self.confirm(target, self.map.rebalance_telemetry().generation, hotspot);
        }
        let mut worker = None;
        if self.enabled
            && let ScaleDecision::Resize { target } = decision
        {
            worker = self.map.spawn_rebalance_if_idle(
                target,
                self.config.rebalance.clone(),
                self.mode,
                Some(layout.generation),
            )?;
            if worker.is_none() {
                decision = ScaleDecision::Busy;
                self.streak = 0;
            }
        }
        Ok(ScaleReport { decision, worker })
    }
}

#[cfg(feature = "async")]
impl<K, V, S> AutoScaler<crate::AsyncShardedHashMap<K, V, S>>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
{
    /// Tokio equivalent of the synchronous tick. Worker startup requires an
    /// entered runtime. Cancellation never detaches an unsupervised worker.
    pub async fn tick(
        &mut self,
        sample: ScaleSample,
    ) -> Result<ScaleReport<crate::AsyncRebalanceHandle>, RebalanceError> {
        let layout = self.map.rebalance_telemetry();
        let slots = self.map.shard_count();
        let entries = self.map.len().await;
        let mut decision = self.plan(sample, &layout, slots, entries);
        if let ScaleDecision::Resize { target } = decision {
            let hotspot = target > slots
                && slots > 1
                && self.map.shard_stats().await.max_load >= entries - entries / 4;
            decision = self.confirm(target, self.map.rebalance_telemetry().generation, hotspot);
        }
        let mut worker = None;
        if self.enabled
            && let ScaleDecision::Resize { target } = decision
        {
            worker = self
                .map
                .spawn_rebalance_if_idle(
                    target,
                    self.config.rebalance.clone(),
                    self.mode,
                    Some(layout.generation),
                )
                .await?;
            if worker.is_none() {
                decision = ScaleDecision::Busy;
                self.streak = 0;
            }
        }
        Ok(ScaleReport { decision, worker })
    }
}
