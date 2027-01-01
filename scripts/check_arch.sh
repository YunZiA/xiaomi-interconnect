#!/usr/bin/env bash
# 架构防回退静态门禁脚本（Single Source of Truth & Anti-Drift Gates）。
# 任何一项违规都会打印具体命中位置并以非零状态退出，供本地检查与 CI 阻塞打包使用。
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"
CORE_SRC="interconnect-sdk/crates/interconnect-core/src"
LINUX_DRIVER_SRC="interconnect-sdk/crates/interconnect-driver-linux/src"
WINDOWS_DRIVER_SRC="interconnect-sdk/crates/interconnect-driver-windows/src"
MACOS_DRIVER_SRC="interconnect-sdk/crates/interconnect-driver-macos/src"

if [[ ! -f interconnect-sdk/Cargo.toml || ! -f interconnect-sdk/Cargo.lock ]]; then
    echo "错误：仓库中的 interconnect-sdk/ 缺少 Cargo.toml 或独立的 Cargo.lock" >&2
    exit 2
fi

if ! command -v rg >/dev/null 2>&1; then
    echo "错误：未找到 rg (ripgrep)，无法执行架构门禁检查" >&2
    exit 2
fi

FAILED=0

check_absent() {
    local title="$1"
    shift
    local output
    if output="$(rg -n "$@" 2>/dev/null)"; then
        echo "[门禁失败] $title"
        echo "$output"
        echo
        FAILED=1
    else
        local rc=$?
        if [[ $rc -ne 1 ]]; then
            echo "[门禁错误] 执行检查 '$title' 失败（退出码 $rc）" >&2
            exit "$rc"
        fi
    fi
}

# Gate 1: GPUI 色彩统一收口至 theme.rs，禁止在 views/components/workspace 中硬编码 rgb/rgba/hsla
check_absent \
    "src/gpui_app/ 除 theme.rs 外禁止硬编码 rgb()/rgba()/hsla()" \
    '\b(rgb|rgba|hsla)\s*\(' \
    src/gpui_app/ \
    --glob '!theme.rs'

# Gate 2: GPUI views 层禁止直接越权调用宿主 API、子进程或未封装的 daemon RPC
check_absent \
    "src/gpui_app/views/ 禁止出现 host::file_manager / resolve_download_dir / Command::new / .call(" \
    'host::file_manager|resolve_download_dir|Command::new|\.call\(' \
    src/gpui_app/views/

check_absent \
    "GPUI 只能通过 Application API 访问业务、运行时和通信能力" \
    -U '\b(crate|super)\s*::\s*(runtime|services|bluetooth|platform|transport|continuity|service_api)\b|use\s+(crate|super)\s*::\s*\{[^;]*\b(runtime|services|bluetooth|platform|transport|continuity|service_api)\s*(::|[},])|\buse\s+(runtime|services|continuity|bluetooth|platform|transport|service_api)\b|\binterconnect_(core|driver_linux|driver_windows|driver_macos)\b|\bRuntime\s*::\s*open\b' \
    src/gpui_app/ --glob '*.rs'

check_absent \
    "业务页面不得直接操作登录会话、云协议客户端和设备命令编号" \
    '\b(PassportLoginSession|MiCloudAccountClient|XiaomiLoginCredential|FIND_CMD_[A-Z_]+|login_blocking|verify_code_blocking|send_code_blocking|QrLogin|QrSession|QrPollMode|QrPollOutcome|create_qr_session|poll_qr(_until_done)?)\b' \
    src/gpui_app/ --glob '*.rs'

check_absent \
    "运行时必须发布明确的业务变更" \
    '\b(notify_ui_changed|subscribe_ui_changes|ui_change_sender)\b' src/runtime/ --glob '*.rs'

check_absent \
    "Runtime 不得反向依赖应用 API，事件契约由双方共享" \
    '\bapplication_api\b' src/runtime/ --glob '*.rs'

check_absent \
    "共享事件契约不得依赖 Runtime、应用 API 或界面" \
    '\b(runtime|application_api|gpui_app|gpui)\b' src/application_events.rs

check_absent \
    "应用 API 和业务服务不得依赖 GPUI 或窗口组件" \
    -U '\b(gpui|gpui_app|gpui_platform)\s*::|\buse\s+(gpui|gpui_platform)\b|use\s+crate\s*::\s*\{[^;]*\bgpui_app\b|crate\s*::\s*gpui_app\b' \
    src/application_api/ src/services/ --glob '*.rs'

check_absent \
    "SDK 及驱动不得引用桌面应用 API" \
    '\bapplication_api\b|\bxiaomi_interconnect\s*::|\buse\s+xiaomi_interconnect\b' \
    "$CORE_SRC" "$LINUX_DRIVER_SRC" "$WINDOWS_DRIVER_SRC" "$MACOS_DRIVER_SRC" --glob '*.rs'

check_absent \
    "工作台的常规更新只能读取对应业务，不允许恢复全量轮询或旧版客户端" \
    '\b(DaemonClient|notify_ui_changed|subscribe_ui_changes|ui_full_snapshot_typed)\b|\.fetch_snapshot\(' \
    src/gpui_app/ src/application_api/ --glob '*.rs' --glob '!test_support.rs'

check_absent \
    "业务服务不得依赖应用 Runtime" \
    -U 'crate\s*::\s*runtime\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\bruntime\b' src/services/

check_absent \
    "Runtime 装配层不得反向依赖 GPUI" \
    -U 'crate\s*::\s*gpui_app\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\bgpui_app\b' src/runtime/

check_absent \
    "Continuity 通用协议层不得依赖 Runtime、业务服务或 GPUI" \
    -U 'crate\s*::\s*(runtime|services|gpui_app)\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\b(runtime|services|gpui_app)\b' src/continuity/

check_absent \
    "SDK Core 禁止应用层、配置、凭据及原生驱动依赖" \
    -U 'crate\s*::\s*(host|runtime|services|gpui_app|platform|bluetooth|paths)\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\b(host|runtime|services|gpui_app|platform|bluetooth|paths)\b|\b(AppConfig|CredentialVault|StoredCredential|DEFAULT_MAX_HISTORY)\b|interconnect_driver_(linux|windows|macos)::|bluer::|windows::Devices::(Bluetooth|WiFiDirect)|objc2::|gpui::|wgpu::|arboard::' \
    "$CORE_SRC" --glob '*.rs'

check_absent \
    "过渡 Continuity 层不允许重新读取桌面配置或凭据" \
    '\b(AppConfig|CredentialVault|StoredCredential|DEFAULT_MAX_HISTORY)\b' \
    src/continuity/ --glob '*.rs'

check_absent \
    "已收口的专用会话端口不得回到过渡协议层" \
    '\b(MirrorSessionPort|RemoteSessionPort|NotificationSessionPort|NotificationRoute|RemoteFileRouteOrchestrator|RemoteFileRouteAction|mishare_reply|ringfind_payload|notification_rpc_opened)\b' \
    src/continuity/ --glob '*.rs'

check_absent \
    "业务服务禁止依赖具体互联平台驱动" \
    'interconnect_driver_(linux|windows|macos)::|bluer::|windows::Devices::(Bluetooth|WiFiDirect)|crate::platform::wifi_p2p' \
    src/services/ --glob '*.rs'

check_absent \
    "驱动不得反向访问主应用或业务" \
    -U 'crate\s*::\s*(runtime|services|gpui_app|host)\s*(::|[;,{])|xiaomi_interconnect::|use\s+crate\s*::\s*\{[^;]*\b(runtime|services|gpui_app|host)\b' \
    "$LINUX_DRIVER_SRC" "$WINDOWS_DRIVER_SRC" "$MACOS_DRIVER_SRC" --glob '*.rs'

