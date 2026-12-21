//! 媒体解码独立于窗口与渲染生命周期。

mod decoder;
pub(super) use decoder::{DecodedYuvFrame, MirrorVideoDecoder};
