//! CoreBluetooth 与 Foundation Objective-C 对象的轻量封装及纯 Rust 编解码辅助。

use interconnect_core::driver_api::GattRequestError;
use objc2::msg_send;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::ffi::{CStr, c_char, c_void};
use uuid::Uuid;

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

#[link(name = "CoreBluetooth", kind = "framework")]
extern "C" {}

/// `CBManagerState` 枚举值（来自 Apple CoreBluetooth）。
pub(crate) const CB_MANAGER_STATE_UNKNOWN: isize = 0;
pub(crate) const CB_MANAGER_STATE_RESETTING: isize = 1;
pub(crate) const CB_MANAGER_STATE_UNSUPPORTED: isize = 2;
pub(crate) const CB_MANAGER_STATE_UNAUTHORIZED: isize = 3;
pub(crate) const CB_MANAGER_STATE_POWERED_OFF: isize = 4;
pub(crate) const CB_MANAGER_STATE_POWERED_ON: isize = 5;

/// `CBPeripheralState` 枚举值。
pub(crate) const CB_PERIPHERAL_STATE_CONNECTED: isize = 2;

/// `CBCharacteristicWriteType` 枚举值。
pub(crate) const CB_CHARACTERISTIC_WRITE_WITH_RESPONSE: isize = 0;
pub(crate) const CB_CHARACTERISTIC_WRITE_WITHOUT_RESPONSE: isize = 1;

/// `CBCharacteristicProperties` 位标志。
pub(crate) const CB_PROP_READ: usize = 0x02;
pub(crate) const CB_PROP_WRITE_WITHOUT_RESPONSE: usize = 0x04;
pub(crate) const CB_PROP_WRITE: usize = 0x08;
pub(crate) const CB_PROP_NOTIFY: usize = 0x10;

/// `CBAttributePermissions` 位标志。
pub(crate) const CB_PERM_READABLE: usize = 0x01;
pub(crate) const CB_PERM_WRITEABLE: usize = 0x02;

/// `CBATTError` 枚举值。
pub(crate) const CB_ATT_ERROR_SUCCESS: isize = 0x00;
pub(crate) const CB_ATT_ERROR_REQUEST_NOT_SUPPORTED: isize = 0x06;
pub(crate) const CB_ATT_ERROR_INVALID_OFFSET: isize = 0x07;
pub(crate) const CB_ATT_ERROR_UNLIKELY_ERROR: isize = 0x0E;

/// CoreBluetooth 广播与初始化字典标准键名。
pub(crate) const KEY_ADV_LOCAL_NAME: &str = "kCBAdvDataLocalName";
pub(crate) const KEY_ADV_MANUFACTURER_DATA: &str = "kCBAdvDataManufacturerData";
pub(crate) const KEY_ADV_SERVICE_DATA: &str = "kCBAdvDataServiceData";
pub(crate) const KEY_ADV_SERVICE_UUIDS: &str = "kCBAdvDataServiceUUIDs";
pub(crate) const KEY_SCAN_ALLOW_DUPLICATES: &str = "kCBScanOptionAllowDuplicates";
pub(crate) const KEY_INIT_SHOW_POWER_ALERT: &str = "kCBInitOptionShowPowerAlert";

/// 蓝牙 SIG 标准基础 UUID 后缀（用于 16-bit / 32-bit CBUUID 展开）。
const BLUETOOTH_BASE_UUID_SUFFIX: &str = "-0000-1000-8000-00805F9B34FB";

/// 跨线程持有已 retain 的 CoreBluetooth/Foundation 对象指针。
///
/// 安全性不变量：所有对底层 CoreBluetooth 对象的访问均须串行调度到其专属 GCD 串行队列执行；
/// 析构时自动包裹 `autoreleasepool`，避免在 Tokio worker 或无 RunLoop 裸线程释放最后引用时
/// 因 `-dealloc` 内部 KVO/XPC 自动释放对象而导致 `AutoreleasePoolPage` 单调累积。
#[derive(Clone)]
pub(crate) struct SendObj(std::mem::ManuallyDrop<Retained<AnyObject>>);

// 安全性：CoreBluetooth 对象引用计数操作为原子操作，且本驱动保证所有可变调用都在对应 GCD 串行队列执行。
unsafe impl Send for SendObj {}
unsafe impl Sync for SendObj {}

impl Drop for SendObj {
    fn drop(&mut self) {
        objc2::rc::autoreleasepool(|_| unsafe {
            std::mem::ManuallyDrop::drop(&mut self.0);
        });
    }
}

impl SendObj {
    /// 接管一个已 retain 的 Objective-C 对象。
    pub(crate) fn new(obj: Retained<AnyObject>) -> Self {
        Self(std::mem::ManuallyDrop::new(obj))
    }