check_absent \
    "禁止恢复已迁出的进程级身份、P2P、GATT 业务调度状态或全局事件总线" \
    '\b(PENDING_DEVICE_TYPE_EVICT_COUNT|request_device_type_cache_evict|has_pending_device_type_cache_evict|take_pending_device_type_cache_evict|GATT_SESSION_LOCKS|CLIPBOARD_PRIORITY|HIGH_PRIORITY_GATT_PENDING|PENDING_P2P_CHANNEL_SERVERS|FAILED_P2P_CHANNEL_SERVERS|LAST_LAN_PEER_MS|PLUGIN_HOST|SERVICE_EVENT_SINK|SERVICE_COMMAND_BUS|CANCELLED_MISHARE_TRANSFERS|TRANSFER_POLICY|FORCED_INFO_SYNC)\b' \
    src/ "$CORE_SRC" "$LINUX_DRIVER_SRC" "$WINDOWS_DRIVER_SRC" "$MACOS_DRIVER_SRC" --glob '*.rs'

check_absent \
    "宿主基础设施不得依赖应用 Runtime" \
    -U 'crate\s*::\s*(runtime|services|continuity|bluetooth|gpui_app|platform)\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\b(runtime|services|continuity|bluetooth|gpui_app|platform)\b' src/host/

check_absent \
    "平台层不得依赖上层协议、业务、Runtime 或 UI" \
    -U 'crate\s*::\s*(continuity|services|runtime|gpui_app)\s*(::|[;,{])|use\s+crate\s*::\s*\{[^;]*\b(continuity|services|runtime|gpui_app)\b' src/platform/

check_absent \
    "地图组件不直接访问运行时异步执行器或默认目录" \
    'runtime::async_rt|default_data_directory' \
    src/gpui_app/components/tile_map/

check_absent \
    "GPUI 模型转换不得探测默认目录、下载设备图片或猜测用户文件路径" \
    'default_data_directory|resolve_or_fetch_device_model|lookup_cached_device_model|resolve_download_dir|var_os\("HOME"\)' \
    src/application_api/models.rs src/application_api/models/

# 所有者标记与端点缓存必须由同一个事务模块管理。
check_absent \
    "account-cache-owner 只能出现在 endpoint_cache.rs" \
    'account-cache-owner' src/ "$CORE_SRC" --glob '!**/discovery/endpoint_cache.rs'

check_absent \
    "仅运行时启动入口可初始化 AppConfig；其他读取不得写盘" \
    'AppConfig::load_or_default\(' src/ \
    --glob '!**/runtime/mod.rs' --glob '!**/host/config.rs'

check_absent \
    "业务缓存必须使用所属运行时的数据目录" \
    'default_data_directory\(' \
    src/services/ src/continuity/session/ \
    src/application_api/ src/continuity/transport/ src/gpui_app/theme.rs

check_absent \
    "身份和密钥持久化必须使用公共原子文件写入" \
    'std::fs::(write|rename)\(' \
    "$CORE_SRC/identity/cert_enrol.rs" "$CORE_SRC/identity/profile.rs" \
    "$CORE_SRC/auth/adv_key_store.rs" "$CORE_SRC/auth/d2d_store.rs" \
    "$CORE_SRC/auth/peer_store.rs"

check_absent \
    "投屏动态库不得先构造非空函数指针再检查符号" \
    'transmute\(libc::dlsym|as \*const \(\)\)\.is_null\(' \
    src/services/mirror/

check_absent \
    "libav 解码和 X11 投屏窗口使用可空类型的动态符号查询" \
    'libc::dlsym\(' \
    src/services/mirror/media/decoder/libav.rs src/services/mirror/audio_sink/avcodec.rs src/services/mirror/wgpu_window/linux.rs

check_absent \
    "libav 动态解码禁止硬编码跨 FFmpeg 主版本漂移的 HEVC AVCodecID" \
    'VideoCodec::Hevc\s*=>\s*17[23]\b|AV_CODEC_ID_HEVC' \
    src/services/mirror/media/decoder/libav.rs

if ! rg -q 'avcodec_find_decoder_by_name' src/services/mirror/media/decoder/libav.rs; then
    echo "[门禁失败] libav.rs 必须通过 avcodec_find_decoder_by_name 查找 HEVC 解码器以兼容 FFmpeg 4–9"
    echo "src/services/mirror/media/decoder/libav.rs"
    echo
    FAILED=1
fi

check_absent \
    "Linux uptime 只由 SDK 公共时间模块读取" \
    '/proc/uptime' src/ "$CORE_SRC" --glob '!**/util/clock.rs'

check_absent \
    "BLE 平台角色只能通过统一角色管理器启动" \
    'BleScanner::start\(|BleAdvertiser::start\(|GattServer::start\(' \
    src/

check_absent \
    "BLE 业务与 Runtime 不直接持有平台适配器句柄" \
    'Arc<([^>]*::)?Adapter>|\bble_adapter\(\)|\bhas_ble_adapter\(' \
    src/runtime/ src/services/

check_absent \
    "BLE 剪贴板同步不得驱逐手机上的整机记录，下线通知由 SDK 在停止时发送" \
    '\bbuild_device_offline_notify\b|\.claim_eviction\s*\(' \
    src/runtime/sync/ble_inbound/ src/services/clipboard/ --glob '*.rs'

# Gate 3: 持久化端点/密钥与默认数据目录单源约束
check_absent \
    "源码禁止硬编码 /private/tmp/ 或遗留调试日志 wlan-debug.log" \
    '/private/tmp/|wlan-debug\.log' \
    src/ interconnect-sdk/crates/ --glob '*.rs'

check_absent \
    "ble-wlan-endpoints.json 只能出现在 endpoint_cache.rs" \
    'ble-wlan-endpoints\.json' \
    src/ "$CORE_SRC" \
    --glob '!**/discovery/endpoint_cache.rs'

check_absent \
    "d2d-keys.json 只能出现在 d2d_store.rs 与 identity/bootstrap.rs" \
    'd2d-keys\.json' \
    src/ "$CORE_SRC" \
    --glob '!**/auth/d2d_store.rs' \
    --glob '!**/identity/bootstrap.rs'

check_absent \
    "adv-keys.json 只能出现在 adv_key_store.rs 与 identity/bootstrap.rs" \
    'adv-keys\.json' \
    src/ "$CORE_SRC" \
    --glob '!**/auth/adv_key_store.rs' \
    --glob '!**/identity/bootstrap.rs'

check_absent \
    "兼容会话层禁止硬编码 \$HOME/.local/share 或 .local/share/clipboard-sync" \
    '\$HOME/\.local/share|\.local/share/clipboard-sync' \
    src/continuity/session/

# Gate 4: 协议与共享 UI 原语不变量
check_absent \
    "outbound_kcp.rs 禁止硬编码 logi_conn_id = 300/301" \
    'logi_conn_id.*=\s*30[01]\b' \
    src/services/file_transfer/engine/outbound_kcp.rs

check_absent \
    "src/gpui_app/views/ 禁止绕过 ui_switch 直接绘制 switch_track" \
    'switch_track' \
    src/gpui_app/views/

check_absent \
    "mipush_cloud.rs 禁止保留重复的 MICLOUD_AES_IV 或 aes128_cbc_ 实现" \
    'MICLOUD_AES_IV|aes128_cbc_' \
    src/services/notify_trans/mipush_cloud.rs

check_absent \
    "mipush_cloud 必须复用 Runtime 注入的内存凭据，禁止直接打开数据库或访问系统钥匙串" \
    'credential_vault|system_vault|system_secret_store|Database::open' \
    src/services/notify_trans/mipush_cloud.rs src/services/notify_trans/mipush_cloud/

# 传输协议不得反向进入平台接入层。
check_absent \
    "Wi-Fi P2P 平台层禁止依赖 NetBus、KCP 或 Channel RPC" \
    'continuity::|XiaomiKcpSession|ChannelRpc(Server|Client)|LogiConn' \
    "$LINUX_DRIVER_SRC/wifi_p2p/" "$WINDOWS_DRIVER_SRC/wifi_p2p/" "$MACOS_DRIVER_SRC/wifi_p2p/"

