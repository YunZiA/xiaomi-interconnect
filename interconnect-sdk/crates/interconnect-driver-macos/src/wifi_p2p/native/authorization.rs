//! macOS 可能从 CoreWLAN 扫描结果中移除网络名。只申请系统授权，不请求坐标或启动定位更新。

use dispatch2::DispatchQueue;
use objc2::msg_send;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use std::cell::OnceCell;

#[link(name = "CoreLocation", kind = "framework")]
extern "C" {}

thread_local! {
    // 系统授权是异步的，管理器必须在主线程上保持存活直至用户完成选择。
    static MANAGER: OnceCell<Retained<AnyObject>> = const { OnceCell::new() };
}

/// 仅在用户发起的直连入组定向扫描未命中后调用，不阻塞主线程或延长无线关联时限。
pub(super) fn request_for_scan() {
    DispatchQueue::main().exec_async(|| {
        autoreleasepool(|_| {
            let Some(class) = AnyClass::get(c"CLLocationManager") else {
                return;
            };
            MANAGER.with(|slot| {
                // CLLocationManager.h 中 CLAuthorizationStatus 是 int，0 表示尚未作出选择。
                let manager = slot.get_or_init(|| unsafe { msg_send![class, new] });
                let status: i32 = unsafe { msg_send![&**manager, authorizationStatus] };
                if status == 0 {
                    let _: () = unsafe { msg_send![&**manager, requestWhenInUseAuthorization] };
                }
            });
        });
    });
}
