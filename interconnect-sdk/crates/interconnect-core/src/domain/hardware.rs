//! 宿主提供的稳定硬件描述，不依赖任何特定平台设备 API。

/// 对应小米设备画像所需的四段稳定源字符串；不属于认证凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardwareDescriptor {
    pub hardware: String,
    pub brand: String,
    pub product: String,
    pub model: String,
}

impl HardwareDescriptor {
    pub(crate) fn normalized(mut self) -> Self {
        let normalize = |value: &str| value.trim().chars().filter(|ch| !ch.is_control()).take(256).collect();
        self.hardware = normalize(&self.hardware);
        self.brand = normalize(&self.brand);
        self.product = normalize(&self.product);
        self.model = normalize(&self.model);
        self
    }
}

impl From<[String; 4]> for HardwareDescriptor {
    fn from([hardware, brand, product, model]: [String; 4]) -> Self {
        Self { hardware, brand, product, model }.normalized()
    }
}
