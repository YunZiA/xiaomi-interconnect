//! 旧版线路要求的 MD5 值统一由现有 RustCrypto 实现计算，不在业务层重复实现算法。

use md5::{Digest, Md5};

pub(crate) fn md5_raw(input: &[u8]) -> [u8; 16] {
    Md5::digest(input).into()
}

pub(crate) fn md5_hex_lower(input: &[u8]) -> String {
    hex::encode(md5_raw(input))
}

pub(crate) fn md5_hex_upper(input: &[u8]) -> String {
    hex::encode_upper(md5_raw(input))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc1321_digest_preserves_wire_hex_case() {
        assert_eq!(md5_hex_lower(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex_upper(b"abc"), "900150983CD24FB0D6963F7D28E17F72");
    }
}
