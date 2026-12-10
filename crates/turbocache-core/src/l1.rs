use crate::eviction::AdaptiveLruLfu;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct CacheBlock {
    pub data: Vec<u8>,
    pub dirty: bool,
    pub dirty_gen: u64,
    pub first_dirty_at: Option<Instant>,
    pub last_write_at: Option<Instant>,
    pub write_hits: u32,
}

/// 一级物理内存缓存（L1 RAM Cache）
/// 支持：独立读写空间比例控制、脏块追踪、重复写合并、Lock Cache、写入后释放
pub struct L1RamCache {
    block_size: usize,
    max_blocks: usize,
    /// 可选读/写配额限制（对应 PrimoCache "Individual Read/Write Cache Space"）
    max_read_blocks: Option<usize>,
    max_write_blocks: Option<usize>,
    lock_cache_content: bool,

    blocks: HashMap<u64, CacheBlock>,
    dirty_set: HashSet<u64>,
    dirty_gen_seq: u64,
    evictor: AdaptiveLruLfu,
}

impl L1RamCache {
    pub fn new(
        block_size: usize,
        max_blocks: usize,
        read_ratio_percent: Option<u8>,
        lock_cache_content: bool,
    ) -> Self {
        let (max_read_blocks, max_write_blocks) = if let Some(r) = read_ratio_percent {
            let r_cap = ((max_blocks as u128) * (r.min(100) as u128) / 100) as usize;
            let w_cap = max_blocks.saturating_sub(r_cap);
            (Some(r_cap), Some(w_cap))
        } else {
            (None, None)
        };

        Self {
            block_size,
            max_blocks,
            max_read_blocks,
            max_write_blocks,
            lock_cache_content,
            blocks: HashMap::with_capacity(max_blocks.min(65536)),
            dirty_set: HashSet::new(),
            dirty_gen_seq: 0,
            evictor: AdaptiveLruLfu::new(max_blocks),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.max_blocks > 0
    }

    pub fn capacity_bytes(&self) -> u64 {
        (self.max_blocks * self.block_size) as u64
    }

    pub fn used_bytes(&self) -> u64 {
        (self.blocks.len() * self.block_size) as u64
    }

    pub fn dirty_block_count(&self) -> usize {
        self.dirty_set.len()
    }

    pub fn has_dirty_in_range(&self, start_bid: u64, end_bid: u64) -> bool {
        if self.dirty_set.is_empty() {
            return false;
        }
        self.dirty_set
            .iter()
            .any(|&bid| bid >= start_bid && bid <= end_bid)
    }

    pub fn dirty_bytes(&self) -> u64 {
        (self.dirty_set.len() * self.block_size) as u64
    }

    pub fn dirty_ratio(&self) -> f64 {
        let write_limit = self.max_write_blocks.unwrap_or(self.max_blocks).max(1);
        self.dirty_set.len() as f64 / write_limit as f64
    }

    pub fn contains(&self, block_id: u64) -> bool {
        self.blocks.contains_key(&block_id)
    }

    pub fn is_dirty(&self, block_id: u64) -> bool {
        self.dirty_set.contains(&block_id)
    }

    pub fn get(&mut self, block_id: u64) -> Option<&[u8]> {
        if self.blocks.contains_key(&block_id) {
            self.evictor.touch(block_id);
            return self.blocks.get(&block_id).map(|b| b.data.as_slice());
        }
        None
    }

    /// 插入一个干净的读缓存块；返回被淘汰的冷块 (block_id, data) 以便降级写入 L2
    pub fn insert_clean(&mut self, block_id: u64, data: Vec<u8>) -> Option<(u64, Vec<u8>)> {
        if !self.is_enabled() {
            return None;
        }
        if let Some(existing) = self.blocks.get_mut(&block_id) {
            if !existing.dirty {
                existing.data = data;
            }
            self.evictor.touch(block_id);
            return None;
        }

        // 若设置了独立读缓存上限，检查当前干净块数量
        if let Some(read_cap) = self.max_read_blocks {
            if read_cap == 0 {
                return None;
            }
            let clean_count = self.blocks.len().saturating_sub(self.dirty_set.len());
            if clean_count >= read_cap {
                let evicted = self.evict_one_clean();
                if evicted.is_none() {
                    return None;
                }
                self.blocks.insert(
                    block_id,
                    CacheBlock {
                        data,
                        dirty: false,
                        dirty_gen: 0,
                        first_dirty_at: None,
                        last_write_at: None,
                        write_hits: 0,
                    },
                );
                self.evictor.insert(block_id, false);
                return evicted;
            }
        }

        let mut evicted = None;
        if self.blocks.len() >= self.max_blocks {
            evicted = self.evict_one_clean();
            if evicted.is_none() {
                // 缓存被脏块或锁定热块占满，拒绝新读块入驻（保护脏数据）
                return None;
            }
        }

        self.blocks.insert(
            block_id,
            CacheBlock {
                data,
                dirty: false,
                dirty_gen: 0,
                first_dirty_at: None,
                last_write_at: None,
                write_hits: 0,
            },
        );
        self.evictor.insert(block_id, false);
        evicted
    }

    /// 写入脏块（用于 Defer-Write）。
    /// 返回 Ok((was_already_dirty, evicted_clean))：
    /// - was_already_dirty = true 表示重复写入合并（Trimmed Write!）
    /// - Err(()) 表示写缓存已满无法容纳新脏块，调用方应触发紧急刷盘/直通
    pub fn upsert_dirty(
        &mut self,
        block_id: u64,
        data: Vec<u8>,
        now: Instant,
    ) -> Result<(bool, Option<(u64, Vec<u8>)>), ()> {
        if !self.is_enabled() {
            return Err(());
        }

        if let Some(existing) = self.blocks.get_mut(&block_id) {
            let was_dirty = existing.dirty;
            if !was_dirty {
                if let Some(w_cap) = self.max_write_blocks {
                    if self.dirty_set.len() >= w_cap {
                        return Err(());
                    }
                }
            }
            self.dirty_gen_seq = self.dirty_gen_seq.wrapping_add(1).max(1);
            existing.data = data;
            existing.dirty = true;
            existing.dirty_gen = self.dirty_gen_seq;
            if existing.first_dirty_at.is_none() {
                existing.first_dirty_at = Some(now);
            }
            existing.last_write_at = Some(now);
            existing.write_hits = existing.write_hits.saturating_add(1);
            self.dirty_set.insert(block_id);
            self.evictor.touch(block_id);
            return Ok((was_dirty, None));
        }

        if let Some(w_cap) = self.max_write_blocks {
            if self.dirty_set.len() >= w_cap {
                return Err(());
            }
        }

        let mut evicted = None;
        if self.blocks.len() >= self.max_blocks {
            evicted = self.evict_one_clean();
            if evicted.is_none() {
                return Err(());
            }
        }

        self.dirty_gen_seq = self.dirty_gen_seq.wrapping_add(1).max(1);
        self.blocks.insert(
            block_id,
            CacheBlock {
                data,
                dirty: true,
                dirty_gen: self.dirty_gen_seq,
                first_dirty_at: Some(now),
                last_write_at: Some(now),
                write_hits: 1,
            },
        );
        self.dirty_set.insert(block_id);
        self.evictor.insert(block_id, false);
        Ok((false, evicted))
    }

    /// 写直通（Write-Through）时同步更新已存在的缓存块，避免脏读
    pub fn update_if_present(&mut self, block_id: u64, data: &[u8]) {
        if let Some(existing) = self.blocks.get_mut(&block_id) {
            existing.data.clear();
            existing.data.extend_from_slice(data);
            self.evictor.touch(block_id);
        }
    }

    /// 收集需要刷盘的脏块 (block_id, dirty_gen) 列表（支持按过期时间筛选或全部收集，并按 block_id 排序实现顺序写聚合！）
    pub fn collect_dirty_candidates(
        &self,
        min_age_secs: Option<u64>,
        max_count: usize,
        now: Instant,
    ) -> Vec<(u64, u64)> {
        let mut ids: Vec<(u64, u64)> = self
            .dirty_set
            .iter()
            .filter_map(|&bid| {
                let b = self.blocks.get(&bid)?;
                if let Some(min_age) = min_age_secs {
                    let t = b.first_dirty_at?;
                    if now.saturating_duration_since(t).as_secs() < min_age {
                        return None;
                    }
                }
                Some((bid, b.dirty_gen))
            })
            .collect();
        // 按块号升序排序：将随机小写入合并为连续顺序写入，大幅提升 HDD 吞吐！
        ids.sort_unstable_by_key(|(bid, _)| *bid);
        if ids.len() > max_count {
            ids.truncate(max_count);
        }
        ids
    }

    pub fn clone_block_data(&self, block_id: u64) -> Option<Vec<u8>> {
        self.blocks.get(&block_id).map(|b| b.data.clone())
    }

    /// 脏块成功落盘后标记干净（严格校验 dirty_gen，防止刷盘期间前台新覆写被误清或误删！）
    pub fn mark_flushed(&mut self, block_id: u64, expected_gen: u64, free_on_written: bool) {
        let Some(cur_gen) = self.blocks.get(&block_id).map(|b| b.dirty_gen) else {
            self.dirty_set.remove(&block_id);
            return;
        };
        if cur_gen != expected_gen {
            return;
        }
        self.dirty_set.remove(&block_id);
        if free_on_written || self.max_read_blocks == Some(0) {
            self.blocks.remove(&block_id);
            self.evictor.remove(block_id);
        } else if let Some(b) = self.blocks.get_mut(&block_id) {
            b.dirty = false;
            b.first_dirty_at = None;
            b.last_write_at = None;
        }
    }

    /// 处理 TRIM / Discard：丢弃失效块
    pub fn discard_block(&mut self, block_id: u64) -> bool {
        self.dirty_set.remove(&block_id);
        self.evictor.remove(block_id);
        self.blocks.remove(&block_id).is_some()
    }

    pub(crate) fn discard_file_blocks(&mut self, start: u64, end: u64) -> u64 {
        let ids: Vec<_> = self
            .blocks
            .keys()
            .copied()
            .filter(|id| (start..end).contains(id))
            .collect();
        for &id in &ids {
            self.discard_block(id);
        }
        ids.len() as u64
    }

    /// 清空全部干净块（调用方需先 flush 脏块）
    pub fn clear_clean(&mut self) {
        let dirty = self.dirty_set.clone();
        self.blocks.retain(|bid, _| dirty.contains(bid));
        self.evictor.clear();
        for &bid in &dirty {
            self.evictor.insert(bid, false);
        }
    }

    pub fn clear_all(&mut self) {
        self.blocks.clear();
        self.dirty_set.clear();
        self.evictor.clear();
    }

    pub fn top_hot_blocks(&self, limit: usize) -> Vec<u64> {
        self.evictor.top_hot_blocks(limit)
    }

    fn evict_one_clean(&mut self) -> Option<(u64, Vec<u8>)> {
        let dirty = &self.dirty_set;
        let victim = self
            .evictor
            .select_victim(self.lock_cache_content, |bid| !dirty.contains(&bid))?;
        self.blocks.remove(&victim).map(|b| (victim, b.data))
    }
}
