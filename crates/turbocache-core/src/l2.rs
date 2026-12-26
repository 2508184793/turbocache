use crate::config::GatherInterval;
use crate::eviction::AdaptiveLruLfu;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const L2_INDEX_MAGIC: &str = "TURBOCACHE_L2_INDEX_V1";
const L2_BIN_INDEX_MAGIC: &[u8; 8] = b"TCL2IDX2";
const L2_WAL_FRAME_MAGIC: &[u8; 4] = b"TCWL";
const WAL_OP_DIRTY: u8 = 1;
const WAL_OP_CLEAN: u8 = 2;
const WAL_OP_DISCARD: u8 = 3;

fn publish_durable_file(from: &Path, to: &Path, replace_existing: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        }
        const MOVEFILE_WRITE_THROUGH: u32 = 8;
        const MOVEFILE_REPLACE_EXISTING: u32 = 1;
        let flags = MOVEFILE_WRITE_THROUGH
            | if replace_existing { MOVEFILE_REPLACE_EXISTING } else { 0 };
        let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
        let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = replace_existing;
        std::fs::rename(from, to)?;
        File::open(to.parent().expect("recovery directory"))?.sync_all()
    }
}

/// Publish a fully written cache metadata file without truncating the previous version on failure.
pub fn replace_cache_metadata(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    let mut file = File::create(&tmp_path)?;
    let result = file.write_all(contents).and_then(|_| file.sync_all());
    drop(file);
    let result = result.and_then(|_| publish_durable_file(&tmp_path, path, true));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp_path);
    }
    result
}

const fn crc32_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < table.len() {
        let mut crc = byte as u32;
        let mut bit = 0;
        while bit < 8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
}

