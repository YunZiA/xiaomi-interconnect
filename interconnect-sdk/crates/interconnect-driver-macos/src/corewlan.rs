//! Apple `CoreWLAN` 框架的统一安全收口层（供 `network` 与 `wifi_p2p` 共用）。
//!
//! 所有 `CWInterface`、`CWNetwork`、`NSString`、`NSError` 借用指针均绑定在
//! [`with_default_interface`] 内部建立的 `autoreleasepool` 生命周期 `'pool` 内，
//! 从类型系统上杜绝自动释放对象指针逃逸出池边界。

use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use std::ffi::{CStr, CString, c_char};
use std::marker::PhantomData;
use std::ptr;

#[link(name = "CoreWLAN", kind = "framework")]
extern "C" {}

/// 生命周期绑定在当前 `autoreleasepool` 内的默认 `CWInterface` 借用句柄。
pub(crate) struct CwInterface<'pool> {
    raw: *mut AnyObject,
    _pool: PhantomData<&'pool ()>,
}

/// 生命周期绑定在当前 `autoreleasepool` 内的 `CWNetwork` 借用句柄。
#[derive(Clone, Copy)]
pub(crate) struct CwNetwork<'pool> {
    raw: *mut AnyObject,
    _pool: PhantomData<&'pool ()>,
}

/// 在 `autoreleasepool` 内获取当前默认 `CWInterface` 并执行回调；
/// `CoreWLAN` 不可用或未检测到默认 Wi-Fi 接口时返回 `None`。
pub(crate) fn with_default_interface<R>(f: impl for<'pool> FnOnce(CwInterface<'pool>) -> R) -> Option<R> {
    autoreleasepool(|_| {
        let cls = AnyClass::get(c"CWWiFiClient")?;
        // SAFETY: CoreWLAN 框架已链接，`sharedWiFiClient` 返回进程级共享单例或 nil。
        let client: *mut AnyObject = unsafe { msg_send![cls, sharedWiFiClient] };
        if client.is_null() {
            return None;
        }
        // SAFETY: `client` 非空有效，`interface` 遵循 Get Rule 返回自动释放的默认 `CWInterface` 或 nil，
        // 指针仅在当前 `autoreleasepool` 闭包内使用，不逃逸。
        let iface: *mut AnyObject = unsafe { msg_send![client, interface] };
        if iface.is_null() {
            return None;
        }
        Some(f(CwInterface {
            raw: iface,
            _pool: PhantomData,
        }))
    })
}

/// 在当前 `autoreleasepool` 内构造自动释放的 `NSString`。
fn nsstring_from_str(value: &str) -> Option<*mut AnyObject> {
    let cstr = CString::new(value).ok()?;
    let cls = AnyClass::get(c"NSString")?;
    // SAFETY: Foundation 框架已链接，调用方位于 `autoreleasepool` 内；`cstr` 为有效 NUL 结尾 UTF-8 字符串，
    // 返回的自动释放 `NSString` 指针不逃逸当前池边界。
    let obj: *mut AnyObject = unsafe { msg_send![cls, stringWithUTF8String: cstr.as_ptr()] };
    (!obj.is_null()).then_some(obj)
}

