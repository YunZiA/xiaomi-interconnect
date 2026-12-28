//! Linux `/dev/uinput` 虚拟输入驱动及跨屏边缘穿越参数定义。
//!
//! 提供内核级虚拟输入设备创建、虚拟鼠标/键盘事件注入，以及用于键鼠跨屏协同的屏幕几何配置。

#[cfg(target_os = "linux")]
use std::fs::{File, OpenOptions};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use tracing::{debug, info, warn};

use anyhow::{Result, bail};

// Linux 输入事件类型与键码（来自 `<linux/input.h>` 与 `<linux/uinput.h>`）
#[cfg(target_os = "linux")]
pub const EV_SYN: u16 = 0x00;
#[cfg(target_os = "linux")]
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;

#[cfg(target_os = "linux")]
pub const SYN_REPORT: u16 = 0x00;

#[cfg(target_os = "linux")]
pub const REL_X: u16 = 0x00;
#[cfg(target_os = "linux")]
pub const REL_Y: u16 = 0x01;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

#[cfg(target_os = "linux")]
pub const UI_SET_EVBIT: libc::Ioctl = libc::_IOW::<libc::c_int>(b'U' as u32, 100);
#[cfg(target_os = "linux")]
pub const UI_SET_KEYBIT: libc::Ioctl = libc::_IOW::<libc::c_int>(b'U' as u32, 101);
#[cfg(target_os = "linux")]
pub const UI_SET_RELBIT: libc::Ioctl = libc::_IOW::<libc::c_int>(b'U' as u32, 102);
#[cfg(target_os = "linux")]
pub const UI_DEV_CREATE: libc::Ioctl = libc::_IO(b'U' as u32, 1);
#[cfg(target_os = "linux")]
pub const UI_DEV_DESTROY: libc::Ioctl = libc::_IO(b'U' as u32, 2);
#[cfg(target_os = "linux")]
const UI_DEV_SETUP: libc::Ioctl = libc::_IOW::<libc::uinput_setup>(b'U' as u32, 3);

#[cfg(target_os = "linux")]
fn input_device_setup(device_name: &str) -> libc::uinput_setup {
    let source = device_name
        .split('\0')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("Virtual input");
    let mut name = [0; libc::UINPUT_MAX_NAME_SIZE];
    // UAPI 名称固定为 80 字节并以 NUL 结尾，截断时保留完整 UTF-8 字符。
    let mut length = source.len().min(name.len() - 1);
    while !source.is_char_boundary(length) {
        length -= 1;
    }
    for (target, byte) in name.iter_mut().zip(&source.as_bytes()[..length]) {
        *target = *byte as libc::c_char;
    }
    libc::uinput_setup {
        id: libc::input_id {
            bustype: 0x06, // <linux/input.h> 中的 BUS_VIRTUAL。
            vendor: 0,
            product: 0,
            version: 1,
        },
        name,
        ff_effects_max: 0,
    }
}

/// Linux UINPUT_VERSION 5 使用 UI_DEV_SETUP；旧内核不支持该 ioctl 时回退至
/// <linux/uinput.h> 所定义的 `uinput_user_dev` 写入契约。本设备没有绝对轴。
#[cfg(target_os = "linux")]
fn configure_input_device(
    setup: &libc::uinput_setup,
    modern: impl FnOnce(&libc::uinput_setup) -> std::io::Result<()>,
    legacy: impl FnOnce(&libc::uinput_user_dev) -> std::io::Result<()>,
) -> std::io::Result<()> {
    match modern(setup) {
        Ok(()) => Ok(()),
        Err(error) if matches!(error.raw_os_error(), Some(libc::EINVAL | libc::ENOTTY)) => {
            let old_setup = libc::uinput_user_dev {
                name: setup.name,
                id: setup.id,
                ff_effects_max: setup.ff_effects_max,
                absmax: [0; libc::ABS_CNT],
                absmin: [0; libc::ABS_CNT],
                absfuzz: [0; libc::ABS_CNT],
                absflat: [0; libc::ABS_CNT],
            };
            legacy(&old_setup)
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn write_legacy_setup(fd: libc::c_int, setup: &libc::uinput_user_dev) -> std::io::Result<()> {
    let size = std::mem::size_of_val(setup);
    loop {
        // 旧版 uinput 需要在一次 write 中收到完整的 uinput_user_dev。
        // SAFETY: `fd` 为已打开的有效 `/dev/uinput` 文件描述符，`setup` 为已初始化的 `#[repr(C)]` 结构体，写入长度严格等于其字节大小。
        let written = unsafe { libc::write(fd, std::ptr::from_ref(setup).cast(), size) };
        if written == size as isize {
            return Ok(());
        }
        if written < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::WriteZero,
            "旧版 uinput 设备描述未完整写入",
        ));
    }
}

/// 远端设备在物理布局中所处的屏幕边缘。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// 用于边缘穿越判定的屏幕尺寸与几何配置。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenGeometry {
    pub width: i32,
    pub height: i32,
    pub active_edge: ScreenEdge,
    pub trigger_threshold_px: i32,
}