check_absent \
    "BLE 业务客户端禁止重复构造物理同步请求或访问平台原生 GATT 句柄" \
    'PhysConnSyncDeviceInfoRequestFrame\s*\{|on_physical_sync_(timeout|response)\(|backend::Link|bluer::gatt|windows::Devices::Bluetooth' \
    src/services/ \
    --glob 'ble_gatt.rs'

check_absent \
    "不得恢复集中会话装配或缓存已失败的 P2P 通道" \
    '\b(SessionBindings|session_bindings|P2pHandoffStore|remember_failed_p2p_channel_server|take_failed_p2p_channel_server)\b' \
    src/ "$CORE_SRC" --glob '*.rs'

check_absent \
    "应用层不得重新实现 SDK 持有的 P2P 入组或 KCP 控制连接" \
    'XiaomiKcp(Session|Listener)::(connect|bind|bind_and_connect)\(|\b(connect_control_session|connect_to_phone_p2p_group)\(' \
    src/ --glob '*.rs'

check_absent \
    "SDK 底层 P2P 介质不得反向依赖会话、服务注册或业务通道" \
    '\b(session|service_contract|channel_rpc)::' "$CORE_SRC/transport/p2p/" --glob '*.rs'

check_absent \
    "业务不可为 SDK GattClient 增加业务 inherent impl" \
    'impl\s+GattClient\b' src/services/

check_absent \
    "投屏媒体解码层不得依赖窗口、渲染或运行时协议控制" \
    'wgpu::|raw_window_handle::|wgpu_window::|runtime::plugins' \
    src/services/mirror/media/

check_absent \
    "投屏窗口仅允许 session_control.rs 直接访问运行时协议会话" \
    'runtime::plugins|runtime::process_runtime|MirrorCastMessage|ProtoFinger|ProtoCommand' \
    src/services/mirror/wgpu_window/ \
    --glob '!session_control.rs'

check_absent \
    "桌面 Runtime 不得重新启用旧 WLAN 监听或兼容会话装配" \
    'manage_wlan\s*=\s*false|inbound::run_service\(|restart_transport_sessions\(|register_authenticated_peer\(|send_file_via_continuity_kcp\(|connect_mirror_control_and_data\(' \
    src/runtime/ --glob '*.rs'

check_absent \
    "应用层不得再次启动 SDK 独占的 BLE 平台角色" \
    '\.start_(scanner|advertiser|peripheral)\(|\bBleRoles::(observe|advertise|peripheral)\(' \
    src/runtime/ src/services/ --glob '*.rs'

check_absent \
    "剪贴板出站不得读取磁盘广播密钥或依赖专用 P2P 装配" \
    'read_local_key|AdvKeyStore|SessionBindings|\bbindings\.p2p\b' \
    src/runtime/clipboard_publication.rs src/runtime/sync/clipboard_sync.rs

check_absent \
    "桌面 Runtime 由启动入口显式注入，禁止恢复进程级 Runtime 查找" \
    '\b(PROCESS_RUNTIME|process_runtime|set_process_runtime|report_to_owner)\b' \
    src/ --glob '*.rs'

check_absent \
    "平台驱动只能依赖 driver_api，不解析 SDK 业务广播或硬编码 Core 特征组" \
    '\bsdk\s*::|\b(XIAOMI_BLE_SERVICE_UUID|XIAOMI_MANUFACTURER_ID|GATT_CHAR_FCC0_WRITE_UUID|GATT_CHAR_FCC0_NOTIFY_UUID)\b' \
    "$LINUX_DRIVER_SRC" "$WINDOWS_DRIVER_SRC" "$MACOS_DRIVER_SRC" --glob '*.rs'

check_absent \
    "底层领域、宿主及业务契约不得反向依赖 SDK 门面" \
    '\bsdk\s*::' "$CORE_SRC/domain/" "$CORE_SRC/host_api.rs" "$CORE_SRC/service_contract/" "$CORE_SRC/driver_api/" --glob '*.rs'

check_absent \
    "驱动契约不得反向依赖 BLE 业务协议或暴露专有线路常量" \
    '\b(ble_proto|ble_constants)\s*::|\bmod\s+ble_constants\b' "$CORE_SRC/driver_api/" --glob '*.rs'

check_absent \
    "错误门面不得反向依赖有状态会话、事件或传输实现" \
    '\b(session|netbus|channel_rpc|ble_proto|events)\s*::' "$CORE_SRC/errors.rs"

check_absent \
    "认证层不得反向引入线路编码模块" \
    '\bwire\s*::' "$CORE_SRC/auth/" --glob '*.rs'

check_absent \
    "NetBus 邮箱与路由原语不得反向依赖高层会话、RPC 或 Topic 注册表" \
    '\b(channel_rpc|message_center|session)\s*::' "$CORE_SRC/netbus/" --glob '*.rs'

check_absent \
    "线路编码与 Topic 注册表不得反向依赖 NetBus 会话实现" \
    '\bnetbus\s*::' "$CORE_SRC/wire/" "$CORE_SRC/message_center/" --glob '*.rs'

check_absent \
    "Linux BLE 公共工作器必须通过中立后端契约访问平台绑定" \
    '\bas\s+native\b|\bbackend::native\b' "$LINUX_DRIVER_SRC/ble/" --glob '*.rs'

check_absent \
    "GPUI 页面必须使用共享搜索组件" \
    'icons/search\.svg' src/gpui_app/views/

check_absent \
    "GPUI 常用字号与圆角必须使用设计 Token" \
    '\.text_size\(px\((11\.?0?|11\.5|12\.?0?|12\.5|13\.?0?|13\.5|14\.?0?|14\.5|15\.?0?)\)\)|\.rounded\(px\((4|6|7|8|10|12|14|16)\.0\)\)' src/gpui_app/

check_absent \
    "GPUI 字体探测与文本渲染模式配置必须统一收口至 text_setup.rs" \
    '\b(all_font_names|set_text_rendering_mode)\s*\(' \
    src/gpui_app/ --glob '*.rs' --glob '!text_setup.rs'

check_absent \
    "设置中心界面文案禁止使用中点符号「·」拼接字段" \
    '·' src/gpui_app/views/control_center/ --glob '*.rs'

check_absent \
    "GPUI 强类型业务命令不得绕回 JSON 控制面" \
    '\bfn\s+call\s*\(|\b(self|client)\.call\s*\(|serde_json::(Value|json)' \
    src/application_api/ --glob '*.rs' --glob '!models.rs' --glob '!**/models/**' \
    --glob '!profile_cache.rs' --glob '!compat.rs' --glob '!test_support.rs'

check_absent \
    "前端与强类型客户端不得经过 JSON 分发器调用业务" \
    '\bdispatch_(daemon_(value|request)|service_api)(_typed)?\b' \
    src/gpui_app/ src/application_api/ --glob '!compat.rs' --glob '!test_support.rs'

check_absent \
    "应用层 BLE 路由必须统一使用 BleEndpoint 单一数据源，禁止重新引入旧地址缓存表与入口" \
    '\b(ble_device_addresses|admitted_ble_route_address|admitted_ble_addresses)\b' \
    src/ --glob '*.rs'

check_absent \
    "应用层与 BLE 业务会话禁止绕过 BleEndpoint 直接按六字节地址调用 acquire/connect/is_connected" \
    '\b(adapter|manager)\.(acquire|connect|is_connected)\(' \
    src/ "$CORE_SRC/session/ble_business.rs" --glob '*.rs'

check_absent \
    "后台守护进程与 IPC 层禁止引用 GPUI 或 wgpu 图形栈" \
    '\b(gpui|gpui_app|gpui_platform|wgpu)\b' \
    src/daemon/ src/ipc/ --glob '*.rs'

check_absent \
    "GPUI 与应用接口层禁止直接解析 device_type 原始字符串，须经 DeviceKind/DeviceCapabilities 单源访问" \
    '\.device_type\.(to_ascii_lowercase|to_lowercase|contains|starts_with|ends_with)\b' \
    src/gpui_app/ src/application_api/ --glob '*.rs'

