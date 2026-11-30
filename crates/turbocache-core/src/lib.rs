pub mod backend;
pub mod config;
pub mod defer_write;
pub mod engine;
pub mod eviction;
pub mod l1;
pub mod l2;
pub mod metrics;
pub mod prefetch;

pub use backend::{BlockBackend, FileBlockBackend};
pub use config::{
    BlockSize, CacheStrategy, CacheTaskConfig, DeferWriteConfig, DeferWriteMode, GatherInterval,
    PrefetchConfig, TargetBackendConfig,
};
pub use engine::CacheEngine;
pub use metrics::{CacheMetrics, MetricsSnapshot};
