//! QuickAuth 本机身份验证抽象与平台实现。
//!
//! - macOS：通过 `LocalAuthentication.framework` 的 `LAContext` 调用系统生物识别或登录密码
//!   （`LAPolicyDeviceOwnerAuthentication = 2`），与官方 Mac 客户端安全模型保持一致；
//!   收到远端 `560` 取消或本地超时时通过 `[LAContext invalidate]` 立即关闭验证弹窗。
//! - 非 macOS 平台：无 `LAContext` 系统弹窗，通过 `unlock_gate` 校验该设备当前存在由本机
//!   桌面端显式发起的解锁请求，防止未授权远端主动触发签名。

use crate::host::lock_policy::LatchMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// 本机可用于 QuickAuth 的认证能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalAuthCapabilities {
    pub(crate) has_password: bool,
    pub(crate) has_biometry: bool,
}

/// 本机身份验证失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalAuthError {
    /// 用户取消或收到远端/本地取消指令。
    Cancelled,
    /// 本机验证失败或不可用。
    Failed,
}

/// 非 macOS 平台的显式解锁请求门禁回调类型。
pub(crate) type UnlockGate = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 跨线程取消令牌，用于把远端 `560` 或本地超时传递到正在进行的本机验证。
#[derive(Default)]
pub(crate) struct AuthCancelToken {
    cancelled: AtomicBool,
    on_cancel: LatchMutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl AuthCancelToken {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// 绑定取消回调；若令牌此前已被取消，则立即触发回调。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_on_cancel(&self, callback: impl FnOnce() + Send + 'static) {
        let immediate = self.on_cancel.with(|slot| {
            if self.cancelled.load(Ordering::Acquire) {
                Some(callback)
            } else {
                *slot = Some(Box::new(callback));
                None
            }
        });
        if let Some(cb) = immediate {
            cb();
        }
    }

    /// 清除取消回调（验证结束时调用以释放原生对象引用）。
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn clear_on_cancel(&self) {
        self.on_cancel.with(|slot| {
            slot.take();
        });
    }

    /// 标记取消并触发已登记的取消回调。
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let callback = self.on_cancel.with(|slot| slot.take());
        if let Some(cb) = callback {
            cb();
        }
    }
}

/// 本机身份验证器接口（测试可注入确定性模拟实现）。
pub(crate) trait LocalAuthVerifier: Send + Sync {
    fn capabilities(&self) -> LocalAuthCapabilities;
    fn authenticate(
        &self,
        peer_id: &str,
        reason: &str,
        cancel: &AuthCancelToken,
    ) -> Result<(), LocalAuthError>;
}

/// 默认平台验证器。
pub(crate) struct PlatformLocalAuthVerifier {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    unlock_gate: Arc<LatchMutex<Option<UnlockGate>>>,
}