check_absent \
    "禁止重新引入把能力位混入 TrustedDeviceInfoFrame.medium_types 或 online_codes 的旧辅助方法" \
    '\b(advertised_medium_types|advertised_online_media)\b' \
    src/ "$CORE_SRC" --glob '*.rs'

check_absent \
    "除 wire/sync_frame.rs 显式编码下线驱逐帧外，禁止直接篡改 TrustedDeviceInfoFrame.medium_types" \
    '\.medium_types\s*(\|=|=[^=])' \
    src/ "$CORE_SRC" --glob '*.rs' --glob '!**/wire/sync_frame.rs'

check_absent \
    "macOS 后台守护进程与投屏子进程禁止使用 Regular 激活策略，GPUI 禁止手写 raw setActivationPolicy: 0" \
    'NSApplicationActivationPolicy::Regular|setActivationPolicy:\s*0' \
    src/daemon/ src/services/mirror/wgpu_window/ src/gpui_app/ --glob '*.rs'

if ! rg -qU '<key>LSUIElement</key>\s*<true/>' scripts/package_release_macos.sh; then
    echo "[门禁失败] macOS 应用包 Info.plist 必须启用 LSUIElement=true，避免后台进程与 --ui 并存产生重复 Dock 图标"
    echo "scripts/package_release_macos.sh"
    echo
    FAILED=1
fi

if [[ ! -f "assets/macos/AppIcon.icon/icon.json" ]]; then
    echo "[门禁失败] 缺少 macOS Liquid Glass 矢量图标包清单 assets/macos/AppIcon.icon/icon.json"
    echo "assets/macos/AppIcon.icon/icon.json"
    echo
    FAILED=1
fi

if ! rg -q 'CFBundleIconName' scripts/package_release_macos.sh \
    || ! rg -q 'actool' scripts/package_release_macos.sh; then
    echo "[门禁失败] macOS 打包脚本必须通过 actool 编译 Assets.car 并写入 CFBundleIconName，避免新版 macOS 图标退回兼容灰框"
    echo "scripts/package_release_macos.sh"
    echo
    FAILED=1
fi

for f in \
    "assets/macos/FinderSync/FinderSync.swift" \
    "assets/macos/FinderSync/Info.plist.in" \
    "assets/macos/FinderSync/FinderSync.entitlements"; do
    if [[ ! -f "$f" ]]; then
        echo "[门禁失败] 缺少 macOS 访达右键扩展源文件 $f"
        echo "$f"
        echo
        FAILED=1
    fi
done

if ! rg -qU '<key>CFBundleURLSchemes</key>\s*<array>\s*<string>xiaomi-interconnect</string>' scripts/package_release_macos.sh \
    || ! rg -q -- '--entitlements' scripts/package_release_macos.sh; then
    echo "[门禁失败] macOS 打包脚本必须注册 xiaomi-interconnect URL Scheme 并携带 --entitlements 签名 FinderSync 扩展"
    echo "scripts/package_release_macos.sh"
    echo
    FAILED=1
fi

check_absent \
    "macOS 打包与开发安装脚本禁止使用 codesign --force --deep，避免剥离 FinderSync 扩展的沙盒 entitlements" \
    'codesign\s+--force\s+--deep' \
    scripts/package_release_macos.sh scripts/dev_install_macos.sh

# Windows 投屏窗口 WM_PAINT 与首帧/重建补绘防回退门禁
if ! rg -q 'WM_PAINT' src/services/mirror/wgpu_window/windows.rs \
    || ! rg -q '\b(ValidateRect|BeginPaint)\b' src/services/mirror/wgpu_window/windows.rs; then
    echo "[门禁失败] Windows 投屏窗口必须处理 WM_PAINT 并校验更新区域（ValidateRect/BeginPaint）"
    echo "src/services/mirror/wgpu_window/windows.rs"
    echo
    FAILED=1
fi

WIN_RENDER_CALLS="$(rg '\.render_frame\(\)' src/services/mirror/wgpu_window/windows.rs | rg -v '^\s*//' | wc -l | tr -d ' ')" || WIN_RENDER_CALLS=0
if [[ "${WIN_RENDER_CALLS}" != "1" ]] || ! rg -q 'present_with' src/services/mirror/wgpu_window/windows.rs; then
    echo "[门禁失败] Windows 投屏窗口必须通过单一呈现入口（present_with）检查 RenderOutcome，禁止散落裸调用 render_frame()"
    echo "src/services/mirror/wgpu_window/windows.rs (render_frame 调用数=${WIN_RENDER_CALLS:-0})"
    echo
    FAILED=1
fi

# Windows 应用图标防回退门禁：防止 build-dependencies 或 build.rs 误按宿主机 cfg 跳过交叉编译资源嵌入。
if [[ ! -f "assets/images/app_icon.ico" ]]; then
    echo "[门禁失败] 缺少 Windows 应用图标资源 assets/images/app_icon.ico"
    echo "assets/images/app_icon.ico"
    echo
    FAILED=1
fi

check_absent \
    "Cargo.toml 禁止将 winresource 放在 target.'cfg(target_os = \"windows\")'.build-dependencies（Cargo 按宿主机求值，交叉编译会跳过嵌入图标）" \
    '^\s*\[target\.\x27cfg\(target_os\s*=\s*"windows"\)\x27\.build-dependencies\]' \
    Cargo.toml

if ! rg -q '^winresource\s*=' Cargo.toml; then
    echo "[门禁失败] Cargo.toml 必须在无条件 [build-dependencies] 中声明 winresource"
    echo "Cargo.toml"
    echo
    FAILED=1
fi

check_absent \
    "build.rs 禁止使用宿主机 #[cfg(target_os = \"windows\")] 判断目标平台，必须读取 CARGO_CFG_TARGET_OS" \
    '^\s*#\[cfg\(.*target_os\s*=\s*"windows"' \
    build.rs

if ! rg -q 'CARGO_CFG_TARGET_OS' build.rs || ! rg -q 'assets/images/app_icon\.ico' build.rs; then
    echo "[门禁失败] build.rs 必须基于 CARGO_CFG_TARGET_OS 为 Windows 目标嵌入 assets/images/app_icon.ico"
    echo "build.rs"
    echo
    FAILED=1
fi

if ! rg -q 'check_pe_icon\.py' scripts/package_release_win.sh; then
    echo "[门禁失败] scripts/package_release_win.sh 必须调用 scripts/check_pe_icon.py 校验产物 PE 图标资源"
    echo "scripts/package_release_win.sh"
    echo
    FAILED=1
fi

if ! python3 scripts/check_pe_icon.py --self-test >/dev/null; then
    echo "[门禁失败] scripts/check_pe_icon.py --self-test 自检失败"
    echo "scripts/check_pe_icon.py"
    echo
    FAILED=1
fi

# Windows 投屏无边框透明自绘壳防回退门禁
check_absent \
    "Windows 投屏窗口禁止恢复系统原生标题栏样式 WS_OVERLAPPEDWINDOW / WS_CAPTION" \
    '\b(WS_OVERLAPPEDWINDOW|WS_CAPTION)\b' \
    src/services/mirror/wgpu_window/windows.rs \
    src/services/mirror/wgpu_window/windows/frame.rs

if ! rg -q 'WM_NCCALCSIZE' src/services/mirror/wgpu_window/windows.rs \
    || ! rg -q 'WM_NCHITTEST' src/services/mirror/wgpu_window/windows.rs; then
    echo "[门禁失败] Windows 投屏窗口必须处理 WM_NCCALCSIZE 与 WM_NCHITTEST 以消除原生外框并支持八向缩放"
    echo "src/services/mirror/wgpu_window/windows.rs"
    echo
    FAILED=1
fi