    /// 对裸指针执行 retain 并封装；指针为空时返回 `None`。
    ///
    /// # Safety
    /// 调用方须保证 `ptr` 为空或指向有效的 Objective-C 对象。
    pub(crate) unsafe fn retain_ptr(ptr: *mut AnyObject) -> Option<Self> {
        let obj = unsafe { Retained::retain(ptr)? };
        Some(Self(std::mem::ManuallyDrop::new(obj)))
    }

    /// 获取底层不可变引用（供 `msg_send!` 调用）。
    pub(crate) fn as_ref(&self) -> &AnyObject {
        &self.0
    }
}

/// 由 Rust 字符串创建 `NSString`（UTF-8 编码，支持任意 UTF-8 字节）。
pub(crate) fn nsstring(s: &str) -> Retained<AnyObject> {
    const NS_UTF8_STRING_ENCODING: usize = 4;
    let cls = AnyClass::get(c"NSString").expect("NSString 类应存在");
    unsafe {
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let raw: *mut AnyObject = msg_send![
            alloc,
            initWithBytes: s.as_ptr() as *const c_void,
            length: s.len(),
            encoding: NS_UTF8_STRING_ENCODING
        ];
        Retained::from_raw(raw).expect("NSString initWithBytes 应成功")
    }
}

/// 从 `NSString` 指针读取 Rust `String`。
///
/// # Safety
/// `obj` 必须为空或指向有效的 `NSString` 对象。
pub(crate) unsafe fn nsstring_to_rust(obj: *const AnyObject) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    let utf8: *const c_char = unsafe { msg_send![obj, UTF8String] };
    if utf8.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(utf8) }.to_string_lossy().into_owned())
}

/// 由字节切片创建 `NSData`。
pub(crate) fn nsdata_from_bytes(bytes: &[u8]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSData").expect("NSData 类应存在");
    unsafe {
        let obj: Option<Retained<AnyObject>> = msg_send![
            cls,
            dataWithBytes: bytes.as_ptr() as *const c_void,
            length: bytes.len()
        ];
        obj.expect("NSData dataWithBytes 应成功")
    }
}

/// 从 `NSData` 指针拷贝出字节向量。
///
/// # Safety
/// `obj` 必须为空或指向有效的 `NSData` 对象。
pub(crate) unsafe fn nsdata_to_vec(obj: *const AnyObject) -> Vec<u8> {
    if obj.is_null() {
        return Vec::new();
    }
    let len: usize = unsafe { msg_send![obj, length] };
    if len == 0 {
        return Vec::new();
    }
    let ptr: *const c_void = unsafe { msg_send![obj, bytes] };
    if ptr.is_null() {
        return Vec::new();
    }
    unsafe { std::slice::from_raw_parts(ptr as *const u8, len) }.to_vec()
}

/// 创建布尔值对应的 `NSNumber`。
pub(crate) fn nsnumber_from_bool(value: bool) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSNumber").expect("NSNumber 类应存在");
    unsafe {
        let obj: Option<Retained<AnyObject>> = msg_send![cls, numberWithBool: Bool::new(value)];
        obj.expect("NSNumber numberWithBool 应成功")
    }
}

/// 从 `NSNumber` 读取 `i16`；用于解析 RSSI（忽略 CoreBluetooth 哨兵值 127）。
///
/// # Safety
/// `obj` 必须为空或指向有效的 `NSNumber` 对象。
pub(crate) unsafe fn nsnumber_to_rssi(obj: *const AnyObject) -> Option<i16> {
    if obj.is_null() {
        return None;
    }
    let raw: isize = unsafe { msg_send![obj, integerValue] };
    if raw == 127 || !(i16::MIN as isize..=i16::MAX as isize).contains(&raw) {
        return None;
    }
    Some(raw as i16)
}

/// 由对象引用切片创建 `NSMutableArray`。
pub(crate) fn nsarray_from_objects(objects: &[&AnyObject]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSMutableArray").expect("NSMutableArray 类应存在");
    unsafe {
        let array: Option<Retained<AnyObject>> = msg_send![cls, arrayWithCapacity: objects.len()];
        let array = array.expect("NSMutableArray arrayWithCapacity 应成功");
        for obj in objects {
            let _: () = msg_send![&*array, addObject: *obj];
        }
        array
    }
}

/// 由 `(key, value)` 对创建 `NSMutableDictionary`。
pub(crate) fn nsdictionary_from_pairs(pairs: &[(&AnyObject, &AnyObject)]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSMutableDictionary").expect("NSMutableDictionary 类应存在");
    unsafe {
        let dict: Option<Retained<AnyObject>> =
            msg_send![cls, dictionaryWithCapacity: pairs.len()];
        let dict = dict.expect("NSMutableDictionary dictionaryWithCapacity 应成功");
        for (key, value) in pairs {
            let _: () = msg_send![&*dict, setObject: *value, forKey: *key];
        }
        dict
    }
}

