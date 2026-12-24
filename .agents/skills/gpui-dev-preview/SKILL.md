---
name: gpui-dev-preview
description: >-
  快速预览、调试小米互联 GPUI 桌面界面并在 macOS 上原地更新应用包（免打包、免拖拽安装、不断后台连接）。
  当用户在本仓库调试或预览 GPUI 界面、修改 `src/gpui_app/` 后想快速运行看效果、
  提到 `scripts/dev_ui.sh`、`scripts/dev_install_macos.sh`、`--dev-attach`、
  原地更新 `/Applications/XiaomiInterconnect.app`，或排查 `--ui` 与后台构建号不一致时激活。
  正式发版打包（生成 `.zip`/`.dmg` 或跨平台发布产物）不适用本 skill，应继续使用 `scripts/package_release_macos.sh` 等发布脚本。
---

# GPUI 开发预览与 macOS 原地快更

本仓库为「常驻后台守护进程 + 独立 `--ui` 子进程」双进程架构。日常迭代优先使用下面两个开发脚本，避免每次改 UI 都走完整打包、图标转换、签名与安装流程。

## 选型

| 改动范围 | 推荐命令 | 说明 |
| --- | --- | --- |
| 仅改界面/样式/交互（`src/gpui_app/`） | `bash scripts/dev_ui.sh` | Debug 增量编译并直连常驻后台，零打包、零重签、不丢登录态与设备连接 |
| 改了 IPC 协议（`src/ipc/protocol.rs`）、`application_api`、后台逻辑、托盘或平台驱动 | `bash scripts/dev_install_macos.sh` | 原地替换 `.app` 内二进制并用本地固定证书重签拉起，跳过图标转换与 `.zip`/`.dmg` 打包 |
| 正式发版 / 产物归档 | `bash scripts/package_release_macos.sh` | 生成完整 `.app`、`.zip`、`.dmg` 及 `.sha256`；本 skill 不替代发布流水线 |

## 方案一：Debug `--ui` 直连常驻后台（日常调样式首选）

```bash
# 增量编译 Debug 二进制，替换旧 --ui 窗口并挂载到常驻后台
bash scripts/dev_ui.sh

# 跳过编译，直接复用 target/debug/xiaomi_interconnect
bash scripts/dev_ui.sh --no-build

# 保留已打开的旧 --ui 窗口不关闭（便于对比）
bash scripts/dev_ui.sh --keep-existing-ui

# 透传自定义数据目录
bash scripts/dev_ui.sh --data-dir /path/to/data
```

关键机制（源码见 `src/main.rs`、`src/gpui_app/mod.rs`、`src/gpui_app/workspace/shortcuts.rs`）：

- `--dev-attach` 仅在 Debug 构建生效；Release 构建会忽略该标志并保留严格的 `build_id` 校验。
- 窗口标题显示为 `小米互联 [DEV]`，macOS 顶部菜单显示「关闭调试界面」；点击该菜单、按 `Cmd+Q` / `Ctrl+Q` 或在终端按 `Ctrl+C` **仅关闭调试界面**，不会向常驻后台发送 `shutdown`。
- 脚本遵循**先编译成功、再关闭旧 `--ui` 进程**的顺序，编译报错时不会关掉当前参考窗口。
- 在 macOS 且未传 `--data-dir` 时，若未检测到常驻后台且 `/Applications/XiaomiInterconnect.app` 存在，脚本会自动以 `open -g -a ... --args --daemon` 静默拉起后台。
- 若之前在 `--mishare-confirm` 参数中传入字面值 `--dev-attach`，仍保持 `MishareConfirm` 角色且不会误开调试挂载。

## 方案二：macOS 原地快更 `.app`

