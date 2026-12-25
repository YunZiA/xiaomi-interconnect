//! 小米互传 5.5.1 在 WLAN 控制通道内协商的 Express 数据帧。
//! 文件块紧接固定长度的 TLV 描述，二者一起验证。结束块的数据长度为零，偏移必须等于文件大小。

use super::{TlvExpressFrame, TlvStreamlet};
use aes_gcm::{aead::{AeadInOut, KeyInit}, Aes128Gcm, Aes256Gcm, Nonce, Tag};
use anyhow::{bail, ensure, Result};

const DESCRIPTION_LEN: usize = 68;
const AUTH_LEN: usize = 12 + 16;
pub(crate) const DATA_HEADER_LEN: usize = 10;
/// 手机可一次发送 2 MiB 的正文，帧上限另计描述与认证开销。
pub(crate) const MAX_DATA_CHUNK: usize = 2 * 1024 * 1024;

/// 两种握手均使用本次协商的随机数据密钥，绝不把会话材料转换为调试文本。
pub(crate) enum DataCipher {
    Short(Aes128Gcm),
    Long(Aes256Gcm),
}

impl DataCipher {
    pub(crate) fn new(key: &[u8]) -> Result<Self> {
        match key.len() {
            16 => Ok(Self::Short(Aes128Gcm::new_from_slice(key).expect("已检查长度"))),
            32 => Ok(Self::Long(Aes256Gcm::new_from_slice(key).expect("已检查长度"))),
            _ => bail!("互传数据连接参数无效"),
        }
    }

    /// 返回含认证开销的线路载荷长度，须在分配缓冲区前调用。
    pub(crate) fn payload_len(header: &[u8; DATA_HEADER_LEN]) -> Result<usize> {
        let size = u32::from_be_bytes(header[6..].try_into()?) as usize;
        let overhead = AUTH_LEN + DESCRIPTION_LEN;
        ensure!((overhead..=overhead + MAX_DATA_CHUNK).contains(&size), "互传数据帧长度无效");
        Ok(size)
    }

    pub(crate) fn encode(&self, stream_id: i32, offset: i64, data: &[u8]) -> Result<Vec<u8>> {
        ensure!(data.len() <= MAX_DATA_CHUNK && offset >= 0, "互传数据超出分片范围");
        let desc = description(stream_id, offset, data.len());
        let size = AUTH_LEN + data.len() + desc.len();
        let mut packet = vec![0; DATA_HEADER_LEN + AUTH_LEN];
        packet[6..DATA_HEADER_LEN].copy_from_slice(&u32::try_from(size)?.to_be_bytes());
        packet.extend_from_slice(data);
        packet.extend_from_slice(&desc);
        let (header, plain) = packet[DATA_HEADER_LEN..].split_at_mut(AUTH_LEN);
        let iv: [u8;12] = rand::random();
        header[..12].copy_from_slice(&iv);
        let nonce = Nonce::from(iv);
        let tag = match self {
            Self::Short(cipher) => cipher.encrypt_inout_detached(&nonce, &[], plain.into()),
            Self::Long(cipher) => cipher.encrypt_inout_detached(&nonce, &[], plain.into()),
        }.map_err(|_| anyhow::anyhow!("互传分片加密失败"))?;
        header[12..].copy_from_slice(&tag);
        Ok(packet)
    }

    /// 按已审批的流、绝对偏移和实际长度匹配完整描述，正文内的相同魔数没有分隔含义。
    pub(crate) fn decode<'a>(&self, payload: &'a mut [u8], stream_id: i32, offset: i64) -> Result<&'a [u8]> {
        ensure!((AUTH_LEN + DESCRIPTION_LEN..=AUTH_LEN + DESCRIPTION_LEN + MAX_DATA_CHUNK).contains(&payload.len()),
            "互传密文长度无效");
        let (header, body) = payload.split_at_mut(AUTH_LEN);
        let nonce = Nonce::try_from(&header[..12]).expect("已检查随机数长度");
        let tag = Tag::try_from(&header[12..]).expect("已检查认证标签长度");
        match self {
            Self::Short(cipher) => cipher.decrypt_inout_detached(&nonce, &[], body.into(), &tag),
            Self::Long(cipher) => cipher.decrypt_inout_detached(&nonce, &[], body.into(), &tag),
        }.map_err(|_| anyhow::anyhow!("互传分片认证失败"))?;
        let (data, desc) = body.split_at(body.len() - DESCRIPTION_LEN);
        let expected = description(stream_id, offset, data.len());
        ensure!(desc == expected, "互传分片编号、位置或长度不符");
        Ok(data)
    }
}

fn description(stream_id: i32, offset: i64, length: usize) -> Vec<u8> {
    let mut bytes = TlvExpressFrame::Streamlet(TlvStreamlet {
        data: Vec::new(), stream_id, offset, state: length as i32,
    }).encode();
    // 结尾的大端 u16 仅计 TLV 长度，空尾片也需要它。
    bytes.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_description_covers_binary_payload_and_empty_end() {
        for len in [16,32] {
            let cipher = DataCipher::new(&vec![7;len]).unwrap();
            for data in [vec![], vec![1,1,255,255,0], vec![5; MAX_DATA_CHUNK]] {
                let mut packet = cipher.encode(2, 7, &data).unwrap();
                let size = DataCipher::payload_len(packet[..10].try_into().unwrap()).unwrap();
                assert_eq!(size, data.len() + 96);
                assert_eq!(packet.len(), size + 10);
                assert_eq!(cipher.decode(&mut packet[10..], 2, 7).unwrap(), data);
            }
        }
    }

    #[test]
    fn wrong_key_corruption_reordering_or_unbounded_data_fail_closed() {
        let cipher = DataCipher::new(&[3;16]).unwrap();
        let encoded = cipher.encode(2, 12, b"fixture").unwrap();
        let mut corrupt = encoded[10..].to_vec();
        corrupt[28] ^= 1;
        assert!(cipher.decode(&mut corrupt, 2, 12).is_err());
        assert!(cipher.decode(&mut encoded[10..].to_vec(), 3, 12).is_err());
        assert!(cipher.decode(&mut encoded[10..].to_vec(), 2, 0).is_err());
        assert!(DataCipher::new(&[0;16]).unwrap().decode(&mut encoded[10..].to_vec(),2,12).is_err());
        assert!(DataCipher::new(&[0;17]).is_err());
        assert!(DataCipher::payload_len(&[0;10]).is_err());
        assert!(DataCipher::payload_len(&[255;10]).is_err());
    }
}