/// 从 `NSUUID` 提取 16 字节原始标识。
///
/// # Safety
/// `nsuuid` 必须为空或指向有效的 `NSUUID` 对象。
pub(crate) unsafe fn nsuuid_to_bytes(nsuuid: *const AnyObject) -> Option<[u8; 16]> {
    if nsuuid.is_null() {
        return None;
    }
    let mut bytes = [0u8; 16];
    let _: () = unsafe { msg_send![nsuuid, getUUIDBytes: bytes.as_mut_ptr()] };
    Some(bytes)
}

/// 由 16 字节构造 `NSUUID`。
pub(crate) fn nsuuid_from_bytes(bytes: &[u8; 16]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSUUID").expect("NSUUID 类应存在");
    unsafe {
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithUUIDBytes: bytes.as_ptr()];
        Retained::from_raw(raw).expect("NSUUID initWithUUIDBytes 应成功")
    }
}

/// 从 `NSError` 提取可读描述文本。
///
/// # Safety
/// `error` 必须为空或指向有效的 `NSError` 对象。
pub(crate) unsafe fn nserror_description(error: *const AnyObject) -> String {
    if error.is_null() {
        return "未知 CoreBluetooth 错误".to_string();
    }
    let desc: *const AnyObject = unsafe { msg_send![error, localizedDescription] };
    unsafe { nsstring_to_rust(desc) }.unwrap_or_else(|| "未知 CoreBluetooth 错误".to_string())
}

/// 将 CoreBluetooth `CBUUID.UUIDString`（支持 16-bit、32-bit 与 128-bit 格式）解析为标准 128-bit [`Uuid`]。
pub(crate) fn cbuuid_str_to_uuid(raw: &str) -> Option<Uuid> {
    let trimmed = raw.trim();
    match trimmed.len() {
        4 if trimmed.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let expanded = format!("0000{}{}", trimmed.to_ascii_uppercase(), BLUETOOTH_BASE_UUID_SUFFIX);
            Uuid::parse_str(&expanded).ok()
        }
        8 if trimmed.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let expanded = format!("{}{}", trimmed.to_ascii_uppercase(), BLUETOOTH_BASE_UUID_SUFFIX);
            Uuid::parse_str(&expanded).ok()
        }
        _ => Uuid::parse_str(trimmed).ok(),
    }
}

/// 将标准 128-bit [`Uuid`] 格式化为 CoreBluetooth `CBUUID` 接受的规范大写字符串。
/// 若属于蓝牙 SIG 基础 UUID 范围且高 16 位为 0，则压缩为 16-bit 短格式，与 CoreBluetooth 规范一致。
pub(crate) fn uuid_to_cbuuid_str(uuid: Uuid) -> String {
    let bytes = uuid.as_bytes();
    // 蓝牙 SIG 基础 UUID 后 12 字节固定为 0000-1000-8000-00805F9B34FB。
    const BASE_TAIL: [u8; 12] = [
        0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB,
    ];
    if bytes[4..16] == BASE_TAIL {
        if bytes[0] == 0 && bytes[1] == 0 {
            return format!("{:02X}{:02X}", bytes[2], bytes[3]);
        }
        return format!(
            "{:02X}{:02X}{:02X}{:02X}",
            bytes[0], bytes[1], bytes[2], bytes[3]
        );
    }
    uuid.hyphenated().encode_upper(&mut Uuid::encode_buffer()).to_owned()
}

/// 由标准 [`Uuid`] 构造 CoreBluetooth `CBUUID` 对象。
pub(crate) fn cbuuid_from_uuid(uuid: Uuid) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"CBUUID").expect("CBUUID 类应存在");
    let s = nsstring(&uuid_to_cbuuid_str(uuid));
    unsafe {
        let obj: Option<Retained<AnyObject>> = msg_send![cls, UUIDWithString: &*s];
        obj.expect("CBUUID UUIDWithString 应成功")
    }
}

/// 从 CoreBluetooth `CBUUID` 对象解析标准 128-bit [`Uuid`]。
///
/// # Safety
/// `cbuuid` 必须为空或指向有效的 `CBUUID` 对象。
pub(crate) unsafe fn cbuuid_to_uuid(cbuuid: *const AnyObject) -> Option<Uuid> {
    if cbuuid.is_null() {
        return None;
    }
    let uuid_str: *const AnyObject = unsafe { msg_send![cbuuid, UUIDString] };
    let text = unsafe { nsstring_to_rust(uuid_str) }?;
    cbuuid_str_to_uuid(&text)
}

/// 按蓝牙规范拆解 `kCBAdvDataManufacturerData`：前 2 字节小端 u16 公司 ID + 剩余载荷。
pub(crate) fn parse_manufacturer_data(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    if raw.len() < 2 {
        return None;
    }
    let company_id = u16::from_le_bytes([raw[0], raw[1]]);
    Some((company_id, raw[2..].to_vec()))
}

