# Clipboard Sync Service API v1

The synchronization lifecycle is exposed through one C ABI symbol:

```c
char *cs_service_request(const char *request_json);
```

The caller releases every response with `cs_free_string`. Requests and
responses are UTF-8 JSON, and every request carries an explicit API version.

## Methods

| Method | Timeout Tier | Parameters | Result |
| --- | --- | --- | --- |
| `ui.full_snapshot` | `2s` (`IPC_TIMEOUT`) | `{}` | Combined devices, clipboard history, MiShare transfers, and preferences |
| `service.start` | `2s` | `{}` | Complete service snapshot |
| `service.stop` | `2s` | `{}` | Complete service snapshot |
| `service.snapshot` | `2s` | `{}` | Complete service snapshot |
| `service.capabilities` | `2s` | `{}` | Protocol, content type and host platform |
| `clipboard.send_text` | `2s` | `{"text":"..."}` | `{"accepted":true}` |
| `clipboard.send_file` | `2s` | `{"path":"/abs/file","mime_type":"..."}` | `{"accepted":true}` |
| `mishare.send` | `600s` (`MISHARE_IPC_TIMEOUT`) | `{"path":"/abs/file","target":"device_id"}` | `{"status":"completed","transport":"continuity_kcp\|continuity_ble_gatt"}` |
| `mishare.transfers` | `2s` | `{}` | Active and persisted MiShare transfer list (with explicit `is_inbound`, `peer_device_name`, `transport_channel`, `start_time_ms`) |
| `ringfind.start` / `ringfind.stop` | `2s` | `{"device_id":"...","device_name":"..."}` | `{"ok":true}` |
| `account.*` | `45s` (`ACCOUNT_IPC_TIMEOUT`) | Credential / login parameters | Account state snapshot |
Example:

```json
{"version":1,"method":"service.snapshot","params":{}}
```

```json
{
  "version": 1,
  "ok": true,
  "result": {
    "running": true,
    "listener_running": true,
    "transport_ready": true,
    "clipboard_monitor_running": true,
    "connected_device_count": 2,
    "protocol": "xiaomi_lyra",
    "platform": "linux",
    "app_version": "0.1.10",
    "state": {"phase":"message_center_ready","trusted_devices":2},
    "devices": [],
    "last_error": null
  }
}
```

Errors have a stable machine code and a bounded display message:

```json
{
  "version": 1,
  "ok": false,
  "error": {"code":"not_connected","message":"Xiaomi MessageCenter is not connected"}
}
```

`service.capabilities` reports Xiaomi Lyra text, image and generic-file
synchronization plus authenticated device presence, remote clipboard history
persistence and source device labels. Capability names describe protocol
behavior; they do not imply that every host operating system already has a
packaged adapter.

## Connection semantics

`connected_device_count` counts authenticated realtime device routes. It does
not count mDNS advertisements or open UDP sockets.
Consequently, UI should display “connected devices” only when this value is
greater than zero. The `devices` array may also contain discovered devices that
are still waiting for authentication; their `connection_state` remains
`not_connected`.

For Xiaomi Universal Clipboard, publishing the current text is only the first
step. The core also serves the phone-initiated Channel SDK/KCP history RPC,
including thumbnail metadata and full-text retrieval. HyperOS can therefore
store the item in the input-method clipboard history and render its source
device label instead of treating it as an ephemeral current-clipboard update.

## Cross-platform boundary

Protocol, authentication, discovery parsing, storage and this API contract are
platform-neutral Rust code. A host adapter supplies the native clipboard,
background lifetime, LAN interface selection and packaging of the realtime
engine.

| Target | Shared API/core | Host integration |
| --- | --- | --- |
| Linux | Ready | Implemented by the bundled native library and helper |
| Windows | Reusable | Package the DLL/helper and implement Windows LAN selection |
| macOS | Reusable | Package/sign the dylib/helper and add clipboard permissions |
| Android | Reusable | Run the engine in-process in an Android foreground service |
| iOS | Reusable | Requires an iOS lifecycle adapter; background clipboard access is restricted |

Flutter controllers consume the typed `ClipboardSyncRepository`; its native
implementation delegates lifecycle commands to `ClipboardSyncServiceApi` and
keeps FFI/platform details outside widgets. A different host adapter therefore
does not require UI changes.

## Linux Daemon & GPUI Desktop Mode

On Linux, the long-lived `clipboard_sync_daemon` (aliased as `xiaomi_interconnect_daemon`) owns the clipboard monitor (`host::local_clipboard`), SQLite connection (`host::storage`), Xiaomi transport (`runtime::sync`), and inbound KCP helper (`xiaomi_inbound_service`). Its Unix-domain socket is private to the current user and accepts one versioned JSON request per line with 3-tier timeout isolation (`2s` general / `45s` account / `600s` MiShare). The GPUI desktop binary (`xiaomi_interconnect`) acts as a pure client across 5 launch modes (`LaunchMode::from_args`):

1. `MainWorkspace` (`--daemon-client`): main desktop window (`ui.sock` single-instance).
2. `DaemonTray` (`--daemon-tray`): lightweight GTK/AppIndicator3 tray host (~11 MB RSS) that bridges X11/Wayland file and text clipboards while the main window is closed.
3. `MiShareSend` (`--mishare-send`): standalone MiShare send popup (`mishare_send.sock` single-instance), which can also be summoned or raised by clicking the desktop notification banner.
4. `MiShareConfirm` (`--mishare-confirm`): inbound file transfer confirmation dialog.
5. `Hidden` (`--hidden`): autostart bootstrapper that ensures the daemon is running and exits.

The daemon's main loop thread exclusively supervises the `--daemon-tray` child process (via `tray_check_requested: AtomicBool`) so `PR_SET_PDEATHSIG(SIGTERM)` is bound to the long-lived daemon main thread rather than short-lived IPC worker threads.
## Xiaomi device scope

There are no phone-model branches or Xiaomi 17-specific constants in the
service. Compatibility is negotiated through Xiaomi's Lyra MessageCenter and
Universal Clipboard Channel SDK wire protocols. A device is supported when its
HyperOS build exposes those protocol services, the devices use the same Xiaomi
account, and the LAN permits their authenticated KCP/UDP route. Model name
alone is neither required nor sufficient.
