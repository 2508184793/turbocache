use super::{l2_has_pending_log, same_path, AppState, L2StorageVolume};
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use turbocache_core::CacheEngine;

const MIB: u64 = 1_048_576;
const MAX_RECLAIM_MB: u64 = 256;

// A sparse cache may have valid blocks well beyond the sum of its live bytes.
// Only the unoccupied tail can be lent without evicting those blocks.
fn unused_tail_mb(size: u64, used: u64, reserve: u64, retained: u64) -> u64 {
    size.saturating_sub(used.saturating_add(reserve).max(retained))
}

fn fair_reclaim_mb(receiver: u64, donor: u64, fair: u64) -> u64 {
    fair.saturating_sub(receiver)
        .min(donor.saturating_sub(fair))
        .min(MAX_RECLAIM_MB)
}

struct Share {
    id: String,
    engine: Arc<CacheEngine>,
    size_mb: u64,
    used_mb: u64,
    new_cache_writes: bool,
    wants_more: bool,
    near_full: bool,
    can_resize: bool,
    inactive: bool,
}

impl AppState {
    /// Periodic pool accounting stays off the cache I/O path.
    pub fn redistribute_shared_l2(&self) {
        let Ok(_change) = self.config_change.try_lock() else {
            return;
        };
        let pools = self.l2_storages.lock().unwrap().clone();
        let mut previous = self.l2_auto_written.lock().unwrap();
        let mut samples = HashMap::new();
        for pool in pools.iter().filter(|pool| pool.shared) {
            let mut shares = Vec::new();
            {
                let tasks = self.tasks.lock().unwrap();
                for (id, task) in tasks.iter() {
                    let cfg = task.engine.config();
                    if !cfg.l2_enabled || !cfg.l2_auto_size || task.disconnect_failed
                        || !cfg.l2_storage_path.as_deref().is_some_and(|p| same_path(p, &pool.path))
                    {
                        continue;
                    }
                    #[cfg(windows)]
                    if task.uses_native_controls() {
                        continue;
                    }
                    let stats = task.engine.metrics_snapshot();
                    let inactive = task.device_offline
                        || task.safely_detached
                        || stats.l2_capacity_bytes == 0;
                    let (last_written, recently_changed) = previous.get(id).copied().unwrap_or_default();
                    let changed = stats.l2_written_bytes > last_written;
                    samples.insert(id.clone(), (stats.l2_written_bytes, changed));
                    let can_resize = stats.l1_dirty_blocks == 0 && stats.l2_dirty_blocks == 0
                        && (!inactive || !l2_has_pending_log(&cfg).unwrap_or(true));
                    let near_full = !inactive && !stats.paused
                        && stats.l2_free_bytes <= stats.l2_capacity_bytes / 5;
                    shares.push(Share {
                        id: id.clone(),
                        engine: Arc::clone(&task.engine),
                        size_mb: cfg.l2_size_mb,
                        used_mb: (stats.l2_used_bytes
                            + stats.l2_pending_gather_blocks as u64 * cfg.block_size.bytes() as u64)
                            .div_ceil(MIB),
                        new_cache_writes: changed,
                        wants_more: near_full && (changed || recently_changed),
                        near_full,
                        can_resize,
                        inactive,
                    });
                }
            }
            if let Err(err) = self.lend_l2_capacity(pool, &shares) {
                crate::log_util::log_info(&format!("[L2] 共享池「{}」调整失败：{err}", pool.name));
            }
        }
        *previous = samples;
    }