if ! rg -q 'WS_EX_NOREDIRECTIONBITMAP' src/services/mirror/wgpu_window/windows/frame.rs \
    || ! rg -q 'DwmSetWindowAttribute' src/services/mirror/wgpu_window/windows/frame.rs; then
    echo "[门禁失败] Windows 投屏窗口必须启用 WS_EX_NOREDIRECTIONBITMAP 并通过 DwmSetWindowAttribute 关闭 DWM 外框与系统圆角"
    echo "src/services/mirror/wgpu_window/windows/frame.rs"
    echo
    FAILED=1
fi

if ! rg -q 'DxgiFromVisual' src/services/mirror/wgpu_window/renderer.rs; then
    echo "[门禁失败] Windows 投屏渲染器必须配置 DxgiFromVisual（DirectComposition）以支持每像素透明合成"
    echo "src/services/mirror/wgpu_window/renderer.rs"
    echo
    FAILED=1
fi

# Windows D3D11 预编译着色器防回退门禁（强制要求微软原生 fxc.exe 产物，永久禁止 Wine vkd3d-shader 回流）
if ! python3 scripts/check_d3d11_shaders.py --self-test >/dev/null; then
    echo "[门禁失败] scripts/check_d3d11_shaders.py --self-test 自检失败"
    echo "scripts/check_d3d11_shaders.py"
    echo
    FAILED=1
fi

if ! python3 scripts/check_d3d11_shaders.py --require-microsoft-fxc; then
    FAILED=1
fi

# 界面偏好（ui_prefs.json）与 Windows DirectComposition 兼容开关单源防回退门禁
check_absent \
    "ui_prefs.json 必须统一收口至 src/host/ui_prefs.rs，禁止在其他模块直接拼接或读写" \
    'ui_prefs\.json' \
    src/ --glob '*.rs' --glob '!**/host/ui_prefs.rs'

check_absent \
    "GPUI_DISABLE_DIRECT_COMPOSITION 环境变量读写必须统一收口至 src/host/ui_prefs.rs" \
    'GPUI_DISABLE_DIRECT_COMPOSITION' \
    src/ --glob '*.rs' --glob '!**/host/ui_prefs.rs'

# 单网卡并发直连防回退门禁（docs/single_nic_concurrent_direct_plan.md §13.2）
check_absent \
    "业务服务层禁止绕过 P2pPolicy/HostAdapter 直接读取切网偏好静态截断 WlanChannelProfile" \
    '\b(permits_p2p|permits_p2p_for_path|prevent_wifi_switch|allow_cross_network|WifiDirectMode)\b' \
    src/services/ --glob '*.rs'

check_absent \
    "SDK Core 禁止直接落盘无线网卡兼容性缓存，须经 HostAdapter 回调持久化" \
    'wifi_compatibility\.json' \
    "$CORE_SRC" --glob '*.rs'

if ! python3 - <<'PY'
import pathlib, re, sys

# 1. 禁止 wifi_self_test 生产代码回退绑定回环地址造假通过。
st_files = [
    pathlib.Path("src/runtime/wifi_self_test/mod.rs"),
    pathlib.Path("src/runtime/wifi_self_test/stage1_static.rs"),
    pathlib.Path("src/runtime/wifi_self_test/stage2_live_go.rs"),
]
prod_part = "\n".join(
    p.read_text(encoding="utf-8").split("#[cfg(test)]", 1)[0] for p in st_files
)
if re.search(r"LOCALHOST|127\.0\.0\.1", prod_part):
    print("[门禁失败] src/runtime/wifi_self_test/{mod,stage1_static,stage2_live_go}.rs 生产代码禁止回退绑定回环地址", file=sys.stderr)
    sys.exit(1)

# 2. 校验 strategy.rs 的出站/入站决策函数在生产代码中存在真实调用点，防止退化为死代码。
neg_text = pathlib.Path("interconnect-sdk/crates/interconnect-core/src/transport/p2p/negotiation.rs").read_text(encoding="utf-8")
neg_prod = neg_text.split("#[cfg(test)]", 1)[0]
if "select_outbound_paths(" not in neg_prod or "decide_inbound_protocol_strategy" not in neg_prod:
    print("[门禁失败] strategy.rs 决策函数必须在 P2pPolicy 生产路径中接入，禁止退化为仅测试代码", file=sys.stderr)
    sys.exit(1)

# 3. 禁止 session/p2p/handoff.rs 绕过服务级客户端入组校验直接调用裸 p2p_query_response(。
handoff_prod = pathlib.Path("interconnect-sdk/crates/interconnect-core/src/session/p2p/handoff.rs").read_text(encoding="utf-8").split("#[cfg(test)]", 1)[0]
if ".p2p_query_response(" in handoff_prod or "p2p_query_response_for_named_service(" not in handoff_prod:
    print("[门禁失败] session/p2p/handoff.rs 必须通过 p2p_query_response_for_named_service() 检查客户端入组权限", file=sys.stderr)
    sys.exit(1)

