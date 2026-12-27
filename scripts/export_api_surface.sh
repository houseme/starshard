#!/usr/bin/env bash
set -euo pipefail

out_file="${1:-/tmp/starshard_api_surface.txt}"

rg -n "^(pub (struct|enum|trait|type|const|mod|use)|\s*pub (async )?fn )" \
  src/entry.rs \
  src/async_entry.rs \
  src/lib.rs \
  src/advanced.rs \
  src/loading.rs \
  src/snapshot.rs \
  src/error.rs \
  src/core/try_write.rs \
  src/core/sync_impl/rebalance_impl.rs \
  src/core/async_impl/rebalance_impl.rs \
  src/core/try_read.rs \
  src/autoscale.rs \
  src/profiling.rs \
  src/ttl/capacity.rs \
  src/ttl.rs \
  src/persistence/group.rs \
  src/persistence/incremental.rs \
  src/persistence.rs \
  src/core/replication/durable.rs \
  src/eviction.rs \
  src/core/sync_impl.rs \
  src/core/async_impl.rs \
  src/serde/async_snapshot.rs > "$out_file"

echo "API surface exported to: $out_file"