impl PlatformLocalAuthVerifier {
    pub(crate) fn new(unlock_gate: Arc<LatchMutex<Option<UnlockGate>>>) -> Self {
        Self { unlock_gate }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{AuthCancelToken, LatchMutex, LocalAuthCapabilities, LocalAuthError};
    use block2::RcBlock;
    use objc2::rc::{autoreleasepool, Retained};
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::msg_send;
    use objc2_foundation::{NSError, NSString};
    use std::sync::mpsc;

    #[link(name = "LocalAuthentication", kind = "framework")]
    extern "C" {}

    /// 生物识别认证策略常量（`LAPolicyDeviceOwnerAuthenticationWithBiometrics = 1`）。
    const LA_POLICY_BIOMETRICS: isize = 1;
    /// 设备所有者认证策略常量（`LAPolicyDeviceOwnerAuthentication = 2`，支持 Touch ID / Apple Watch / 登录密码）。
    const LA_POLICY_DEVICE_OWNER: isize = 2;
    /// Touch ID 生物识别类型常量（`LABiometryTypeTouchID = 1`）。
    const LA_BIOMETRY_TOUCH_ID: isize = 1;
    /// 本机认证取消类错误码（`LAErrorUserCancel = -2`、`LAErrorSystemCancel = -4`、`LAErrorAppCancel = -9`）。
    const LA_ERR_USER_CANCEL: isize = -2;
    const LA_ERR_SYSTEM_CANCEL: isize = -4;
    const LA_ERR_APP_CANCEL: isize = -9;

    /// `LAContext::invalidate` 由苹果文档保证线程安全，可在取消线程上安全调用；
    /// 释放时置于 `autoreleasepool` 内，避免后台 Rust 线程泄漏自动释放对象。
    struct SendContext(Option<Retained<AnyObject>>);
    // SAFETY: 苹果 LocalAuthentication 文档保证 `LAContext::invalidate` 可跨线程安全调用，
    // 本封装仅用于跨线程转移对象并在取消回调中触发 `invalidate`。
    unsafe impl Send for SendContext {}

    impl Drop for SendContext {
        fn drop(&mut self) {
            if let Some(ctx) = self.0.take() {
                autoreleasepool(|_| drop(ctx));
            }
        }
    }

    fn new_la_context() -> Option<Retained<AnyObject>> {
        let cls = AnyClass::get(c"LAContext")?;
        // SAFETY: 已通过 `AnyClass::get(c"LAContext")` 确认类存在，调用标准无参构造器 `new`
        // 返回可空的拥有型 ObjC 对象引用。
        let ctx: Option<Retained<AnyObject>> = unsafe { msg_send![cls, new] };
        ctx
    }

    pub(super) fn capabilities() -> LocalAuthCapabilities {
        autoreleasepool(|_| {
            let Some(ctx) = new_la_context() else {
                return LocalAuthCapabilities {
                    has_password: false,
                    has_biometry: false,
                };
            };
            let mut owner_err: *mut NSError = std::ptr::null_mut();
            // SAFETY: `ctx` 为有效 `LAContext` 实例，`&mut owner_err` 指向已初始化为空指针的可写错误输出槽。
            let can_owner: Bool = unsafe {
                msg_send![&*ctx, canEvaluatePolicy: LA_POLICY_DEVICE_OWNER, error: &mut owner_err]
            };
            let mut bio_err: *mut NSError = std::ptr::null_mut();
            // SAFETY: `ctx` 为有效 `LAContext` 实例，`&mut bio_err` 指向已初始化为空指针的可写错误输出槽。
            let can_bio: Bool = unsafe {
                msg_send![&*ctx, canEvaluatePolicy: LA_POLICY_BIOMETRICS, error: &mut bio_err]
            };
            let has_biometry = if can_bio.as_bool() {
                // SAFETY: `ctx` 为有效 `LAContext` 实例，且已在前置 `canEvaluatePolicy` 后读取只读枚举属性 `biometryType`。
                let bio_type: isize = unsafe { msg_send![&*ctx, biometryType] };
                bio_type == LA_BIOMETRY_TOUCH_ID
            } else {
                false
            };
            LocalAuthCapabilities {
                has_password: can_owner.as_bool(),
                has_biometry,
            }
        })
    }

    pub(super) fn authenticate(reason: &str, cancel: &AuthCancelToken) -> Result<(), LocalAuthError> {
        if cancel.is_cancelled() {
            return Err(LocalAuthError::Cancelled);
        }
        let (rx, _live_ctx) = autoreleasepool(|_| {
            let Some(ctx) = new_la_context() else {
                return Err(LocalAuthError::Failed);
            };
            let mut check_err: *mut NSError = std::ptr::null_mut();
            // SAFETY: `ctx` 为有效 `LAContext` 实例，`&mut check_err` 指向已初始化为空指针的可写错误输出槽。
            let can_eval: Bool = unsafe {
                msg_send![&*ctx, canEvaluatePolicy: LA_POLICY_DEVICE_OWNER, error: &mut check_err]
            };
            if !can_eval.as_bool() {
                return Err(LocalAuthError::Failed);
            }

            let cancel_ctx = SendContext(Some(ctx.clone()));
            cancel.set_on_cancel(move || {
                autoreleasepool(|_| {
                    let cancel_ctx = cancel_ctx;
                    if let Some(ctx_ref) = cancel_ctx.0.as_deref() {
                        // SAFETY: `ctx_ref` 为有效 `LAContext` 实例，`invalidate` 为线程安全的无参方法。
                        let _: () = unsafe { msg_send![ctx_ref, invalidate] };
                    }
                });
            });

            let (tx, rx) = mpsc::channel::<Result<(), LocalAuthError>>();
            let tx = LatchMutex::new(Some(tx));
            let reply = RcBlock::new(move |success: Bool, err: *mut NSError| {
                autoreleasepool(|_| {
                    let outcome = if success.as_bool() {
                        Ok(())
                    } else if !err.is_null() {
                        // SAFETY: 已确认 `err` 非空，且该 `NSError` 指针在 LocalAuthentication 回复回调执行期间保持有效。
                        let code: isize = unsafe { msg_send![err, code] };
                        if matches!(code, LA_ERR_USER_CANCEL | LA_ERR_SYSTEM_CANCEL | LA_ERR_APP_CANCEL)
                        {
                            Err(LocalAuthError::Cancelled)
                        } else {
                            Err(LocalAuthError::Failed)
                        }
                    } else {
                        Err(LocalAuthError::Failed)
                    };
                    if let Some(sender) = tx.with(|slot| slot.take()) {
                        let _ = sender.send(outcome);
                    }
                });
            });

            let reason_ns = NSString::from_str(reason);
            // SAFETY: `ctx`、`reason_ns` 与堆分配的 `reply`（`RcBlock`）均为有效 ObjC 对象，
            // 参数与返回签名匹配 `LAContext::evaluatePolicy:localizedReason:reply:` 官方声明。
            let _: () = unsafe {
                msg_send![
                    &*ctx,
                    evaluatePolicy: LA_POLICY_DEVICE_OWNER,
                    localizedReason: &*reason_ns,
                    reply: &*reply
                ]
            };
            Ok((rx, SendContext(Some(ctx))))
        })?;

        let result = rx.recv().unwrap_or(Err(LocalAuthError::Failed));
        cancel.clear_on_cancel();
        drop(_live_ctx);
        if cancel.is_cancelled() {
            Err(LocalAuthError::Cancelled)
        } else {
            result
        }
    }
}

impl LocalAuthVerifier for PlatformLocalAuthVerifier {
    fn capabilities(&self) -> LocalAuthCapabilities {
        #[cfg(target_os = "macos")]
        {
            macos::capabilities()
        }
        #[cfg(not(target_os = "macos"))]
        {
            LocalAuthCapabilities {
                has_password: true,
                has_biometry: false,
            }
        }
    }

    fn authenticate(
        &self,
        peer_id: &str,
        reason: &str,
        cancel: &AuthCancelToken,
    ) -> Result<(), LocalAuthError> {
        #[cfg(target_os = "macos")]
        {
            let _ = peer_id;
            macos::authenticate(reason, cancel)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = reason;
            if cancel.is_cancelled() {
                return Err(LocalAuthError::Cancelled);
            }
            let gate = self.unlock_gate.with(|slot| slot.clone());
            let allowed = gate.is_some_and(|f| f(peer_id));
            if allowed {
                Ok(())
            } else {
                Err(LocalAuthError::Failed)
            }
        }
    }
}