pub fn crc32_ieee(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = crc32_table();
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc = (crc >> 8) ^ TABLE[((crc as u8) ^ b) as usize];
    }
    !crc
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn failed_index_publish_keeps_the_previous_index() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        let root = std::env::temp_dir().join(format!("turbocache-index-replace-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let mut cache = L2SsdCache::open_or_create(
            "replace-test", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        let original = std::fs::read(&cache.index_path).unwrap();
        let tmp = root.join("cache.tcl2.idx.bin.tmp");
        std::fs::create_dir(&tmp).unwrap();
        cache.write_block_now(0, &[0xab; 4096]).unwrap();
        assert!(cache.shutdown_cleanly().is_err());
        assert_eq!(std::fs::read(&cache.index_path).unwrap(), original);
        std::fs::remove_dir(&tmp).unwrap();
        cache.shutdown_cleanly().unwrap();
        assert_eq!(L2SsdCache::load_binary_index(&cache.index_path, "replace-test", 4096, 256).unwrap().len(), 1);
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_groups_never_alias_and_respect_new_data() {
        let mut zeros = ZeroBlocks::default();
        zeros.insert(7);
        let other = (8193 * 64) + 7;
        assert!(!zeros.contains(other));
        zeros.insert(other);
        assert!(!zeros.contains(7));
        zeros.remove(7);
        assert!(zeros.contains(other));
        zeros.discard_range(other, other + 1);
        assert!(!zeros.contains(other));
        zeros.insert(1 << 40);
        zeros.discard_range(1 << 40, 2 << 40);
        assert!(!zeros.contains(1 << 40));
    }

    #[test]
    fn busy_gather_drains_backlog_and_cancels_stale_reads() {
        let root = std::env::temp_dir().join(format!("tc-gather-busy-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cache = L2SsdCache::open_or_create(
            "busy", &root.join("cache.tcl2"), 1, 4096, Some(100), GatherInterval::Slow, true,
        ).unwrap();
        cache.sample_gather(8 * 4096);
        for id in 0..5 {
            cache.enqueue_gather(id, vec![id as u8; 4096]);
        }
        assert!(!cache.should_gather_now(false));
        cache.enqueue_gather(5, vec![5; 4096]);
        let batch = cache.begin_gather_batch(false, false, 2).unwrap();
        assert_eq!(cache.gather_data(1).unwrap()[0], 1);
        cache.discard_file_blocks(1, 3).unwrap();
        cache.enqueue_gather(1, vec![42; 4096]);
        let generation = batch.clear_generation;
        let results = L2SsdCache::execute_gather_batch(batch);
        cache.commit_gather_batch(generation, results);
        assert!(!cache.contains_block(1));
        assert!(!cache.contains(2));
        assert_eq!(cache.gather_data(1).unwrap()[0], 42);
        assert_eq!(cache.process_gather(false, false, 2).unwrap(), 8192);
        assert_eq!(cache.process_gather(false, false, 2).unwrap(), 8192);
        assert_eq!(cache.read_block(1).unwrap().unwrap()[0], 42);
        assert_eq!(cache.pending_gather_count(), 0);

        for id in 10..19 {
            cache.enqueue_gather(id, vec![0; 4096]);
        }
        assert_eq!(cache.gather_dropped_bytes, 4096);
        assert!(!cache.contains(10));
        let batch = cache.begin_gather_batch(false, false, 1).unwrap();
        let (slot, id, _) = batch.staged[0];
        cache.commit_gather_batch(batch.clear_generation, vec![(vec![(slot, id)], 4096, false)]);
        assert_eq!(cache.gather_failed_bytes, 4096);
        assert!(!cache.contains(id));
        drop(batch);
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_shutdown_saves_all_waiting_read_blocks() {
        let root = std::env::temp_dir().join(format!("turbocache-shutdown-gather-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let open = || L2SsdCache::open_or_create(
            "gather-test", &storage, 8, 4096, Some(100), GatherInterval::Instant, true,
        ).unwrap();
        let mut cache = open();
        for block in 0..1025 {
            cache.enqueue_gather(block, vec![0x6d; 4096]);
        }
        cache.shutdown_cleanly().unwrap();
        drop(cache);
        let mut cache = open();
        assert_eq!(cache.used_bytes(), 1025 * 4096);
        assert_eq!(cache.read_block(1024).unwrap(), Some(vec![0x6d; 4096]));
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_index_does_not_restore_truncated_slots_after_growth() {
        let root = std::env::temp_dir().join(format!("turbocache-truncated-index-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mib = 1_048_576;
        let block_size = 512 * 1024;
        let data = vec![0xa5; block_size];
        for resize_through_service in [true, false] {
            let storage = root.join(format!("cache-{resize_through_service}.tcl2"));
            let open = || L2SsdCache::open_or_create(
                "resize-test", &storage, 2, block_size, None, GatherInterval::Instant, true,
            ).unwrap();
            let mut cache = open();
            for block in 0..4 {
                cache.write_block_now(block, &data).unwrap();
            }
            cache.shutdown_cleanly().unwrap();
            drop(cache);

            let file = OpenOptions::new().write(true).open(&storage).unwrap();
            if resize_through_service {
                L2SsdCache::truncate_storage_file(&storage, mib).unwrap();
                file.set_len(2 * mib).unwrap();
            } else {
                // An older release truncated the data file and left the old index behind.
                file.set_len(mib).unwrap();
            }
            drop(file);
            let mut cache = open();
            assert_eq!(cache.read_block(0).unwrap().as_deref(), Some(data.as_slice()));
            assert_eq!(cache.read_block(1).unwrap().as_deref(), Some(data.as_slice()));
            assert!(cache.read_block(2).unwrap().is_none());
            assert!(cache.read_block(3).unwrap().is_none());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn truncated_dirty_slot_stops_recovery_without_growing_or_discarding_the_log() {
        let root = std::env::temp_dir().join(format!("turbocache-truncated-dirty-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let block_size = 512 * 1024;
        let open = || L2SsdCache::open_or_create(
            "dirty-resize-test", &storage, 2, block_size, None, GatherInterval::Instant, true,
        );
        let mut cache = open().unwrap();
        let data = vec![0xcc; block_size];
        let plan = cache.prepare_dirty_write(&[(0, &data), (1, &data), (2, &data)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan).unwrap();
        cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
        let wal = L2SsdCache::wal_path_for(&storage);
        let original_wal = std::fs::read(&wal).unwrap();
        drop(cache);
        OpenOptions::new().write(true).open(&storage).unwrap().set_len(1_048_576).unwrap();
        assert!(matches!(open(), Err(err) if err.kind() == io::ErrorKind::InvalidData));
        assert_eq!(std::fs::metadata(storage).unwrap().len(), 1_048_576);
        assert_eq!(std::fs::read(wal).unwrap(), original_wal);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unmapped_dirty_block_is_retired_only_after_backup_is_written() {
        let root = std::env::temp_dir().join(format!("turbocache-orphaned-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let mut cache = L2SsdCache::open_or_create(
            "orphan-test", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        let keep = [0x44; 4096];
        let orphan = [0xab; 4096];
        let plan = cache.prepare_dirty_write(&[(1, &keep), (2, &orphan)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan).unwrap();
        cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
        assert!(cache.quarantine_unmapped_writes(&storage, |offset| offset == 8192).is_err());
        assert_eq!(cache.dirty_block_count(), 2);
        let (count, backup) = cache.quarantine_unmapped_writes(
            &root.join("backups"), |offset| offset == 8192,
        ).unwrap().unwrap();
        let bytes = std::fs::read(backup).unwrap();
        assert_eq!(&bytes[..8], b"TCORPH01");
        assert_eq!(&bytes[bytes.len() - 4096..], &orphan);
        assert_eq!(count, 1);
        assert!(cache.is_dirty(1));
        assert!(!cache.is_dirty(2));
        drop(cache);
        let reopened = L2SsdCache::open_or_create(
            "orphan-test", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        assert!(reopened.is_dirty(1));
        assert!(!reopened.is_dirty(2));
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dirty_write_wal_failure_rejects_commit_and_releases_slots() {
        let root = std::env::temp_dir().join(format!("turbocache-wal-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let mut cache = L2SsdCache::open_or_create(
            "wal-fail", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();

        let wal_path = L2SsdCache::wal_path_for(&cache.data_path);
        // 用只读句柄替换 wal_file，稳定模拟 WAL 写入失败（如权限/锁/磁盘错误）
        let ro_wal = OpenOptions::new().read(true).open(&wal_path).unwrap();
        cache.replace_wal_file_for_test(ro_wal);

        let data0 = [0x11; 4096];
        let data1 = [0x22; 4096];
        let plan = cache.prepare_dirty_write(&[(10, &data0), (11, &data1)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan).unwrap();

        let err = cache.commit_dirty_write(plan, true, Instant::now()).unwrap_err();
        assert_eq!(cache.dirty_block_count(), 0, "WAL 写入失败不得提交脏块（err={err}）");
        assert_eq!(cache.used_bytes(), 0, "WAL 写入失败不得提交槽位映射");
        assert_eq!(cache.free_slots_len(), 2, "预留的 2 个槽位必须全部归还");
        assert!(!cache.is_dirty(10));
        assert!(!cache.is_dirty(11));

        // 恢复可写 WAL 后，后续写入应正常提交且重启可恢复
        let rw_wal = OpenOptions::new().read(true).write(true).open(&wal_path).unwrap();
        cache.replace_wal_file_for_test(rw_wal);
        let plan2 = cache.prepare_dirty_write(&[(10, &data0)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan2).unwrap();
        let (total, _) = cache.commit_dirty_write(plan2, true, Instant::now()).unwrap();
        assert_eq!(total, 1);
        assert_eq!(cache.dirty_block_count(), 1);
        cache.sync_dirty_wal().unwrap();
        drop(cache);

        let reopened = L2SsdCache::open_or_create(
            "wal-fail", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        assert!(reopened.is_dirty(10));
        assert!(!reopened.is_dirty(11));
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flush_clean_wal_failure_retains_dirty_flag_and_prevents_slot_reuse() {
        let root = std::env::temp_dir().join(format!("turbocache-clean-wal-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let mut cache = L2SsdCache::open_or_create(
            "clean-wal-fail", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();

        let aa = [0xAA; 4096];
        let bb = [0xBB; 4096];
        let cc = [0xCC; 4096];
        let plan = cache.prepare_dirty_write(&[(1, &aa), (2, &bb)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan).unwrap();
        cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
        cache.sync_dirty_wal().unwrap();

        let slot1 = cache.block_to_slot[&1];
        let gen1 = cache.dirty_blocks[&1].1;
        let wal_path = L2SsdCache::wal_path_for(&cache.data_path);
        let ro_wal = OpenOptions::new().read(true).open(&wal_path).unwrap();
        cache.replace_wal_file_for_test(ro_wal);

        // 刷盘完成日志写入失败：必须返回 Err，保留脏标记且绝不回收 slot1！
        assert!(cache.mark_dirty_flushed_batch(&[(1, gen1)], true).is_err());
        assert!(cache.is_dirty(1), "WAL 失败后旧块必须仍保持脏状态");
        assert_eq!(cache.dirty_block_count(), 2);
        assert_eq!(cache.block_to_slot.get(&1).copied(), Some(slot1));
        assert_eq!(cache.free_slots_len(), 0, "旧块槽位绝不能进入空闲队列被新块复用");

        // discard_block 遇到 WAL 写入失败也必须保留脏标记与槽位
        assert!(cache.discard_block(1).is_err());
        assert!(cache.is_dirty(1));
        assert_eq!(cache.block_to_slot.get(&1).copied(), Some(slot1));

        // 恢复 WAL 写入权限后写入新块 CC：新块不能复用 slot1；模拟断电重启后旧块 1 仍是 AA（绝不会被 CC 污染）
        let rw_wal = OpenOptions::new().read(true).write(true).open(&wal_path).unwrap();
        cache.replace_wal_file_for_test(rw_wal);
        let plan_cc = cache.prepare_dirty_write(&[(3, &cc)]).unwrap();
        L2SsdCache::execute_dirty_write(&plan_cc).unwrap();
        cache.commit_dirty_write(plan_cc, true, Instant::now()).unwrap();
        let slot3 = cache.block_to_slot[&3];
        assert_ne!(slot3, slot1, "新块绝不能复用尚未写完 CLEAN 日志的旧槽位");
        cache.sync_dirty_wal().unwrap();
        drop(cache);

        let reopened = L2SsdCache::open_or_create(
            "clean-wal-fail", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        assert!(reopened.is_dirty(1));
        assert!(reopened.is_dirty(2));
        assert!(reopened.is_dirty(3));
        let mut buf = vec![0u8; 4096];
        let off1 = (reopened.block_to_slot[&1] as u64) * 4096;
        pread_exact(&reopened.file, off1, &mut buf).unwrap();
        assert_eq!(buf, aa, "重启后块 1 必须仍是 AA，不能读到 CC");
        let off3 = (reopened.block_to_slot[&3] as u64) * 4096;
        pread_exact(&reopened.file, off3, &mut buf).unwrap();
        assert_eq!(buf, cc);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_wal_tail_is_repaired_on_open_so_subsequent_writes_recover() {
        let root = std::env::temp_dir().join(format!("turbocache-wal-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let aa = [0xAA; 4096];
        let dd = [0xDD; 4096];

        // 1. 首次写入块 1 并同步 WAL，模拟崩溃退出
        let wal_path;
        let valid_len;
        {
            let mut cache = L2SsdCache::open_or_create(
                "wal-tail", &storage, 1, 4096, None, GatherInterval::Instant, true,
            ).unwrap();
            wal_path = L2SsdCache::wal_path_for(&cache.data_path);
            let plan = cache.prepare_dirty_write(&[(1, &aa)]).unwrap();
            L2SsdCache::execute_dirty_write(&plan).unwrap();
            cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
            cache.sync_dirty_wal().unwrap();
            valid_len = std::fs::metadata(&wal_path).unwrap().len();
        }

        // 2. 人为追加半条损坏的 WAL 残尾（模拟写帧中途断电）
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            f.write_all(L2_WAL_FRAME_MAGIC).unwrap();
            f.write_all(b"\x01\x01\x00").unwrap();
            f.sync_data().unwrap();
        }
        assert!(std::fs::metadata(&wal_path).unwrap().len() > valid_len);

        // 3. 首次重启：应恢复块 1，并且立刻将 WAL 截断修复到有效帧末尾，随后新写入块 2 也正常落盘
        {
            let mut cache = L2SsdCache::open_or_create(
                "wal-tail", &storage, 1, 4096, None, GatherInterval::Instant, true,
            ).unwrap();
            assert!(cache.is_dirty(1));
            assert_eq!(
                std::fs::metadata(&wal_path).unwrap().len(),
                valid_len,
                "打开时必须将损坏尾部截断并同步到最后一条有效记录末尾"
            );

            let plan2 = cache.prepare_dirty_write(&[(2, &dd)]).unwrap();
            L2SsdCache::execute_dirty_write(&plan2).unwrap();
            cache.commit_dirty_write(plan2, true, Instant::now()).unwrap();
            cache.sync_dirty_wal().unwrap();
            // 再次模拟异常退出（不调用 shutdown_cleanly）
        }

        // 4. 第二次重启：旧块 1 和残尾修复后新写的块 2 必须全部恢复！
        let reopened = L2SsdCache::open_or_create(
            "wal-tail", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        assert!(reopened.is_dirty(1), "第二次重启必须保留旧块 1");
        assert!(reopened.is_dirty(2), "第二次重启必须恢复残尾修复后写入的新块 2");
        let mut buf = vec![0u8; 4096];
        let off1 = (reopened.block_to_slot[&1] as u64) * 4096;
        pread_exact(&reopened.file, off1, &mut buf).unwrap();
        assert_eq!(buf, aa);
        let off2 = (reopened.block_to_slot[&2] as u64) * 4096;
        pread_exact(&reopened.file, off2, &mut buf).unwrap();
        assert_eq!(buf, dd);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn damaged_wal_frame_preserves_the_entire_log() {
        let root = std::env::temp_dir().join(format!("tc-wal-crc-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let open = || L2SsdCache::open_or_create(
            "wal-crc", &storage, 1, 4096, None, GatherInterval::Instant, true,
        );
        let mut cache = open().unwrap();
        let wal = cache.wal_path.clone();
        for id in 0..3 {
            let plan = cache.prepare_dirty_write(&[(id, &[4; 4096])]).unwrap();
            L2SsdCache::execute_dirty_write(&plan).unwrap();
            cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
        }
        cache.sync_dirty_wal().unwrap();
        drop(cache);
        let original = std::fs::read(&wal).unwrap();
        let frame = original.len() / 3;
        for offset in [0, frame + 4, frame + 5, frame + 13, original.len() - 1] {
            let mut damaged = original.clone();
            damaged[offset] ^= 0x80;
            std::fs::write(&wal, &damaged).unwrap();
            assert_eq!(open().err().unwrap().kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read(&wal).unwrap(), damaged);
        }
        std::fs::write(&wal, original).unwrap();
        assert_eq!(open().unwrap().dirty_block_count(), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unclean_binary_index_prevents_stale_legacy_slot_reuse() {
        let root = std::env::temp_dir().join(format!("tc-legacy-unclean-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let open = || L2SsdCache::open_or_create(
            "legacy", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        let mut cache = open();
        cache.write_block_now(42, &[9; 4096]).unwrap();
        let legacy = L2IndexFile {
            magic: L2_INDEX_MAGIC.into(), task_id: "legacy".into(),
            block_size: 4096, max_slots: 256, clean_shutdown: true,
            mapping: vec![(1, 0)],
        };
        std::fs::write(&cache.legacy_json_index_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        drop(cache);
        assert!(open().read_block(1).unwrap().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_wal_on_open_fails_without_truncating_pending_writes() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!("turbocache-wal-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let storage = root.join("cache.tcl2");
        let ee = [0xEE; 4096];

        let wal_path;
        let wal_len;
        {
            let mut cache = L2SsdCache::open_or_create(
                "wal-lock", &storage, 1, 4096, None, GatherInterval::Instant, true,
            ).unwrap();
            wal_path = L2SsdCache::wal_path_for(&cache.data_path);
            let plan = cache.prepare_dirty_write(&[(5, &ee)]).unwrap();
            L2SsdCache::execute_dirty_write(&plan).unwrap();
            cache.commit_dirty_write(plan, true, Instant::now()).unwrap();
            cache.sync_dirty_wal().unwrap();
            wal_len = std::fs::metadata(&wal_path).unwrap().len();
            assert!(wal_len > 0);
        }

        // 用独占 share_mode(0) 暂时阻止读取 WAL：启动必须失败，且严禁截断原有日志
        let lock_guard = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&wal_path)
            .unwrap();
        let open_err = L2SsdCache::open_or_create(
            "wal-lock", &storage, 1, 4096, None, GatherInterval::Instant, true,
        );
        assert!(open_err.is_err(), "WAL 暂时无法读取时必须报错，绝不能视为空日志");
        drop(lock_guard);

        assert_eq!(
            std::fs::metadata(&wal_path).unwrap().len(),
            wal_len,
            "读取失败后必须完整保留原 WAL 内容"
        );

        // 解锁后再次打开：必须完整恢复待写块 5 (0xEE)
        let reopened = L2SsdCache::open_or_create(
            "wal-lock", &storage, 1, 4096, None, GatherInterval::Instant, true,
        ).unwrap();
        assert!(reopened.is_dirty(5));
        let mut buf = vec![0u8; 4096];
        let off = (reopened.block_to_slot[&5] as u64) * 4096;
        pread_exact(&reopened.file, off, &mut buf).unwrap();
        assert_eq!(buf, ee);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }
}

/// 线程安全定位读（Windows 使用 ReadFile+OVERLAPPED 单次系统调用，无需持锁与 Seek）
pub(crate) fn pread_exact(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !buf.is_empty() {
            let n = file.seek_read(buf, offset)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "L2 pread EOF"));
            }
            offset += n as u64;
            buf = &mut buf[n..];
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(buf, offset)
    }
}

/// 线程安全定位写（Windows 使用 WriteFile+OVERLAPPED 单次系统调用，无需持锁与 Seek）
pub(crate) fn pwrite_all(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        while !data.is_empty() {
            let n = file.seek_write(data, offset)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "L2 pwrite zero"));
            }
            offset += n as u64;
            data = &data[n..];
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset)
    }
}

/// 锁外批量连续读计划（已 pin 住对应物理槽位，保证读取期间绝不会被淘汰或覆写复用！）
pub struct L2ReadRun {
    pub file: Arc<File>,
    pub start_slot: u32,
    pub file_offset: u64,
    pub block_count: usize,
}

pub struct L2GatherBatch {
    file: Arc<File>,
    block_size: usize,
    pub clear_generation: u64,
    staged: Vec<(u32, u64, Arc<Vec<u8>>)>,
}

/// L2 SSD 延迟写缓存：锁外批量顺序写入计划（采用 Copy-on-Write 写私有新槽位，零撕裂读！）
pub struct L2DirtyWriteChunk {
    pub file_offset: u64,
    pub data: Vec<u8>,
}

pub struct L2DirtyWritePlan {
    pub file: Arc<File>,
    pub clear_generation: u64,
    pub reserved_dirty_slots: usize,
    pub chunks: Vec<L2DirtyWriteChunk>,
    /// (new_slot_index, block_id, was_already_dirty)
    pub items: Vec<(u32, u64, bool)>,
}

/// L2 SSD 脏块刷回底层盘时的读出定位项（已 pin 住槽位，刷完后统一 unpin）
pub struct L2FlushItem {
    pub block_id: u64,
    pub dirty_gen: u64,
    pub slot: u32,
    pub l2_file_offset: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct L2IndexFile {
    magic: String,
    task_id: String,
    block_size: usize,
    max_slots: usize,
    clean_shutdown: bool,
    mapping: Vec<(u64, usize)>,
}

// Only clean, verified all-zero reads are represented here. Each entry covers
// 64 consecutive blocks. Collisions evict a group, never alias another file.
// Allocate at the first zero run, at most 128 KiB per active L2 cache.
#[derive(Default)]
struct ZeroBlocks(Vec<(u64, u64)>);

impl ZeroBlocks {
    const GROUPS: usize = 8192;

    fn index(group: u64) -> usize {
        ((group ^ (group >> 13) ^ (group >> 26)) as usize) % Self::GROUPS
    }

    fn contains(&self, id: u64) -> bool {
        let group = id / 64;
        self.0.get(Self::index(group))
            .is_some_and(|&(tag, bits)| tag == group && bits & (1 << (id % 64)) != 0)
    }

    fn insert(&mut self, id: u64) {
        if self.0.is_empty() {
            self.0.resize(Self::GROUPS, (0, 0));
        }
        let group = id / 64;
        let entry = &mut self.0[Self::index(group)];
        if entry.0 != group {
            *entry = (group, 0);
        }
        entry.1 |= 1 << (id % 64);
    }

    fn remove(&mut self, id: u64) {
        let group = id / 64;
        if let Some((tag, bits)) = self.0.get_mut(Self::index(group)) {
            if *tag == group {
                *bits &= !(1 << (id % 64));
            }
        }
    }

    fn discard_range(&mut self, start: u64, end: u64) {
        // Evict at group granularity for large file deletes.
        if self.0.is_empty() || start >= end {
            return;
        }
        let groups = start / 64..=(end - 1) / 64;
        if end - start < 64 * Self::GROUPS as u64 {
            for group in groups {
                let entry = &mut self.0[Self::index(group)];
                if entry.0 == group {
                    entry.1 = 0;
                }
            }
        } else {
            for (tag, bits) in &mut self.0 {
                if groups.contains(tag) {
                    *bits = 0;
                }
            }
        }
    }
}

/// 二级 SSD 持久化缓存（L2 SSD Cache）
///
/// 核心保障：
/// - **按需分配槽位**：不再预分配几百万元素的槽位数组/空闲队列，20 GiB + 4 KiB 空缓存初始内存 ~0 MiB；
/// - **并发槽位 Pin + Copy-on-Write**：正在被前台读取或后台刷盘读取的槽位绝不会被淘汰或覆写复用，根除错块与撕裂读；
/// - **紧凑二进制索引 + 脏块崩溃 WAL**：`*.idx.bin` 毫秒级启停，`*.dirty.wal` 支持硬断电/强杀后自动恢复未落盘脏块。
pub struct L2SsdCache {
    task_id: String,
    data_path: PathBuf,
    index_path: PathBuf,
    legacy_json_index_path: PathBuf,
    wal_path: PathBuf,
    block_size: usize,
    max_slots: usize,
    /// None 表示自动动态共享读写空间；Some(0..=100) 表示固定读占比
    read_ratio_percent: Option<u8>,
    max_write_slots: usize,
    gather_interval: GatherInterval,
    trim_enabled: bool,

    file: Arc<File>,
    wal_file: Option<File>,
    /// block_id -> slot_index (u32 节省 64 位内存占用一半，最高支持 42 亿槽位)
    block_to_slot: HashMap<u64, u32>,
    /// 懒分配水位线：尚未首次分配过的槽位区间为 [next_fresh_slot .. max_slots)
    next_fresh_slot: u32,
    /// 仅存放已释放待复用的槽位（空缓存启动时长度为 0，彻底消除 100 MiB 预分配内存！）
    free_slots: VecDeque<u32>,
    /// 正在被锁外并发读取/刷盘读取的槽位引用计数（pin > 0 时禁止淘汰/复用）
    pinned_slots: HashMap<u32, u32>,
    /// 逻辑上已被覆盖/释放但尚有并发读者 pin 住的槽位，待 pin 归零后自动归还 free_slots
    deferred_free_slots: HashSet<u32>,
    /// CoW 覆写已有脏块释放出的旧槽位：必须等新 WAL 帧 sync_data() 落盘后才能归还复用，防止断电跨块串数据
    pending_wal_free_slots: Vec<u32>,
    evictor: AdaptiveLruLfu,
    /// L2 脏块映射：block_id -> (首次变脏时间, 写入代号防并发覆写竞态)
    dirty_blocks: HashMap<u64, (Instant, u64)>,
    dirty_gen_seq: u64,
    /// 正在锁外写入中的脏槽位配额预留计数，防止并发 prepare_dirty_write 超出 max_write_slots
    in_flight_dirty_slots: usize,
    /// 自上次 WAL 清空/压缩以来累计追加的 WAL 条目数，用于定期原子检查点压缩防 WAL 无限膨胀
    wal_entries_since_compact: usize,

    // 按序号出队，按块号读取或撤销。锁外写 SSD 时共享同一份只读数据。
    gather_queue: BTreeMap<u64, u64>,
    queued: HashMap<u64, (u64, Arc<Vec<u8>>)>,
    zeros: ZeroBlocks,
    pub(crate) zero_fill_bytes: u64,
    pub(crate) zero_hit_bytes: u64,
    next_sequence: u64,
    gather_budget: usize,
    draining: bool,
    last_gather_flush: Instant,
    pub(crate) gather_dropped_bytes: u64,
    pub(crate) gather_failed_bytes: u64,
    pub(crate) gather_hit_bytes: u64,
    gather_written_bytes: u64,
    gather_sample: Instant,
    pub(crate) gather_mib_s: f64,
    clear_generation: u64,
    gather_in_flight: Option<HashMap<u64, Arc<Vec<u8>>>>,
}

impl L2SsdCache {
    pub fn task_storage_path(path: &Path, task_id: &str) -> PathBuf {
        if !path.is_dir() {
            return path.to_owned();
        }
        let encoded: String = task_id.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        path.join(format!("task-{encoded}.tcl2"))
    }

    fn compute_max_write_slots(max_slots: usize, read_ratio_percent: Option<u8>) -> usize {
        if max_slots == 0 {
            return 0;
        }
        match read_ratio_percent {
            None => max_slots,
            Some(r) => {
                let ratio = r.min(100);
                if ratio >= 100 {
                    0
                } else {
                    (((max_slots as u128) * ((100 - ratio) as u128)) / 100).max(1) as usize
                }
            }
        }
    }

    pub fn open_or_create(
        task_id: &str,
        storage_path: impl AsRef<Path>,
        size_mb: u64,
        block_size: usize,
        read_ratio_percent: Option<u8>,
        gather_interval: GatherInterval,
        trim_enabled: bool,
    ) -> io::Result<Self> {
        let data_path = storage_path.as_ref().to_path_buf();
        if let Some(parent) = data_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut bin_os = data_path.as_os_str().to_os_string();
        bin_os.push(".idx.bin");
        let index_path = PathBuf::from(bin_os);

        let mut json_os = data_path.as_os_str().to_os_string();
        json_os.push(".idx.json");
        let legacy_json_index_path = PathBuf::from(json_os);

        let mut wal_os = data_path.as_os_str().to_os_string();
        wal_os.push(".dirty.wal");
        let wal_path = PathBuf::from(wal_os);

        let total_bytes = size_mb.max(1) * 1024 * 1024;
        let max_slots = ((total_bytes / block_size as u64).min(u32::MAX as u64) as usize).max(1);

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&data_path)?;
        let expected_len = (max_slots as u64) * (block_size as u64);
        let existing_len = file.metadata()?.len();
        let backed_slots = (existing_len / block_size as u64).min(max_slots as u64) as usize;

        let mut block_to_slot: HashMap<u64, u32> = HashMap::new();
        let mut slot_to_bid: HashMap<u32, u64> = HashMap::new();
        let mut used_slots: HashSet<u32> = HashSet::new();
        let mut evictor = AdaptiveLruLfu::new(max_slots);
        let mut dirty_blocks: HashMap<u64, (Instant, u64)> = HashMap::new();
        let mut dirty_gen_seq: u64 = 0;

        // 仅首次迁移使用旧索引。二进制索引标记异常退出后，旧 JSON 的槽位可能已经被复用。
        let restored_pairs = if index_path.try_exists()? {
            Self::load_binary_index(&index_path, task_id, block_size, max_slots)
        } else {
            Self::load_legacy_json_index(&legacy_json_index_path, task_id, block_size, max_slots)
        };
        if let Some(pairs) = restored_pairs {
            block_to_slot.reserve(pairs.len());
            slot_to_bid.reserve(pairs.len());
            used_slots.reserve(pairs.len());
            for (bid, slot) in pairs {
                if (slot as usize) < backed_slots && used_slots.insert(slot) {
                    block_to_slot.insert(bid, slot);
                    slot_to_bid.insert(slot, bid);
                    evictor.insert(bid, false);
                }
            }
        }

        // 2. 无论上次是否异常断电，始终重放 *.dirty.wal，恢复 SSD 中尚未刷回原盘的脏块，并记录最后一条有效帧末尾
        //    注意：仅把 NotFound 视为空日志；任何读取/锁冲突错误必须直接上抛，绝不能误判为空日志并截断！
        let (recovered_dirty, valid_wal_end, wal_needs_repair) = Self::replay_dirty_wal(&wal_path)?;
        if recovered_dirty.values().any(|&slot| slot as usize >= backed_slots) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "L2 待写日志引用了不可用的缓存块，已保留日志"));
        }
        // 校验两个不同脏块绝不能共享同一个物理槽位
        let mut dirty_slots: HashSet<u32> = HashSet::with_capacity(recovered_dirty.len());
        for &slot in recovered_dirty.values() {
            if !dirty_slots.insert(slot) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "L2 待写日志存在冲突的物理槽位映射，已保留日志",
                ));
            }
        }
        if !recovered_dirty.is_empty() {
            // 标记为已过期，使后台线程启动后立刻把恢复的脏块安全刷回原盘
            let expired_ts = Instant::now()
                .checked_sub(Duration::from_secs(3600))
                .unwrap_or_else(Instant::now);
            for (bid, slot) in recovered_dirty {
                // 若干净索引中已有另一个块指向同一物理槽位，必须先剔除该干净块避免槽位别名污染！
                if let Some(&existing_bid) = slot_to_bid.get(&slot) {
                    if existing_bid != bid {
                        block_to_slot.remove(&existing_bid);
                        evictor.remove(existing_bid);
                        slot_to_bid.remove(&slot);
                    }
                }
                if let Some(old_slot) = block_to_slot.insert(bid, slot) {
                    if old_slot != slot {
                        used_slots.remove(&old_slot);
                        if slot_to_bid.get(&old_slot) == Some(&bid) {
                            slot_to_bid.remove(&old_slot);
                        }
                    }
                }
                slot_to_bid.insert(slot, bid);
                used_slots.insert(slot);
                if !evictor.contains(bid) {
                    evictor.insert(bid, false);
                }
                dirty_gen_seq = dirty_gen_seq.wrapping_add(1).max(1);
                dirty_blocks.insert(bid, (expired_ts, dirty_gen_seq));
            }
        }

        // 3. 懒分配水位线计算：仅将 [0..next_fresh_slot) 内的空洞放入 free_slots，空缓存初始占用 0 字节！
        let mut next_fresh_slot: u32 = 0;
        let mut free_slots = VecDeque::new();
        if !used_slots.is_empty() {
            let max_used = used_slots.iter().copied().max().unwrap_or(0);
            next_fresh_slot = max_used.saturating_add(1).min(max_slots as u32);
            for s in 0..next_fresh_slot {
                if !used_slots.contains(&s) {
                    free_slots.push_back(s);
                }
            }
        }

        let mut wal_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&wal_path)?;
        // 若 WAL 存在断电残尾（或已无待恢复脏块但文件仍有历史残留），先截断并同步尾部后再接受新写入，
        // 避免新帧追加到损坏尾部之后导致下次重启无法恢复！
        let target_wal_len = if dirty_blocks.is_empty() {
            0
        } else {
            valid_wal_end
        };
        if wal_needs_repair || wal_file.metadata()?.len() != target_wal_len {
            wal_file.set_len(target_wal_len)?;
            wal_file.seek(SeekFrom::Start(target_wal_len))?;
            wal_file.sync_data()?;
        }

        let normalized_ratio = read_ratio_percent.map(|r| r.min(100));
        let max_write_slots = Self::compute_max_write_slots(max_slots, normalized_ratio);
        let mut cache = Self {
            task_id: task_id.to_string(),
            data_path,
            index_path,
            legacy_json_index_path,
            wal_path,
            block_size,
            max_slots,
            read_ratio_percent: normalized_ratio,
            max_write_slots,
            gather_interval,
            trim_enabled,
            file: Arc::new(file),
            wal_file: Some(wal_file),
            block_to_slot,
            next_fresh_slot,
            free_slots,
            pinned_slots: HashMap::new(),
            deferred_free_slots: HashSet::new(),
            pending_wal_free_slots: Vec::new(),
            evictor,
            dirty_blocks,
            dirty_gen_seq,
            in_flight_dirty_slots: 0,
            wal_entries_since_compact: 0,
            gather_queue: BTreeMap::new(),
            queued: HashMap::new(),
            zeros: ZeroBlocks::default(),
            zero_fill_bytes: 0,
            zero_hit_bytes: 0,
            next_sequence: 0,
            gather_budget: 128 << 20,
            draining: false,
            gather_dropped_bytes: 0,
            gather_failed_bytes: 0,
            gather_hit_bytes: 0,
            gather_written_bytes: 0,
            gather_sample: Instant::now(),
            gather_mib_s: 0.0,
            last_gather_flush: Instant::now(),
            clear_generation: 0,
            gather_in_flight: None,
        };

        // 如果 WAL 无残留脏块，清空旧 WAL；若恢复出了脏块，保留 WAL 直到全部刷盘完成
        if cache.dirty_blocks.is_empty() {
            let _ = cache.truncate_wal();
        }

        // 启动时写入 clean_shutdown = false 标记，若异常断电则下次启动仅信任 WAL 脏块并废弃旧干净索引
        cache.persist_index(false)?;
        if existing_len < expected_len {
            cache.file.set_len(expected_len)?;
        }
        Ok(cache)
    }

    /// Limit the stored index to bytes that will still exist after a storage resize.
    pub fn truncate_storage_file(path: &Path, new_len: u64) -> io::Result<()> {
        let sidecar = |suffix: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let wal = sidecar(".dirty.wal");
        let (pending_dirty, _, _) = Self::replay_dirty_wal(&wal)?;
        if !pending_dirty.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "L2 仍有未落盘待写日志，禁止截断缓存文件",
            ));
        }
        let file = OpenOptions::new().write(true).open(path)?;
        let old_len = file.metadata()?.len();
        let retained_len = old_len.min(new_len);
        let binary = sidecar(".idx.bin");
        match std::fs::read(&binary) {
            Ok(mut bytes) if bytes.len() >= 19 && bytes.starts_with(L2_BIN_INDEX_MAGIC) && bytes[16] != 0 => {
                let block_size = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
                let slots = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
                if block_size != 0 {
                    let retained_slots = (retained_len / u64::from(block_size)).min(u64::from(slots)) as u32;
                    if retained_slots < slots {
                        bytes[12..16].copy_from_slice(&retained_slots.to_le_bytes());
                        replace_cache_metadata(&binary, &bytes)?;
                    }
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let legacy = sidecar(".idx.json");
        match std::fs::read(&legacy) {
            Ok(bytes) => {
                if let Ok(mut index) = serde_json::from_slice::<L2IndexFile>(&bytes) {
                    if index.clean_shutdown && index.block_size != 0 {
                        let retained_slots = retained_len / index.block_size as u64;
                        let before = index.mapping.len();
                        index.mapping.retain(|(_, slot)| (*slot as u64) < retained_slots);
                        if index.mapping.len() != before {
                        replace_cache_metadata(&legacy, &serde_json::to_vec(&index)?)?;
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        if retained_len < old_len {
            file.set_len(retained_len)?;
        }
        Ok(())
    }

    pub fn capacity_bytes(&self) -> u64 {
        (self.max_slots * self.block_size) as u64
    }

    pub(crate) fn occupied_tail_bytes(&self) -> u64 {
        self.block_to_slot.values().max()
            .map_or(0, |&slot| (u64::from(slot) + 1) * self.block_size as u64)
    }

    pub(crate) fn closed_cache_tail_bytes(
        data_path: &Path,
        task_id: &str,
        block_size: usize,
        size_mb: u64,
    ) -> io::Result<u64> {
        let sidecar = |suffix: &str| {
            let mut name = data_path.as_os_str().to_owned();
            name.push(suffix);
            PathBuf::from(name)
        };
        let wal = sidecar(".dirty.wal");
        let (pending_dirty, _, _) = Self::replay_dirty_wal(&wal)?;
        if !pending_dirty.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "L2 存在未落盘待写日志，拒绝离线缩容",
            ));
        }
        let binary_index = sidecar(".idx.bin");
        let legacy_index = sidecar(".idx.json");
        let max_slots = (size_mb * 1_048_576 / block_size as u64).min(u64::from(u32::MAX)) as usize;
        if let Some(blocks) = Self::load_binary_index(&binary_index, task_id, block_size, max_slots) {
            return Ok(blocks.into_iter().map(|(_, slot)| u64::from(slot) + 1).max().unwrap_or(0)
                * block_size as u64);
        }
        if binary_index.try_exists()? || legacy_index.try_exists()? {
            // A legacy or unverified index must go through normal cache startup before lending.
            return Err(io::ErrorKind::WouldBlock.into());
        }
        Ok(0)
    }

    /// 内存内原地扩缩容：先完成扩容 set_len（失败则不改动任何状态），绝不向磁盘写入 `clean_shutdown = true`！
    pub fn resize_in_place(
        &mut self,
        new_size_mb: u64,
        read_ratio_percent: Option<u8>,
        gather_interval: GatherInterval,
        trim_enabled: bool,
        resize_file: bool,
    ) -> io::Result<()> {
        if !self.dirty_blocks.is_empty() || self.in_flight_dirty_slots > 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "L2 仍有未刷盘脏块，无法原地调整容量",
            ));
        }
        if !self.pending_wal_free_slots.is_empty() {
            self.sync_wal_durable()?;
        }
        let new_total_bytes = new_size_mb
            .max(1)
            .checked_mul(1024 * 1024)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "L2 容量超出支持范围"))?;
        let new_max_slots = ((new_total_bytes / self.block_size as u64)
            .min(u32::MAX as u64) as usize)
            .max(1);
        let expected_len = (new_max_slots as u64) * (self.block_size as u64);

        if new_max_slots < self.max_slots
            && self
                .pinned_slots
                .keys()
                .any(|&slot| (slot as usize) >= new_max_slots)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "L2 尾部槽位正被并发读取，无法立即缩容",
            ));
        }

        // 调整底层文件失败时保留原容量和索引。
        let file_len = self.file.metadata()?.len();
        if file_len < expected_len || (resize_file && file_len > expected_len) {
            self.file.set_len(expected_len)?;
        }

        let shrunk = new_max_slots < self.max_slots;
        self.max_slots = new_max_slots;
        self.update_options(read_ratio_percent, gather_interval, trim_enabled);
        self.evictor.set_capacity(new_max_slots);

        if shrunk {
            // 递增清表代数，防止锁外正在写入旧尾部槽位的 gather 批次提交越界槽位
            self.clear_generation = self.clear_generation.wrapping_add(1);
            let mut dropped_bids = Vec::new();
            self.block_to_slot.retain(|&bid, &mut slot| {
                if (slot as usize) < new_max_slots {
                    true
                } else {
                    dropped_bids.push(bid);
                    false
                }
            });
            for bid in dropped_bids {
                self.evictor.remove(bid);
            }
            self.free_slots.retain(|&slot| (slot as usize) < new_max_slots);
            self.deferred_free_slots
                .retain(|&slot| (slot as usize) < new_max_slots);
            self.next_fresh_slot = self.next_fresh_slot.min(new_max_slots as u32);
        }
        Ok(())
    }

    pub fn used_bytes(&self) -> u64 {
        (self.block_to_slot.len() * self.block_size) as u64
    }

    pub fn pending_gather_count(&self) -> usize {
        self.queued.len() + self.gather_in_flight.as_ref().map_or(0, HashMap::len)
    }

    pub fn is_write_enabled(&self) -> bool {
        self.max_write_slots > 0
    }

    pub fn read_ratio_percent(&self) -> Option<u8> {
        self.read_ratio_percent
    }

    pub fn contains(&self, block_id: u64) -> bool {
        self.contains_block(block_id) || self.gather_data(block_id).is_some() || self.is_zero(block_id)
    }

    pub(crate) fn is_zero(&self, id: u64) -> bool {
        self.zeros.contains(id)
    }

    pub(crate) fn remember_zeros(&mut self, first: u64, count: usize) {
        if self.read_ratio_percent == Some(0) {
            return;
        }
        for id in first..first + count as u64 {
            if !self.contains(id) {
                self.zeros.insert(id);
                self.zero_fill_bytes += self.block_size as u64;
            }
        }
    }

    pub fn is_dirty(&self, block_id: u64) -> bool {
        self.dirty_blocks.contains_key(&block_id)
    }

    pub fn has_dirty_in_range(&self, start_bid: u64, end_bid: u64) -> bool {
        if self.dirty_blocks.is_empty() {
            return false;
        }
        self.dirty_blocks
            .keys()
            .any(|&bid| bid >= start_bid && bid <= end_bid)
    }

    pub fn dirty_block_count(&self) -> usize {
        self.dirty_blocks.len()
    }

    pub fn dirty_bytes(&self) -> u64 {
        (self.dirty_blocks.len() * self.block_size) as u64
    }

    pub fn dirty_ratio(&self) -> f64 {
        if self.max_write_slots == 0 {
            0.0
        } else {
            self.dirty_blocks.len() as f64 / self.max_write_slots as f64
        }
    }

    pub fn file_handle(&self) -> Arc<File> {
        Arc::clone(&self.file)
    }

    pub(crate) fn update_options(
        &mut self,
        read_ratio_percent: Option<u8>,
        gather_interval: GatherInterval,
        trim_enabled: bool,
    ) {
        self.read_ratio_percent = read_ratio_percent.map(|r| r.min(100));
        self.max_write_slots = Self::compute_max_write_slots(self.max_slots, self.read_ratio_percent);
        self.gather_interval = gather_interval;
        if self.read_ratio_percent == Some(0) {
            self.gather_queue.clear();
            self.queued.clear();
            self.zeros = ZeroBlocks::default();
            self.draining = false;
            if let Some(batch) = &mut self.gather_in_flight {
                batch.clear();
            }
        }
        self.trim_enabled = trim_enabled;
    }

    pub fn contains_block(&self, block_id: u64) -> bool {
        self.block_to_slot.contains_key(&block_id)
    }

    pub fn should_gather_now(&self, system_idle: bool) -> bool {
        if self.gather_queue.is_empty() {
            return false;
        }
        self.draining
            || self.gather_queue.len() * 4 >= self.gather_limit() * 3
            || self.gather_interval.ignore_busy()
            || system_idle
            || self.last_gather_flush.elapsed() >= Duration::from_millis(self.gather_interval.as_millis())
    }

    fn gather_limit(&self) -> usize {
        self.max_slots.min(self.gather_budget / self.block_size).max(1)
    }

    pub(crate) fn reset_gather_metrics(&mut self) {
        self.gather_dropped_bytes = 0;
        self.gather_failed_bytes = 0;
        self.gather_hit_bytes = 0;
        self.zero_fill_bytes = 0;
        self.zero_hit_bytes = 0;
        self.gather_written_bytes = 0;
        self.gather_sample = Instant::now();
        self.gather_mib_s = 0.0;
    }

    pub(crate) fn sample_gather(&mut self, bytes: usize) {
        self.gather_budget = bytes;
        let elapsed = self.gather_sample.elapsed().as_secs_f64();
        if elapsed >= 0.5 {
            self.gather_mib_s = self.gather_written_bytes as f64 / 1048576.0 / elapsed;
            self.gather_written_bytes = 0;
            self.gather_sample = Instant::now();
        }
    }

    pub(crate) fn gather_data(&self, id: u64) -> Option<&[u8]> {
        self.queued.get(&id).map(|(_, data)| data.as_slice())
            .or_else(|| self.gather_in_flight.as_ref()?.get(&id).map(|data| data.as_slice()))
    }

    fn cancel_gather(&mut self, id: u64) {
        self.zeros.remove(id);
        if let Some((seq, _)) = self.queued.remove(&id) {
            self.gather_queue.remove(&seq);
        }
        if let Some(batch) = &mut self.gather_in_flight {
            batch.remove(&id);
        }
    }

    fn pin_slot(&mut self, slot: u32) {
        *self.pinned_slots.entry(slot).or_insert(0) += 1;
    }

    fn unpin_slot(&mut self, slot: u32) {
        let should_remove = if let Some(cnt) = self.pinned_slots.get_mut(&slot) {
            if *cnt <= 1 {
                true
            } else {
                *cnt -= 1;
                false
            }
        } else {
            false
        };
        if should_remove {
            self.pinned_slots.remove(&slot);
            if self.deferred_free_slots.remove(&slot) {
                self.free_slots.push_back(slot);
            }
        }
    }

    pub fn unpin_contiguous(&mut self, start_slot: u32, block_count: usize) {
        for i in 0..block_count {
            self.unpin_slot(start_slot + i as u32);
        }
    }

    pub fn unpin_slot_list(&mut self, slots: &[u32]) {
        for &s in slots {
            self.unpin_slot(s);
        }
    }

    fn release_slot(&mut self, slot: u32) {
        if self.pinned_slots.contains_key(&slot) {
            self.deferred_free_slots.insert(slot);
        } else {
            self.free_slots.push_back(slot);
        }
    }

    /// 规划一段连续 L2 槽位批量读取并立即 pin 住槽位（调用方读完后必须调用 `unpin_contiguous`！）
    pub fn plan_contiguous_read(
        &mut self,
        start_block_id: u64,
        max_blocks: usize,
        dirty_only: bool,
    ) -> Option<L2ReadRun> {
        if dirty_only && !self.dirty_blocks.contains_key(&start_block_id) {
            return None;
        }
        let &start_slot = self.block_to_slot.get(&start_block_id)?;
        self.evictor.touch(start_block_id);
        self.pin_slot(start_slot);
        let cap = max_blocks.min((1024 * 1024 / self.block_size).max(1));
        let mut count = 1usize;
        while count < cap {
            let next_bid = start_block_id + count as u64;
            if dirty_only && !self.dirty_blocks.contains_key(&next_bid) {
                break;
            }
            match self.block_to_slot.get(&next_bid) {
                Some(&slot) if slot as usize == start_slot as usize + count => {
                    self.evictor.touch(next_bid);
                    self.pin_slot(slot);
                    count += 1;
                }
                _ => break,
            }
        }
        Some(L2ReadRun {
            file: Arc::clone(&self.file),
            start_slot,
            file_offset: (start_slot as u64) * (self.block_size as u64),
            block_count: count,
        })
    }

    /// 从 L2 读取缓存块（持有 EngineInner 锁期间调用，用于 RMW 或测试）
    pub fn read_block(&mut self, block_id: u64) -> io::Result<Option<Vec<u8>>> {
        if self.is_zero(block_id) {
            return Ok(Some(vec![0; self.block_size]));
        }
        let Some(&slot) = self.block_to_slot.get(&block_id) else {
            return Ok(None);
        };
        let mut buf = vec![0u8; self.block_size];
        let offset = (slot as u64) * (self.block_size as u64);
        pread_exact(&self.file, offset, &mut buf)?;
        self.evictor.touch(block_id);
        Ok(Some(buf))
    }

    /// 零分配从 L2 直读指定块区间（供原盘 broker 与单测调用）
    pub fn read_block_slice(&mut self, block_id: u64, in_block_off: usize, dst: &mut [u8]) -> io::Result<bool> {
        if self.is_zero(block_id) {
            dst.fill(0);
            return Ok(true);
        }
        let Some(&slot) = self.block_to_slot.get(&block_id) else {
            return Ok(false);
        };
        let offset = (slot as u64) * (self.block_size as u64) + in_block_off as u64;
        pread_exact(&self.file, offset, dst)?;
        self.evictor.touch(block_id);
        Ok(true)
    }

    /// 将块加入 Gather 队列等待异步落入 L2
    pub fn enqueue_gather(&mut self, block_id: u64, data: Vec<u8>) {
        if self.read_ratio_percent == Some(0) {
            return;
        }
        if self.contains(block_id) {
            return;
        }
        let pending = self.pending_gather_count();
        let limit = self.gather_limit();
        if pending >= limit {
            self.gather_dropped_bytes += self.block_size as u64;
            // 缩减预算时由后台排空，避免在前台一次性释放大量内存。
            if pending > limit || self.gather_queue.is_empty() {
                return;
            }
            if let Some((_, id)) = self.gather_queue.pop_first() {
                self.queued.remove(&id);
            }
        }
        let seq = self.next_sequence;
        self.next_sequence = seq.wrapping_add(1);
        self.gather_queue.insert(seq, block_id);
        self.queued.insert(block_id, (seq, Arc::new(data)));
    }

    pub(crate) fn invalidate_clean_range(&mut self, start: u64, end: u64) {
        debug_assert!(self.dirty_blocks.is_empty());
        if self.zeros.0.is_empty() && self.block_to_slot.is_empty() && self.pending_gather_count() == 0 {
            return;
        }
        for id in start..=end {
            self.cancel_gather(id);
            if let Some(&slot) = self.block_to_slot.get(&id) {
                self.remove_slot(id, slot);
            }
        }
    }

    /// 如果 L2 中已存在某块且底层被写入了新数据，立即失效以保持强一致性（若旧槽位正被并发读则延迟回收）
    pub fn invalidate_or_update(&mut self, block_id: u64, new_data: Option<&[u8]>) -> io::Result<()> {
        self.cancel_gather(block_id);
        if let Some(&slot) = self.block_to_slot.get(&block_id) {
            if self.dirty_blocks.contains_key(&block_id) {
                if self.dirty_blocks.len() == 1 {
                    self.truncate_wal()?;
                } else {
                    self.append_wal_removed(&[block_id], WAL_OP_DISCARD)?;
                    self.sync_wal_durable()?;
                }
                self.dirty_blocks.remove(&block_id);
            }
            if let Some(data) = new_data {
                if self.pinned_slots.contains_key(&slot) {
                    // 旧槽位正被并发读取，改用 Copy-on-Write 新槽位
                    self.remove_slot(block_id, slot);
                    self.write_block_now(block_id, data)?;
                } else {
                    let offset = (slot as u64) * (self.block_size as u64);
                    pwrite_all(&self.file, offset, data)?;
                    self.evictor.touch(block_id);
                }
            } else {
                self.remove_slot(block_id, slot);
            }
        }
        Ok(())
    }

    /// 第一阶段（持锁）：从 Gather 队列取出一批块并预留私有槽位。
    pub fn begin_gather_batch(
        &mut self,
        system_idle: bool,
        force: bool,
        max_batch: usize,
    ) -> Option<L2GatherBatch> {
        if self.gather_in_flight.is_some() || self.gather_queue.is_empty()
            || (!force && !self.should_gather_now(system_idle))
        {
            return None;
        }
        let count = self.gather_queue.len().min(max_batch);
        let mut staged = Vec::with_capacity(count);
        let mut in_flight = HashMap::with_capacity(count);
        for _ in 0..count {
            let (_, id) = self.gather_queue.pop_first().unwrap();
            let (_, data) = self.queued.remove(&id).unwrap();
            if self.block_to_slot.contains_key(&id) {
                continue;
            }
            if let Some(slot) = self.reserve_slot_uncommitted() {
                in_flight.insert(id, Arc::clone(&data));
                staged.push((slot, id, data));
            } else {
                self.gather_dropped_bytes += self.block_size as u64;
            }
        }
        self.draining = !self.gather_queue.is_empty();
        if staged.is_empty() {
            self.last_gather_flush = Instant::now();
            return None;
        }
        self.gather_in_flight = Some(in_flight);
        Some(L2GatherBatch {
            file: Arc::clone(&self.file),
            block_size: self.block_size,
            clear_generation: self.clear_generation,
            staged,
        })
    }

    /// 第二阶段（锁外执行）：按 SSD 槽位排序，每次合并写入最多 2 MiB。
    pub fn execute_gather_batch(mut batch: L2GatherBatch) -> Vec<(Vec<(u32, u64)>, u64, bool)> {
        let staged = &mut batch.staged;
        staged.sort_unstable_by_key(|(slot, _, _)| *slot);
        let mut results = Vec::new();
        let mut merged = Vec::new();
        let mut i = 0usize;
        while i < staged.len() {
            let start_slot = staged[i].0;
            let mut j = i + 1;
            let mut total_bytes = staged[i].2.len();
            while j < staged.len()
                && staged[j].0 == staged[j - 1].0 + 1
                && total_bytes < 2 * 1024 * 1024
            {
                total_bytes += staged[j].2.len();
                j += 1;
            }
            let blocks = &staged[i..j];
            let data = if blocks.len() == 1 {
                blocks[0].2.as_slice()
            } else {
                merged.clear();
                merged.reserve(total_bytes);
                for (_, _, data) in blocks {
                    merged.extend_from_slice(data);
                }
                merged.as_slice()
            };
            let offset = u64::from(start_slot) * batch.block_size as u64;
            let ok = pwrite_all(&batch.file, offset, data).is_ok();
            let items = blocks.iter().map(|&(slot, id, _)| (slot, id)).collect();
            results.push((items, data.len() as u64, ok));
            i = j;
        }
        results
    }

    /// 第三阶段（极短持锁）：提交已落盘的槽位索引；若写盘期间块被新写入覆盖或清空则安全丢弃
    pub fn commit_gather_batch(
        &mut self,
        clear_generation: u64,
        results: Vec<(Vec<(u32, u64)>, u64, bool)>,
    ) -> u64 {
        let valid = self.gather_in_flight.take().unwrap_or_default();
        self.last_gather_flush = Instant::now();
        self.draining = !self.gather_queue.is_empty();

        if clear_generation != self.clear_generation {
            return 0;
        }

        let mut written = 0u64;
        for (items, bytes, ok) in results {
            if !ok {
                self.gather_failed_bytes += bytes;
                for (slot, _) in items {
                    self.release_slot(slot);
                }
                continue;
            }
            written += bytes;
            for (slot, block_id) in items {
                if !valid.contains_key(&block_id) || self.block_to_slot.contains_key(&block_id) {
                    self.release_slot(slot);
                } else {
                    self.block_to_slot.insert(block_id, slot);
                    self.evictor.insert(block_id, false);
                }
            }
        }
        self.gather_written_bytes += written;
        written
    }

    /// 同步 Gather（供关闭刷盘或单线程调用使用）
    pub fn process_gather(&mut self, system_idle: bool, force: bool, max_batch: usize) -> io::Result<u64> {
        let Some(batch) = self.begin_gather_batch(system_idle, force, max_batch) else {
            return Ok(0);
        };
        let gen = batch.clear_generation;
        let results = Self::execute_gather_batch(batch);
        Ok(self.commit_gather_batch(gen, results))
    }

    /// 懒分配一个未被映射且未被任何读者 pin 住的空闲槽位（必要时淘汰最冷的非脏、非 pin 块）
    fn reserve_slot_uncommitted(&mut self) -> Option<u32> {
        while let Some(free) = self.free_slots.pop_front() {
            if !self.pinned_slots.contains_key(&free) {
                return Some(free);
            }
            self.deferred_free_slots.insert(free);
        }
        if (self.next_fresh_slot as usize) < self.max_slots {
            let slot = self.next_fresh_slot;
            self.next_fresh_slot += 1;
            return Some(slot);
        }
        if !self.pending_wal_free_slots.is_empty() && self.sync_wal_durable().is_ok() {
            while let Some(free) = self.free_slots.pop_front() {
                if !self.pinned_slots.contains_key(&free) {
                    return Some(free);
                }
                self.deferred_free_slots.insert(free);
            }
        }
        let dirty = &self.dirty_blocks;
        let b2s = &self.block_to_slot;
        let pinned = &self.pinned_slots;
        let victim_bid = self.evictor.select_victim(false, |bid| {
            !dirty.contains_key(&bid)
                && b2s
                    .get(&bid)
                    .is_some_and(|s| !pinned.contains_key(s))
        })?;
        self.block_to_slot.remove(&victim_bid)
    }

    /// L2 SSD 延迟写缓存：阶段 1（Copy-on-Write 预留私有新槽位并合并连续写计划，绝不覆盖正在并发读取的旧槽位！）
    pub fn prepare_dirty_write(
        &mut self,
        blocks: &[(u64, &[u8])],
    ) -> Result<L2DirtyWritePlan, ()> {
        if self.max_write_slots == 0 || blocks.is_empty() {
            return Err(());
        }
        let mut new_dirty_needed = 0usize;
        for &(bid, _) in blocks {
            if !self.dirty_blocks.contains_key(&bid) {
                new_dirty_needed += 1;
            }
        }
        if self.dirty_blocks.len() + self.in_flight_dirty_slots + new_dirty_needed
            > self.max_write_slots
        {
            return Err(());
        }

        // 总是分配私有新槽位执行 Copy-on-Write，彻底杜绝锁外写 SSD 期间并发读者读到半写/错块！
        let mut assigned: Vec<(u32, u64, bool, usize)> = Vec::with_capacity(blocks.len());
        for (idx, &(bid, _)) in blocks.iter().enumerate() {
            self.cancel_gather(bid);
            let was_dirty = self.dirty_blocks.contains_key(&bid);
            let Some(slot) = self.reserve_slot_uncommitted() else {
                for (prev_slot, _, _, _) in assigned {
                    self.release_slot(prev_slot);
                }
                return Err(());
            };
            assigned.push((slot, bid, was_dirty, idx));
        }

        let mut sorted = assigned.clone();
        sorted.sort_unstable_by_key(|(slot, _, _, _)| *slot);

        let mut chunks = Vec::new();
        let mut i = 0usize;
        while i < sorted.len() {
            let start_slot = sorted[i].0;
            let mut j = i + 1;
            let mut total_bytes = blocks[sorted[i].3].1.len();
            while j < sorted.len()
                && sorted[j].0 == sorted[j - 1].0 + 1
                && total_bytes < 2 * 1024 * 1024
            {
                total_bytes += blocks[sorted[j].3].1.len();
                j += 1;
            }
            let mut merged = Vec::with_capacity(total_bytes);
            for k in i..j {
                merged.extend_from_slice(blocks[sorted[k].3].1);
            }
            chunks.push(L2DirtyWriteChunk {
                file_offset: (start_slot as u64) * (self.block_size as u64),
                data: merged,
            });
            i = j;
        }

        let items = assigned
            .into_iter()
            .map(|(slot, bid, was_dirty, _)| (slot, bid, was_dirty))
            .collect();

        self.in_flight_dirty_slots += new_dirty_needed;
        Ok(L2DirtyWritePlan {
            file: Arc::clone(&self.file),
            clear_generation: self.clear_generation,
            reserved_dirty_slots: new_dirty_needed,
            chunks,
            items,
        })
    }

    /// L2 SSD 延迟写缓存：阶段 2（锁外全速写入本地 SSD，并在提交 WAL 前保证数据落盘）
    pub fn execute_dirty_write(plan: &L2DirtyWritePlan) -> io::Result<u64> {
        let mut written = 0u64;
        for chunk in &plan.chunks {
            pwrite_all(&plan.file, chunk.file_offset, &chunk.data)?;
            written += chunk.data.len() as u64;
        }
        plan.file.sync_data()?;
        Ok(written)
    }

    /// L2 SSD 延迟写缓存：阶段 3（先落盘脏块 WAL 再原子切换 CoW 槽位；失败则归还预留槽位并上抛错误）
    pub fn commit_dirty_write(
        &mut self,
        plan: L2DirtyWritePlan,
        ok: bool,
        now: Instant,
    ) -> io::Result<(usize, usize)> {
        self.in_flight_dirty_slots = self
            .in_flight_dirty_slots
            .saturating_sub(plan.reserved_dirty_slots);
        if plan.clear_generation != self.clear_generation {
            return Ok((0, 0));
        }
        if !ok {
            for (slot, _, _) in plan.items {
                self.release_slot(slot);
            }
            return Ok((0, 0));
        }

        let wal_pairs: Vec<(u64, u32)> = plan
            .items
            .iter()
            .map(|&(new_slot, bid, _)| (bid, new_slot))
            .collect();
        if let Err(err) = self.append_wal_dirty(&wal_pairs) {
            for (slot, _, _) in plan.items {
                self.release_slot(slot);
            }
            return Err(err);
        }

        let mut total_blocks = 0usize;
        let mut trimmed_blocks = 0usize;
        for (new_slot, bid, was_dirty) in plan.items {
            self.dirty_gen_seq = self.dirty_gen_seq.wrapping_add(1).max(1);
            let gen = self.dirty_gen_seq;
            let prev_dirty = self.dirty_blocks.contains_key(&bid);
            if let Some(old_slot) = self.block_to_slot.insert(bid, new_slot) {
                if old_slot != new_slot {
                    if prev_dirty {
                        // 旧脏槽位仍被旧 WAL 帧引用，必须等新 WAL 帧 sync_data() 落盘后才能释放复用！
                        self.pending_wal_free_slots.push(old_slot);
                    } else {
                        self.release_slot(old_slot);
                    }
                }
            }
            if self.evictor.contains(bid) {
                self.evictor.touch(bid);
            } else {
                self.evictor.insert(bid, false);
            }
            let first_ts = self
                .dirty_blocks
                .get(&bid)
                .map(|(ts, _)| *ts)
                .unwrap_or(now);
            self.dirty_blocks.insert(bid, (first_ts, gen));
            total_blocks += 1;
            if was_dirty {
                trimmed_blocks += 1;
            }
        }
        Ok((total_blocks, trimmed_blocks))
    }

    /// 收集满足刷盘条件的 L2 脏块并立即 pin 住对应槽位（调用方刷完后必须调用 `unpin_slot_list`！）
    pub fn collect_dirty_flush_items(
        &mut self,
        min_age_secs: Option<u64>,
        max_blocks: usize,
        now: Instant,
    ) -> Vec<L2FlushItem> {
        let mut items: Vec<L2FlushItem> = self
            .dirty_blocks
            .iter()
            .filter_map(|(&bid, &(ts, gen))| {
                let age_ok = match min_age_secs {
                    None => true,
                    Some(secs) => now.saturating_duration_since(ts).as_secs() >= secs,
                };
                if !age_ok {
                    return None;
                }
                let &slot = self.block_to_slot.get(&bid)?;
                Some(L2FlushItem {
                    block_id: bid,
                    dirty_gen: gen,
                    slot,
                    l2_file_offset: (slot as u64) * (self.block_size as u64),
                })
            })
            .collect();
        items.sort_unstable_by_key(|x| x.block_id);
        if items.len() > max_blocks {
            items.truncate(max_blocks);
        }
        for item in &items {
            self.pin_slot(item.slot);
        }
        items
    }

    /// 脏块成功刷回并同步至底层盘后，先持久化 WAL 清理记录再释放脏标记与 SSD 槽位；
    /// 若 WAL 写入或同步失败，保留脏标记与槽位以便后续重试，绝不回收仍被旧日志引用的槽位！
    pub fn mark_dirty_flushed_batch(
        &mut self,
        items: &[(u64, u64)],
        free_on_written: bool,
    ) -> io::Result<usize> {
        let mut cleaned = Vec::new();
        for &(block_id, expected_gen) in items {
            if let Some(&(_, cur_gen)) = self.dirty_blocks.get(&block_id) {
                if cur_gen == expected_gen {
                    cleaned.push(block_id);
                }
            }
        }
        if cleaned.is_empty() {
            return Ok(0);
        }

        let unique_cleaned: HashSet<u64> = cleaned.iter().copied().collect();
        if unique_cleaned.len() >= self.dirty_blocks.len() {
            self.truncate_wal()?;
        } else {
            self.append_wal_removed(&cleaned, WAL_OP_CLEAN)?;
            self.sync_wal_durable()?;
        }

        for &block_id in &cleaned {
            self.dirty_blocks.remove(&block_id);
            if free_on_written || self.read_ratio_percent == Some(0) {
                if let Some(&slot) = self.block_to_slot.get(&block_id) {
                    self.remove_slot(block_id, slot);
                }
            }
        }
        self.maybe_compact_wal();
        Ok(cleaned.len())
    }

    /// 直接写入 L2（用于 Instant 模式或测试）
    pub fn write_block_now(&mut self, block_id: u64, data: &[u8]) -> io::Result<()> {
        self.cancel_gather(block_id);
        let existing_unpinned = self
            .block_to_slot
            .get(&block_id)
            .copied()
            .filter(|s| !self.pinned_slots.contains_key(s));
        let (slot, is_new) = if let Some(s) = existing_unpinned {
            (s, false)
        } else if let Some(s) = self.reserve_slot_uncommitted() {
            (s, true)
        } else {
            return Ok(());
        };

        let offset = (slot as u64) * (self.block_size as u64);
        if let Err(err) = pwrite_all(&self.file, offset, data) {
            if is_new {
                self.release_slot(slot);
            }
            return Err(err);
        }
        if is_new {
            if let Some(old_slot) = self.block_to_slot.insert(block_id, slot) {
                if old_slot != slot {
                    self.release_slot(old_slot);
                }
            }
            if !self.evictor.contains(block_id) {
                self.evictor.insert(block_id, false);
            }
        }
        self.evictor.touch(block_id);
        Ok(())
    }

    /// TRIM / 文件截断删除支持：对脏块先持久化 WAL_OP_DISCARD 再清脏与释放槽位；
    /// 干净块同样必须无条件失效以防后续扩展/重建命中已截断或已删除的过期缓存数据。
    pub fn discard_block(&mut self, block_id: u64) -> io::Result<bool> {
        self.cancel_gather(block_id);
        let was_dirty = self.dirty_blocks.contains_key(&block_id);
        if was_dirty {
            if self.dirty_blocks.len() == 1 {
                self.truncate_wal()?;
            } else {
                self.append_wal_removed(&[block_id], WAL_OP_DISCARD)?;
                self.sync_wal_durable()?;
            }
            self.dirty_blocks.remove(&block_id);
        }
        if let Some(&slot) = self.block_to_slot.get(&block_id) {
            self.remove_slot(block_id, slot);
            return Ok(true);
        }
        Ok(was_dirty)
    }

    pub(crate) fn discard_file_blocks(&mut self, start: u64, end: u64) -> io::Result<u64> {
        self.zeros.discard_range(start, end);
        let dirty_ids: Vec<_> = self
            .dirty_blocks
            .keys()
            .copied()
            .filter(|id| (start..end).contains(id))
            .collect();
        self.discard_dirty_ids(&dirty_ids)?;
        let clean_ids: Vec<_> = self
            .block_to_slot
            .keys()
            .copied()
            .filter(|id| (start..end).contains(id))
            .collect();
        if let Some(batch) = &mut self.gather_in_flight {
            batch.retain(|id, _| !(start..end).contains(id));
        }
        self.queued.retain(|id, (seq, _)| {
            if (start..end).contains(id) {
                self.gather_queue.remove(seq);
                return false;
            }
            true
        });
        for &id in &clean_ids {
            if let Some(&slot) = self.block_to_slot.get(&id) {
                self.remove_slot(id, slot);
            }
        }
        Ok((dirty_ids.len() + clean_ids.len()) as u64)
    }

    fn discard_dirty_ids(&mut self, ids: &[u64]) -> io::Result<()> {
        if !ids.is_empty() {
            if let Some(batch) = &mut self.gather_in_flight {
                for id in ids {
                    batch.remove(id);
                }
            }
            let unique_ids: HashSet<u64> = ids.iter().copied().collect();
            if unique_ids.len() >= self.dirty_blocks.len() {
                self.truncate_wal()?;
            } else {
                self.append_wal_removed(ids, WAL_OP_DISCARD)?;
                self.sync_wal_durable()?;
            }
        }
        for &id in ids {
            self.dirty_blocks.remove(&id);
            if let Some(&slot) = self.block_to_slot.get(&id) {
                self.remove_slot(id, slot);
            }
        }
        self.maybe_compact_wal();
        Ok(())
    }

    pub(crate) fn quarantine_unmapped_writes(
        &mut self,
        directory: &Path,
        is_missing: impl Fn(u64) -> bool,
    ) -> io::Result<Option<(usize, PathBuf)>> {
        let mut ids: Vec<_> = self.dirty_blocks.keys().copied()
            .filter(|&id| is_missing(id * self.block_size as u64))
            .collect();
        if ids.is_empty() {
            return Ok(None);
        }
        ids.sort_unstable();
        std::fs::create_dir_all(directory)?;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default().as_nanos();
        let name = format!("orphaned-{}-{stamp}", std::process::id());
        let pending = directory.join(format!("{name}.partial"));
        let target = directory.join(format!("{name}.tcrecovery"));
        let mut backup = OpenOptions::new().write(true).create_new(true).open(&pending)?;
        // Header: format, block size, block count, task ID. Each record stores its virtual
        // block ID, original SSD slot, and the complete block payload.
        backup.write_all(b"TCORPH01")?;
        backup.write_all(&(self.block_size as u32).to_le_bytes())?;
        backup.write_all(&(ids.len() as u64).to_le_bytes())?;
        backup.write_all(&(self.task_id.len() as u32).to_le_bytes())?;
        backup.write_all(self.task_id.as_bytes())?;
        let mut bytes = vec![0; self.block_size];
        for &id in &ids {
            let slot = self.block_to_slot.get(&id).copied()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "待隔离块缺少 SSD 地址"))?;
            pread_exact(&self.file, slot as u64 * self.block_size as u64, &mut bytes)?;
            backup.write_all(&id.to_le_bytes())?;
            backup.write_all(&slot.to_le_bytes())?;
            backup.write_all(&bytes)?;
        }
        backup.sync_all()?;
        drop(backup);
        publish_durable_file(&pending, &target, false)?;
        self.discard_dirty_ids(&ids)?;
        Ok(Some((ids.len(), target)))
    }

    pub fn clear(&mut self) -> io::Result<()> {
        // 先确认清空并同步 WAL，再回收内存槽位与重置水位线，防止旧日志引用被复用的槽位
        if !self.dirty_blocks.is_empty()
            || self
                .wal_file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .map(|m| m.len())
                .unwrap_or(1)
                > 0
        {
            self.truncate_wal()?;
        }
        self.clear_generation = self.clear_generation.wrapping_add(1);
        self.gather_in_flight = None;
        self.in_flight_dirty_slots = 0;
        self.pending_wal_free_slots.clear();
        self.block_to_slot.clear();
        self.dirty_blocks.clear();
        self.free_slots.clear();
        self.deferred_free_slots.clear();
        // 若仍有并发读者 pin 住的旧槽位，继续保护直到 unpin；无 pin 时直接重置懒分配水位到 0！
        if self.pinned_slots.is_empty() {
            self.next_fresh_slot = 0;
        } else {
            let max_pinned = self.pinned_slots.keys().copied().max().unwrap_or(0);
            self.next_fresh_slot = max_pinned.saturating_add(1).min(self.max_slots as u32);
            for &s in self.pinned_slots.keys() {
                self.deferred_free_slots.insert(s);
            }
            for s in 0..self.next_fresh_slot {
                if !self.pinned_slots.contains_key(&s) {
                    self.free_slots.push_back(s);
                }
            }
        }
        self.evictor.clear();
        self.gather_queue.clear();
        self.queued.clear();
        self.zeros = ZeroBlocks::default();
        self.draining = false;
        self.persist_index(false)?;
        Ok(())
    }

    /// 安全关闭时落盘索引并标记 clean_shutdown = true
    pub fn shutdown_cleanly(&mut self) -> io::Result<()> {
        // The worker has stopped. The queue already has a byte limit, so finish it
        // in one pass before publishing the index rather than dropping its tail.
        self.process_gather(true, true, self.gather_queue.len())?;
        self.file.sync_data()?;
        if self.dirty_blocks.is_empty() {
            if self
                .wal_file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .map(|m| m.len())
                .unwrap_or(1)
                > 0
            {
                self.truncate_wal()?;
            }
        } else {
            // 仍有未刷源盘脏块时必须把 .dirty.wal 刷至物理介质，避免重启时干净索引吞掉未同步的 WAL 尾帧
            self.sync_wal_durable()?;
        }
        self.persist_index(true)
    }

    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// 供测试验证懒分配内存开销：返回当前空闲队列实际元素数
    #[cfg(test)]
    pub(crate) fn free_slots_len(&self) -> usize {
        self.free_slots.len()
    }

    #[cfg(test)]
    pub(crate) fn replace_wal_file_for_test(&mut self, file: File) {
        self.wal_file = Some(file);
    }

    #[cfg(test)]
    pub(crate) fn wal_path_for(data_path: &Path) -> PathBuf {
        let mut p = data_path.as_os_str().to_os_string();
        p.push(".dirty.wal");
        PathBuf::from(p)
    }

    fn remove_slot(&mut self, block_id: u64, slot: u32) {
        self.block_to_slot.remove(&block_id);
        self.dirty_blocks.remove(&block_id);
        self.release_slot(slot);
        self.evictor.remove(block_id);
    }

    // -------------------------------------------------------------------------
    // 崩溃恢复 Dirty WAL（*.dirty.wal）：硬断电后重启自动恢复未落盘脏块
    // -------------------------------------------------------------------------

    fn append_wal_dirty(&mut self, pairs: &[(u64, u32)]) -> io::Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let mut payload = Vec::with_capacity(pairs.len() * 12);
        for &(bid, slot) in pairs {
            payload.extend_from_slice(&bid.to_le_bytes());
            payload.extend_from_slice(&slot.to_le_bytes());
        }
        self.write_wal_frame(WAL_OP_DIRTY, pairs.len() as u32, &payload)
    }

    fn append_wal_removed(&mut self, bids: &[u64], op: u8) -> io::Result<()> {
        if bids.is_empty() {
            return Ok(());
        }
        let mut payload = Vec::with_capacity(bids.len() * 8);
        for &bid in bids {
            payload.extend_from_slice(&bid.to_le_bytes());
        }
        self.write_wal_frame(op, bids.len() as u32, &payload)
    }

    fn write_wal_frame(&mut self, op: u8, count: u32, payload: &[u8]) -> io::Result<()> {
        let crc = crc32_ieee(payload);
        let mut frame = Vec::with_capacity(13 + payload.len());
        frame.extend_from_slice(L2_WAL_FRAME_MAGIC);
        frame.push(op);
        frame.extend_from_slice(&count.to_le_bytes());
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(payload);
        let wal = self
            .wal_file
            .as_mut()
            .ok_or_else(|| io::Error::other("L2 WAL 文件未打开"))?;
        let old_len = wal.seek(SeekFrom::End(0))?;
        if let Err(err) = wal.write_all(&frame).and_then(|_| wal.flush()) {
            let _ = wal.set_len(old_len);
            let _ = wal.seek(SeekFrom::Start(old_len));
            return Err(err);
        }
        self.wal_entries_since_compact = self.wal_entries_since_compact.saturating_add(count as usize);
        Ok(())
    }

    fn drain_pending_wal_free_slots(&mut self) {
        let slots = std::mem::take(&mut self.pending_wal_free_slots);
        for slot in slots {
            self.release_slot(slot);
        }
    }

    fn sync_wal_durable(&mut self) -> io::Result<()> {
        self.file.sync_data()?;
        let wal = self
            .wal_file
            .as_ref()
            .ok_or_else(|| io::Error::other("L2 WAL 文件未打开"))?;
        wal.sync_data()?;
        self.drain_pending_wal_free_slots();
        Ok(())
    }

    /// 持续写入期间定期对 .dirty.wal 做原子检查点压缩，防止日志无限膨胀导致 SSD 耗尽或重启 OOM
    fn maybe_compact_wal(&mut self) {
        if self.dirty_blocks.is_empty() {
            return;
        }
        let threshold = self.dirty_blocks.len().saturating_mul(4).max(4096);
        if self.wal_entries_since_compact < threshold {
            return;
        }
        let _ = self.compact_wal_locked();
    }

    fn compact_wal_locked(&mut self) -> io::Result<()> {
        let mut pairs: Vec<(u64, u32)> = self
            .dirty_blocks
            .keys()
            .filter_map(|&bid| self.block_to_slot.get(&bid).map(|&slot| (bid, slot)))
            .collect();
        pairs.sort_unstable_by_key(|(bid, _)| *bid);
        let mut payload = Vec::with_capacity(pairs.len() * 12);
        for &(bid, slot) in &pairs {
            payload.extend_from_slice(&bid.to_le_bytes());
            payload.extend_from_slice(&slot.to_le_bytes());
        }
        let crc = crc32_ieee(&payload);
        let mut frame = Vec::with_capacity(13 + payload.len());
        frame.extend_from_slice(L2_WAL_FRAME_MAGIC);
        frame.push(WAL_OP_DIRTY);
        frame.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(&payload);

        let mut tmp_os = self.wal_path.as_os_str().to_os_string();
        tmp_os.push(".compact.tmp");
        let tmp_path = PathBuf::from(tmp_os);
        {
            let mut tmp = File::create(&tmp_path)?;
            tmp.write_all(&frame)?;
            tmp.sync_all()?;
        }

        // 先释放原 WAL 文件句柄以便 Windows MoveFileExW 原子替换；失败则重开原 WAL 保证不丢句柄
        let old_handle = self.wal_file.take();
        drop(old_handle);
        let publish_res = publish_durable_file(&tmp_path, &self.wal_path, true);
        if publish_res.is_err() {
            let _ = std::fs::remove_file(&tmp_path);
        }
        let reopened = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&self.wal_path)?;
        self.wal_file = Some(reopened);
        publish_res?;
        self.wal_entries_since_compact = pairs.len();
        self.drain_pending_wal_free_slots();
        Ok(())
    }

    /// 将 L2 数据文件与脏块 WAL 刷至 SSD 物理介质（由后台定时或显式刷盘触发，兼顾 600MB/s 写吞吐与断电恢复）
    pub fn sync_dirty_wal(&mut self) -> io::Result<()> {
        if !self.dirty_blocks.is_empty() || !self.pending_wal_free_slots.is_empty() {
            self.sync_wal_durable()?;
            self.maybe_compact_wal();
        }
        Ok(())
    }

    fn truncate_wal(&mut self) -> io::Result<()> {
        let wal = self
            .wal_file
            .as_mut()
            .ok_or_else(|| io::Error::other("L2 WAL 文件未打开"))?;
        wal.set_len(0)?;
        wal.seek(SeekFrom::Start(0))?;
        wal.sync_data()?;
        self.wal_entries_since_compact = 0;
        self.drain_pending_wal_free_slots();
        Ok(())
    }

    fn replay_dirty_wal(path: &Path) -> io::Result<(HashMap<u64, u32>, u64, bool)> {
        let mut dirty = HashMap::new();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((dirty, 0, false)),
            Err(err) => return Err(err),
        };
        let mut off = 0usize;
        while off < bytes.len() {
            let corrupt = || io::Error::new(
                io::ErrorKind::InvalidData,
                format!("L2 待写日志在偏移 {off} 处损坏，已保留原日志"),
            );
            let tail = &bytes[off..];
            let prefix = tail.len().min(L2_WAL_FRAME_MAGIC.len());
            if tail[..prefix] != L2_WAL_FRAME_MAGIC[..prefix] {
                return Err(corrupt());
            }
            if tail.len() < 13 {
                break;
            }
            let op = bytes[off + 4];
            let count = u32::from_le_bytes(bytes[off + 5..off + 9].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(bytes[off + 9..off + 13].try_into().unwrap());
            let entry_len = match op {
                WAL_OP_DIRTY => 12usize,
                WAL_OP_CLEAN | WAL_OP_DISCARD => 8usize,
                _ => return Err(corrupt()),
            };
            let payload_len = count.checked_mul(entry_len).ok_or_else(corrupt)?;
            let payload_start = off + 13;
            let payload_end = payload_start.checked_add(payload_len).ok_or_else(corrupt)?;
            if payload_end > bytes.len() {
                // 长度字段损坏也可能越过文件末尾。后面还存在帧头时禁止截断。
                if bytes[payload_start..].windows(4).any(|w| w == L2_WAL_FRAME_MAGIC) {
                    return Err(corrupt());
                }
                break;
            }
            let payload = &bytes[payload_start..payload_end];
            if crc32_ieee(payload) != expected_crc {
                return Err(corrupt());
            }
            match op {
                WAL_OP_DIRTY => {
                    for chunk in payload.chunks_exact(12) {
                        let bid = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
                        let slot = u32::from_le_bytes(chunk[8..12].try_into().unwrap());
                        dirty.insert(bid, slot);
                    }
                }
                WAL_OP_CLEAN | WAL_OP_DISCARD => {
                    for chunk in payload.chunks_exact(8) {
                        let bid = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
                        dirty.remove(&bid);
                    }
                }
                _ => return Err(corrupt()),
            }
            off = payload_end;
        }
        let needs_repair = bytes.len() > off;
        Ok((dirty, off as u64, needs_repair))
    }

    // -------------------------------------------------------------------------
    // 紧凑二进制索引持久化（*.idx.bin + 兼容旧 *.idx.json）
    // -------------------------------------------------------------------------

    fn load_binary_index(
        path: &Path,
        expected_task_id: &str,
        expected_block_size: usize,
        expected_max_slots: usize,
    ) -> Option<Vec<(u64, u32)>> {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() < 31 || &bytes[0..8] != L2_BIN_INDEX_MAGIC {
            return None;
        }
        let block_size = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        let max_slots = u32::from_le_bytes(bytes[12..16].try_into().ok()?) as usize;
        let clean = bytes[16] != 0;
        if !clean || block_size != expected_block_size {
            return None;
        }
        let id_len = u16::from_le_bytes(bytes[17..19].try_into().ok()?) as usize;
        let id_end = 19usize.checked_add(id_len)?;
        let header_end = id_end.checked_add(12)?;
        if bytes.len() < header_end {
            return None;
        }
        let task_id = std::str::from_utf8(&bytes[19..id_end]).ok()?;
        if task_id != expected_task_id {
            return None;
        }
        let count = u64::from_le_bytes(bytes[id_end..id_end + 8].try_into().ok()?) as usize;
        let expected_crc = u32::from_le_bytes(bytes[id_end + 8..header_end].try_into().ok()?);
        let payload = &bytes[header_end..];
        let payload_len = count.checked_mul(12)?;
        if payload.len() != payload_len {
            return None;
        }
        if crc32_ieee(payload) != expected_crc {
            return None;
        }
        let valid_slots = max_slots.min(expected_max_slots);
        let mut pairs = Vec::with_capacity(count.min(valid_slots));
        for chunk in payload.chunks_exact(12) {
            let bid = u64::from_le_bytes(chunk[0..8].try_into().ok()?);
            let slot = u32::from_le_bytes(chunk[8..12].try_into().ok()?);
            if (slot as usize) < valid_slots {
                pairs.push((bid, slot));
            }
        }
        Some(pairs)
    }

    fn load_legacy_json_index(
        path: &Path,
        expected_task_id: &str,
        expected_block_size: usize,
        expected_max_slots: usize,
    ) -> Option<Vec<(u64, u32)>> {
        let raw = std::fs::read_to_string(path).ok()?;
        let idx = serde_json::from_str::<L2IndexFile>(&raw).ok()?;
        if idx.magic == L2_INDEX_MAGIC
            && idx.task_id == expected_task_id
            && idx.block_size == expected_block_size
            && idx.max_slots == expected_max_slots
            && idx.clean_shutdown
        {
            Some(
                idx.mapping
                    .into_iter()
                    .filter_map(|(b, s)| u32::try_from(s).ok().map(|su| (b, su)))
                    .collect(),
            )
        } else {
            None
        }
    }

    fn persist_index(&self, clean_shutdown: bool) -> io::Result<()> {
        let id_bytes = self.task_id.as_bytes();
        let id_len = id_bytes.len().min(u16::MAX as usize);
        let entry_count = if clean_shutdown {
            self.block_to_slot.len()
        } else {
            0
        };
        let mut payload = Vec::with_capacity(entry_count * 12);
        if clean_shutdown {
            for (&bid, &slot) in &self.block_to_slot {
                payload.extend_from_slice(&bid.to_le_bytes());
                payload.extend_from_slice(&slot.to_le_bytes());
            }
        }
        let crc = crc32_ieee(&payload);

        let mut buf = Vec::with_capacity(31 + id_len + payload.len());
        buf.extend_from_slice(L2_BIN_INDEX_MAGIC);
        buf.extend_from_slice(&(self.block_size as u32).to_le_bytes());
        buf.extend_from_slice(&(self.max_slots as u32).to_le_bytes());
        buf.push(if clean_shutdown { 1 } else { 0 });
        buf.extend_from_slice(&(id_len as u16).to_le_bytes());
        buf.extend_from_slice(&id_bytes[..id_len]);
        buf.extend_from_slice(&(entry_count as u64).to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&payload);

        replace_cache_metadata(&self.index_path, &buf)?;
        if clean_shutdown && self.legacy_json_index_path.exists() {
            let _ = std::fs::remove_file(&self.legacy_json_index_path);
        }
        Ok(())
    }
}
