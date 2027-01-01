# Project Architecture

> **English** | [简体中文](architecture.zh-CN.md)

This document describes the architectural boundaries between the desktop application, background daemon, interconnect business services, and the standalone SDK workspace. For the contribution workflow, see [`CONTRIBUTING.md`](../CONTRIBUTING.md); for build and verification commands, see the [Build and Packaging Guide](build.md).

## Architecture Overview (Desktop App + Standalone Interconnect SDK Workspace)

The desktop application and the [Interconnect SDK](../interconnect-sdk/README.md) live in the same Git repository. The application lives under `src/` and consumes the standalone Cargo workspace under `interconnect-sdk/` via versioned path dependencies. [`scripts/check_arch.sh`](../scripts/check_arch.sh) and the SDK dependency checker enforce strict one-way dependencies.

1. **Multi-Role Single Binary, Daemon, and Frontend Layer (`src/main.rs`, `src/daemon/`, `src/ipc/`, `src/gpui_app/`)**:
   - `ProcessRole` dispatches 6 startup roles at the earliest stage of `main()`: `LaunchOrActivate` (default entry: activates an existing daemon or becomes the daemon and spawns `--ui`), `DaemonOnly` (`--daemon` / `--hidden` silent background daemon and native tray with zero GPUI/GPU dependencies), `Ui` (`--ui` standalone main UI child process), `MishareConfirm` (`--mishare-confirm` inbound receive confirmation dialog), `MirrorWindow` (`--mirror-window` dedicated screen mirroring render window), and `ConfigureFirewall` (`--configure-firewall` one-shot Windows Firewall inbound rule configuration).
   - The UI child process communicates over local IPC via the [Application API (Chinese)](modules/12_application_api.md) `AppClient` and subscribes to domain-scoped `Store`s. Closing the main window terminates the `--ui` process immediately to free all graphics memory while the daemon keeps connections and the tray running.
2. **Runtime Assembly and Control Plane (`src/runtime/`)**:
   - **Daemon-Owned Runtime**: The background daemon exclusively owns `Arc<Runtime>`, implementing the SDK's `HostAdapter`, `IdentityProvider`, `DriverFactory`, `ServiceRegistration` (including PC/Pad and standalone MacBook identity switching via `device_profile`), auto-update scheduling (`updater.rs`), and `control_plane/` for lifecycle management and global snapshot aggregation.
3. **Interconnect Business Services Layer (`src/services/`)**:
   - Clipboard, MiShare, screen mirroring, remote files, ring-to-find, and notification relay each maintain their own protocol adapters and plug into the SDK via `ServiceRegistry`, `TopicRegistry`, and RPC or stream channels. Services that handle BLE GATT messages implement adapters in their own `ble_gatt.rs`.
   - `services/mirror/` manages media decoding, audio output, and the standalone wgpu rendering window. Video decoders live under `media/decoder/`, including libavcodec, Windows Media Foundation, and macOS VideoToolbox backends.
4. **Cross-Platform Interconnect SDK (`interconnect-sdk/crates/`)**:
   - **`interconnect-core`**: Pure protocol and session core with zero UI, business, or hardware-library dependencies. Provides `InterconnectEngine`, device discovery (mDNS), certificate and D2D authentication, KCP / P2P negotiation, Channel RPC / Stream, `MessageCenter` Topics, and BLE/P2P driver contracts (`driver_api`).
   - **`interconnect-driver-linux` / `interconnect-driver-windows` / `interconnect-driver-macos`**: Implement `BleDriver`, `WifiP2pDriver`, `GattLink`, and network status traits, encapsulating BlueZ D-Bus / NetworkManager, WinRT BLE / WLAN API, and macOS CoreBluetooth / CoreWLAN details.
5. **Host Infrastructure and Platform Layer (`src/host/`, `src/platform/`)**:
   - `host/` wraps desktop clipboard monitoring (`arboard` / native macOS bridge), SQLite history storage, OS-native credential vaults (Linux Secret Service / Windows DPAPI / macOS Keychain), compile-time static-catalog redacted logging and diagnostic export (`host/logging/`), update downloading and verification (`host/updater/`), system notifications, and icon/device-render caches.
   - `platform/` provides network interface enumeration, Wi-Fi P2P driver bridging, firewall management, virtual input, and battery status.

