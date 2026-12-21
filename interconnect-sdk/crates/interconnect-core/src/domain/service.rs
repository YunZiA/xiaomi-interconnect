//! 业务能力描述与线路序列化独立，宿主不依赖 prost 报文。

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BusinessServiceInfo {
    pub service_name: String,
    pub package_name: String,
    pub service_data: Vec<u8>,
    pub flag: u32,
    pub customized_app_name: String,
}