    fn lend_l2_capacity(&self, pool: &L2StorageVolume, shares: &[Share]) -> io::Result<()> {
        let inactive_space = shares.iter().any(|s| s.inactive && s.can_resize && s.size_mb > 1);
        let wants_space = |s: &Share| s.can_resize && (s.wants_more || (s.near_full && inactive_space));
        if !shares.iter().any(wants_space) {
            return Ok(());
        }
        let reserved = self.pool_reservations(&pool.path, None)?;
        if reserved > pool.size_mb {
            return Ok(());
        }
        let mut available = pool.size_mb - reserved;
        let total_auto_mb = shares.iter().map(|s| s.size_mb).sum::<u64>() + available;
        let fair_mb = total_auto_mb / shares.len() as u64;
        let reserve_mb = (fair_mb / 16).clamp(1, 256);
        let Some(receiver) = shares
            .iter()
            .filter(|s| wants_space(s))
            .min_by_key(|s| (!s.new_cache_writes, !s.wants_more, s.size_mb >= fair_mb, s.size_mb, &s.id))
        else {
            return Ok(());
        };

        let mut donors: Vec<_> = shares
            .iter()
            .filter(|s| s.id != receiver.id && s.can_resize)
            .collect();
        donors.sort_by(|a, b| a.id.cmp(&b.id));
        for donor in donors.iter().filter(|s| s.inactive) {
            available += self.lend_inactive_space(donor, 1, true)?;
        }

        // First exhaust safe tails across the entire pool. Recheck under the
        // engine operation lock in case a new read used the tail meanwhile.
        for donor in donors.iter().filter(|s| !s.inactive && receiver.wants_more) {
            let fair_deficit = fair_mb.saturating_sub(receiver.size_mb + available);
            if donor.size_mb <= donor.used_mb.saturating_add(reserve_mb)
                || (donor.wants_more && (fair_deficit == 0 || donor.size_mb <= fair_mb))
            {
                continue;
            }
            let mut amount = unused_tail_mb(
                donor.size_mb, donor.used_mb, reserve_mb, donor.engine.retained_l2_mb()?,
            );
            if donor.wants_more {
                amount = amount.min(fair_deficit).min(donor.size_mb.saturating_sub(fair_mb));
            }
            if amount == 0 {
                continue;
            }
            match donor.engine.try_resize_shared_l2(donor.size_mb - amount, Some(reserve_mb)) {
                Ok(()) => {
                    // Persist each shrink before growing another file. A crash here
                    // can leave space unassigned, but cannot overcommit the pool.
                    self.write_store(&self.persisted_store())?;
                    available += amount;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }

        // Wait for renewed cache pressure after lending unused space. Reclaim
        // from at most one inactive cache per pass, in small increments.
        if available == 0 && receiver.near_full && receiver.new_cache_writes {
            for donor in donors.iter().filter(|s| s.inactive && s.size_mb > 1) {
                let step_mb = (donor.size_mb / 16).clamp(1, MAX_RECLAIM_MB);
                available = self.lend_inactive_space(donor, donor.size_mb - step_mb, false)?;
                if available != 0 {
                    break;
                }
            }
        }
        // Reclaim live blocks from one online borrower only under renewed
        // pressure, with the same per-pass ceiling as disconnected caches.
        if available == 0 && receiver.new_cache_writes && receiver.size_mb < fair_mb {
            for donor in donors.iter().filter(|s| !s.inactive && s.size_mb > fair_mb) {
                let amount = fair_reclaim_mb(receiver.size_mb, donor.size_mb, fair_mb);
                match donor.engine.try_resize_shared_l2(donor.size_mb - amount, None) {
                    Ok(()) => {
                        self.write_store(&self.persisted_store())?;
                        available = amount;
                        break;
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(err) => return Err(err),
                }
            }
        }
        if available == 0 {
            return Ok(());
        }

        let new_size_mb = receiver.size_mb + available;
        let mut store = self.persisted_store();
        let cfg = store.tasks.iter_mut().find(|cfg| cfg.id == receiver.id).unwrap();
        cfg.l2_size_mb = new_size_mb;
        // Persist the larger limit before the engine can accept writes into it.
        self.write_store(&store)?;
        if let Err(err) = receiver.engine.try_resize_shared_l2(new_size_mb, None) {
            self.write_store(&self.persisted_store())?;
            if err.kind() != io::ErrorKind::WouldBlock {
                return Err(err);
            }
        }
        Ok(())
    }

    fn lend_inactive_space(&self, donor: &Share, target_mb: u64, preserve_read_cache: bool) -> io::Result<u64> {
        match donor.engine.try_shrink_inactive_shared_l2(target_mb, preserve_read_cache) {
            Ok(released) => {
                if released > 0 {
                    self.write_store(&self.persisted_store())?;
                }
                Ok(released)
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(0),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_tail_and_live_reclaim_use_separate_limits() {
        // Only 1 MiB is valid, but it occupies the 18th MiB of a 24 MiB cache.
        assert_eq!(unused_tail_mb(24, 1, 1, 18), 6);
        assert_eq!(unused_tail_mb(24, 1, 1, 24), 0);
        assert_eq!(unused_tail_mb(24, 18, 1, 18), 5);
        assert_eq!(fair_reclaim_mb(1024, 49 * 1024, 25 * 1024), 256);
        assert_eq!(fair_reclaim_mb(10, 19, 12), 2);
        assert_eq!(fair_reclaim_mb(1, 13, 12), 1);
    }
}
