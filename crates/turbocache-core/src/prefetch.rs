use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct PrefetchSnapshot {
    pub task_id: String,
    pub block_size: usize,
    pub hot_blocks: Vec<u64>,
}

/// 保存热点块快照（用于关机/停止后下次启动自动预热 L1 缓存）
pub fn save_snapshot(
    path: &Path,
    task_id: &str,
    block_size: usize,
    hot_blocks: Vec<u64>,
) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let snap = PrefetchSnapshot {
        task_id: task_id.to_string(),
        block_size,
        hot_blocks,
    };
    let json = serde_json::to_string_pretty(&snap)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    std::fs::write(path, json)
}

/// 加载热点块快照
pub fn load_snapshot(path: &Path, task_id: &str, block_size: usize) -> io::Result<Vec<u64>> {
    let raw = std::fs::read_to_string(path)?;
    let snap: PrefetchSnapshot =
        serde_json::from_str(&raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if snap.task_id == task_id && snap.block_size == block_size {
        Ok(snap.hot_blocks)
    } else {
        Ok(Vec::new())
    }
}
