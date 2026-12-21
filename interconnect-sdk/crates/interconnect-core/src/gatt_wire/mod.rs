//! 独立于驱动和业务会话的 GATT 线路分帧、容量及对端重组原语。

pub(crate) mod ingress;
mod framing;
pub use framing::*;
