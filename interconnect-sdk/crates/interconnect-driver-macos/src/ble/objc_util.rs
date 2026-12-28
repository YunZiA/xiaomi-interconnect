//! CoreBluetooth 与 Foundation Objective-C 对象的轻量封装及纯 Rust 编解码辅助。
//!
//! 本模块是 macOS BLE 驱动中所有 Foundation / CoreBluetooth `msg_send!` 的统一收口层，
//! 负责维护 ObjC 引用计数（Create/Get Rule）、`autoreleasepool` 边界与 GCD 串行队列亲和性契约。

use anyhow::{Result, anyhow};
use dispatch2::DispatchQueue;
use interconnect_core::driver_api::GattRequestError;
use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::ffi::{CStr, c_char, c_void};
use std::ptr;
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
const CB_ATT_ERROR_INVALID_OFFSET: isize = 0x07;
pub(crate) const CB_ATT_ERROR_UNLIKELY_ERROR: isize = 0x0E;

/// CoreBluetooth 广播与初始化字典标准键名。
pub(crate) const KEY_ADV_LOCAL_NAME: &str = "kCBAdvDataLocalName";
pub(crate) const KEY_ADV_MANUFACTURER_DATA: &str = "kCBAdvDataManufacturerData";
pub(crate) const KEY_ADV_SERVICE_DATA: &str = "kCBAdvDataServiceData";
const KEY_ADV_SERVICE_UUIDS: &str = "kCBAdvDataServiceUUIDs";
const KEY_SCAN_ALLOW_DUPLICATES: &str = "kCBScanOptionAllowDuplicates";
const KEY_INIT_SHOW_POWER_ALERT: &str = "kCBInitOptionShowPowerAlert";

/// 蓝牙 SIG 标准基础 UUID 后缀（用于 16-bit / 32-bit CBUUID 展开）。
const BLUETOOTH_BASE_UUID_SUFFIX: &str = "-0000-1000-8000-00805F9B34FB";

/// 跨线程持有已 retain 的 CoreBluetooth/Foundation 对象指针。
///
/// 安全性不变量：所有对底层 CoreBluetooth 对象的访问均须串行调度到其专属 GCD 串行队列执行；
/// 析构时自动包裹 `autoreleasepool`，避免在 Tokio worker 或无 RunLoop 裸线程释放最后引用时
/// 因 `-dealloc` 内部 KVO/XPC 自动释放对象而导致 `AutoreleasePoolPage` 单调累积。
#[derive(Clone)]
pub(crate) struct SendObj(std::mem::ManuallyDrop<Retained<AnyObject>>);

// SAFETY: CoreBluetooth/Foundation 对象的引用计数增减由 ObjC 运行时原子操作保证；
// 本驱动保证所有可变状态访问均串行调度到对应 GCD 串行队列执行，跨线程转移所有权安全。
unsafe impl Send for SendObj {}

// SAFETY: CoreBluetooth/Foundation 对象的引用计数增减为原子操作，且调用方仅在对应 GCD
// 串行队列内通过 `as_ref()` 发起消息发送，不存在并发数据竞争。
unsafe impl Sync for SendObj {}

impl Drop for SendObj {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            // SAFETY: `self.0` 仅在 `Drop` 中销毁一次，且外层已包裹 `autoreleasepool`
            // 以即时排空 `-dealloc` 期间产生的临时自动释放对象。
            unsafe {
                std::mem::ManuallyDrop::drop(&mut self.0);
            }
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
        // SAFETY: 由调用方保证 `ptr` 为空或指向有效 ObjC 对象；`Retained::retain`
        // 遵循 Get Rule 递增引用计数并接管一份独立所有权。
        let obj = unsafe { Retained::retain(ptr)? };
        Some(Self(std::mem::ManuallyDrop::new(obj)))
    }

    /// 获取底层不可变引用（供 CoreBluetooth 串行队列内消息发送使用）。
    pub(crate) fn as_ref(&self) -> &AnyObject {
        &self.0
    }
}

/// 由 Rust 字符串创建 `NSString`（UTF-8 编码，支持任意 UTF-8 字节）。
pub(crate) fn nsstring(s: &str) -> Retained<AnyObject> {
    const NS_UTF8_STRING_ENCODING: usize = 4;
    let cls = AnyClass::get(c"NSString").expect("NSString 类应存在");
    // SAFETY: Foundation 框架已链接，`alloc` + `initWithBytes:length:encoding:` 遵循 Create Rule
    // 返回 +1 所有权指针，由 `Retained::from_raw` 接管；`s` 的字节切片在调用期间有效。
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
/// `obj` 必须为空或指向有效的 `NSString` 对象，且当前线程处于有效的 `autoreleasepool` 作用域内。
pub(crate) unsafe fn nsstring_to_rust(obj: *const AnyObject) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `obj` 为有效 `NSString`；`UTF8String` 返回以 NUL 结尾的内部/自动释放缓冲区指针。
    let utf8: *const c_char = unsafe { msg_send![obj, UTF8String] };
    if utf8.is_null() {
        return None;
    }
    // SAFETY: `utf8` 非空且由 `NSString.UTF8String` 保证以 NUL 结尾，在当前作用域内只读拷贝。
    let cstr = unsafe { CStr::from_ptr(utf8) };
    Some(cstr.to_string_lossy().into_owned())
}