# 4. 禁止 transport/p2p/association.rs 冻结入组前基线布尔，必须使用分阶段实时网卡关联检查。
assoc_prod = pathlib.Path("interconnect-sdk/crates/interconnect-core/src/transport/p2p/association.rs").read_text(encoding="utf-8").split("#[cfg(test)]", 1)[0]
if "baseline_switches_wifi" in assoc_prod or "live_switches_primary_wifi_before_associate" not in assoc_prod or "live_switches_primary_wifi_after_associate" not in assoc_prod:
    print("[门禁失败] transport/p2p/association.rs 必须分阶段实时校验网卡关联状态，禁止静态冻结 baseline_switches_wifi", file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

check_absent \
    "GPUI 与应用接口层禁止手写散落的自检等级与路径字符串匹配，须经 WifiSelfTestGrade/ActiveDiagnosticPath 单源访问" \
    '"LocalGoVerified"|"lan_wlan"|"ble_gatt"|"wifi_p2p"' \
    src/gpui_app/ src/application_api/ --glob '*.rs' --glob '!layout_tests.rs' --glob '!diagnostics.rs'

# 内存与唤醒防回退门禁：
# 1. macOS BLE 驱动结构体必须经由自带 autoreleasepool 析构保护的 SendObj 持有 ObjC 对象；
# 2. src/runtime/ 禁止在无交互门控的 loop + sleep/interval 中周期调用 probe_ble_adapter / probe_adapter_info。
check_absent \
    "macOS BLE 驱动（除 objc_util.rs 外）禁止结构体字段直接持有裸 Retained<，须统一使用 SendObj" \
    -U 'struct\s+[A-Za-z0-9_]+[^{;]*\{[^}]*\bRetained\s*<|struct\s+[A-Za-z0-9_]+[^;{]*\([^)]*\bRetained\s*<' \
    "$MACOS_DRIVER_SRC/ble/" --glob '*.rs' --glob '!objc_util.rs'

check_absent \
    "src/runtime/ 除 driver_factory.rs 外禁止直接调用底层 probe_adapter_info" \
    '\bprobe_adapter_info\b' \
    src/runtime/ --glob '*.rs' --glob '!driver_factory.rs'

check_absent \
    "src/runtime/ 除 driver_factory.rs 与 ble_inbound/mod.rs 外禁止调用 probe_ble_adapter" \
    '\bprobe_ble_adapter\b' \
    src/runtime/ --glob '*.rs' --glob '!driver_factory.rs' --glob '!**/ble_inbound/mod.rs'

if ! python3 - <<'PY'
import pathlib, re, sys

path = pathlib.Path("src/runtime/sync/ble_inbound/mod.rs")
text = path.read_text(encoding="utf-8")
m = re.search(
    r"fn\s+spawn_adapter_info_refresher\b.*?(?=\n    (?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+|\Z)",
    text,
    re.S,
)
if not m:
    print("[门禁失败] 未找到 spawn_adapter_info_refresher 定义", file=sys.stderr)
    sys.exit(1)
body = m.group(0)
if "subscribe_ble_adapter_info" not in body:
    print("[门禁失败] macOS 适配器刷新器必须使用 subscribe_ble_adapter_info 事件流，禁止轮询重建", file=sys.stderr)
    sys.exit(1)
if "probe_ble_adapter" in body:
    has_loop_sleep = ("loop" in body) and ("sleep(" in body or "interval(" in body)
    has_interactive_gate = "subscribe_interactive_clients" in body and "wait_for(" in body
    if has_loop_sleep and not has_interactive_gate:
        print("[门禁失败] src/runtime/ 禁止在无交互门控的 loop + sleep/interval 中周期调用 probe_ble_adapter", file=sys.stderr)
        sys.exit(1)
PY
then
    FAILED=1
fi

# 多语言（i18n）单源与防漂移门禁
check_absent \
    "src/i18n/ 必须保持零上层依赖，禁止引用 gpui/runtime/services/application_api/daemon/ipc 等模块" \
    -U '\b(crate|super)\s*::\s*(gpui_app|runtime|services|application_api|continuity|bluetooth|platform|daemon|ipc)\b|\bgpui\s*::' \
    src/i18n/ --glob '*.rs'

check_absent \
    "除控制中心通用设置页外，src/gpui_app/views/ 禁止直接修改语言偏好" \
    '\bset_language_preference\s*\(' \
    src/gpui_app/views/ --glob '*.rs' --glob '!**/control_center/general.rs' --glob '!**/*_tests.rs' --glob '!**/tests.rs'

if ! python3 - <<'PY'
import pathlib, re, sys

CJK_RE = re.compile(r"[\u4e00-\u9fff]")
TR_CALL_RE = re.compile(r'\btr\s*\(\s*"')
TEXT_INPUT_ZH_RE = re.compile(r'TextInput::new\s*\(\s*cx\s*,\s*"[^"]*[\u4e00-\u9fff]')

scan_targets = [
    pathlib.Path("src/gpui_app"),
    pathlib.Path("src/daemon/tray.rs"),
    pathlib.Path("src/host/notify.rs"),
    pathlib.Path("src/host/notify"),
    pathlib.Path("src/host/windows_context_menu.rs"),
    pathlib.Path("src/application_api/error.rs"),
    pathlib.Path("src/application_api/settings.rs"),
]

files = []
for target in scan_targets:
    if target.is_file():
        files.append(target)
    elif target.is_dir():
        files.extend(sorted(target.rglob("*.rs")))

errors = []
for path in files:
    rel = path.as_posix()
    if rel.endswith("_tests.rs") or rel.endswith("/tests.rs") or rel.endswith("test_support.rs"):
        continue
    text = path.read_text(encoding="utf-8")
    # 仅检查生产代码部分（截断 #[cfg(test)] / #[cfg(all(test...))] 之后）
    split_match = re.search(r'^\s*#\[cfg\((?:all\()?\s*test\b', text, re.M)
    prod = text[: split_match.start()] if split_match else text

    # 1. 禁止 TextInput::new(cx, "<中文>")，必须改用 TextInput::new_localized
    for m in TEXT_INPUT_ZH_RE.finditer(prod):
        line = prod.count("\n", 0, m.start()) + 1
        errors.append(f"{rel}:{line}: TextInput 占位文案含中文，请使用 TextInput::new_localized")

    # 2. 业务代码通过文案键取值，禁止重新引入内联双语文案。
    for m in TR_CALL_RE.finditer(prod):
        line = prod.count("\n", 0, m.start()) + 1
        errors.append(f"{rel}:{line}: 请使用 tr!(分组::文案键)")

# TOML 解析及键和参数的一致性由 localnx 在构建时检查。这里沿用单行文案检查，兼容 Python 3.9。
english = pathlib.Path("src/i18n/locales/en-US.toml")
for number, line in enumerate(english.read_text(encoding="utf-8").splitlines(), 1):
    if line.lstrip().startswith("#"):
        continue
    if CJK_RE.search(line) or re.search(r'''=\s*(["'])\s*\1\s*(?:#.*)?$''', line):
        errors.append(f"{english}:{number}: 英文文案为空或包含中文")

if errors:
    print("[门禁失败] 多语言静态防漂移检查未通过：", file=sys.stderr)
    for err in errors[:30]:
        print("  " + err, file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

# Wave 2 架构防回退双静态门禁：
# 门禁 A：application_api 与 runtime/control_plane 单向边界
check_absent \
    "application_api 禁止反向依赖 control_plane" \
    '\bcontrol_plane\b' \
    src/application_api/ --glob '*.rs'

# 门禁 B：生产代码语义锁防回退（退役 sync_lock，禁止裸锁 unwrap 与毒化偷取 into_inner）
if ! python3 - <<'PY'
import pathlib, re, sys

MOD_TEST_RE = re.compile(
    r'^\s*#\[cfg\((?:all\()?\s*test\b[^\n]*\]\s*(?:\n\s*#\[[^\]]*\]\s*)*\n\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+',
    re.M,
)
SYNC_LOCK_RE = re.compile(r'\b(sync_lock|lock_or_recover|read_or_recover|write_or_recover)\b')
LOCK_UNWRAP_RE = re.compile(r'\.(lock|read|write)\(\)\s*\.unwrap\(')
POISON_STEAL_RE = re.compile(
    r'poisoned\.into_inner\(|unwrap_or_else\s*\([^)]*into_inner\(|Err\s*\([^)]*\)\s*=>[^;{}]*into_inner\('
)

DRIVER_PREFIXES = (
    "interconnect-sdk/crates/interconnect-driver-linux/",
    "interconnect-sdk/crates/interconnect-driver-windows/",
    "interconnect-sdk/crates/interconnect-driver-macos/",
)
LOCK_POLICY_FILE = "interconnect-sdk/crates/interconnect-core/src/util/lock_policy.rs"

errors = []
for root in (pathlib.Path("src"), pathlib.Path("interconnect-sdk/crates")):
    if not root.exists():
        continue
    for path in sorted(root.rglob("*.rs")):
        rel = path.as_posix()
        if (
            rel.endswith("_tests.rs")
            or rel.endswith("/tests.rs")
            or rel.endswith("test_support.rs")
            or "/tests/" in rel
        ):
            continue
        text = path.read_text(encoding="utf-8")
        # 仅检查生产代码部分（截断 #[cfg(test)] / #[cfg(all(test...))] 测试模块之后）
        split_match = MOD_TEST_RE.search(text)
        prod = text[: split_match.start()] if split_match else text

        for m in SYNC_LOCK_RE.finditer(prod):
            line = prod.count("\n", 0, m.start()) + 1
            errors.append(f"{rel}:{line}: 生产代码禁止重新引入已退役的 {m.group(0)}")

        if rel == LOCK_POLICY_FILE or rel.startswith(DRIVER_PREFIXES):
            continue

        for m in LOCK_UNWRAP_RE.finditer(prod):
            line = prod.count("\n", 0, m.start()) + 1
            errors.append(f"{rel}:{line}: 生产代码禁止裸锁 {m.group(0)!r}，请改用 lock_policy 语义锁原语")

        for m in POISON_STEAL_RE.finditer(prod):
            line = prod.count("\n", 0, m.start()) + 1
            errors.append(f"{rel}:{line}: 生产代码禁止吞毒偷取锁值 ({m.group(0)!r})，请改用 lock_policy 语义锁原语")

if errors:
    print("[门禁失败] 生产代码语义锁防回退检查未通过：", file=sys.stderr)
    for err in errors[:50]:
        print("  " + err, file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

# Wave 3.3 FFI 硬门禁防回退校验：
# 1. 校验 6 个根文件均声明 #![deny(unsafe_op_in_unsafe_fn)] 与 #![deny(clippy::undocumented_unsafe_blocks)]；
# 2. 跨平台扫描全仓（含 macOS 宿主未编译的 linux/windows cfg 代码块）中每处 unsafe { 与 unsafe impl，
#    强制紧邻上方存在含中文说明的 // SAFETY: 不变量注释。
for ffi_root in \
    "$CORE_SRC/lib.rs" \
    "$LINUX_DRIVER_SRC/lib.rs" \
    "$WINDOWS_DRIVER_SRC/lib.rs" \
    "$MACOS_DRIVER_SRC/lib.rs" \
    "src/main.rs" \
    "src/services/mirror/mod.rs"; do
    if [[ ! -f "$ffi_root" ]]; then
        echo "[门禁失败] 缺少 FFI 硬门禁根文件: $ffi_root"
        echo "$ffi_root"
        echo
        FAILED=1
        continue
    fi
    if ! rg -q '^\s*#!\[deny\(unsafe_op_in_unsafe_fn\)\]' "$ffi_root" \
        || ! rg -q '^\s*#!\[deny\(clippy::undocumented_unsafe_blocks\)\]' "$ffi_root"; then
        echo "[门禁失败] $ffi_root 必须同时声明 #![deny(unsafe_op_in_unsafe_fn)] 与 #![deny(clippy::undocumented_unsafe_blocks)]"
        echo "$ffi_root"
        echo
        FAILED=1
    fi
done

if ! python3 - <<'PY'
import pathlib, re, sys

CJK_RE = re.compile(r"[\u4e00-\u9fff]")
UNSAFE_SITE_RE = re.compile(r"\bunsafe\s*(?:\{|impl\b)")


def strip_rust_comments_and_strings(src: str) -> str:
    """将 Rust 注释与字符串/字符字面量替换为空格，严格保留换行符以保持行号不变。"""
    out = []
    n = len(src)
    i = 0
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        # 行注释
        if ch == "/" and nxt == "/":
            out.append("  ")
            i += 2
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # 块注释（支持 Rust 嵌套块注释）
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                elif src[i] == "\n":
                    out.append("\n")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue
        # 原始字符串字面量: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_prefix = 0
        if ch == "r":
            raw_prefix = 1
        elif ch in ("b", "c") and nxt == "r":
            raw_prefix = 2
        if raw_prefix:
            j = i + raw_prefix
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                out.append(" " * (j - i + 1))
                i = j + 1
                closing = '"' + ("#" * hashes)
                while i < n:
                    if src.startswith(closing, i):
                        out.append(" " * len(closing))
                        i += len(closing)
                        break
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
                continue
        # 普通字符串 / 字节字符串 / C 字符串
        if ch == '"' or (ch in ("b", "c") and nxt == '"'):
            step = 2 if ch in ("b", "c") else 1
            out.append(" " * step)
            i += step
            while i < n:
                c = src[i]
                if c == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue
        # 字符 / 字节字符字面量（排除生命周期 'a）
        if ch == "'" or (ch == "b" and nxt == "'"):
            start_q = i + (1 if ch == "b" else 0)
            if start_q + 2 < n and src[start_q + 1] == "\\":
                end_q = start_q + 3
                while end_q < n and end_q <= start_q + 10 and src[end_q] != "'" and src[end_q] != "\n":
                    end_q += 1
                if end_q < n and src[end_q] == "'":
                    out.append(" " * (end_q - i + 1))
                    i = end_q + 1
                    continue
            elif start_q + 2 < n and src[start_q + 2] == "'" and src[start_q + 1] != "\n":
                out.append(" " * (start_q + 3 - i))
                i = start_q + 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def has_chinese_safety_comment_above(lines: list[str], target_idx: int) -> bool:
    """校验 target_idx（0-indexed）上方紧邻处是否存在含中文说明的 `// SAFETY:` 注释。"""
    j = target_idx - 1
    comment_block: list[str] = []
    skipped_expr_lines = 0
    in_attr_brackets = 0
    scanned = 0
    while j >= 0 and scanned < 20:
        scanned += 1
        s = lines[j].strip()
        if s.startswith("//"):
            comment_block.append(s)
            j -= 1
            continue
        if comment_block:
            # 已收集完一个紧邻注释块，检查其中是否包含带中文的 SAFETY: 说明
            ordered = list(reversed(comment_block))
            joined = "\n".join(ordered)
            idx = joined.find("SAFETY:")
            if idx != -1 and CJK_RE.search(joined[idx:]):
                return True
            comment_block.clear()
            # 若该注释块不含 SAFETY:，仅当上方紧邻属性时允许继续上溯
            if not s.startswith("#[") and in_attr_brackets == 0:
                return False
        if not s:
            return False
        if in_attr_brackets > 0 or s.startswith("#[") or s.endswith("]"):
            # 跳过单行或多行属性（如 #[cfg(...)] / #[allow(...)]）
            in_attr_brackets += s.count("]") - s.count("[")
            if in_attr_brackets < 0:
                in_attr_brackets = 0
            j -= 1
            continue
        if skipped_expr_lines < 2 and not s.endswith((";", "{", "}")):
            skipped_expr_lines += 1
            j -= 1
            continue
        return False

    if comment_block:
        ordered = list(reversed(comment_block))
        joined = "\n".join(ordered)
        idx = joined.find("SAFETY:")
        if idx != -1 and CJK_RE.search(joined[idx:]):
            return True
    return False


errors = []
for root in (pathlib.Path("src"), pathlib.Path("interconnect-sdk/crates")):
    if not root.exists():
        continue
    for path in sorted(root.rglob("*.rs")):
        rel = path.as_posix()
        text = path.read_text(encoding="utf-8")
        if "unsafe" not in text:
            continue
        stripped = strip_rust_comments_and_strings(text)
        lines = text.splitlines()
        for m in UNSAFE_SITE_RE.finditer(stripped):
            line_no = stripped.count("\n", 0, m.start()) + 1
            if not has_chinese_safety_comment_above(lines, line_no - 1):
                errors.append(
                    f"{rel}:{line_no}: `{m.group(0).strip()}` 紧邻上方缺少含中文说明的 `// SAFETY:` 不变量注释"
                )

if errors:
    print("[门禁失败] Wave 3.3 FFI 中文 `// SAFETY:` 静态门禁检查未通过：", file=sys.stderr)
    for err in errors[:50]:
        print("  " + err, file=sys.stderr)
    if len(errors) > 50:
        print(f"  ... 共 {len(errors)} 处未达标", file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

# Windows 零位置权限 Wi-Fi API 防回退门禁：
# 1. 剥离注释与字符串字面量后扫描 interconnect-driver-windows/src 全部 .rs 文件，
#    禁止在可执行代码中重新引入触发 Windows 位置权限审计的 WLAN/WinRT API；
# 2. 校验 interconnect-driver-windows/Cargo.toml 不引入 Devices_WiFi 或 Devices_Geolocation 特性。
if ! python3 - <<'PY'
import pathlib, re, sys

FORBIDDEN_WIN_LOCATION_RE = re.compile(
    r"\b("
    r"wlan_intf_opcode_current_connection|"
    r"WlanGetNetworkBssList|"
    r"WlanGetAvailableNetworkList|"
    r"WlanScan|"
    r"WLAN_NOTIFICATION_SOURCE_MSM|"
    r"GetLanIdentifiers|"
    r"Geolocator|"
    r"WiFiAdapter"
    r")\b"
)
FORBIDDEN_CARGO_FEATURE_RE = re.compile(
    r"(?<!\w)(Devices_WiFi|Devices_Geolocation)(?!\w)"
)


def strip_rust_comments_and_strings(src: str) -> str:
    """将 Rust 注释与字符串/字符字面量替换为空格，严格保留换行符以保持行号不变。"""
    out = []
    n = len(src)
    i = 0
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        # 行注释
        if ch == "/" and nxt == "/":
            out.append("  ")
            i += 2
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        # 块注释（支持 Rust 嵌套块注释）
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                elif src[i] == "\n":
                    out.append("\n")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue
        # 原始字符串字面量: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_prefix = 0
        if ch == "r":
            raw_prefix = 1
        elif ch in ("b", "c") and nxt == "r":
            raw_prefix = 2
        if raw_prefix:
            j = i + raw_prefix
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1
                j += 1
            if j < n and src[j] == '"':
                out.append(" " * (j - i + 1))
                i = j + 1
                closing = '"' + ("#" * hashes)
                while i < n:
                    if src.startswith(closing, i):
                        out.append(" " * len(closing))
                        i += len(closing)
                        break
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
                continue
        # 普通字符串 / 字节字符串 / C 字符串
        if ch == '"' or (ch in ("b", "c") and nxt == '"'):
            step = 2 if ch in ("b", "c") else 1
            out.append(" " * step)
            i += step
            while i < n:
                c = src[i]
                if c == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    i += 2
                elif c == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if c == "\n" else " ")
                    i += 1
            continue
        # 字符 / 字节字符字面量（排除生命周期 'a）
        if ch == "'" or (ch == "b" and nxt == "'"):
            start_q = i + (1 if ch == "b" else 0)
            if start_q + 2 < n and src[start_q + 1] == "\\":
                end_q = start_q + 3
                while end_q < n and end_q <= start_q + 10 and src[end_q] != "'" and src[end_q] != "\n":
                    end_q += 1
                if end_q < n and src[end_q] == "'":
                    out.append(" " * (end_q - i + 1))
                    i = end_q + 1
                    continue
            elif start_q + 2 < n and src[start_q + 2] == "'" and src[start_q + 1] != "\n":
                out.append(" " * (start_q + 3 - i))
                i = start_q + 3
                continue
        out.append(ch)
        i += 1
    return "".join(out)


errors = []
win_src = pathlib.Path("interconnect-sdk/crates/interconnect-driver-windows/src")
if not win_src.is_dir():
    errors.append(f"缺少目录: {win_src.as_posix()}")
else:
    for path in sorted(win_src.rglob("*.rs")):
        rel = path.as_posix()
        text = path.read_text(encoding="utf-8")
        stripped = strip_rust_comments_and_strings(text)
        for m in FORBIDDEN_WIN_LOCATION_RE.finditer(stripped):
            line_no = stripped.count("\n", 0, m.start()) + 1
            errors.append(
                f"{rel}:{line_no}: Windows 驱动禁止调用受位置权限门控的 API `{m.group(1)}`"
            )

win_cargo = pathlib.Path("interconnect-sdk/crates/interconnect-driver-windows/Cargo.toml")
if not win_cargo.is_file():
    errors.append(f"缺少文件: {win_cargo.as_posix()}")
else:
    for line_no, raw_line in enumerate(win_cargo.read_text(encoding="utf-8").splitlines(), 1):
        code_part = raw_line.split("#", 1)[0]
        for m in FORBIDDEN_CARGO_FEATURE_RE.finditer(code_part):
            errors.append(
                f"{win_cargo.as_posix()}:{line_no}: Windows 驱动 Cargo.toml 禁止启用 `{m.group(1)}` 特性"
            )

if errors:
    print("[门禁失败] Windows 零位置权限 Wi-Fi API 静态门禁检查未通过：", file=sys.stderr)
    for err in errors[:50]:
        print("  " + err, file=sys.stderr)
    if len(errors) > 50:
        print(f"  ... 共 {len(errors)} 处违规", file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

# Windows 远程文件单一原生 SMB2 数据面防回退门禁：
# 1. 禁止重新引入 SmbClientBackend、backend_smb2.rs、windows_smb.rs 或 windows/backend.rs 平行副本；
# 2. 禁止在 src/services/remote_file/windows/ 中重复定义 trait RemoteFsBackend / RemoteFsFile；
# 3. 校验 smb.rs 中 run_smbclient_cmd 与 list_via_smbclient 保持 #[cfg(not(windows))]，避免 Windows 回退命令行 smbclient。
if ! python3 - <<'PY'
import pathlib, re, sys

errors = []
for forbidden_file in (
    "src/services/remote_file/backend_smb2.rs",
    "src/services/remote_file/windows_smb.rs",
    "src/services/remote_file/windows/backend.rs",
):
    if pathlib.Path(forbidden_file).exists():
        errors.append(f"禁止重新引入平行 SMB 数据面文件: {forbidden_file}")

remote_root = pathlib.Path("src/services/remote_file")
for path in sorted(remote_root.rglob("*.rs")):
    rel = path.as_posix()
    text = path.read_text(encoding="utf-8")
    if "SmbClientBackend" in text:
        errors.append(f"{rel}: 禁止重新引入 SmbClientBackend，Windows 须统一走 smb2_windows::WindowsSmbBackend")
    if rel.startswith("src/services/remote_file/windows/"):
        if re.search(r'\btrait\s+RemoteFs(?:Backend|File)\b', text):
            errors.append(f"{rel}: 禁止在 windows 子模块重复定义 RemoteFsBackend/RemoteFsFile，须复用 backend.rs")

smb_rs = pathlib.Path("src/services/remote_file/smb.rs")
if smb_rs.is_file():
    smb_text = smb_rs.read_text(encoding="utf-8")
    for fn_name in ("run_smbclient_cmd", "list_via_smbclient"):
        pattern = rf'#\[cfg\(not\(windows\)\)\]\s*\n\s*pub\(super\)\s+fn\s+{fn_name}\b'
        if not re.search(pattern, smb_text):
            errors.append(f"src/services/remote_file/smb.rs: {fn_name} 必须保持 #[cfg(not(windows))] 隔离")

if errors:
    print("[门禁失败] Windows 远程文件单一 SMB2 数据面门禁未通过：", file=sys.stderr)
    for err in errors:
        print("  " + err, file=sys.stderr)
    sys.exit(1)
PY
then
    FAILED=1
fi

if ! python3 - <<'PY'
import pathlib, re, sys

lock_text = pathlib.Path("Cargo.lock").read_text(encoding="utf-8")
smb_crates = ("smb", "smb-dtyp", "smb-fscc", "smb-msg", "smb-rpc", "smb-transport")
versions = {}
for name in smb_crates:
    matches = re.findall(
        rf'\[\[package\]\]\s+name = "{re.escape(name)}"\s+version = "([^"]+)"',
        lock_text,
    )
    if len(matches) != 1:
        print(
            f"[门禁失败] Cargo.lock 中 `{name}` 期望恰好 1 个版本条目，实际找到 {len(matches)} 个: {matches}",
            file=sys.stderr,
        )
        sys.exit(1)
    versions[name] = matches[0]

expected = versions["smb"]
mismatched = {k: v for k, v in versions.items() if v != expected}
if mismatched:
    print(
        f"[门禁失败] Cargo.lock 中 smb 子 crate 版本与 smb ({expected}) 不一致: {mismatched}；"
        "上游 smb-rs 0.10.x 存在破坏性变更，必须通过 cargo update --precise 将全部 smb-* 子 crate 锁齐到同一版本",
        file=sys.stderr,
    )
    sys.exit(1)
PY
then
    FAILED=1
fi

# Windows 右键互传菜单与 SendTo 单一事实源防回退门禁
if [[ ! -f "src/host/windows_context_menu.rs" ]]; then
    echo "[门禁失败] 缺少 Windows 右键互传菜单宿主模块 src/host/windows_context_menu.rs"
    echo "src/host/windows_context_menu.rs"
    echo
    FAILED=1
fi

check_absent \
    "Windows 右键互传注册表键与 FOLDERID_SendTo 只能出现在 src/host/windows_context_menu.rs" \
    'XiaomiInterconnectMiShare|FOLDERID_SendTo' \
    src/ --glob '*.rs' --glob '!**/host/windows_context_menu.rs'

if ! rg -q -- '--mishare-send' src/main.rs \
    || ! rg -q 'windows_context_menu::sync_if_enabled' src/daemon/mod.rs; then
    echo "[门禁失败] src/main.rs 必须支持 --mishare-send 且 src/daemon/mod.rs 须在启动时调用 windows_context_menu::sync_if_enabled 自校正"
    echo "src/main.rs / src/daemon/mod.rs"
    echo
    FAILED=1
fi

if [[ "$FAILED" -ne 0 ]]; then
    echo "架构防回退门禁检查未通过。" >&2
    exit 1
fi

echo "所有架构防回退静态门禁检查已通过。"
