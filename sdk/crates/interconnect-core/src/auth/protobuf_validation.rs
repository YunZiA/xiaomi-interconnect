//! 认证消息共用的严格 Protobuf 信封校验；未知字段保留前向兼容，已知单值字段不得重复。

use anyhow::{anyhow, bail};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WireType {
    Varint = 0,
    LengthDelimited = 2,
}

#[derive(Clone, Copy)]
pub(super) struct FieldRule {
    number: u32,
    wire_type: WireType,
    repeated: bool,
}

impl FieldRule {
    pub(super) const fn singular(number: u32, wire_type: WireType) -> Self {
        Self {
            number,
            wire_type,
            repeated: false,
        }
    }
}

/// 对已知 protobuf tag 强制执行 wire-type 与单值防重校验，同时跳过前向兼容的未知 tag。
pub(super) fn validate_wire_fields(data: &[u8], rules: &[FieldRule], label: &str) -> anyhow::Result<()> {
    let mut offset = 0usize;
    let mut seen = vec![false; rules.len()];
    while offset < data.len() {
        let key = read_varint(data, &mut offset, label)?;
        let field_number = (key >> 3) as u32;
        let wire_number = (key & 0x07) as u8;
        if field_number == 0 {
            bail!("{label} contains protobuf field zero");
        }
        if let Some((index, rule)) = rules
            .iter()
            .enumerate()
            .find(|(_, rule)| rule.number == field_number)
        {
            if wire_number != rule.wire_type as u8 {
                bail!("{label} field {field_number} has the wrong protobuf wire type");
            }
            if seen[index] && !rule.repeated {
                bail!("{label} contains duplicate protobuf field {field_number}");
            }
            seen[index] = true;
        }
        match wire_number {
            0 => {
                let _ = read_varint(data, &mut offset, label)?;
            }
            1 => {
                offset = offset
                    .checked_add(8)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated 64-bit field"))?;
            }
            2 => {
                let len = read_varint(data, &mut offset, label)?;
                let len =
                    usize::try_from(len).map_err(|_| anyhow!("{label} field is too large"))?;
                offset = offset
                    .checked_add(len)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated field"))?;
            }
            5 => {
                offset = offset
                    .checked_add(4)
                    .filter(|end| *end <= data.len())
                    .ok_or_else(|| anyhow!("{label} contains a truncated 32-bit field"))?;
            }
            other => bail!("{label} field {field_number} has unsupported wire type {other}"),
        }
    }
    Ok(())
}

fn read_varint(data: &[u8], offset: &mut usize, label: &str) -> anyhow::Result<u64> {
    let mut value = 0u64;
    for shift in (0..70).step_by(7) {
        let byte = *data
            .get(*offset)
            .ok_or_else(|| anyhow!("{label} contains a truncated varint"))?;
        *offset += 1;
        if shift == 63 && byte > 1 {
            bail!("{label} contains an overflowing varint");
        }
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            if shift > 0 && byte == 0 {
                bail!("{label} contains a non-canonical varint");
            }
            return Ok(value);
        }
    }
    bail!("{label} contains an overlong varint")
}
