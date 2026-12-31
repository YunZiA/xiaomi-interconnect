<p align="center">
  <img src="assets/images/app_icon.png" width="88" alt="" />
</p>

<h1 align="center">小米互联 (Xiaomi Interconnect)</h1>

<p align="center">
  让 macOS、Windows 与 Linux 作为同账号设备原生接入小米澎湃互联
</p>

<p align="center">
  <a href="#下载与安装">下载安装</a> &nbsp;|&nbsp;
  <a href="#快速上手">快速上手</a> &nbsp;|&nbsp;
  <a href="CONTRIBUTING.zh-CN.md">贡献指南</a>
</p>

<p align="center">
  <a href="README.md">English</a> &nbsp;|&nbsp;
  <strong>简体中文</strong>
</p>

> **免责声明**：本项目为社区独立开发的跨平台协议互操作客户端，非小米官方产品，与小米集团无隶属或背书关系。请勿用于任何违反当地法律法规或服务条款的用途。

---

## 界面预览

<p align="center">
  <img src="docs/images/ui-devices.png" width="880" alt="" />
</p>

| 跨端剪贴板 | 小米互传 | 手机通知流转 |
| :---: | :---: | :---: |
| <img src="docs/images/ui-clipboard.png" alt="" /> | <img src="docs/images/ui-mishare.png" alt="" /> | <img src="docs/images/ui-notifications.png" alt="" /> |

---

## 核心亮点

- **双通道跨端剪贴板**：电脑与小米手机/平板双向实时同步文本、富文本与图片；同局域网高速直达，手机关闭 Wi-Fi 时自动回退低功耗蓝牙（BLE）同步文本。
- **小米互传（MiShare）**：拖拽文件到设备卡片即可高速发送，macOS 内置访达右键「使用小米互传发送」快捷菜单，Windows 支持在「设置 → 通用」开启文件右键互传菜单与「发送到」快捷入口；支持局域网高速直传及脱机热点/蓝牙回退，未授权入站请求默认弹窗确认。
- **手机通知流转**：短信、验证码与应用消息实时推送至桌面，提醒弹窗支持一键复制验证码或全文，默认过滤音乐切歌等媒体播放控制通知。
- **妙享投屏与全场景协同**：支持手机投屏与桌面鼠标反向触控（独立硬件渲染窗口）、实时显示手机亮灭屏与电量、一键响铃查找手机、浏览下载手机远程文件，以及查看小米云（相册、笔记、待办、查找设备）。
- **超轻量后台常驻与自动更新**：纯 Rust + GPUI 原生构建，自动跟随系统深浅色主题；后台守护进程零 GPU 占用常驻托盘，关闭主窗口即释放图形内存；「设置 → 关于」内置稳定版 / 预览版更新检查。

---

## 下载与安装

直接从 GitHub Releases 获取对应平台的预编译安装包（均附带 `SHA256SUMS.txt` 校验文件）：