/// 由字节切片创建 `NSData`。
fn nsdata_from_bytes(bytes: &[u8]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSData").expect("NSData 类应存在");
    // SAFETY: Foundation 框架已链接，`dataWithBytes:length:` 拷贝 `bytes` 指向的缓冲区，
    // 返回的自动释放对象由 `objc2` 按类型签名自动 retain 为 `Retained<AnyObject>`。
    let obj: Option<Retained<AnyObject>> = unsafe {
        msg_send![
            cls,
            dataWithBytes: bytes.as_ptr() as *const c_void,
            length: bytes.len()
        ]
    };
    obj.expect("NSData dataWithBytes 应成功")
}

/// 从 `NSData` 指针拷贝出字节向量。
///
/// # Safety
/// `obj` 必须为空或指向有效的 `NSData` 对象。
pub(crate) unsafe fn nsdata_to_vec(obj: *const AnyObject) -> Vec<u8> {
    if obj.is_null() {
        return Vec::new();
    }
    // SAFETY: 由调用方保证 `obj` 为有效 `NSData`，`length` 返回有效字节长度。
    let len: usize = unsafe { msg_send![obj, length] };
    if len == 0 {
        return Vec::new();
    }
    // SAFETY: 由调用方保证 `obj` 为有效 `NSData`，`bytes` 返回至少 `len` 字节的只读指针。
    let ptr: *const c_void = unsafe { msg_send![obj, bytes] };
    if ptr.is_null() {
        return Vec::new();
    }
    // SAFETY: `ptr` 非空且由 `NSData` 保证在本次同步调用期间拥有至少 `len` 字节有效只读内存。
    let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    slice.to_vec()
}

/// 创建布尔值对应的 `NSNumber`。
fn nsnumber_from_bool(value: bool) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSNumber").expect("NSNumber 类应存在");
    // SAFETY: Foundation 框架已链接，`numberWithBool:` 返回自动释放的 `NSNumber`，
    // 由 `objc2` 自动 retain 为 `Retained<AnyObject>`。
    let obj: Option<Retained<AnyObject>> =
        unsafe { msg_send![cls, numberWithBool: Bool::new(value)] };
    obj.expect("NSNumber numberWithBool 应成功")
}

/// 从 `NSNumber` 读取 `i16`；用于解析 RSSI（忽略 CoreBluetooth 哨兵值 127）。
///
/// # Safety
/// `obj` 必须为空或指向有效的 `NSNumber` 对象。
pub(crate) unsafe fn nsnumber_to_rssi(obj: *const AnyObject) -> Option<i16> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `obj` 为有效 `NSNumber`，`integerValue` 为只读标量查询。
    let raw: isize = unsafe { msg_send![obj, integerValue] };
    if raw == 127 || !(i16::MIN as isize..=i16::MAX as isize).contains(&raw) {
        return None;
    }
    Some(raw as i16)
}

/// 由对象引用切片创建 `NSMutableArray`。
fn nsarray_from_objects(objects: &[&AnyObject]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSMutableArray").expect("NSMutableArray 类应存在");
    // SAFETY: Foundation 框架已链接，`arrayWithCapacity:` 返回的集合由 `objc2` 自动 retain；
    // 切片内每个 `&AnyObject` 均非空有效，`addObject:` 内部对其执行 retain。
    unsafe {
        let array: Option<Retained<AnyObject>> = msg_send![cls, arrayWithCapacity: objects.len()];
        let array = array.expect("NSMutableArray arrayWithCapacity 应成功");
        for obj in objects {
            let _: () = msg_send![&*array, addObject: *obj];
        }
        array
    }
}

/// 查询 `NSArray` 元素数量；指针为空时返回 0。
///
/// # Safety
/// `array` 必须为空或指向有效的 `NSArray` 对象。
pub(crate) unsafe fn nsarray_count(array: *const AnyObject) -> usize {
    if array.is_null() {
        return 0;
    }
    // SAFETY: 由调用方保证 `array` 为有效 `NSArray`，`count` 返回当前元素个数。
    unsafe { msg_send![array, count] }
}

/// 按索引读取 `NSArray` 中的元素裸指针（不增加引用计数）；索引越界时由调用方保证不会发生。
///
/// # Safety
/// `array` 必须指向有效的 `NSArray` 对象且 `idx < nsarray_count(array)`。
pub(crate) unsafe fn nsarray_object_at(array: *const AnyObject, idx: usize) -> *mut AnyObject {
    // SAFETY: 由调用方保证 `array` 有效且 `idx` 在有效边界内；遵循 Get Rule 返回借用指针。
    unsafe { msg_send![array, objectAtIndex: idx] }
}

