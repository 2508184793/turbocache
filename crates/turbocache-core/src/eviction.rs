use std::collections::{HashMap, HashSet, VecDeque};

/// 融合 LRU + LFU 的两段式自适应缓存淘汰策略（SLRU + 频率衰减）
///
/// 设计要点（对应 PrimoCache 的抗顺序扫描冲刷淘汰算法）：
/// - Probation（观察区，占 25%）：新载入的块先进入观察区，单次顺序大文件扫描只会冲刷观察区
/// - Protected（热点保护区，占 75%）：被再次命中的块晋升到保护区，避免被一次性冷数据挤出
/// - 频率衰减（Aging）：每经过一定访问周期，所有热块的频次右移衰减，防止历史冷块长期霸占
/// - Lock Cache 支持：锁定模式下已进入保护区的热块拒绝被冷数据淘汰
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    Probation,
    Protected,
}

#[derive(Debug, Clone)]
struct MetaEntry {
    segment: Segment,
    freq: u16,
    last_tick: u64,
    pinned: bool,
}

#[derive(Debug)]
pub struct AdaptiveLruLfu {
    capacity: usize,
    protected_limit: usize,
    protected_count: usize,
    tick: u64,
    aging_interval: u64,
    entries: HashMap<u64, MetaEntry>,
    probation: VecDeque<u64>,
    protected: VecDeque<u64>,
}

