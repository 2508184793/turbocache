use crate::config::{DeferWriteConfig, DeferWriteMode};
use std::collections::VecDeque;
use std::time::Instant;

/// 延迟写入调度决策
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlushPlan {
    /// 只刷超过指定秒数的脏块；None 表示忽略年龄直接刷
    pub min_age_secs: Option<u64>,
    /// 本轮最多刷出多少块
    pub max_blocks: usize,
}

/// 实现 PrimoCache 全部 5 种延迟写入（Defer-Write）调度模式：
/// - Native: 到期即刷
/// - Intelligent: 到期刷 + 脏块达 90% 且系统空闲（或忽略忙闲）时提前刷出 15%
/// - IdleFlush: 到期刷 + 系统空闲时刷出全部脏块
/// - Buffer: 脏块达 40% 时后台刷盘，目标是保留 80% 可用写缓冲
/// - Average: 基于滑动时间窗口平滑写盘速率，避免 I/O 尖峰
pub struct DeferWriteScheduler {
    /// 记录最近 10 秒的写入块数采样 (timestamp, blocks_written)
    recent_writes: VecDeque<(Instant, usize)>,
}

impl DeferWriteScheduler {
    pub fn new() -> Self {
        Self {
            recent_writes: VecDeque::new(),
        }
    }

    pub fn record_incoming_write(&mut self, blocks: usize, now: Instant) {
        self.recent_writes.push_back((now, blocks));
        while let Some(&(ts, _)) = self.recent_writes.front() {
            if now.saturating_duration_since(ts).as_secs() > 10 {
                self.recent_writes.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn compute_plan(
        &self,
        cfg: &DeferWriteConfig,
        dirty_blocks: usize,
        dirty_ratio: f64,
        system_idle: bool,
    ) -> Option<FlushPlan> {
        if dirty_blocks == 0 {
            return None;
        }
        // 若延迟写入已关闭（如崩溃恢复或切回直写后），立即排空残留脏块，防止脏块滞留
        if !cfg.enabled {
            return Some(FlushPlan {
                min_age_secs: None,
                max_blocks: dirty_blocks,
            });
        }

        let effective_idle = system_idle || cfg.ignore_busy;

        match cfg.mode {
            DeferWriteMode::Native => Some(FlushPlan {
                min_age_secs: Some(cfg.latency_secs),
                max_blocks: dirty_blocks,
            }),
            DeferWriteMode::Intelligent => {
                if dirty_ratio >= 0.90 && effective_idle {
                    let trickle = ((dirty_blocks as f64) * 0.15).ceil() as usize;
                    Some(FlushPlan {
                        min_age_secs: None,
                        max_blocks: trickle.max(1),
                    })
                } else {
                    Some(FlushPlan {
                        min_age_secs: Some(cfg.latency_secs),
                        max_blocks: dirty_blocks,
                    })
                }
            }
            DeferWriteMode::IdleFlush => {
                if system_idle {
                    Some(FlushPlan {
                        min_age_secs: None,
                        max_blocks: dirty_blocks,
                    })
                } else {
                    Some(FlushPlan {
                        min_age_secs: Some(cfg.latency_secs),
                        max_blocks: dirty_blocks,
                    })
                }
            }
            DeferWriteMode::Buffer => {
                if dirty_ratio >= 0.40 && effective_idle {
                    // 刷出多余脏块，力争保持 ~80% 空闲写缓冲
                    let target_keep = ((dirty_blocks as f64) * (0.20 / dirty_ratio.max(0.20))) as usize;
                    let to_flush = dirty_blocks.saturating_sub(target_keep).max(1);
                    Some(FlushPlan {
                        min_age_secs: None,
                        max_blocks: to_flush,
                    })
                } else {
                    Some(FlushPlan {
                        min_age_secs: Some(cfg.latency_secs),
                        max_blocks: dirty_blocks,
                    })
                }
            }
            DeferWriteMode::Average => {
                let sum_recent: usize = self.recent_writes.iter().map(|(_, b)| *b).sum();
                let avg_per_sec = ((sum_recent as f64) / 10.0).ceil() as usize;
                let batch = avg_per_sec.max(4).min(dirty_blocks);
                if dirty_ratio >= 0.75 {
                    Some(FlushPlan {
                        min_age_secs: None,
                        max_blocks: batch,
                    })
                } else {
                    Some(FlushPlan {
                        min_age_secs: Some(cfg.latency_secs),
                        max_blocks: batch,
                    })
                }
            }
        }
    }
}

impl Default for DeferWriteScheduler {
    fn default() -> Self {
        Self::new()
    }
}
