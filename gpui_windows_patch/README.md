# gpui-pre-windows 交叉编译补丁

本目录是 `gpui-pre-windows`（crates.io `0.3.14`）的本地补丁副本，通过
workspace 根 `Cargo.toml` 的 `[patch.crates-io]` 接管该依赖。

## 为什么存在

上游 `build.rs` 只在 Windows 宿主机上编译 HLSL 着色器
（`#[cfg(target_os = "windows")]` + release）。用 cargo-xwin 从 Linux 交叉编译
Windows 目标时 build.rs 的着色器步骤被整体跳过，但 crate 源码在 release 下仍
`include!` `shaders_bytes.rs` → 交叉构建必然失败。

## 补丁内容

- `build.rs`：非 Windows 宿主机时改为写出 `shaders_bytes.rs`（内容为
  `include!("src/shaders_bytes.generated.rs")`）；Windows 宿主机仍走上游
  fxc.exe 编译路径，行为不变。
- `src/shaders_bytes.generated.rs`：预生成的 16 个着色器常量
  （`*_VERTEX_BYTES` / `*_FRAGMENT_BYTES`），由仓库脚本
  `scripts/gen_gpui_shaders.sh` 用 Wine 包装的 `fxc.exe`
  （`GPUI_FXC_PATH`，见 `~/.local/opt/winsdk-bin/fxc`）生成。

## 重新生成着色器常量

上游 hlsl 或模块清单变更后：

```sh
export GPUI_FXC_PATH=~/.local/opt/winsdk-bin/fxc
./scripts/gen_gpui_shaders.sh gpui_windows_patch/src
```