```text
┌────────────────────────────────────────────┐          ┌──────────────────────────────────┐
│  GPUI (--ui / confirm) · wgpu (mirror)     │          │  Xiaomi Phone / Tablet (HyperOS) │
│    │ Store → AppClient ◄── IPC ──►         │          │                                  │
│  Daemon / Tray (src/daemon, src/ipc)       │          │  milink / mi_connect_service     │
│    ▼                                       │          │                                  │
│  Runtime & Services (src/runtime,          │          │                                  │
│    src/services, src/host, src/platform)   │          │                                  │
├────────────────────────────────────────────┤          │                                  │
│ interconnect-sdk/crates/interconnect-core  │◄─ WLAN ─►│  Xiaomi Account / Cert / D2D     │
│    ├─ sdk::InterconnectEngine / Registry   │   KCP /  │  UniversalClipboardService       │
│    ├─ wire / auth / identity / discovery   │   TCP    │  MiShare / Cast / RemoteFile     │
│    ├─ netbus / channel_rpc / p2p / topic   │          │  SharedChannel / RingFind        │
│    └─ driver_api::{BleDriver,WifiP2p}      │◄─ BLE ──►│  notifi_trans (Notifications)    │
├────────────────────────────────────────────┤  (GATT)  │  BLE 0xFCC0 / 0xFDAA GATT        │
│ interconnect-driver-{linux,windows,macos}  │          │  Lyra Continuity Framework       │
└────────────────────────────────────────────┘          └──────────────────────────────────┘
```

## Background Residency and System Integration

Across Linux, Windows, and macOS desktop sessions, Xiaomi Interconnect uses a lightweight multi-process residency model:

1. **Zero-GPU Background Daemon & On-Demand UI**: The background daemon (`--daemon`) owns the interconnect runtime and system tray / menu bar icon without initializing a GPUI graphics context. Closing the main window exits the `--ui` child process immediately to release all GUI/GPU memory while clipboard sync and device connections stay active. Only tray **Quit** or **Settings → About → Stop and Quit** terminates the daemon. Launch at login starts `--daemon` via OS autostart entries on Linux / Windows and a native `~/Library/LaunchAgents` plist on macOS. On macOS, `LSUIElement=true` ensures a single Dock icon is shown only while the main window is open. Single-instance enforcement is backed by a daemon lock and local IPC, so launching again simply activates the existing window.
2. **Automatic Connectivity**: Monitors network interfaces and Bluetooth state automatically, performs discovery and mutual authentication, maintains keepalives, and reconnects across network switches or drops.
3. **Application Process Grouping (Linux)**: Under systemd user sessions, the main process registers `app-com.xiaomi.interconnect-<PID>.scope` so system monitors group the process and its worker threads under Xiaomi Interconnect.

## Repository Layout