#[cfg(target_os = "linux")]
impl Default for ScreenGeometry {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            active_edge: ScreenEdge::Right,
            trigger_threshold_px: 2,
        }
    }
}

#[cfg(target_os = "linux")]
/// Linux `/dev/uinput` 虚拟鼠标与键盘控制器。
pub struct VirtualInputDevice {
    device_file: Option<File>,
    is_created: Arc<AtomicBool>,
}

#[cfg(not(target_os = "linux"))]
/// 非 Linux 平台上的虚拟输入控制器空实现桩。
pub struct VirtualInputDevice;

#[cfg(not(target_os = "linux"))]
impl VirtualInputDevice {
    pub fn is_available() -> bool {
        false
    }
    pub fn create(_device_name: &str) -> Result<Self> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_event(&self, _event_type: u16, _code: u16, _value: i32) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_mouse_motion(&self, _dx: i32, _dy: i32) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_mouse_button(&self, _button_code: u16, _pressed: bool) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
    pub fn emit_key(&self, _key_code: u16, _pressed: bool) -> Result<()> {
        bail!("Virtual input is only supported on Linux")
    }
}

#[cfg(target_os = "linux")]
impl VirtualInputDevice {
    /// 检测当前宿主机是否存在可访问的 `/dev/uinput`。
    pub fn is_available() -> bool {
        Path::new("/dev/uinput").exists()
    }