```bash
# 默认构建 Debug 二进制，原地覆盖 /Applications/XiaomiInterconnect.app 并重签拉起
bash scripts/dev_install_macos.sh

# 使用 Release 二进制原地更新
bash scripts/dev_install_macos.sh --release

# 跳过编译，复用已有产物
bash scripts/dev_install_macos.sh --skip-build

# 更新并重签后仅静默启动后台（或传 --no-launch 完全不启动）
bash scripts/dev_install_macos.sh --daemon-only
bash scripts/dev_install_macos.sh --no-launch

# 强制重建单源 .app 骨架（图标、Assets.car、Info.plist）并刷新 LaunchServices 图标缓存
bash scripts/dev_install_macos.sh --refresh-bundle

# 指定目标 .app 路径（烟测时务必配合 --no-launch 使用临时目录）
bash scripts/dev_install_macos.sh --skip-build --no-launch --app-dir /tmp/xi-dev-install-smoke/XiaomiInterconnect.app
```

关键机制：

- 默认走 Debug 增量构建，**不注入**带时间戳的 `CLIPBOARD_SYNC_BUILD_ID`，保护现有增量缓存。
- 先优雅停止旧进程，再 `rm -f` 删除旧可执行文件解除 inode 后拷贝新二进制，防止 Apple Silicon 上覆盖已映射 Mach-O 触发代码签名缓存异常。
- 签名身份按 `CODESIGN_IDENTITY` → 钥匙串中的 `"XiaomiInterconnect Local Dev"` → ad-hoc `"-"` 依次选取，并用 `codesign --verify --deep --strict` 校验。若尚未配置本地固定证书导致钥匙串反复弹窗，可先运行一次 `bash scripts/setup_macos_codesign_cert.sh`。
- 若目标 `.app/Contents/Info.plist` 不存在（首次安装）、显式传入 `--refresh-bundle`，或在 `actool` 可用时检测到 `Assets.car` / `CFBundleIconName` 缺失或 `assets/macos/AppIcon.icon/` 有更新，会自动调用 `scripts/package_release_macos.sh --skip-build --no-zip --no-dmg` 重建单源 `.app` 骨架、拷入目标路径并通知 LaunchServices 刷新图标缓存（注意该步骤会同时刷新 `dist/XiaomiInterconnect.app`）。

## 操作边界与排障

- **保护增量缓存**：不要强行覆盖 `RUSTC_WRAPPER`，也不要在日常开发脚本里注入每次变化的时间戳 `CLIPBOARD_SYNC_BUILD_ID`。
- **禁止宽泛杀进程**：不要用 `pkill -f xiaomi_interconnect` 清理界面（会误杀常驻后台、弹窗进程或编辑命令本身）；脚本已通过 `ps -axo pid=,comm=` 精确按可执行文件基名/路径与参数 token 识别。
- **macOS Bash 3.2 注意**：修改 `scripts/dev_ui.sh` 或 `scripts/dev_install_macos.sh` 时，变量紧邻中文字符必须写成 `${VAR}`，避免 `set -u` 下触发 `unbound variable`。
- **`sccache: error: Operation not permitted`**：若 Cargo 持续重放该错误（且直接执行 `sccache "$(rustup which rustc)" -vV` 正常），检查 `target/.rustc_info.json` 是否缓存了历史失败记录；确认后删除该文件并预热 `sccache --start-server` 再重试，不要贸然关闭 `rustc-wrapper` 触发冷编译。
- **保护当前使用中的正式包**：对 `scripts/dev_install_macos.sh` 做烟测验证时，必须指定临时 `--app-dir` 并加上 `--no-launch`，避免替换或重启用户正在使用的 `/Applications/XiaomiInterconnect.app`。

## 验证命令

```bash
# 脚本语法检查
bash -n scripts/dev_ui.sh scripts/dev_install_macos.sh

# 相关参数解析与开发挂载策略单测
cargo test --locked --bin xiaomi_interconnect -- parse_launch_args dev_attach_policy activation_policy

# 架构防回退静态门禁（若默认 PATH 缺少 rg，先补齐 rg 所在目录）
bash scripts/check_arch.sh
```
