//! 宿主采集用于首次构造身份档案的硬件描述，已保存档案不随探测结果变化。

pub(crate) fn hardware_identity_strings() -> [String; 4] {
    let architecture = std::env::consts::ARCH.to_owned();
    let board_name = read_stable_text("/sys/class/dmi/id/board_name");
    let board_vendor = read_stable_text("/sys/class/dmi/id/board_vendor");
    let product_name = read_stable_text("/sys/class/dmi/id/product_name");
    let product_version = read_stable_text("/sys/class/dmi/id/product_version");
    let sys_vendor = read_stable_text("/sys/class/dmi/id/sys_vendor");
    [
        board_name.unwrap_or_else(|| architecture.clone()),
        sys_vendor.or(board_vendor).unwrap_or_else(|| crate::paths::platform_name().into()),
        product_name.unwrap_or_else(|| "PC".into()),
        product_version.unwrap_or(architecture),
    ]
}

fn read_stable_text(path: &str) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let normalized: String = text.trim().chars()
        .filter(|character| !character.is_control())
        .take(256)
        .collect();
    (!normalized.is_empty()).then_some(normalized)
}
