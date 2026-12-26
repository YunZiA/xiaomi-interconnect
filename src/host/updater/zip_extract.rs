//! 纯 Rust 精简 ZIP 单文件提取器（基于现有 `flate2`，零新增外部依赖）。
//!
//! 用于 Windows 便携更新包原地解压 `xiaomi_interconnect.exe`，避免拉起外部控制台窗口。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use flate2::read::DeflateDecoder;

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CDH_SIGNATURE: u32 = 0x0201_4b50;
const LFH_SIGNATURE: u32 = 0x0403_4b50;

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16> {
    let slice: [u8; 2] = buf
        .get(off..off + 2)
        .context("ZIP 头长度不足")?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32> {
    let slice: [u8; 4] = buf
        .get(off..off + 4)
        .context("ZIP 头长度不足")?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

/// 从 ZIP 归档中按基名（忽略大小写）提取单个目标文件到 `dest_path`。
pub fn extract_named_file_from_zip(
    zip_path: &Path,
    target_file_name: &str,
    dest_path: &Path,
) -> Result<()> {
    let mut file = File::open(zip_path).context("打开更新 ZIP 归档失败")?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        bail!("无效的 ZIP 归档（文件过短）");
    }

    // 在文件末尾最多 65557 字节内逆向搜索 End of Central Directory (EOCD)。
    let tail_len = file_len.min(65_557) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    let mut eocd_pos = None;
    for idx in (0..=tail_len.saturating_sub(22)).rev() {
        if read_u32_le(&tail, idx)? == EOCD_SIGNATURE {
            let comment_len = read_u16_le(&tail, idx + 20)? as usize;
            if idx + 22 + comment_len == tail_len {
                eocd_pos = Some(idx);
                break;
            }
        }
    }
    let eocd_idx = eocd_pos.context("未在 ZIP 归档中找到中央目录结束记录")?;
    let total_entries = read_u16_le(&tail, eocd_idx + 10)? as usize;
    let cd_size = read_u32_le(&tail, eocd_idx + 12)? as usize;
    let cd_offset = read_u32_le(&tail, eocd_idx + 16)? as u64;

    if cd_offset.saturating_add(cd_size as u64) > file_len {
        bail!("ZIP 中央目录偏移越界");
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd = vec![0u8; cd_size];
    file.read_exact(&mut cd)?;

    let mut cursor = 0usize;
    let mut matched = None;
    for _ in 0..total_entries {
        if cursor + 46 > cd.len() || read_u32_le(&cd, cursor)? != CDH_SIGNATURE {
            bail!("ZIP 中央目录项损坏");
        }
        let method = read_u16_le(&cd, cursor + 10)?;
        let compressed_size = read_u32_le(&cd, cursor + 20)? as u64;
        let uncompressed_size = read_u32_le(&cd, cursor + 24)? as u64;
        let name_len = read_u16_le(&cd, cursor + 28)? as usize;
        let extra_len = read_u16_le(&cd, cursor + 30)? as usize;
        let comment_len = read_u16_le(&cd, cursor + 32)? as usize;
        let local_offset = read_u32_le(&cd, cursor + 42)? as u64;

        let name_end = cursor + 46 + name_len;
        let entry_name = std::str::from_utf8(cd.get(cursor + 46..name_end).context("ZIP 条目名越界")?)
            .context("ZIP 条目名非 UTF-8")?;
        cursor = name_end + extra_len + comment_len;

        // 防止路径穿越并按路径末段匹配目标文件名。
        if entry_name.contains("..") || entry_name.starts_with('/') || entry_name.starts_with('\\') {
            continue;
        }
        let base_name = entry_name.rsplit(['/', '\\']).next().unwrap_or("");
        if base_name.eq_ignore_ascii_case(target_file_name) {
            matched = Some((method, compressed_size, uncompressed_size, local_offset));
            break;
        }
    }

    let (method, compressed_size, uncompressed_size, local_offset) =
        matched.with_context(|| format!("ZIP 归档中未找到目标文件 {target_file_name}"))?;

    file.seek(SeekFrom::Start(local_offset))?;
    let mut lfh = [0u8; 30];
    file.read_exact(&mut lfh)?;
    if read_u32_le(&lfh, 0)? != LFH_SIGNATURE {
        bail!("ZIP 本地文件头损坏");
    }
    let lfh_name_len = read_u16_le(&lfh, 26)? as u64;
    let lfh_extra_len = read_u16_le(&lfh, 28)? as u64;
    let data_offset = local_offset + 30 + lfh_name_len + lfh_extra_len;
    if data_offset.saturating_add(compressed_size) > file_len {
        bail!("ZIP 条目数据区越界");
    }

    file.seek(SeekFrom::Start(data_offset))?;
    let mut limited = file.take(compressed_size);
    let mut out = File::create(dest_path).context("创建解压目标文件失败")?;

    let written = match method {
        0 => std::io::copy(&mut limited, &mut out).context("复制未压缩 ZIP 条目失败")?,
        8 => {
            let mut decoder = DeflateDecoder::new(limited);
            std::io::copy(&mut decoder, &mut out).context("解压 Deflate ZIP 条目失败")?
        }
        other => bail!("不支持的 ZIP 压缩方式: {other}"),
    };
    out.flush()?;
    if written != uncompressed_size {
        let _ = std::fs::remove_file(dest_path);
        bail!("ZIP 解压长度校验失败（期望 {uncompressed_size}，实际 {written}）");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;

    fn build_single_entry_zip(entry_name: &str, content: &[u8], deflate: bool) -> Vec<u8> {
        let (method, compressed) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(content).unwrap();
            (8u16, enc.finish().unwrap())
        } else {
            (0u16, content.to_vec())
        };

        let mut buf = Vec::new();
        // Local File Header
        buf.extend_from_slice(&LFH_SIGNATURE.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&method.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // crc32 占位
        buf.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(content.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(entry_name.as_bytes());
        buf.extend_from_slice(&compressed);

        let cd_offset = buf.len() as u32;
        // Central Directory Header
        buf.extend_from_slice(&CDH_SIGNATURE.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&method.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(content.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(entry_name.as_bytes());

        let cd_size = buf.len() as u32 - cd_offset;
        // EOCD
        buf.extend_from_slice(&EOCD_SIGNATURE.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
    }

    #[test]
    fn extracts_stored_and_deflated_entries() {
        let dir = tempfile::tempdir().unwrap();
        let payload = b"MZ-fake-windows-executable-content-0123456789".repeat(32);

        for (deflate, name) in [(false, "stored.zip"), (true, "deflated.zip")] {
            let zip_bytes = build_single_entry_zip(
                "xiaomi-interconnect-0.2.0-windows-x64/xiaomi_interconnect.exe",
                &payload,
                deflate,
            );
            let zip_path = dir.path().join(name);
            std::fs::write(&zip_path, zip_bytes).unwrap();
            let out_path = dir.path().join(format!("{name}.exe"));
            extract_named_file_from_zip(&zip_path, "xiaomi_interconnect.exe", &out_path).unwrap();
            assert_eq!(std::fs::read(&out_path).unwrap(), payload);
        }
    }
}
