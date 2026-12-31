# GPUI Windows D3D11 预编译着色器（`.cso`）

本目录存放官方 `gpui_renderer_d3d11`（当前对应 `0.3.0`）预编译的 16 个 DirectX 11 着色器字节码（`{module}_{vs,ps}.cso`，覆盖 `quad`、`opaque_quad`、`shadow`、`path_tile`、`underline`、`monochrome_sprite`、`subpixel_sprite`、`polychrome_sprite` 共 8 组模块）。

## 用途

- 在非 Windows 宿主机（如 Linux/macOS 通过 `cargo-xwin --release`）交叉编译 Windows 发布包时，宿主机没有原生 `fxc.exe`。
- 官方 `gpui_renderer_d3d11` 的 `build.rs` 原生支持环境变量 `GPUI_SHADERS_DIR`；仓库已在 `.cargo/config.toml` 中将其指向本目录，交叉编译与本地构建均会自动复制这些 `.cso` 文件到 `$OUT_DIR`。
- 本目录位于 `assets/windows/` 而非 `assets/images/`，不会被 `rust-embed` 打入 macOS/Linux 二进制。

## 许可证

- 这些 `.cso` 文件由上游 Zed `gpui_renderer_d3d11` 的 `src/shaders.hlsl` 编译而来，遵循上游 GPUI 的 `Apache-2.0` 许可证（见同目录 `LICENSE-APACHE`）。
- 上游 `src/shaders.hlsl` 中包含源自 Microsoft Terminal 的 alpha 校正片段，遵循 `MIT` 许可证。

## 如何重新生成（推荐：微软 Windows SDK 原生 `fxc.exe`）

`scripts/check_arch.sh` 会调用 `scripts/check_d3d11_shaders.py` 校验 16 个 `.cso` 的 DXBC 容器结构，以及 `CRATE_CHECKSUM` 与 `Cargo.lock` 中 `gpui_renderer_d3d11` 的 `checksum` 是否一致。升级 `gpui` 或替换旧版 Wine 产物时，**推荐始终使用微软 Windows SDK 原生 `fxc.exe` 重新编译**：

### 方式一：通过 GitHub Actions `windows-latest` 一键生成（无本地 Windows 环境时推荐）

1. 在 GitHub Actions 中手动触发 `.github/workflows/build-windows-shaders.yml`（`Build Windows D3D11 Shaders`）。
2. 该工作流会在 `windows-latest` 上运行 `scripts/gen_gpui_shaders.ps1`，使用微软原生 `fxc.exe` 编译全部 16 个 `.cso`、写入 `CRATE_CHECKSUM`，并通过 `scripts/check_d3d11_shaders.py --require-microsoft-fxc` 严格校验 DXBC `RDEF` 编译器标识。
3. 下载工作流产物 `gpui-d3d11-shaders-native-fxc`，覆盖解压到本目录 `assets/windows/gpui_d3d11_shaders/`。
4. 在本地运行严格校验确认全部产物来自微软原生 `fxc.exe`：

   ```sh
   python3 scripts/check_d3d11_shaders.py --require-microsoft-fxc --print-summary
   ```

### 方式二：在本地 Windows（已安装 Windows 10/11 SDK）直接生成

```powershell
pwsh -File scripts/gen_gpui_shaders.ps1
```

脚本会自动定位 `Cargo.lock` 对应的 `gpui_renderer_d3d11/src/shaders.hlsl` 与本机最新 Windows SDK 的 `x64\fxc.exe`，生成全部 16 个 `.cso`、更新 `CRATE_CHECKSUM` 并自动执行 `--require-microsoft-fxc` 校验。

> [!WARNING]
> 仓库中的 `scripts/gen_gpui_shaders.sh`（配合 Wine `vkd3d-shader`）仅保留作历史参考，**不应用于生产 Windows 发布包**。`vkd3d-shader 2.1` 在编译含 `SV_ClipDistance` 的 `monochrome_sprite_ps` / `subpixel_sprite_ps` 时存在已知的 DXBC `ISGN` 差异，可能导致部分 Windows 显卡驱动下文字渲染异常。

> [!NOTE]
> 待通过上述 `windows-latest` 工作流生成的 16 份微软原生 `fxc.exe` `.cso` 文件提交入库后，可在 `scripts/check_arch.sh` 的 `check_d3d11_shaders.py` 调用处追加 `--require-microsoft-fxc`，永久锁死防止非微软编译器产物回流。