/// 由 `(key, value)` 对创建 `NSMutableDictionary`。
fn nsdictionary_from_pairs(pairs: &[(&AnyObject, &AnyObject)]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSMutableDictionary").expect("NSMutableDictionary 类应存在");
    // SAFETY: Foundation 框架已链接，`dictionaryWithCapacity:` 返回由 `objc2` retain 的字典；
    // 所有 `key`/`value` 引用均非空有效，`setObject:forKey:` 内部按规范拷贝键并 retain 值。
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

/// 从 `NSDictionary` 读取指定键对应的值指针（遵循 Get Rule，不增加引用计数）。
///
/// # Safety
/// `dict` 必须为空或指向有效的 `NSDictionary` 对象，`key` 必须指向有效的键对象。
pub(crate) unsafe fn nsdict_object_for_key(
    dict: *const AnyObject,
    key: *const AnyObject,
) -> *const AnyObject {
    if dict.is_null() || key.is_null() {
        return ptr::null();
    }
    // SAFETY: 由调用方保证 `dict` 为有效 `NSDictionary` 且 `key` 有效，`objectForKey:` 返回借用指针或 nil。
    unsafe { msg_send![dict, objectForKey: key] }
}

/// 获取 `NSDictionary` 的所有键数组指针（遵循 Get Rule）。
///
/// # Safety
/// `dict` 必须为空或指向有效的 `NSDictionary` 对象，且当前处于有效 `autoreleasepool` 内。
pub(crate) unsafe fn nsdict_all_keys(dict: *const AnyObject) -> *const AnyObject {
    if dict.is_null() {
        return ptr::null();
    }
    // SAFETY: 由调用方保证 `dict` 为有效 `NSDictionary`，`allKeys` 返回自动释放的 `NSArray`。
    unsafe { msg_send![dict, allKeys] }
}

/// 从 `NSUUID` 提取 16 字节原始标识。
///
/// # Safety
/// `nsuuid` 必须为空或指向有效的 `NSUUID` 对象。
unsafe fn nsuuid_to_bytes(nsuuid: *const AnyObject) -> Option<[u8; 16]> {
    if nsuuid.is_null() {
        return None;
    }
    let mut bytes = [0u8; 16];
    // SAFETY: 由调用方保证 `nsuuid` 为有效 `NSUUID`，`bytes` 为 16 字节可写栈缓冲区。
    let _: () = unsafe { msg_send![nsuuid, getUUIDBytes: bytes.as_mut_ptr()] };
    Some(bytes)
}

/// 由 16 字节构造 `NSUUID`。
fn nsuuid_from_bytes(bytes: &[u8; 16]) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"NSUUID").expect("NSUUID 类应存在");
    // SAFETY: Foundation 框架已链接，`alloc` + `initWithUUIDBytes:` 遵循 Create Rule 返回 +1 对象，
    // `bytes` 指向 16 字节有效内存，由 `Retained::from_raw` 接管所有权。
    unsafe {
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let raw: *mut AnyObject = msg_send![alloc, initWithUUIDBytes: bytes.as_ptr()];
        Retained::from_raw(raw).expect("NSUUID initWithUUIDBytes 应成功")
    }
}

/// 从 `NSError` 提取可读描述文本。
///
/// # Safety
/// `error` 必须为空或指向有效的 `NSError` 对象，且当前处于有效 `autoreleasepool` 内。
pub(crate) unsafe fn nserror_description(error: *const AnyObject) -> String {
    if error.is_null() {
        return "未知 CoreBluetooth 错误".to_string();
    }
    // SAFETY: 由调用方保证 `error` 为有效 `NSError`，`localizedDescription` 返回自动释放 `NSString`。
    let desc: *const AnyObject = unsafe { msg_send![error, localizedDescription] };
    // SAFETY: `desc` 来自 `NSError.localizedDescription`，为空或有效 `NSString`。
    let text = unsafe { nsstring_to_rust(desc) };
    text.unwrap_or_else(|| "未知 CoreBluetooth 错误".to_string())
}