impl AdaptiveLruLfu {
    pub fn new(capacity: usize) -> Self {
        let protected_limit = ((capacity as f64) * 0.75).round() as usize;
        let aging_interval = (capacity.max(64) as u64) * 4;
        Self {
            capacity,
            protected_limit,
            protected_count: 0,
            tick: 0,
            aging_interval,
            entries: HashMap::with_capacity(capacity.min(65536)),
            probation: VecDeque::new(),
            protected: VecDeque::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, block_id: u64) -> bool {
        self.entries.contains_key(&block_id)
    }

    /// 记录一次访问（读或写命中），提升热度并可能从观察区晋升到热点保护区
    pub fn touch(&mut self, block_id: u64) {
        self.tick = self.tick.wrapping_add(1);
        self.maybe_age();

        if let Some(entry) = self.entries.get_mut(&block_id) {
            entry.freq = entry.freq.saturating_add(1);
            entry.last_tick = self.tick;
            if entry.segment == Segment::Probation && entry.freq >= 2 {
                entry.segment = Segment::Protected;
                self.protected_count += 1;
                self.protected.push_back(block_id);
                self.rebalance_protected();
            } else if entry.segment == Segment::Protected {
                self.protected.push_back(block_id);
            } else {
                self.probation.push_back(block_id);
            }
            self.compact_queues_if_needed();
        }
    }

    /// 插入一个新块到观察区
    pub fn insert(&mut self, block_id: u64, pinned: bool) {
        self.tick = self.tick.wrapping_add(1);
        self.maybe_age();

        if self.entries.contains_key(&block_id) {
            self.touch(block_id);
            return;
        }
        self.entries.insert(
            block_id,
            MetaEntry {
                segment: Segment::Probation,
                freq: 1,
                last_tick: self.tick,
                pinned,
            },
        );
        self.probation.push_back(block_id);
        self.compact_queues_if_needed();
    }

    pub fn remove(&mut self, block_id: u64) {
        if let Some(meta) = self.entries.remove(&block_id) {
            if meta.segment == Segment::Protected {
                self.protected_count = self.protected_count.saturating_sub(1);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.probation.clear();
        self.protected.clear();
        self.protected_count = 0;
        self.tick = 0;
    }

    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.protected_limit = ((capacity as f64) * 0.75).round() as usize;
        self.aging_interval = (capacity.max(64) as u64) * 4;
        self.rebalance_protected();
    }

    /// 选择一个可淘汰的块（跳过脏块由调用方通过 can_evict 谓词控制，支持 Lock Cache）
    pub fn select_victim<F>(&mut self, lock_protected: bool, mut can_evict: F) -> Option<u64>
    where
        F: FnMut(u64) -> bool,
    {
        // 1. 优先从 Probation（观察区）头部找最久未用且频次最低的候选
        let mut scanned = 0usize;
        let max_scan = self.probation.len().min(64);
        let mut best: Option<(u64, u16, u64)> = None;
        let mut requeue = Vec::new();

        while scanned < max_scan {
            let Some(bid) = self.probation.pop_front() else {
                break;
            };
            scanned += 1;
            let Some(meta) = self.entries.get(&bid) else {
                continue;
            };
            if meta.segment != Segment::Probation {
                continue;
            }
            if meta.pinned || !can_evict(bid) {
                requeue.push(bid);
                continue;
            }
            // 综合考量频次与最近访问时间（LFU + LRU）
            match best {
                None => best = Some((bid, meta.freq, meta.last_tick)),
                Some((prev_bid, prev_freq, prev_tick)) => {
                    if (meta.freq, meta.last_tick) < (prev_freq, prev_tick) {
                        requeue.push(prev_bid);
                        best = Some((bid, meta.freq, meta.last_tick));
                    } else {
                        requeue.push(bid);
                    }
                }
            }
        }
        for bid in requeue {
            self.probation.push_back(bid);
        }
        if let Some((victim, _, _)) = best {
            self.entries.remove(&victim);
            return Some(victim);
        }

        // 2 & 3. 未锁定热点区时，退而求其次从 Protected 头部选择最冷块
        if !lock_protected {
            let max_prot_scan = self.protected.len().min(64);
            let mut prot_best: Option<(u64, u16, u64)> = None;
            let mut prot_requeue = Vec::new();
            for _ in 0..max_prot_scan {
                let Some(bid) = self.protected.pop_front() else {
                    break;
                };
                let Some(meta) = self.entries.get(&bid) else {
                    continue;
                };
                if meta.segment != Segment::Protected {
                    continue;
                }
                if meta.pinned || !can_evict(bid) {
                    prot_requeue.push(bid);
                    continue;
                }
                match prot_best {
                    None => prot_best = Some((bid, meta.freq, meta.last_tick)),
                    Some((prev_bid, prev_freq, prev_tick)) => {
                        if (meta.freq, meta.last_tick) < (prev_freq, prev_tick) {
                            prot_requeue.push(prev_bid);
                            prot_best = Some((bid, meta.freq, meta.last_tick));
                        } else {
                            prot_requeue.push(bid);
                        }
                    }
                }
            }
            for bid in prot_requeue {
                self.protected.push_back(bid);
            }
            if let Some((victim, _, _)) = prot_best {
                if let Some(meta) = self.entries.remove(&victim) {
                    if meta.segment == Segment::Protected {
                        self.protected_count = self.protected_count.saturating_sub(1);
                    }
                }
                return Some(victim);
            }
        }

        // 4. 全表兜底扫描（处理队列稀疏情况）
        let fallback = self
            .entries
            .iter()
            .filter(|(&bid, m)| {
                !m.pinned && !(lock_protected && m.segment == Segment::Protected) && can_evict(bid)
            })
            .min_by_key(|(_, m)| (m.freq, m.last_tick))
            .map(|(&bid, _)| bid);

        if let Some(victim) = fallback {
            if let Some(meta) = self.entries.remove(&victim) {
                if meta.segment == Segment::Protected {
                    self.protected_count = self.protected_count.saturating_sub(1);
                }
            }
        }
        fallback
    }

    /// 导出最热的 Top-N 块 ID（用于 Prefetch Last Cache 开机预取）
    pub fn top_hot_blocks(&self, limit: usize) -> Vec<u64> {
        let mut items: Vec<(u64, u8, u16, u64)> = self
            .entries
            .iter()
            .map(|(&bid, m)| {
                let seg_score = if m.segment == Segment::Protected { 1 } else { 0 };
                (bid, seg_score, m.freq, m.last_tick)
            })
            .collect();
        items.sort_by(|a, b| (b.1, b.2, b.3).cmp(&(a.1, a.2, a.3)));
        items.into_iter().take(limit).map(|x| x.0).collect()
    }

    fn rebalance_protected(&mut self) {
        while self.protected_count > self.protected_limit {
            let Some(bid) = self.protected.pop_front() else {
                break;
            };
            if let Some(meta) = self.entries.get_mut(&bid) {
                if meta.segment == Segment::Protected {
                    meta.segment = Segment::Probation;
                    self.probation.push_back(bid);
                    self.protected_count = self.protected_count.saturating_sub(1);
                }
            }
        }
    }

    fn maybe_age(&mut self) {
        if self.aging_interval > 0 && self.tick % self.aging_interval == 0 {
            for meta in self.entries.values_mut() {
                meta.freq = (meta.freq >> 1).max(1);
            }
        }
    }

    fn compact_queues_if_needed(&mut self) {
        let limit = self.capacity.max(64) * 4;
        if self.probation.len() > limit {
            Self::dedup_queue(&mut self.probation, &self.entries, Segment::Probation);
        }
        if self.protected.len() > limit {
            Self::dedup_queue(&mut self.protected, &self.entries, Segment::Protected);
        }
    }

    /// 从后往前去重，仅保留每个块在其所属分段中的最新一条记录，防止热读队列无限膨胀
    fn dedup_queue(queue: &mut VecDeque<u64>, entries: &HashMap<u64, MetaEntry>, seg: Segment) {
        let mut seen = HashSet::with_capacity(entries.len());
        let mut kept = Vec::with_capacity(entries.len());
        for &bid in queue.iter().rev() {
            if matches!(entries.get(&bid), Some(m) if m.segment == seg) && seen.insert(bid) {
                kept.push(bid);
            }
        }
        kept.reverse();
        queue.clear();
        queue.extend(kept);
    }
}