    /// 打开 `/dev/uinput` 并注册按键与相对坐标能力后创建虚拟输入设备。
    pub fn create(device_name: &str) -> Result<Self> {
        if !Self::is_available() {
            bail!("/dev/uinput not found; ensure uinput kernel module is loaded");
        }

        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/uinput")
        {
            Ok(f) => f,
            Err(err) => {
                warn!(
                    ?err,
                    "Cannot open /dev/uinput; user may need input/uinput group permissions"
                );
                bail!("Failed to open /dev/uinput: {}", err);
            }
        };

        let fd = file.as_raw_fd();

        // SAFETY: `fd` 为刚打开的有效 `/dev/uinput` 描述符，各 `UI_SET_*`、`UI_DEV_SETUP` 与 `UI_DEV_CREATE` 均按 Linux `uinput` UAPI 契约传入对应整型位或已初始化的 `uinput_setup` 指针。
        unsafe {
            // 启用按键事件
            if libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) < 0 {
                bail!("Failed to enable EV_KEY");
            }
            // 启用相对位移事件
            if libc::ioctl(fd, UI_SET_EVBIT, EV_REL as libc::c_int) < 0 {
                bail!("Failed to enable EV_REL");
            }

            // 启用鼠标轴与按键
            libc::ioctl(fd, UI_SET_RELBIT, REL_X as libc::c_int);
            libc::ioctl(fd, UI_SET_RELBIT, REL_Y as libc::c_int);
            libc::ioctl(fd, UI_SET_RELBIT, REL_WHEEL as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_LEFT as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_RIGHT as libc::c_int);
            libc::ioctl(fd, UI_SET_KEYBIT, BTN_MIDDLE as libc::c_int);

            // 启用常用键盘键码（1..=255）
            for key in 1..256 {
                libc::ioctl(fd, UI_SET_KEYBIT, key as libc::c_int);
            }

            let setup = input_device_setup(device_name);
            configure_input_device(
                &setup,
                |setup| {
                    if libc::ioctl(fd, UI_DEV_SETUP, std::ptr::from_ref(setup)) < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                },
                |setup| write_legacy_setup(fd, setup),
            )
            .map_err(|error| anyhow::anyhow!("Failed to configure uinput device: {error}"))?;

            // 创建虚拟设备
            if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                bail!("Failed to create uinput device");
            }
        }

        info!(
            device_name,
            "Created virtual uinput device for Synergy input redirection"
        );
        Ok(Self {
            device_file: Some(file),
            is_created: Arc::new(AtomicBool::new(true)),
        })
    }

    /// 发送单条输入事件并紧跟 `EV_SYN` 同步刷新。
    pub fn emit_event(&self, event_type: u16, code: u16, value: i32) -> Result<()> {
        let Some(ref file) = self.device_file else {
            return Ok(());
        };
        let fd = file.as_raw_fd();

        #[repr(C)]
        struct InputEvent {
            tv_sec: libc::time_t,
            tv_usec: libc::suseconds_t,
            type_: u16,
            code: u16,
            value: i32,
        }

        let ev = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: event_type,
            code,
            value,
        };

        let syn = InputEvent {
            tv_sec: 0,
            tv_usec: 0,
            type_: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        };

        // SAFETY: `fd` 在 `self.device_file` 存活期内有效，`ev` 与 `syn` 均为与内核 `input_event` 一致的 `#[repr(C)]` 栈变量且长度精确匹配。
        unsafe {
            let ev_ptr = &ev as *const _ as *const libc::c_void;
            let syn_ptr = &syn as *const _ as *const libc::c_void;
            let size = std::mem::size_of::<InputEvent>();
            libc::write(fd, ev_ptr, size);
            libc::write(fd, syn_ptr, size);
        }

        Ok(())
    }

    /// 发送虚拟鼠标相对移动事件。
    pub fn emit_mouse_motion(&self, dx: i32, dy: i32) -> Result<()> {
        self.emit_event(EV_REL, REL_X, dx)?;
        self.emit_event(EV_REL, REL_Y, dy)?;
        Ok(())
    }

    /// 发送鼠标按键按下或释放事件。
    pub fn emit_mouse_button(&self, button_code: u16, pressed: bool) -> Result<()> {
        self.emit_event(EV_KEY, button_code, if pressed { 1 } else { 0 })
    }

    /// 发送键盘按键按下或释放事件。
    pub fn emit_key(&self, key_code: u16, pressed: bool) -> Result<()> {
        self.emit_event(EV_KEY, key_code, if pressed { 1 } else { 0 })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod setup_tests {
    use super::*;

    #[test]
    fn setup_layout_matches_linux_uapi() {
        use std::mem::{offset_of, size_of};
        assert_eq!(size_of::<libc::input_id>(), 8);
        assert_eq!(size_of::<libc::uinput_setup>(), 92);
        assert_eq!(offset_of!(libc::uinput_setup, name), 8);
        assert_eq!(offset_of!(libc::uinput_setup, ff_effects_max), 88);
        assert_eq!(size_of::<libc::uinput_user_dev>(), 1116);
        assert_eq!(offset_of!(libc::uinput_user_dev, id), 80);
        assert_eq!(offset_of!(libc::uinput_user_dev, absmax), 92);
        #[cfg(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64"))]
        assert_eq!(UI_DEV_SETUP, 0x405c5503);
    }

    #[test]
    fn setup_name_is_nul_terminated_and_utf8_valid() {
        let name = "测".repeat(40);
        let setup = input_device_setup(&name);
        let bytes: Vec<u8> = setup.name.iter().map(|&byte| byte as u8).collect();
        let end = bytes.iter().position(|&byte| byte == 0).unwrap();
        assert_eq!(end, 78);
        assert_eq!(std::str::from_utf8(&bytes[..end]).unwrap(), "测".repeat(26));
        let setup = input_device_setup("test\0ignored");
        let bytes: Vec<u8> = setup.name.iter().map(|&byte| byte as u8).collect();
        assert_eq!(&bytes[..5], b"test\0");
    }

    #[test]
    fn legacy_setup_is_used_only_for_unsupported_ioctl() {
        let setup = input_device_setup("fixture");
        configure_input_device(&setup, |_| Ok(()), |_| panic!("现代接口成功后不得回退")).unwrap();
        for errno in [libc::EINVAL, libc::ENOTTY] {
            configure_input_device(
                &setup,
                |_| Err(std::io::Error::from_raw_os_error(errno)),
                |legacy| {
                    assert_eq!(legacy.name, setup.name);
                    assert_eq!(legacy.id.bustype, setup.id.bustype);
                    assert_eq!(legacy.ff_effects_max, 0);
                    assert_eq!(legacy.absmax, [0; libc::ABS_CNT]);
                    Ok(())
                },
            )
            .unwrap();
        }
        let result = configure_input_device(
            &setup,
            |_| Err(std::io::Error::from_raw_os_error(libc::EACCES)),
            |_| panic!("权限失败不得回退"),
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EACCES));
    }
}

#[cfg(target_os = "linux")]
impl Drop for VirtualInputDevice {
    fn drop(&mut self) {
        if let Some(file) = self.device_file.take() {
            if self.is_created.load(Ordering::Acquire) {
                // SAFETY: `file` 为本设备独占持有的有效 `/dev/uinput` 描述符，关闭前仅执行一次 `UI_DEV_DESTROY`。
                unsafe {
                    libc::ioctl(file.as_raw_fd(), UI_DEV_DESTROY);
                }
                debug!("Destroyed virtual uinput device");
            }
        }
    }
}