/// 将 CoreBluetooth `CBUUID.UUIDString`（支持 16-bit、32-bit 与 128-bit 格式）解析为标准 128-bit [`Uuid`]。
pub(crate) fn cbuuid_str_to_uuid(raw: &str) -> Option<Uuid> {
    let trimmed = raw.trim();
    match trimmed.len() {
        4 if trimmed.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let expanded = format!(
                "0000{}{}",
                trimmed.to_ascii_uppercase(),
                BLUETOOTH_BASE_UUID_SUFFIX
            );
            Uuid::parse_str(&expanded).ok()
        }
        8 if trimmed.bytes().all(|b| b.is_ascii_hexdigit()) => {
            let expanded = format!(
                "{}{}",
                trimmed.to_ascii_uppercase(),
                BLUETOOTH_BASE_UUID_SUFFIX
            );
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
    uuid.hyphenated()
        .encode_upper(&mut Uuid::encode_buffer())
        .to_owned()
}

/// 由标准 [`Uuid`] 构造 CoreBluetooth `CBUUID` 对象。
fn cbuuid_from_uuid(uuid: Uuid) -> Retained<AnyObject> {
    let cls = AnyClass::get(c"CBUUID").expect("CBUUID 类应存在");
    let s = nsstring(&uuid_to_cbuuid_str(uuid));
    // SAFETY: CoreBluetooth 框架已链接，`UUIDWithString:` 接受有效规范格式 `NSString`，
    // 返回的自动释放 `CBUUID` 由 `objc2` 自动 retain。
    let obj: Option<Retained<AnyObject>> = unsafe { msg_send![cls, UUIDWithString: &*s] };
    obj.expect("CBUUID UUIDWithString 应成功")
}

/// 从 CoreBluetooth `CBUUID` 对象解析标准 128-bit [`Uuid`]。
///
/// # Safety
/// `cbuuid` 必须为空或指向有效的 `CBUUID` 对象，且当前处于有效 `autoreleasepool` 内。
pub(crate) unsafe fn cbuuid_to_uuid(cbuuid: *const AnyObject) -> Option<Uuid> {
    if cbuuid.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `cbuuid` 为有效 `CBUUID`，`UUIDString` 返回自动释放 `NSString`。
    let uuid_str: *const AnyObject = unsafe { msg_send![cbuuid, UUIDString] };
    // SAFETY: `uuid_str` 为空或有效 `NSString`。
    let text = unsafe { nsstring_to_rust(uuid_str) }?;
    cbuuid_str_to_uuid(&text)
}

// ---------------------------------------------------------------------------
// CoreBluetooth 角色对象与 FFI 操作收口封装
// ---------------------------------------------------------------------------

/// 初始化 `CBCentralManager`（不弹出系统电源提示窗），并封装为 [`SendObj`]。
pub(crate) fn cb_init_central_manager(
    delegate: &SendObj,
    queue: &DispatchQueue,
) -> Result<SendObj> {
    let key = nsstring(KEY_INIT_SHOW_POWER_ALERT);
    let value = nsnumber_from_bool(false);
    let options = nsdictionary_from_pairs(&[(&*key, &*value)]);
    let cls = AnyClass::get(c"CBCentralManager")
        .ok_or_else(|| anyhow!("CoreBluetooth CBCentralManager 类不可用"))?;
    // SAFETY: CoreBluetooth 框架已链接，`delegate` 与 `options` 均为有效 ObjC 对象，
    // `queue` 为有效 GCD 串行队列；`alloc` + `initWithDelegate:queue:options:` 遵循 Create Rule
    // 返回 +1 所有权指针，由 `Retained::from_raw` 接管。
    let manager: Option<Retained<AnyObject>> = unsafe {
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let raw: *mut AnyObject = msg_send![
            alloc,
            initWithDelegate: delegate.as_ref(),
            queue: queue,
            options: &*options
        ];
        Retained::from_raw(raw)
    };
    let manager = manager.ok_or_else(|| anyhow!("初始化 CBCentralManager 失败"))?;
    Ok(SendObj::new(manager))
}

/// 初始化 `CBPeripheralManager`（不弹出系统电源提示窗），并封装为 [`SendObj`]。
pub(crate) fn cb_init_peripheral_manager(
    delegate: &SendObj,
    queue: &DispatchQueue,
) -> Result<SendObj> {
    let key = nsstring(KEY_INIT_SHOW_POWER_ALERT);
    let value = nsnumber_from_bool(false);
    let options = nsdictionary_from_pairs(&[(&*key, &*value)]);
    let cls = AnyClass::get(c"CBPeripheralManager")
        .ok_or_else(|| anyhow!("CoreBluetooth CBPeripheralManager 类不可用"))?;
    // SAFETY: CoreBluetooth 框架已链接，`delegate` 与 `options` 均为有效 ObjC 对象，
    // `queue` 为有效 GCD 串行队列；`alloc` + `initWithDelegate:queue:options:` 遵循 Create Rule
    // 返回 +1 所有权指针，由 `Retained::from_raw` 接管。
    let manager: Option<Retained<AnyObject>> = unsafe {
        let alloc: *mut AnyObject = msg_send![cls, alloc];
        let raw: *mut AnyObject = msg_send![
            alloc,
            initWithDelegate: delegate.as_ref(),
            queue: queue,
            options: &*options
        ];
        Retained::from_raw(raw)
    };
    let manager = manager.ok_or_else(|| anyhow!("初始化 CBPeripheralManager 失败"))?;
    Ok(SendObj::new(manager))
}

/// 读取 `CBManager` 或 `CBPeripheral` 的 `state` 枚举值。
///
/// # Safety
/// `obj` 必须指向有效的 `CBCentralManager`、`CBPeripheralManager` 或 `CBPeripheral`，
/// 且在对应 GCD 串行队列上调用。
pub(crate) unsafe fn cb_state(obj: *const AnyObject) -> isize {
    // SAFETY: 由调用方保证 `obj` 非空、类型支持 `state` 选择器且满足 GCD 串行队列亲和性。
    unsafe { msg_send![obj, state] }
}

/// 设置或清空 CoreBluetooth 对象（`CBCentralManager` / `CBPeripheralManager` / `CBPeripheral`）的委托。
///
/// # Safety
/// 调用方须保证在目标对象所属的 GCD 串行队列上执行，且 `delegate` 生命周期覆盖委托激活期间。
pub(crate) unsafe fn cb_set_delegate(obj: &AnyObject, delegate: Option<&AnyObject>) {
    let ptr: *const AnyObject = match delegate {
        Some(d) => d as *const AnyObject,
        None => ptr::null(),
    };
    // SAFETY: 由调用方保证 `obj` 支持 `setDelegate:` 且在对应 GCD 串行队列执行。
    let _: () = unsafe { msg_send![obj, setDelegate: ptr] };
}

/// 从 `CBPeer`（`CBPeripheral` 或 `CBCentral`）提取 16 字节 `identifier` UUID。
///
/// # Safety
/// `peer` 必须为空或指向有效的 `CBPeer` 子类对象。
pub(crate) unsafe fn cb_peer_identifier_bytes(peer: *const AnyObject) -> Option<[u8; 16]> {
    if peer.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `peer` 为有效 `CBPeer`，`identifier` 返回借用的 `NSUUID`。
    let identifier: *const AnyObject = unsafe { msg_send![peer, identifier] };
    // SAFETY: `identifier` 为空或有效 `NSUUID`。
    unsafe { nsuuid_to_bytes(identifier) }
}

/// 从 `CBAttribute`（`CBService` 或 `CBCharacteristic`）读取标准 128-bit [`Uuid`]。
///
/// # Safety
/// `attr` 必须为空或指向有效的 `CBAttribute` 子类对象，且当前处于有效 `autoreleasepool` 内。
pub(crate) unsafe fn cb_attribute_uuid(attr: *const AnyObject) -> Option<Uuid> {
    if attr.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `attr` 为有效 `CBAttribute`，`UUID` 返回借用的 `CBUUID`。
    let cbuuid: *const AnyObject = unsafe { msg_send![attr, UUID] };
    // SAFETY: `cbuuid` 为空或有效 `CBUUID`。
    unsafe { cbuuid_to_uuid(cbuuid) }
}

/// 读取 `CBCharacteristic` 所属的 `CBService` 指针（遵循 Get Rule）。
///
/// # Safety
/// `characteristic` 必须为空或指向有效的 `CBCharacteristic` 对象。
pub(crate) unsafe fn cb_characteristic_service(
    characteristic: *const AnyObject,
) -> *const AnyObject {
    if characteristic.is_null() {
        return ptr::null();
    }
    // SAFETY: 由调用方保证 `characteristic` 为有效 `CBCharacteristic`，`service` 返回弱引用/借用指针。
    unsafe { msg_send![characteristic, service] }
}

/// 读取 `CBCharacteristic.value` 并拷贝为字节向量；值为空时返回 `None`。
///
/// # Safety
/// `characteristic` 必须为空或指向有效的 `CBCharacteristic` 对象，且在对应 GCD 串行队列上调用。
pub(crate) unsafe fn cb_characteristic_value(characteristic: *const AnyObject) -> Option<Vec<u8>> {
    if characteristic.is_null() {
        return None;
    }
    // SAFETY: 由调用方保证 `characteristic` 有效，`value` 返回借用的 `NSData` 或 nil。
    let value: *const AnyObject = unsafe { msg_send![characteristic, value] };
    if value.is_null() {
        return None;
    }
    // SAFETY: `value` 非空且为有效 `NSData`。
    Some(unsafe { nsdata_to_vec(value) })
}

/// 启动 `CBCentralManager` 扫描。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，且 `manager` 为有效 `CBCentralManager`。
pub(crate) unsafe fn cb_central_scan_for_peripherals(
    manager: &AnyObject,
    allow_duplicates: bool,
) {
    let key = nsstring(KEY_SCAN_ALLOW_DUPLICATES);
    let value = nsnumber_from_bool(allow_duplicates);
    let options = nsdictionary_from_pairs(&[(&*key, &*value)]);
    let nil: *const AnyObject = ptr::null();
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行，`manager` 与 `options` 均有效。
    let _: () = unsafe {
        msg_send![manager, scanForPeripheralsWithServices: nil, options: &*options]
    };
}

/// 停止 `CBCentralManager` 扫描。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，且 `manager` 为有效 `CBCentralManager`。
pub(crate) unsafe fn cb_central_stop_scan(manager: &AnyObject) {
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且 `manager` 有效。
    let _: () = unsafe { msg_send![manager, stopScan] };
}

/// 通过 `retrievePeripheralsWithIdentifiers:` 按 16 字节 UUID 检索外设。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，且 `manager` 为有效 `CBCentralManager`。
pub(crate) unsafe fn cb_central_retrieve_peripheral(
    manager: &AnyObject,
    uuid_bytes: &[u8; 16],
) -> Option<SendObj> {
    let nsuuid = nsuuid_from_bytes(uuid_bytes);
    let ids = nsarray_from_objects(&[&*nsuuid]);
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行，`ids` 为有效 `NSArray<NSUUID>`。
    let peripherals: *const AnyObject =
        unsafe { msg_send![manager, retrievePeripheralsWithIdentifiers: &*ids] };
    // SAFETY: `peripherals` 为空或 `retrievePeripheralsWithIdentifiers:` 返回的有效 `NSArray`。
    let count = unsafe { nsarray_count(peripherals) };
    if count == 0 {
        return None;
    }
    // SAFETY: 已确认 `count > 0`，索引 0 合法。
    let first = unsafe { nsarray_object_at(peripherals, 0) };
    // SAFETY: `first` 为数组内有效 `CBPeripheral` 元素指针，按 Get Rule retain 后封装为 `SendObj`。
    unsafe { SendObj::retain_ptr(first) }
}

/// 发起 `CBCentralManager` 到指定 `CBPeripheral` 的物理连接。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，`manager` 与 `peripheral` 均须有效。
pub(crate) unsafe fn cb_central_connect_peripheral(manager: &AnyObject, peripheral: &AnyObject) {
    let nil: *const AnyObject = ptr::null();
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且对象均有效。
    let _: () = unsafe { msg_send![manager, connectPeripheral: peripheral, options: nil] };
}

/// 取消或断开 `CBCentralManager` 到指定 `CBPeripheral` 的物理连接。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，`manager` 与 `peripheral` 均须有效。
pub(crate) unsafe fn cb_central_cancel_connection(manager: &AnyObject, peripheral: &AnyObject) {
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且对象均有效。
    let _: () = unsafe { msg_send![manager, cancelPeripheralConnection: peripheral] };
}

/// 发起 `CBPeripheral` 的服务发现。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`peripheral` 须有效。
pub(crate) unsafe fn cb_peripheral_discover_services(peripheral: &AnyObject, uuids: &[Uuid]) {
    let cbuuids: Vec<Retained<AnyObject>> = uuids.iter().map(|u| cbuuid_from_uuid(*u)).collect();
    let refs: Vec<&AnyObject> = cbuuids.iter().map(|u| &**u).collect();
    let array = nsarray_from_objects(&refs);
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行，`peripheral` 与 `array` 均有效。
    let _: () = unsafe { msg_send![peripheral, discoverServices: &*array] };
}

/// 枚举 `CBPeripheral` 上所有已发现的服务 `(Uuid, SendObj)`。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`peripheral` 须有效。
pub(crate) unsafe fn cb_peripheral_services(peripheral: &AnyObject) -> Vec<(Uuid, SendObj)> {
    let mut out = Vec::new();
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行，`services` 返回借用 `NSArray<CBService>` 或 nil。
    let services: *const AnyObject = unsafe { msg_send![peripheral, services] };
    // SAFETY: `services` 为空或有效 `NSArray`。
    let count = unsafe { nsarray_count(services) };
    for idx in 0..count {
        // SAFETY: `idx < count`，在数组边界内。
        let svc = unsafe { nsarray_object_at(services, idx) };
        if svc.is_null() {
            continue;
        }
        // SAFETY: `svc` 为有效 `CBService`。
        let uuid = unsafe { cb_attribute_uuid(svc) };
        // SAFETY: `svc` 为有效 `CBService`，按 Get Rule retain 后封装为 `SendObj`。
        let obj = unsafe { SendObj::retain_ptr(svc) };
        if let (Some(uuid), Some(obj)) = (uuid, obj) {
            out.push((uuid, obj));
        }
    }
    out
}

/// 发起指定 `CBService` 的特征发现。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`peripheral` 与 `service` 均须有效。
pub(crate) unsafe fn cb_peripheral_discover_characteristics(
    peripheral: &AnyObject,
    service: &AnyObject,
    uuids: &[Uuid],
) {
    let cbuuids: Vec<Retained<AnyObject>> = uuids.iter().map(|u| cbuuid_from_uuid(*u)).collect();
    let refs: Vec<&AnyObject> = cbuuids.iter().map(|u| &**u).collect();
    let arr = nsarray_from_objects(&refs);
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且各对象均有效。
    let _: () =
        unsafe { msg_send![peripheral, discoverCharacteristics: &*arr, forService: service] };
}

/// 枚举 `CBService` 上所有已发现的特征 `(Uuid, SendObj)`。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`service` 须有效。
pub(crate) unsafe fn cb_service_characteristics(service: &AnyObject) -> Vec<(Uuid, SendObj)> {
    let mut out = Vec::new();
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行，`characteristics` 返回借用 `NSArray` 或 nil。
    let chars: *const AnyObject = unsafe { msg_send![service, characteristics] };
    // SAFETY: `chars` 为空或有效 `NSArray`。
    let count = unsafe { nsarray_count(chars) };
    for idx in 0..count {
        // SAFETY: `idx < count`，在数组边界内。
        let ch = unsafe { nsarray_object_at(chars, idx) };
        if ch.is_null() {
            continue;
        }
        // SAFETY: `ch` 为有效 `CBCharacteristic`。
        let uuid = unsafe { cb_attribute_uuid(ch) };
        // SAFETY: `ch` 为有效 `CBCharacteristic`，按 Get Rule retain 后封装为 `SendObj`。
        let obj = unsafe { SendObj::retain_ptr(ch) };
        if let (Some(uuid), Some(obj)) = (uuid, obj) {
            out.push((uuid, obj));
        }
    }
    out
}

/// 查询 `CBPeripheral` 指定写入类型的单次最大写入长度。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，`peripheral` 须有效。
pub(crate) unsafe fn cb_peripheral_max_write_length(
    peripheral: &AnyObject,
    write_type: isize,
) -> usize {
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且 `peripheral` 有效。
    unsafe { msg_send![peripheral, maximumWriteValueLengthForType: write_type] }
}

/// 查询 `CBPeripheral` 当前是否允许立即发送无响应写入。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，`peripheral` 须有效。
pub(crate) unsafe fn cb_peripheral_can_send_write_without_response(peripheral: &AnyObject) -> bool {
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且 `peripheral` 有效。
    let can_send: Bool = unsafe { msg_send![peripheral, canSendWriteWithoutResponse] };
    can_send.as_bool()
}

/// 向 `CBPeripheral` 指定特征写入数据。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`peripheral` 与 `characteristic` 均须有效。
pub(crate) unsafe fn cb_peripheral_write_value(
    peripheral: &AnyObject,
    payload: &[u8],
    characteristic: &AnyObject,
    write_type: isize,
) {
    let data = nsdata_from_bytes(payload);
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且各对象均有效。
    let _: () = unsafe {
        msg_send![
            peripheral,
            writeValue: &*data,
            forCharacteristic: characteristic,
            type: write_type
        ]
    };
}

/// 开启或关闭 `CBPeripheral` 指定特征的通知订阅。
///
/// # Safety
/// 必须在中心角色专属 GCD 串行队列上调用，`peripheral` 与 `characteristic` 均须有效。
pub(crate) unsafe fn cb_peripheral_set_notify_value(
    peripheral: &AnyObject,
    enabled: bool,
    characteristic: &AnyObject,
) {
    // SAFETY: 由调用方保证在中心角色 GCD 串行队列执行且各对象均有效。
    let _: () = unsafe {
        msg_send![
            peripheral,
            setNotifyValue: Bool::new(enabled),
            forCharacteristic: characteristic
        ]
    };
}

/// 启动 `CBPeripheralManager` 可连接服务 UUID 广播。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`manager` 须有效。
pub(crate) unsafe fn cb_pm_start_advertising(
    manager: &AnyObject,
    service_uuids: &[Uuid],
    local_name: Option<&str>,
) {
    let cbuuids: Vec<Retained<AnyObject>> =
        service_uuids.iter().map(|u| cbuuid_from_uuid(*u)).collect();
    let refs: Vec<&AnyObject> = cbuuids.iter().map(|u| &**u).collect();
    let svc_array = nsarray_from_objects(&refs);
    let svc_key = nsstring(KEY_ADV_SERVICE_UUIDS);

    let dict = if let Some(local_name) = local_name {
        let name_key = nsstring(KEY_ADV_LOCAL_NAME);
        let name_val = nsstring(local_name);
        nsdictionary_from_pairs(&[(&*svc_key, &*svc_array), (&*name_key, &*name_val)])
    } else {
        nsdictionary_from_pairs(&[(&*svc_key, &*svc_array)])
    };
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行，`manager` 与广播字典均有效。
    let _: () = unsafe { msg_send![manager, startAdvertising: &*dict] };
}

/// 停止 `CBPeripheralManager` 广播。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列上调用，`manager` 须有效。
pub(crate) unsafe fn cb_pm_stop_advertising(manager: &AnyObject) {
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行且 `manager` 有效。
    let _: () = unsafe { msg_send![manager, stopAdvertising] };
}

/// 向 `CBPeripheralManager` 添加 GATT 服务。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列上调用，`manager` 与 `service` 均须有效。
pub(crate) unsafe fn cb_pm_add_service(manager: &AnyObject, service: &AnyObject) {
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行且对象均有效。
    let _: () = unsafe { msg_send![manager, addService: service] };
}

/// 移除 `CBPeripheralManager` 已注册的全部 GATT 服务。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列上调用，`manager` 须有效。
pub(crate) unsafe fn cb_pm_remove_all_services(manager: &AnyObject) {
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行且 `manager` 有效。
    let _: () = unsafe { msg_send![manager, removeAllServices] };
}

/// 通过 `CBPeripheralManager` 回复指定 `CBATTRequest`。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列上调用，`manager` 与 `request` 均须有效。
pub(crate) unsafe fn cb_pm_respond_to_request(
    manager: *const AnyObject,
    request: *const AnyObject,
    status: isize,
) {
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行且 `manager`/`request` 均非空有效。
    let _: () = unsafe { msg_send![manager, respondToRequest: request, withResult: status] };
}

/// 向已订阅的中央设备发送通知帧；返回 `true` 表示已提交至 CoreBluetooth 发送队列，`false` 表示背压。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列的 `autoreleasepool` 内调用，`manager` 与 `characteristic` 均须有效。
pub(crate) unsafe fn cb_pm_update_value(
    manager: &AnyObject,
    payload: &[u8],
    characteristic: &AnyObject,
    centrals: Option<&[SendObj]>,
) -> bool {
    let data = nsdata_from_bytes(payload);
    let ok: Bool = if let Some(list) = centrals {
        let refs: Vec<&AnyObject> = list.iter().map(|c| c.as_ref()).collect();
        let arr = nsarray_from_objects(&refs);
        // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行，目标特征与中央设备数组均有效。
        unsafe {
            msg_send![
                manager,
                updateValue: &*data,
                forCharacteristic: characteristic,
                onSubscribedCentrals: &*arr
            ]
        }
    } else {
        let nil: *const AnyObject = ptr::null();
        // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行，传入 `nil` 表示广播给全部订阅者。
        unsafe {
            msg_send![
                manager,
                updateValue: &*data,
                forCharacteristic: characteristic,
                onSubscribedCentrals: nil
            ]
        }
    };
    ok.as_bool()
}

/// 读取 `CBATTRequest.characteristic` 指针（遵循 Get Rule）。
///
/// # Safety
/// `request` 必须指向有效的 `CBATTRequest`。
pub(crate) unsafe fn cb_att_request_characteristic(request: *const AnyObject) -> *const AnyObject {
    // SAFETY: 由调用方保证 `request` 为有效 `CBATTRequest`。
    unsafe { msg_send![request, characteristic] }
}

/// 读取 `CBATTRequest.offset`。
///
/// # Safety
/// `request` 必须指向有效的 `CBATTRequest`。
pub(crate) unsafe fn cb_att_request_offset(request: *const AnyObject) -> usize {
    // SAFETY: 由调用方保证 `request` 为有效 `CBATTRequest`。
    unsafe { msg_send![request, offset] }
}

/// 读取 `CBATTRequest.central` 指针（遵循 Get Rule）。
///
/// # Safety
/// `request` 必须指向有效的 `CBATTRequest`。
pub(crate) unsafe fn cb_att_request_central(request: *const AnyObject) -> *mut AnyObject {
    // SAFETY: 由调用方保证 `request` 为有效 `CBATTRequest`。
    unsafe { msg_send![request, central] }
}

/// 读取 `CBATTRequest.value` 并拷贝为字节向量。
///
/// # Safety
/// `request` 必须指向有效的 `CBATTRequest`。
pub(crate) unsafe fn cb_att_request_value(request: *const AnyObject) -> Vec<u8> {
    // SAFETY: 由调用方保证 `request` 为有效 `CBATTRequest`，`value` 返回借用 `NSData` 或 nil。
    let value_obj: *const AnyObject = unsafe { msg_send![request, value] };
    // SAFETY: `value_obj` 为空或有效 `NSData`。
    unsafe { nsdata_to_vec(value_obj) }
}

/// 设置 `CBATTRequest.value` 响应载荷。
///
/// # Safety
/// `request` 必须指向有效的 `CBATTRequest`，且当前处于外设串行队列的 `autoreleasepool` 内。
pub(crate) unsafe fn cb_att_request_set_value(request: *mut AnyObject, bytes: &[u8]) {
    let data = nsdata_from_bytes(bytes);
    // SAFETY: 由调用方保证 `request` 为有效 `CBATTRequest`，`data` 为有效 `NSData`。
    let _: () = unsafe { msg_send![request, setValue: &*data] };
}

/// 查询 `CBCentral.maximumUpdateValueLength`。
///
/// # Safety
/// 必须在外设角色专属 GCD 串行队列上调用，`central` 须有效。
pub(crate) unsafe fn cb_central_max_update_length(central: &AnyObject) -> usize {
    // SAFETY: 由调用方保证在外设角色 GCD 串行队列执行且 `central` 有效。
    unsafe { msg_send![central, maximumUpdateValueLength] }
}

/// 构造 CoreBluetooth `CBMutableCharacteristic` 并封装为 [`SendObj`]。
pub(crate) fn cb_create_mutable_characteristic(
    uuid: u128,
    properties: usize,
    permissions: usize,
) -> Result<SendObj> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CBMutableCharacteristic")
            .ok_or_else(|| anyhow!("CBMutableCharacteristic 类不可用"))?;
        let cbuuid = cbuuid_from_uuid(Uuid::from_u128(uuid));
        let nil: *const AnyObject = ptr::null();
        // SAFETY: CoreBluetooth 框架已链接，`alloc` + `initWithType:properties:value:permissions:`
        // 遵循 Create Rule 返回 +1 对象，由 `Retained::from_raw` 接管。
        let obj: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![cls, alloc];
            let raw: *mut AnyObject = msg_send![
                alloc,
                initWithType: &*cbuuid,
                properties: properties,
                value: nil,
                permissions: permissions
            ];
            Retained::from_raw(raw)
        };
        let obj = obj.ok_or_else(|| anyhow!("构造 CBMutableCharacteristic 失败"))?;
        Ok(SendObj::new(obj))
    })
}