- **[下载最新稳定版（Latest）](https://github.com/YunZiA/xiaomi-interconnect/releases/latest)** — 推荐日常使用
- **[下载滚动预览版（Nightly）](https://github.com/YunZiA/xiaomi-interconnect/releases/tag/nightly)** — 体验最新主干功能与修复

| 平台 | 推荐安装包 | 安装与首次运行说明 |
| :--- | :--- | :--- |
| **macOS** (13.0+) | Apple Silicon：`*-macos-arm64.dmg`<br>Intel：`*-macos-x86_64.dmg` | 打开 `.dmg` 将 `XiaomiInterconnect.app` 拖入「应用程序（`/Applications`）」。社区未公证构建首次打开若遇系统拦截，请在「系统设置 → 隐私与安全性」点击「仍要打开」，或在终端执行下方放行命令。 |
| **Windows** (10/11 x64) | `*-windows-x64.zip` | 解压后直接运行单文件 `xiaomi_interconnect.exe`（资源已内嵌，免安装）。首次运行如弹出 Windows 防火墙提示，请勾选允许**专用网络**通信。 |
| **Linux** (x64) | 便携推荐：`*-linux-amd64.AppImage`<br>Debian / Ubuntu：`*-linux-amd64.deb`<br>Fedora：`*-linux-amd64.rpm`<br>通用归档：`*-linux-amd64.tar.gz` | AppImage 赋予执行权限即可直接运行；`.deb` 和 `.rpm` 支持系统级安装；`.tar.gz` 内置单用户 `install.sh`（自动配置桌面入口与开机自启）。 |
| **Linux** (ARM64 / AArch64) | Debian / Ubuntu 用 `*-linux-arm64.deb`<br>Fedora 用 `*-linux-arm64.rpm`<br>通用归档 `*-linux-arm64.tar.gz`<br>便携版 `*-linux-arm64.AppImage`（如有） | 适用于 64 位 ARM Linux 桌面。若所选版本没有 ARM64 附件，可[从源码原生打包](#开发者与源码构建)。 |

Linux 可用 `uname -m` 查看架构。`aarch64` 或 `arm64` 选 `linux-arm64`，`x86_64` 选 `linux-amd64`。32 位 ARM 系统（如 `armv7l`）无法使用 ARM64 包。

<details>
<summary>展开查看各平台常用安装 / 放行命令</summary>

**macOS 首次打开 Gatekeeper 放行：**

```bash
xattr -cr /Applications/XiaomiInterconnect.app
```

**Linux 安装与卸载**

以下以 ARM64 为例，x86_64 用户将文件名中的 `arm64` 改为 `amd64`。在下载目录中按格式选择一组命令。

```bash
# Debian / Ubuntu 系统级安装，交由 apt 解析依赖
sudo apt install ./xiaomi-interconnect-*-linux-arm64.deb
```

```bash
# Fedora 系统级安装或升级。通过 RPM 安装后，应用内更新会下载同架构的 RPM。
sudo dnf install ./xiaomi-interconnect-*-linux-arm64.rpm
```

```bash
# AppImage 单文件便携运行（无需 root）
chmod +x xiaomi-interconnect-*-linux-arm64.AppImage
./xiaomi-interconnect-*-linux-arm64.AppImage
```

```bash
# tar.gz 单用户安装（无需 sudo）
tar -xzf xiaomi-interconnect-*-linux-arm64.tar.gz
./xiaomi-interconnect-*-linux-arm64/install.sh
```

卸载 `.tar.gz` 单用户安装时，运行 `~/.local/opt/xiaomi-interconnect/uninstall.sh`。

AppImage 和 `.tar.gz` 仍依赖系统图形库。如果启动时提示缺少 `libxkbcommon-x11.so.0`，Debian / Ubuntu 用户可运行 `sudo apt install libxkbcommon-x11-0`，或改用 `.deb` 让 apt 安装依赖。若提示系统的 glibc 版本过低，可在本机[从源码打包](#开发者与源码构建)。

</details>

---

## 快速上手

1. **手机端准备**<br>
   使用小米/红米手机或平板（建议 Xiaomi HyperOS），同时开启 **WLAN 与蓝牙**，确认已登录小米账号，并在系统「设置 → 更多连接 / 互联互通」中开启跨设备剪贴板、小米互传与协同相关开关。
2. **桌面端登录与授权**<br>
   启动桌面客户端，登录**同一个小米账号**并完成二次验证。首次启动请按系统提示允许**蓝牙**与**本地网络**权限，稍等数秒即可在「设备互联」页看到在线设备。
3. **小米电脑同网收件（实验性）**
   - 保持「小米电脑」身份，在「设置 → 设备互联 → 高级网络设置」开启「纯局域网接收」。首次需确认申请独立设备证书。手机分享时选择名称带「（局域网）」的目标。原电脑目标继续沿用现有直连策略。[使用与验证说明](docs/modules/02_mishare_file_transfer.md#小米电脑双身份局域网接收)
4. **其他电脑主身份（实验性）**
   - 在「设置 → 设备互联 → 主身份」选择「其他电脑」，可用局域网互传并试用跨设备剪贴板和远程文件管理。已有纯局域网接收证书可直接复用。[使用与验证说明](docs/modules/15_other_pc_identity.md)
5. **按业务选择身份（实验性）**
   - 在「设置 → 设备互联 → 身份与业务分配」选择副身份。小米电脑、MacBook 和其他电脑可任选两种，按业务分配给其中一方。副身份只走局域网。修改会断开当前会话，「恢复默认」可重新使用原接收设置。[组合与限制](docs/modules/16_identity_routing.md)
   - 「网络与直连」设置只作用于主身份，副身份固定使用局域网。[网络策略](docs/modules/16_identity_routing.md#网络策略)
6. **macOS 推荐配置**
   - **切换 MacBook 独立身份**：前往「设置 → 设备互联」，按指引首次申请独立证书并切换为 `MacBook` 模式（默认优先局域网、禁止自动切换 Wi-Fi，可获得更佳的同网互传与妙享投屏反控体验）。
   - **启用访达右键发送**：前往 macOS「系统设置 → 通用 → 登录项与扩展 → 访达扩展」勾选启用小米互联扩展，即可在访达右键文件选择「使用小米互传发送」。
7. **Windows 右键互传菜单（可选）**
   - 前往「设置 → 通用 → 资源管理器菜单」，可免管理员一键开启**文件右键互传菜单**（Windows 10 直接在一级右键显示，Windows 11 位于「显示更多选项」）或**「发送到」菜单**快捷入口；移动程序目录或切换语言后会自动同步路径与文案。

---

## 功能与平台支持

| 功能 | macOS | Windows | Linux | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| **双向剪贴板同步** | ✅ | ✅ | ✅ | 局域网支持文本、富文本与图片；蓝牙离线短文本三端可用，BLE 长文本拉取已在 Windows 实测通过 |
| **小米互传 (MiShare)** | ✅ | ✅ | ✅ | 同网高速互传三端可用；macOS 同网及手机热点双向实测通过（默认优先局域网、禁止自动切网）；Linux 支持 Wi-Fi P2P 直连 |
| **手机通知流转** | ✅ | ✅ | ✅ | 局域网与云端 MiPush 双通道，支持一键复制验证码与自动过滤媒体控制通知 |
| **屏幕状态与响铃查找** | ✅ | ✅ | ✅ | 实时同步手机亮灭屏、电量与充电状态，支持向手机下发查找响铃 |
| **妙享投屏与反向控制** | ⚠️ | ⚠️ | ⚠️ | 独立硬件渲染窗口与鼠标触控反控已在 macOS `MacBook` 身份下同网实测通过，跨平台与多机型兼容持续完善中 |
| **MacBook 独立身份与扫码组网** | ✅ | ✅ | ✅ | 支持按需申请独立证书与身份隔离、扫码组网入口及 macOS 热点断开后原网恢复 |
| **远程文件与小米云服务** | ⚠️ | ⚠️ | ⚠️ | 支持浏览下载手机远程文件及查看小米云相册、笔记、待办与查找设备，跨机型兼容持续验证中 |
| **零 GPU 后台驻留与内置更新** | ✅ | ✅ | ✅ | 关闭窗口即释放图形内存，支持系统托盘控制、开机自启与稳定版/预览版更新检查 |

> **规划中 / 暂未开放的能力**：应用接续、键鼠共享、跨端相机、通话流转与网络协同目前仅保留底层协议桩，尚未面向用户开放。各模块实测边界见 [核心模块技术文档](docs/modules/README.md)。

---

## 隐私与安全

- **直连无第三方服务器**：账号登录与小米云同步直连小米官方接口；设备间的剪贴板、文件互传、通知流转与投屏均在局域网或蓝牙内基于 X.509 设备证书与 D2D 协商密钥端到端加密，不经过任何第三方中转服务器。
- **系统级凭据保管**：登录令牌由各操作系统原生凭据库加密存储（macOS Keychain / Windows DPAPI / Linux Secret Service），不以明文落盘。
- **最小化外发与脱敏诊断**：应用通知图标仅按应用包名解析并本地缓存 30 天，绝不外发通知或剪贴板正文；诊断导出自动剔除账号、设备标识与正文内容。

---

## 常见问题与反馈

<details>
<summary>开启小米云高级数据保护后，如何验证可信设备并同步内容？</summary>

**实验性功能，尚未完成真实账号联调。** 在笔记、待办或相册页触发同步。出现端到端加密提示时，点击「发送验证码」，在应用内输入可信设备通知中的六位数字，点击「验证并同步」。不要在问题反馈中附上验证码或密钥。无需关闭高级数据保护。

授权仅在本次后台登录会话有效。退出登录、重启后台或云端更新密钥后需要重新验证。受保护的内容和缩略图不写入普通缓存，主动下载的照片和视频会以可直接打开的文件保存到所选目录。按参考客户端的字段范围，笔记标题、文件名和目录等元数据不在内容加密范围内。云空间配额和查找设备独立同步。

目前可解密笔记正文、摘要、子笔记、待办及相册文件，支持普通笔记、简单待办、笔记图片及相册原件的加密写入。带子笔记的记录暂不支持编辑，正文和摘要不同的复合待办可切换完成状态，暂不支持改写正文。笔记摘要与正文不同时，写入时留空摘要，由客户端从正文生成。视频及无法本地解码的图片不会生成上传缩略图。[协议范围与验证说明](docs/modules/08_storage_and_ui_boundaries.md#小米云内容写入与账号代次)

</details>

<details>
<summary>登录后搜不到手机，或设备一直显示“未连接”怎么办？</summary>

1. 确认手机与电脑登录的是**同一个小米账号**，且两端均已开启 **蓝牙** 与 **WLAN**。
2. 确认两端处于同一局域网子网，且路由器未开启 **AP 隔离 / 访客网络隔离**。
3. 检查系统权限：macOS 需在「系统设置 → 隐私与安全性」中允许「蓝牙」与「本地网络」；Windows 需在防火墙放行 `xiaomi_interconnect.exe`；开启全局代理或 TUN 虚拟网卡时，建议将局域网网段加入直连绕过列表。

</details>

<details>
<summary>macOS 提示“无法打开 / 已损坏”，或访达右键看不到「使用小米互传发送」？</summary>

- **Gatekeeper 拦截**：由于社区版本未经 Apple 公证，首次打开可在「系统设置 → 隐私与安全性」点击「仍要打开」，或在终端执行 `xattr -cr /Applications/XiaomiInterconnect.app`。
- **访达扩展未显示**：请将 `XiaomiInterconnect.app` 放入 `/Applications` 后至少启动一次，再到「系统设置 → 通用 → 登录项与扩展 → 访达扩展」勾选启用小米互联扩展。

</details>

<details>
<summary>关闭主窗口后还会继续同步吗？如何彻底退出？</summary>

会的。关闭主窗口仅退出界面子进程以释放 GPU 内存，轻量后台守护进程仍常驻系统托盘（macOS 菜单栏）维持剪贴板同步与设备连接。如需彻底停止服务，可右键系统托盘选择「退出」，或在「设置 → 关于」中点击「停止并退出」。

</details>

<details>
<summary>Linux 环境下剪贴板、蓝牙或钥匙串异常如何排查？</summary>

请确认系统已运行 `bluetoothd`（BlueZ）、`avahi-daemon`（mDNS 局域网发现）以及桌面钥匙串服务（如 GNOME Keyring / KWallet 提供的 Secret Service）。如在无头或精简桌面环境运行，可导出诊断包查看具体驱动初始化日志。

</details>

### 提交问题（Issue）

遇到连接、互传或投屏异常时，可在客户端打开「设置 → 诊断」点击「导出诊断包」保存脱敏后的 `.json.gz` 文件，前往 [GitHub Issues](https://github.com/YunZiA/xiaomi-interconnect/issues) 提交问题时附上该文件、操作系统版本及手机公开市场型号即可。

---

## 开发者与源码构建

在 **ARM64 Linux 桌面**上安装 Rust 和 [Linux 构建依赖](docs/build.zh-CN.md#1-系统依赖首次准备) 后，可在仓库根目录直接运行原生打包脚本。

```bash
./scripts/package_release.sh
```

`dist/` 下会生成 `*-linux-arm64.deb`、`*-linux-arm64.tar.gz` 和 `.sha256` 校验文件。AppImage 工具和运行时可用时还会生成 `*-linux-arm64.AppImage`。从 x86_64 Linux 交叉构建请参阅[打包指南](docs/build.zh-CN.md#linux-arm64-交叉打包)。

<details>
<summary>从源码快速编译（需要 Rust 工具链）</summary>

```bash
git clone https://github.com/YunZiA/xiaomi-interconnect.git
cd xiaomi-interconnect
cargo run --release
```

各平台首次编译依赖、架构门禁检查与三端打包脚本，请详见[贡献指南](CONTRIBUTING.zh-CN.md)和[源码构建与打包指南](docs/build.zh-CN.md)。

</details>

- [**贡献指南 (`CONTRIBUTING.zh-CN.md`)**](CONTRIBUTING.zh-CN.md) — Issue、Pull Request、代码规范、隐私要求与提交前自查
- [**项目架构 (`docs/architecture.zh-CN.md`)**](docs/architecture.zh-CN.md) — 5 层架构图、进程模型与源码目录结构
- [**源码构建与打包 (`docs/build.zh-CN.md`)**](docs/build.zh-CN.md) — 三端编译依赖、打包流水线与回归验证
- [**核心模块技术文档 (`docs/modules/`)**](docs/modules/README.md) — 剪贴板、互传、通知、认证、投屏与 MacBook 身份的详细实现与验收记录
- [**跨平台互联 SDK (`interconnect-sdk/`)**](interconnect-sdk/README.zh-CN.md) — 零 UI 依赖的协议内核与三端原生驱动 Workspace
- [**底层协议逆向规范 (`docs/xiaomi_protocol.md`)**](docs/xiaomi_protocol.md) — 小米连续性协议帧格式与握手规范

---

## 开源许可证

本项目（含桌面客户端与 [`interconnect-sdk`](interconnect-sdk/README.zh-CN.md)）基于 [**GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**](LICENSE) 开源发布。
