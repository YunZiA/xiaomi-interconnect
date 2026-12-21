.PHONY: run build-rust release clean help

# 默认: 构建 Rust 原生服务与 GPUI 客户端并启动
run: build-rust
	cd rust && cargo run --release --features gpui-ui --bin xiaomi_interconnect
# 构建 Rust 原生库
build-rust:
	cd rust && cargo build --release --features gpui-ui \
		--bin xiaomi_interconnect --bin clipboard_sync_daemon \
		--bin xiaomi_inbound_service --bin mishare_send
# 调试模式运行
debug:
	cd rust && cargo run --features gpui-ui --bin xiaomi_interconnect
# 构建可分发的 tar.gz、Debian 安装包和 AppImage 便携包
release:
	./scripts/package_release.sh

# 清理
clean:
	cd rust && cargo clean
	rm -rf dist build tools/appimagetool
# 安装系统依赖 (仅首次)
install-deps:
	sudo apt install -y libx11-dev libxfixes-dev libxrandr-dev libxtst-dev \
		libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev \
		libsecret-1-dev libsqlite3-dev cmake clang pkg-config \
		libgtk-3-dev libavahi-client-dev libfuse2 file

help:
	@echo "小米互联 (xiaomi-interconnect) — Linux 跨设备剪贴板与隔空互传服务 (纯 Rust 原生)"
	@echo ""
	@echo "  make run          构建并运行 GPUI 客户端"
	@echo "  make build-rust   构建 Rust 核心服务与 GPUI 客户端"
	@echo "  make debug        调试模式运行"
	@echo "  make release      构建 release 安装包 (tar.gz / deb / AppImage)"
	@echo "  make clean        清理构建产物"
	@echo "  make install-deps 安装系统依赖"