/// 构造 CoreBluetooth `CBMutableService` 并绑定特征列表后封装为 [`SendObj`]。
pub(crate) fn cb_create_mutable_service(
    uuid: u128,
    primary: bool,
    characteristics: &[SendObj],
) -> Result<SendObj> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CBMutableService")
            .ok_or_else(|| anyhow!("CBMutableService 类不可用"))?;
        let cbuuid = cbuuid_from_uuid(Uuid::from_u128(uuid));
        // SAFETY: CoreBluetooth 框架已链接，`alloc` + `initWithType:primary:` 遵循 Create Rule
        // 返回 +1 对象，由 `Retained::from_raw` 接管。
        let svc: Option<Retained<AnyObject>> = unsafe {
            let alloc: *mut AnyObject = msg_send![cls, alloc];
            let raw: *mut AnyObject =
                msg_send![alloc, initWithType: &*cbuuid, primary: Bool::new(primary)];
            Retained::from_raw(raw)
        };
        let svc = svc.ok_or_else(|| anyhow!("构造 CBMutableService 失败"))?;
        let refs: Vec<&AnyObject> = characteristics.iter().map(|c| c.as_ref()).collect();
        let arr = nsarray_from_objects(&refs);
        // SAFETY: `svc` 与 `arr` 均为刚创建的有效 ObjC 对象，`setCharacteristics:` 拷贝特征数组。
        let _: () = unsafe { msg_send![&*svc, setCharacteristics: &*arr] };
        Ok(SendObj::new(svc))
    })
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
            // SAFETY: `this` 为已设置 ivars 的有效 `Allocated<AutoreleasedChildProbe>`，调用父类 `init` 完成构造。
            let child: Retained<AutoreleasedChildProbe> = unsafe { msg_send![super(this), init] };
            let raw = Retained::into_raw(child);
            // SAFETY: `raw` 为有效的 +1 所有权 ObjC 对象，调用 `autorelease` 将其所有权移交当前线程自动释放池。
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
                let this = DeallocAutoreleaseParentProbe::alloc()
                    .set_ivars(Arc::clone(&counter_for_thread));
                // SAFETY: `this` 为已设置 ivars 的有效 `Allocated<DeallocAutoreleaseParentProbe>`，调用父类 `init` 完成构造。
                let parent: Retained<DeallocAutoreleaseParentProbe> =
                    unsafe { msg_send![super(this), init] };
                // SAFETY: `DeallocAutoreleaseParentProbe` 继承自 `NSObject`，可安全向上转型为 `AnyObject`。
                let erased = unsafe { Retained::cast_unchecked(parent) };
                SendObj::new(erased)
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
            // SAFETY: `data` 为刚创建的有效 `NSData` 对象。
            let decoded = unsafe { nsdata_to_vec(&*data) };
            assert_eq!(decoded, payload);

            // 验证 NSString 与 NSUUID 编解码。
            let s = nsstring("fixture-local-name");
            // SAFETY: `s` 为刚创建的有效 `NSString`，且位于 `autoreleasepool` 内。
            let decoded_str = unsafe { nsstring_to_rust(&*s) };
            assert_eq!(decoded_str.as_deref(), Some("fixture-local-name"));

            let raw_uuid = [0x22u8; 16];
            let nsuuid = nsuuid_from_bytes(&raw_uuid);
            // SAFETY: `nsuuid` 为刚创建的有效 `NSUUID`。
            let decoded_uuid = unsafe { nsuuid_to_bytes(&*nsuuid) };
            assert_eq!(decoded_uuid, Some(raw_uuid));

            // 验证 CBUUID 往返。
            let uuid = Uuid::parse_str("a1b2c3d4-e5f6-47a8-9b0c-1d2e3f4a5b6c").unwrap();
            let cbuuid = cbuuid_from_uuid(uuid);
            // SAFETY: `cbuuid` 为刚创建的有效 `CBUUID`，且位于 `autoreleasepool` 内。
            let round_tripped = unsafe { cbuuid_to_uuid(&*cbuuid) };
            assert_eq!(round_tripped, Some(uuid));
        });
    }
}
