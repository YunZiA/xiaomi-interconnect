//! 可独立于 MessageCenter 线路编码及注册表使用的主题邮箱值类型。

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TopicKey {
    Static(u32),
    Dynamic(String),
}

/// 静态主题保留两组独立字节；动态主题名称由 key 表达。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicEnvelope {
    pub key: TopicKey,
    pub sequence: u8,
    pub base_data: Vec<u8>,
    pub extend_data: Vec<u8>,
}
/// 需要反向数据流的主题仅投递给已就绪的完整会话。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicAudience {
    All,
    StreamCapable,
}