/// 从 `NSString` 指针读取去空白后的非空 Rust 字符串。
fn nsstring_to_trimmed_string(obj: *mut AnyObject) -> Option<String> {
    if obj.is_null() {
        return None;
    }
    // SAFETY: `obj` 非空且由调用方保证指向当前 `autoreleasepool` 内有效的 `NSString`。
    let utf8: *const c_char = unsafe { msg_send![obj, UTF8String] };
    if utf8.is_null() {
        return None;
    }
    // SAFETY: `utf8` 非空且以 NUL 结尾，仅在当前同步调用期间只读拷贝。
    let text = unsafe { CStr::from_ptr(utf8) }
        .to_string_lossy()
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

/// 从 `NSError` 指针提取可读描述文本。
fn nserror_description(err: *mut AnyObject) -> String {
    if err.is_null() {
        return "未知 CoreWLAN 错误".to_owned();
    }
    // SAFETY: `err` 非空且指向当前 `autoreleasepool` 内有效的 `NSError`。
    let desc: *mut AnyObject = unsafe { msg_send![err, localizedDescription] };
    nsstring_to_trimmed_string(desc).unwrap_or_else(|| "CoreWLAN 操作失败".to_owned())
}

impl<'pool> CwInterface<'pool> {
    /// 读取接口 BSD 名称（例如 `en0`）。
    pub(crate) fn interface_name(&self) -> Option<String> {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let obj: *mut AnyObject = unsafe { msg_send![self.raw, interfaceName] };
        nsstring_to_trimmed_string(obj)
    }

    /// 读取当前已关联的 SSID（受 macOS 定位权限遮蔽或未关联时返回 `None`）。
    pub(crate) fn ssid(&self) -> Option<String> {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let obj: *mut AnyObject = unsafe { msg_send![self.raw, ssid] };
        nsstring_to_trimmed_string(obj)
    }

    /// 查询接口射频电源是否开启。
    pub(crate) fn power_on(&self) -> bool {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let power: Bool = unsafe { msg_send![self.raw, powerOn] };
        power.as_bool()
    }

    /// 查询接口当前是否已激活 Wi-Fi 服务关联。
    pub(crate) fn service_active(&self) -> bool {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let active: Bool = unsafe { msg_send![self.raw, serviceActive] };
        active.as_bool()
    }

    /// 读取接口硬件 MAC 字符串（可能受系统隐私策略遮蔽）。
    pub(crate) fn hardware_address(&self) -> Option<String> {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let obj: *mut AnyObject = unsafe { msg_send![self.raw, hardwareAddress] };
        nsstring_to_trimmed_string(obj)
    }

    /// 查询当前是否存在有效的 `wlanChannel` 对象。
    pub(crate) fn has_wlan_channel(&self) -> bool {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let channel: *mut AnyObject = unsafe { msg_send![self.raw, wlanChannel] };
        !channel.is_null()
    }

    /// 读取当前关联信道的信道号（未关联时返回 `None`）。
    pub(crate) fn wlan_channel_number(&self) -> Option<isize> {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let channel_obj: *mut AnyObject = unsafe { msg_send![self.raw, wlanChannel] };
        if channel_obj.is_null() {
            return None;
        }
        // SAFETY: `channel_obj` 非空且为有效 `CWChannel`。
        let number: isize = unsafe { msg_send![channel_obj, channelNumber] };
        Some(number)
    }

    /// 断开当前 Wi-Fi 关联。
    pub(crate) fn disassociate(&self) {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWInterface`。
        let _: () = unsafe { msg_send![self.raw, disassociate] };
    }

    /// 按指定 SSID 定向扫描候选网络列表；`include_hidden` 为 `true` 时保留隐藏网络。
    pub(crate) fn scan_for_networks(
        &self,
        ssid: &str,
        include_hidden: bool,
    ) -> Result<Vec<CwNetwork<'pool>>, String> {
        let Some(ssid_ns) = nsstring_from_str(ssid) else {
            return Err("Wi-Fi SSID 包含非法空字符".to_owned());
        };
        let mut scan_err: *mut AnyObject = ptr::null_mut();
        let networks: *mut AnyObject = if include_hidden {
            // SAFETY: `self.raw` 为有效 `CWInterface`（macOS 10.13+ 支持 `includeHidden:`），
            // `ssid_ns` 与 `&mut scan_err` 有效，返回的 `NSSet<CWNetwork>` 归当前 `autoreleasepool` 所有。
            unsafe {
                msg_send![
                    self.raw,
                    scanForNetworksWithName: ssid_ns,
                    includeHidden: Bool::YES,
                    error: &mut scan_err
                ]
            }
        } else {
            // SAFETY: `self.raw` 为有效 `CWInterface`，`ssid_ns` 与 `&mut scan_err` 有效，
            // 返回的 `NSSet<CWNetwork>` 归当前 `autoreleasepool` 所有。
            unsafe {
                msg_send![
                    self.raw,
                    scanForNetworksWithName: ssid_ns,
                    error: &mut scan_err
                ]
            }
        };
        if networks.is_null() {
            return if !scan_err.is_null() {
                Err(nserror_description(scan_err))
            } else {
                Ok(Vec::new())
            };
        }
        // SAFETY: `networks` 为有效 `NSSet<CWNetwork>`，`allObjects` 返回自动释放 `NSArray`。
        let all_objects: *mut AnyObject = unsafe { msg_send![networks, allObjects] };
        if all_objects.is_null() {
            // SAFETY: `networks` 为有效 `NSSet<CWNetwork>`，`anyObject` 返回借用元素或 nil。
            let first: *mut AnyObject = unsafe { msg_send![networks, anyObject] };
            return Ok(if first.is_null() {
                Vec::new()
            } else {
                vec![CwNetwork {
                    raw: first,
                    _pool: PhantomData,
                }]
            });
        }
        // SAFETY: `all_objects` 为有效 `NSArray`。
        let count: usize = unsafe { msg_send![all_objects, count] };
        let mut list = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: `index < count`，在数组有效边界内。
            let candidate: *mut AnyObject = unsafe { msg_send![all_objects, objectAtIndex: index] };
            if !candidate.is_null() {
                list.push(CwNetwork {
                    raw: candidate,
                    _pool: PhantomData,
                });
            }
        }
        Ok(list)
    }

    /// 关联至目标 `CWNetwork`；密码为空时按开放网络处理。
    pub(crate) fn associate(
        &self,
        network: CwNetwork<'pool>,
        password: &str,
    ) -> Result<(), String> {
        let pwd_ns = if password.is_empty() {
            ptr::null_mut()
        } else {
            match nsstring_from_str(password) {
                Some(ns) => ns,
                None => return Err("Wi-Fi 密码包含非法空字符".to_owned()),
            }
        };
        let mut assoc_err: *mut AnyObject = ptr::null_mut();
        // SAFETY: `self.raw` 为有效 `CWInterface`，`network.raw` 为同一 `autoreleasepool` 内的有效 `CWNetwork`，
        // `pwd_ns` 为空或有效 `NSString`，`&mut assoc_err` 为有效输出错误指针。
        let ok: Bool = unsafe {
            msg_send![
                self.raw,
                associateToNetwork: network.raw,
                password: pwd_ns,
                error: &mut assoc_err
            ]
        };
        if ok.as_bool() {
            Ok(())
        } else {
            Err(nserror_description(assoc_err))
        }
    }
}

impl CwNetwork<'_> {
    /// 读取网络 BSSID 字符串（可能受定位权限遮蔽返回 `None`）。
    pub(crate) fn bssid(&self) -> Option<String> {
        // SAFETY: `self.raw` 在 `'pool` 生命周期内为有效 `CWNetwork`。
        let obj: *mut AnyObject = unsafe { msg_send![self.raw, bssid] };
        nsstring_to_trimmed_string(obj)
    }
}
