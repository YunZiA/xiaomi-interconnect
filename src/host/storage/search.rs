//! 剪贴板子串检索的候选索引。每条记录只保留有界位图，碰撞可能多读正文，不能据此判定命中。

use super::{ClipboardRecord, Connection, Database};
use rusqlite::params;
use std::{collections::HashSet, path::Path};

#[cfg(test)]
mod tests;

/// 位图使用二次幂字节数，大小随正文增长，最大 16 KiB。空切片表示位图已饱和，必须复核正文。
pub(crate) struct SearchIndex(Vec<u8>);

/// 使用 UTF-8 字节窗口。中文单字已覆盖三个字节，短于三个字节的查询使用同长度的窗口。
/// 长查询只取前 64 个窗口，限制粘贴大段文本时每条记录的探测开销。
pub(crate) struct SearchProbe(Vec<u32>);

/// 缺少索引的旧记录也属于候选项。等页面确实读取该条正文时再补建，避免重复读取或提前扫描后续页。
#[derive(Default)]
pub(crate) struct SearchCandidates {
    pub(crate) ids: HashSet<i64>,
    missing: HashSet<i64>,
}

impl SearchCandidates {
    pub(crate) fn from_indexed(ids: HashSet<i64>) -> Self {
        Self { ids, ..Self::default() }
    }

    pub(crate) fn index_loaded(&self, db: &Database, records: &[ClipboardRecord]) -> anyhow::Result<()> {
        if self.missing.is_empty() {
            return Ok(());
        }
        // 正文不可原地修改。锁外计算位图，重取连接后只为仍然存在的主键保存。
        let indexes = records.iter()
            .filter(|r| self.missing.contains(&r.id))
            .map(|r| (r.id, SearchIndex::new(&r.content)))
            .collect::<Vec<_>>();
        if !indexes.is_empty() {
            let mut connection = db.connection()?;
            let tx = connection.transaction()?;
            for (id, index) in indexes {
                index.save(&tx, id)?;
            }
            tx.commit()?;
        }
        Ok(())
    }
}

fn hash(window: &[u8]) -> u32 {
    let key = window.iter().fold(1u32, |key, byte| (key << 8) | u32::from(*byte));
    key.wrapping_mul(0x9e37_79b1)
}

fn position(hash: u32, len: usize) -> (usize, u8) {
    let bit = hash >> (32 - len.trailing_zeros() - 3);
    (bit as usize / 8, 1 << (bit % 8))
}

impl SearchProbe {
    /// 查询词须与正文一样使用 Unicode 小写，空查询走普通分页。
    pub(crate) fn new(query: &str) -> Self {
        let width = query.len().clamp(1, 3);
        Self(query.as_bytes().windows(width).take(64).map(hash).collect())
    }

    fn matches(&self, bits: &[u8]) -> bool {
        !bits.len().is_power_of_two() || self.0.iter().all(|&hash| {
            let (byte, mask) = position(hash, bits.len());
            bits[byte] & mask != 0
        })
    }
}

impl SearchIndex {
    pub(crate) fn new(content: &str) -> Self {
        let len = content.len().clamp(64, 16 * 1024).next_power_of_two();
        let mut bits = vec![0u8; len];
        let mut used = 0;
        let lower = content.to_lowercase();
        let filename = Path::new(content).file_name().and_then(|n| n.to_str()).unwrap_or("文件");
        // 文件名的空值回退和依赖上下文的 Unicode 小写也须与界面的精确匹配一致。
        let extra = (filename != content).then(|| filename.to_lowercase())
            .filter(|name| !lower.contains(name));
        for text in std::iter::once(lower.as_str()).chain(extra.as_deref()) {
            for width in (1..=3).rev() {
                for window in text.as_bytes().windows(width) {
                    let (byte, mask) = position(hash(window), len);
                    if bits[byte] & mask == 0 {
                        bits[byte] |= mask;
                        used += 1;
                        if used >= len * 7 {
                            return Self(Vec::new());
                        }
                    }
                }
            }
        }
        Self(bits)
    }

    pub(crate) fn may_match(&self, probe: &SearchProbe) -> bool {
        probe.matches(&self.0)
    }

    pub(super) fn save(&self, db: &Connection, id: i64) -> anyhow::Result<()> {
        db.prepare_cached(
            "INSERT OR IGNORE INTO clipboard_search_v1(record_id, grams)
             SELECT id, ?2 FROM clipboard_history WHERE id = ?1"
        )?
            .execute(params![id, &self.0])?;
        Ok(())
    }
}

impl Database {
    /// 只探测已通过时间、类型和游标筛选的记录。
    pub(crate) fn search_candidates(&self, ids: &[i64], probe: &SearchProbe) -> anyhow::Result<SearchCandidates> {
        let mut candidates = SearchCandidates::default();
        let c = self.connection()?;
        let mut stmt = c.prepare_cached(
            "SELECT ids.value, s.grams FROM json_each(?1) AS ids
             LEFT JOIN clipboard_search_v1 AS s ON s.record_id = ids.value"
        )?;
        let mut rows = stmt.query([serde_json::to_string(ids)?])?;
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            match row.get_ref(1)? {
                rusqlite::types::ValueRef::Blob(bits) if !probe.matches(bits) => continue,
                rusqlite::types::ValueRef::Null => {
                    candidates.missing.insert(id);
                }
                _ => {}
            }
            candidates.ids.insert(id);
        }
        Ok(candidates)
    }
}
