# Interconnect SDK

> **English** | [简体中文](README.zh-CN.md)

The Interconnect SDK provides the cross-platform continuity protocol core and native platform drivers. This directory is a standalone Cargo workspace sharing a Git repository with the Xiaomi Interconnect desktop application. The desktop app consumes its crates through versioned Cargo path dependencies.

## Workspace

| Crate | Responsibility |
| --- | --- |
| `interconnect-core` | Identity and authentication, discovery, session lifecycle, KCP, logical channels, RPC, encrypted streams, MessageCenter Topics, BLE/P2P protocols, and driver contracts |
| `interconnect-driver-linux` | Native Linux BLE, Wi-Fi P2P, and physical resource recovery |
| `interconnect-driver-windows` | Native Windows BLE, Wi-Fi P2P, and network status diagnostics |
| `interconnect-driver-macos` | Native macOS BLE (CoreBluetooth), Wi-Fi status, and personal hotspot Wi-Fi restoration (CoreWLAN) |

`interconnect-core` has no dependency on the desktop application, hardware driver crates, or UI. Default features support full authentication with already-provisioned certificates; hosts that need online certificate enrollment, credential refresh, and `client_sign` can enable the `account-enrol` feature. When hardware support is unavailable, an application can inject an empty driver set to run hardware-free network protocols and loopback tests. Linux, Windows, and macOS hosts inject their corresponding platform driver crate.

## Host Integration

The desktop application runs in native SDK mode by default, with the engine acting as the sole supervisor of WLAN and BLE platform roles. While identity bootstrap is incomplete, only discovery runs; once authentication material is ready, a new generation starts without falling back to legacy listeners.

1. Implement `sdk::host_adapter::HostAdapter` and `sdk::identity_provider::IdentityProvider` to supply your data directory, account, device description, and consistent versioned snapshots.
2. Inject the platform-supported drivers through `DriverSet`. Drivers depend only on Core's public `driver_api`.
3. Create an `InterconnectEngine` and register `ServiceSpec` along with `RpcChannelHandler` / `StreamChannelHandler` / `TopicHandler`.
4. Start the engine, subscribe to bounded events, read snapshots, and connect to discovered peers. Use `connect_peer` for WLAN and `connect_ble_peer` for BLE central; endpoints are only candidates — business channels are granted only to peers that pass wire authentication and satisfy service policies.
5. Outbound WLAN/BLE connections return a `ConnectionTask` to await authentication and MessageCenter readiness, inspect failures, or cancel pending tasks. For RPC, use `send_or_open_tracked` or `ChannelSender::send_tracked` to obtain request-level delivery receipts; inspect lease snapshots for actual channel negotiation and worker state. For Topics, use `publish_topic_tracked`, `broadcast_topic_tracked`, or `TopicContext::reply_tracked` (broadcasts return per-peer receipts; simple untracked publish APIs share the same mailbox). For outbound streams, request negotiation via `open_stream_channel`; the encrypted stream itself is owned exclusively by the registered handler. Events, enqueuing, and transport submission do not constitute business-level success — see the [Reliability Contract (Chinese)](docs/reliability.md). Accounts, file confirmations, paths, and business payload semantics remain the responsibility of the host or handler.
6. Propagate snapshot updates via `notify_host_changed`; identity generation changes revoke old channels and restart under the new identity after stop completes. Business callbacks may call non-blocking `request_stop`, and must never wait on `stop` from their own worker thread.

Failures from the engine and authenticated route facades return `sdk::SdkResult`; branch on stable categories with `error.code()` and inspect diagnostic context with `error.cause()`. Send-queue entry points preserve `ChannelSendError`, which also exposes `code()` and returns the undelivered raw payload via `into_payload()`. Asynchronous `ChannelError` events include both an error code and diagnostic text.

## Standalone Build

Run from this directory (`interconnect-sdk/`):

```sh
cargo check --locked -p interconnect-core
cargo test --locked -p interconnect-core
cargo test --locked -p interconnect-core --all-features
python3 scripts/check_dependencies.py --target "$(rustc -vV | awk '/^host: / { print $2 }')"
bash scripts/verify.sh
```

The SDK's `Cargo.lock` is resolved and maintained independently from the desktop application's lockfile. On Windows, Core uses raw WinSock APIs via `windows-sys`, while the Windows driver retains `windows` for WinRT. Core enables only `std` on `chrono` for certificate date parsing, while regular wall-clock timestamps go through `util::clock` without depending on timezone databases. Legacy X25519 keys and display fields have been removed and Core authentication continues to use P-256; dependency gates forbid reintroducing X25519/Curve25519 crates or SHA-1 under default features.

On Linux, the default `bluer-backend` uses the battle-tested D-Bus binding; a `zbus` backend without `libdbus-sys` can be selected independently:

```sh
cargo check --locked -p interconnect-driver-linux --no-default-features --features zbus-backend --all-targets
cargo test --locked -p interconnect-driver-linux --no-default-features --features zbus-backend
```

When both features are enabled, both backends compile and `bluer` remains the default; callers can explicitly pick `zbus` per instance via `LinuxBleDriver::with_backend(LinuxBleBackend::Zbus)` or pair it with a notification policy via `with_backend_and_notification_mode`. In that dual-feature build, `bluer` stays in the dependency graph, so it cannot be used for native-D-Bus-free releases. Uncompiled backends never fall back dynamically. `verify.sh` checks the Core feature matrix and dependency boundaries, both Linux backends, and the current host platform driver. Production cutover to the `zbus` backend and connection-level notifications still requires passing [BLE Driver Acceptance (Chinese)](docs/ble-driver.md).

## Documentation

- [Architecture and Runtime Contract (Chinese)](docs/architecture.md)
- [Connection, Channel, and Request Delivery Reliability Contract (Chinese)](docs/reliability.md)
- [BLE Driver Contract (Chinese)](docs/ble-driver.md)

Running `bash scripts/verify.sh` from the desktop application root verifies both the application and the SDK, and compares resolved versions of shared types across both lockfiles. To use the SDK standalone, only the manifest, lockfile, source, and verification scripts inside this directory are needed.