```text
xiaomi-interconnect/
├── interconnect-sdk/                   # Interconnect SDK (standalone Cargo workspace)
│   ├── Cargo.toml / Cargo.lock         # Independent workspace manifest and lockfile
│   ├── README.md / README.zh-CN.md     # SDK documentation (English / Simplified Chinese)
│   ├── crates/
│   │   ├── interconnect-core/          # Protocol core (wire/auth/identity/discovery/netbus/p2p/channel_rpc/sdk/driver_api)
│   │   ├── interconnect-driver-linux/  # Native Linux BLE (BlueZ) and Wi-Fi P2P (NetworkManager) driver
│   │   ├── interconnect-driver-windows/# Native Windows BLE (WinRT) and Wi-Fi P2P (WLAN API) driver
│   │   └── interconnect-driver-macos/  # Native macOS BLE (CoreBluetooth) and CoreWLAN network/hotspot restore driver
│   ├── docs/                           # SDK architecture, reliability, and BLE driver contracts (Chinese)
│   └── scripts/                        # verify.sh and check_dependencies.py
├── src/
│   ├── main.rs                         # Multi-role desktop entry point (daemon / --ui / confirm / mirror / firewall)
│   ├── paths.rs                        # Data directory and platform path resolution
│   ├── daemon/                         # Background daemon, single-instance lock, native tray, and child supervision
│   ├── ipc/                            # Local IPC server/client and subscription bridge
│   ├── i18n/                           # System locale detection, language preference, and message lookup
│   │   ├── locales/                    # zh-CN.toml and en-US.toml, checked by localnx at compile time
│   ├── gpui_app/                       # Desktop frontend (standalone --ui / confirm GPUI child processes)
│   │   ├── mod.rs                      # UI child entry, build consistency check, and macOS Dock policy
│   │   ├── workspace.rs / workspace/   # Main workspace state machine, view routing, and shortcuts
│   │   ├── assets.rs                   # Icon resolution, device model renders, and avatar cache
│   │   ├── theme.rs                    # Light/dark semantic color palette and design tokens
│   │   ├── store/                      # Domain-scoped subscriptions, cloud snapshots, and UI feedback
│   │   ├── components/                 # Shared UI primitives
│   │   └── views/                      # Main views and standalone popups
│   │       ├── clipboard.rs            # "Clipboard" list and detail view
│   │       ├── mishare.rs              # "MiShare" device cards and transfer history view
│   │       ├── interconnect.rs         # "Interconnect" online devices view
│   │       ├── device_detail.rs        # Device details and Ring to Find view
│   │       ├── notifications_view.rs   # "Notifications" history view and actions
│   │       ├── remote_files.rs         # "Files" remote browsing, categories, and download view
│   │       ├── micloud/                # Xiaomi Cloud (Photos, Notes, Tasks, Find Device)
│   │       ├── login.rs                # Account login and two-factor verification view
│   │       ├── control_center/         # Settings modal (account/general/interconnect/diagnostics/about)
│   │       └── mishare_window/         # Inbound receive confirmation dialog (confirm_window.rs)
│   ├── bootstrap.rs                    # Primary instance runtime assembly and dependency injection
│   ├── application_api/                # AppClient, domain APIs (incl. updater.rs), models, errors, subscriptions, Unix compat
│   ├── runtime/                        # Runtime assembly, control plane, and lifecycle coordinator
│   │   ├── mod.rs                      # Arc<Runtime> aggregate root
│   │   ├── host_adapter.rs / identity_provider.rs / driver_factory.rs / service_registration.rs
│   │   ├── p2p_services.rs             # Per-generation P2P service admission, dispatch, and mirror keepalive policy
│   │   ├── control_plane/              # Service API method dispatcher (snapshot / clipboard / mishare / mirror / config_account)
│   │   ├── clipboard_store.rs          # Clipboard history persistence, deduplication, and loop prevention
│   │   ├── updater.rs                  # Stable / nightly update checking and installation scheduling
│   │   ├── service_threads.rs / service_events.rs / service_bus.rs
│   │   └── sync/                       # Service sync schedulers (devices/clipboard_sync/ble_inbound/mishare/ringfind/mirror_cast)
│   ├── services/                       # Interconnect business services (decoupled peers + dedicated adapters)
│   │   ├── clipboard/                  # Clipboard topic codec/handler, history cache, BLE coordination, virtual paste
│   │   ├── file_transfer/              # MiShare engine (KCP/Express/BLE), streaming receive, confirmation gate
│   │   ├── ringfind/                   # Ring-to-find signaling, BLE handshake, and audio playback
│   │   ├── notify_trans/               # Cross-device notification relay, AES-GCM decryption, MiPush cloud push
│   │   ├── mirror/                     # Screen mirroring: Lyra 00070727, miplayService/cast, RTSP/MPEG-TS, media/decoder, wgpu_window
│   │   ├── remote_file/                # Remote file browsing and DistributedFile dual channel (SMB / HTTP)
│   │   ├── micloud/                    # Xiaomi Cloud API, Passport login, Photos/Notes/Tasks/Find Device
│   │   └── {aiot_action, deviceprofile, handoff, hotspot, kv_sync, messenger, shared_channel, synergy}/
│   ├── continuity/ & src/bluetooth/    # Transitional desktop session adapters and SDK protocol re-export boundaries
│   ├── host/                           # Desktop host adapters (clipboard / storage / notify / credential_vault / cache / logging / updater)
│   └── platform/                       # Network interfaces, Wi-Fi P2P driver bridge, firewall, virtual input, battery
├── docs/
│   ├── images/                         # Redacted UI screenshots for README (not embedded in binaries)
│   ├── modules/                        # Core module and architecture technical docs (01–16 + index, Chinese)
│   ├── architecture.md / architecture.zh-CN.md # Project architecture (English / Simplified Chinese)
│   ├── build.md / build.zh-CN.md       # Source build, packaging, and verification (English / Simplified Chinese)
│   ├── xiaomi_protocol.md              # Reverse-engineered protocol spec and frame formats (Chinese)
│   ├── xiaomi_continuity_wire_invariants.md # Byte-level wire invariants (Chinese)
│   ├── service_api.md                  # In-process Service API contract (Chinese)
│   └── ui_architecture_and_modal_invariants.md # GPUI desktop UI architecture & modal invariants (Chinese)
├── .github/workflows/                  # CI and cross-platform Release / Nightly pipelines (release.yml)
├── assets/                             # Source images, desktop templates, assets/macos/ (icon & Finder Sync), assets/windows/gpui_d3d11_shaders/
├── scripts/                            # Release packaging (.sh / .ps1), packaging/ install/uninstall, macOS dev scripts, check_arch.sh
├── Cargo.toml / Cargo.lock             # Main application manifest and lockfile (path dependency on interconnect-sdk/)
├── build.rs                            # Injects build_id, Windows PE icon, and compile-time static log catalog
├── LICENSE                             # GNU AGPL-3.0-only license
├── CONTRIBUTING.md / CONTRIBUTING.zh-CN.md # Contribution workflow & guidelines (English / Simplified Chinese)
└── README.md / README.zh-CN.md         # End-user project homepage (English / Simplified Chinese)
```

The desktop binary `xiaomi_interconnect` (`src/main.rs`) is the default `cargo run` target. Linux release packaging also enables `linux-p2p-helper` to build and bundle the standalone [`xiaomi-p2p-client`](../interconnect-sdk/crates/interconnect-driver-linux/src/wifi_p2p/helper/main.rs). It handles Wi-Fi Direct group joining only for a single authorization session and tears down the requested group once the parent closes stdin.

Application builds use the root `Cargo.lock`, while standalone SDK verification uses `interconnect-sdk/Cargo.lock`. Both share the root `target/` directory, so `cargo clean` clears both caches. When bumping the SDK version, update the version requirement in the root manifest and run `bash scripts/verify.sh`.