/// 对 GATT Read 响应载荷执行偏移量切片；偏移超出长度时返回 `InvalidOffset`。
pub(crate) fn slice_read_offset(value: &[u8], offset: usize) -> Result<Vec<u8>, GattRequestError> {
    if offset > value.len() {
        return Err(GattRequestError::InvalidOffset);
    }
    Ok(value[offset..].to_vec())
}

/// 将 [`GattRequestError`] 映射为 CoreBluetooth `CBATTError` 状态码。
pub(crate) fn gatt_error_to_cb_att_status(error: GattRequestError) -> isize {
    match error {
        GattRequestError::NotSupported => CB_ATT_ERROR_REQUEST_NOT_SUPPORTED,
        GattRequestError::InvalidOffset => CB_ATT_ERROR_INVALID_OFFSET,
        GattRequestError::Failed | GattRequestError::Disconnected => CB_ATT_ERROR_UNLIKELY_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::rc::autoreleasepool;
    use objc2::runtime::NSObject;
    use objc2::{AnyThread, DefinedClass, define_class};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Arc<AtomicUsize>]
        struct AutoreleasedChildProbe;

        impl AutoreleasedChildProbe {}
    );

    impl Drop for AutoreleasedChildProbe {
        fn drop(&mut self) {
            self.ivars().fetch_sub(1, Ordering::AcqRel);
        }
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = Arc<AtomicUsize>]
        struct DeallocAutoreleaseParentProbe;

        impl DeallocAutoreleaseParentProbe {}
    );

    impl Drop for DeallocAutoreleaseParentProbe {
        fn drop(&mut self) {
            // 模拟 CoreBluetooth `-dealloc` 在析构时向当前线程自动释放池投递临时对象。
            let counter = Arc::clone(self.ivars());
            counter.fetch_add(1, Ordering::AcqRel);
            let this = AutoreleasedChildProbe::alloc().set_ivars(counter);
            let child: Retained<AutoreleasedChildProbe> = unsafe { msg_send![super(this), init] };
            let raw = Retained::into_raw(child);
            let _: *mut AnyObject = unsafe { msg_send![raw, autorelease] };
        }
    }

    #[test]
    fn send_obj_drop_drains_autorelease_pool_on_bare_thread() {
        let alive_children = Arc::new(AtomicUsize::new(0));
        let counter_for_thread = Arc::clone(&alive_children);

        // 在无 NSRunLoop、无外层 autoreleasepool 的裸线程上释放 SendObj，
        // 并在线程退出前当场断言子探针已随 SendObj::drop 内置池弹出而立即销毁。
        let alive_immediately_after_drop = std::thread::spawn(move || {
            let parent_obj = {
                let this = DeallocAutoreleaseParentProbe::alloc().set_ivars(Arc::clone(&counter_for_thread));
                let parent: Retained<DeallocAutoreleaseParentProbe> =
                    unsafe { msg_send![super(this), init] };
                SendObj::new(unsafe { Retained::cast_unchecked(parent) })
            };
            drop(parent_obj);
            counter_for_thread.load(Ordering::Acquire)
        })
        .join()
        .expect("裸线程测试执行失败");

        assert_eq!(
            alive_immediately_after_drop, 0,
            "SendObj::drop 必须在返回前即时排空 -dealloc 产生的自动释放对象"
        );
        assert_eq!(alive_children.load(Ordering::Acquire), 0);
    }

    #[test]
    fn foundation_and_cbuuid_msg_send_encodings_round_trip() {
        autoreleasepool(|_| {
            // 验证 NSData::bytes 返回 *const c_void 在 objc2 debug 编码校验下不 panic。
            let payload = b"fixture-ble-payload";
            let data = nsdata_from_bytes(payload);
            assert_eq!(unsafe { nsdata_to_vec(&*data) }, payload);

            // 验证 NSString 与 NSUUID 编解码。
            let s = nsstring("fixture-local-name");
            assert_eq!(
                unsafe { nsstring_to_rust(&*s) }.as_deref(),
                Some("fixture-local-name")
            );
            let raw_uuid = [0x22u8; 16];
            let nsuuid = nsuuid_from_bytes(&raw_uuid);
            assert_eq!(unsafe { nsuuid_to_bytes(&*nsuuid) }, Some(raw_uuid));

            // 验证 CBUUID 往返。
            let uuid = Uuid::parse_str("a1b2c3d4-e5f6-47a8-9b0c-1d2e3f4a5b6c").unwrap();
            let cbuuid = cbuuid_from_uuid(uuid);
            assert_eq!(unsafe { cbuuid_to_uuid(&*cbuuid) }, Some(uuid));
        });
    }
}
