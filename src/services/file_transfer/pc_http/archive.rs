//! 旧版 PC 推送使用的 UStar TAR 与未压缩 ZIP 归档收发。

use super::model::{PcFileEntry, PcPulledFile};
use anyhow::{Context, bail};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(super) fn safe_file_name(name: &str, fallback: &str) -> String {
    let candidate = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty() && *value != "." && *value != "..")
        .unwrap_or(fallback);
    candidate.replace(['/', '\\', '\0'], "_")
}

/// 在内存中为 `files` 构建 POSIX UStar TAR 归档（`D1/a.java`）。
pub fn build_ustar_tar(files: &[PcFileEntry]) -> anyhow::Result<Vec<u8>> {
    if files.is_empty() {
        bail!("cannot build TAR for empty file list");
    }
    let mut out = Vec::new();
    for file in files {
        let path = file
            .local_path
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing local_path for {}", file.name))?;
        let data = std::fs::read(path)
            .with_context(|| format!("failed to read {} for TAR", path.display()))?;
        let mut header = [0u8; 512];
        let name_str = safe_file_name(&file.name, &file.id);
        let name_bytes = name_str.as_bytes();
        let copy_len = name_bytes.len().min(99);
        header[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_octal = format!("{:011o}\0", data.len());
        header[124..136].copy_from_slice(size_octal.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let chk_octal = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(chk_octal.as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&data);
        let pad = (512 - (data.len() % 512)) % 512;
        if pad > 0 {
            out.resize(out.len() + pad, 0);
        }
    }
    out.resize(out.len() + 1024, 0);
    Ok(out)
}

pub(super) fn is_ustar_tar(bytes: &[u8]) -> bool {
    bytes.len() >= 512 && &bytes[257..262] == b"ustar"
}

pub(super) fn extract_ustar_tar(
    bytes: &[u8],
    dest_dir: &Path,
    fallback_name: &str,
) -> anyhow::Result<Vec<PcPulledFile>> {
    let mut offset = 0usize;
    let mut files = Vec::new();
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = header[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let raw_name = std::str::from_utf8(&header[..name_end]).unwrap_or(fallback_name);
        let size_str = std::str::from_utf8(&header[124..136])
            .unwrap_or("0")
            .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let size = usize::from_str_radix(size_str, 8).unwrap_or(0);
        let typeflag = header[156];
        offset += 512;
        if offset + size > bytes.len() {
            bail!("truncated TAR entry {}", raw_name);
        }
        let data = &bytes[offset..offset + size];
        if typeflag == 0 || typeflag == b'0' {
            let file_name = safe_file_name(raw_name, fallback_name);
            let path = dest_dir.join(&file_name);
            std::fs::write(&path, data)?;
            let sha256 = hex::encode(Sha256::digest(data));
            files.push(PcPulledFile {
                file_name,
                path,
                size: data.len() as u64,
                sha256,
            });
        }
        offset += (size + 511) & !511;
    }
    Ok(files)
}

pub(super) fn extract_stored_zip(
    bytes: &[u8],
    dest_dir: &Path,
    fallback_name: &str,
) -> anyhow::Result<Vec<PcPulledFile>> {
    let mut offset = 0usize;
    let mut files = Vec::new();
    while offset + 30 <= bytes.len() && &bytes[offset..offset + 4] == b"PK\x03\x04" {
        let compression = u16::from_le_bytes([bytes[offset + 8], bytes[offset + 9]]);
        let comp_size = u32::from_le_bytes([
            bytes[offset + 18],
            bytes[offset + 19],
            bytes[offset + 20],
            bytes[offset + 21],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[offset + 26], bytes[offset + 27]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[offset + 28], bytes[offset + 29]]) as usize;
        let data_start = offset + 30 + name_len + extra_len;
        if compression != 0 || data_start + comp_size > bytes.len() {
            bail!("unsupported or truncated ZIP entry in PC push stream");
        }
        let raw_name = std::str::from_utf8(&bytes[offset + 30..offset + 30 + name_len])
            .unwrap_or(fallback_name);
        let data = &bytes[data_start..data_start + comp_size];
        if !raw_name.ends_with('/') {
            let file_name = safe_file_name(raw_name, fallback_name);
            let path = dest_dir.join(&file_name);
            std::fs::write(&path, data)?;
            let sha256 = hex::encode(Sha256::digest(data));
            files.push(PcPulledFile {
                file_name,
                path,
                size: data.len() as u64,
                sha256,
            });
        }
        offset = data_start + comp_size;
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TemporaryDirectory(std::path::PathBuf);

    impl TemporaryDirectory {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("pc-archive-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ustar_roundtrip_preserves_file_names_contents_and_padding() {
        let temp = TemporaryDirectory::new();
        let destination = temp.0.join("output");
        std::fs::create_dir(&destination).unwrap();
        let contents = [
            ("example.txt", vec![b'a'; 41]),
            ("sample.bin", vec![42; 513]),
        ];
        let entries: Vec<PcFileEntry> = contents
            .iter()
            .enumerate()
            .map(|(index, (name, data))| {
                let path = temp.0.join(name);
                std::fs::write(&path, data).unwrap();
                PcFileEntry {
                    name: name.to_string(),
                    size: data.len() as u64,
                    id: index.to_string(),
                    md5: String::new(),
                    file_type: 0,
                    path: String::new(),
                    local_path: Some(path),
                    mime_type: "application/octet-stream".to_owned(),
                }
            })
            .collect();
        let archive = build_ustar_tar(&entries).unwrap();
        assert!(is_ustar_tar(&archive));
        assert_eq!(archive.len() % 512, 0);
        let pulled = extract_ustar_tar(&archive, &destination, "received_file").unwrap();
        assert_eq!(pulled.len(), contents.len());
        for (file, (name, data)) in pulled.iter().zip(contents.iter()) {
            assert_eq!(file.file_name, *name);
            assert_eq!(&std::fs::read(&file.path).unwrap(), data);
            assert_eq!(file.size, data.len() as u64);
            assert_eq!(file.sha256, hex::encode(Sha256::digest(data)));
        }
    }

    #[test]
    fn stored_zip_extracts_uncompressed_file_entry() {
        let temp = TemporaryDirectory::new();
        let name = b"example.txt";
        let data = b"hello";
        // 当前提取器按 ZIP 本地文件条目读取，不依赖末尾的中央目录。
        let mut archive = vec![0; 30];
        archive[..4].copy_from_slice(b"PK\x03\x04");
        archive[4..6].copy_from_slice(&20u16.to_le_bytes());
        archive[14..18].copy_from_slice(&0x3610a686u32.to_le_bytes());
        archive[18..22].copy_from_slice(&(data.len() as u32).to_le_bytes());
        archive[22..26].copy_from_slice(&(data.len() as u32).to_le_bytes());
        archive[26..28].copy_from_slice(&(name.len() as u16).to_le_bytes());
        archive.extend_from_slice(name);
        archive.extend_from_slice(data);
        let files = extract_stored_zip(&archive, &temp.0, "received_file").unwrap();
        assert_eq!(files.len(), 1);
        let file = &files[0];
        assert_eq!(file.file_name, "example.txt");
        assert_eq!(file.size, data.len() as u64);
        assert_eq!(std::fs::read(&file.path).unwrap(), data);
        assert_eq!(file.sha256, hex::encode(Sha256::digest(data)));
    }
}
