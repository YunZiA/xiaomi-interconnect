# GPUI Windows D3D11 预编译着色器（`.cso`）

本目录存放官方 `gpui_renderer_d3d11`（当前对应 `0.3.0`）预编译的 16 个 DirectX 11 着色器字节码（`{module}_{vs,ps}.cso`，覆盖 `quad`、`opaque_quad`、`shadow`、`path_tile`、`underline`、`monochrome_sprite`、`subpixel_sprite`、`polychrome_sprite` 共 8 组模块）。

## 用途

- 在非 Windows 宿主机（如 Linux/macOS 通过 `cargo-xwin --release`）交叉编译 Windows 发布包时，宿主机没有原生 `fxc.exe`。
- 官方 `gpui_renderer_d3d11` 的 `build.rs` 原生支持环境变量 `GPUI_SHADERS_DIR`；仓库已在 `.cargo/config.toml` 中将其指向本目录，交叉编译与本地构建均会自动复制这些 `.cso` 文件到 `$OUT_DIR`。
- 本目录位于 `assets/windows/` 而非 `assets/images/`，不会被 `rust-embed` 打入 macOS/Linux 二进制。

## 许可证

- 这些 `.cso` 文件由上游 Zed `gpui_renderer_d3d11` 的 `src/shaders.hlsl` 编译而来，遵循上游 GPUI 的 `Apache-2.0` 许可证（见同目录 `LICENSE-APACHE`）。
- 上游 `src/shaders.hlsl` 中包含源自 Microsoft Terminal 的 alpha 校正片段，遵循 `MIT` 许可证。

## 升级 `gpui` 后如何重新生成

`scripts/check_arch.sh` 会校验 `CRATE_CHECKSUM` 与 `Cargo.lock` 中 `gpui_renderer_d3d11` 的 `checksum` 是否一致。升级 `gpui` 版本后若校验不通过：

1. 在 Windows 或已配置 Wine 包装 `fxc.exe` 的 Linux 环境中重新编译 16 个 `.cso` 文件：

   ```sh
   export GPUI_FXC_PATH=~/.local/opt/winsdk-bin/fxc
   ./scripts/gen_gpui_shaders.sh <path/to/gpui_renderer_d3d11/src/shaders.hlsl> assets/windows/gpui_d3d11_shaders
   ```

2. 将 `Cargo.lock` 中新版 `gpui_renderer_d3d11` 的 `checksum` 写入本目录的 `CRATE_CHECKSUM`。
