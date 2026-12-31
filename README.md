<p align="center">
  <img src="assets/images/app_icon.png" width="88" alt="" />
</p>

<h1 align="center">Xiaomi Interconnect</h1>

<p align="center">
  Connect macOS, Windows, and Linux desktops natively to Xiaomi HyperConnect under the same Xiaomi Account
</p>

<p align="center">
  <a href="#download-and-installation">Download</a> &nbsp;|&nbsp;
  <a href="#quick-start">Quick Start</a> &nbsp;|&nbsp;
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <strong>English</strong> &nbsp;|&nbsp;
  <a href="README.zh-CN.md">简体中文</a>
</p>

> **Disclaimer**: This project is an independent, community-developed cross-platform protocol interoperability client. It is not an official Xiaomi product and is not affiliated with or endorsed by Xiaomi Corporation. Do not use it in violation of local laws, regulations, or terms of service.

---

## Interface Preview

<p align="center">
  <img src="docs/images/ui-devices.png" width="880" alt="" />
</p>

| Cross-Device Clipboard | MiShare | Phone Notifications |
| :---: | :---: | :---: |
| <img src="docs/images/ui-clipboard.png" alt="" /> | <img src="docs/images/ui-mishare.png" alt="" /> | <img src="docs/images/ui-notifications.png" alt="" /> |

---

## Highlights

- **Dual-Channel Cross-Device Clipboard**: Real-time bidirectional sync of plain text, rich text, and images between your computer and Xiaomi phones/tablets. Uses high-speed direct transfer on the same LAN and automatically falls back to Bluetooth Low Energy (BLE) for text when Wi-Fi is turned off on the phone.
- **MiShare File Transfer**: Drag and drop files onto a device card for high-speed transfers, plus a built-in **Send with MiShare** Finder context menu on macOS and optional File Explorer context menu / **Send to** integration on Windows (**Settings → General**). Supports high-speed LAN transfers with hotspot/BLE fallback, and prompts for confirmation on unauthorized inbound requests by default.
- **Phone Notification Relay**: Pushes SMS messages, verification codes, and app notifications to your desktop in real time. Toast popups support one-click copying of verification codes or full text, and filter out media playback controls (such as track changes) by default.
- **Screen Mirroring & Continuity**: Mirror your phone screen with desktop mouse reverse touch control in a dedicated hardware-rendered window, monitor phone screen state and battery in real time, ring your phone to find it, browse and download phone files remotely, and access Xiaomi Cloud (Photos, Notes, Tasks, and Find Device).
- **Ultra-Lightweight Background Daemon & Built-In Updates**: Built natively in pure Rust + GPUI with automatic system light/dark theme switching. The background daemon stays in the system tray with zero GPU usage and frees all graphics memory as soon as the main window closes. Built-in stable / nightly update checks are available in **Settings → About**.

---

## Download and Installation

Download prebuilt packages for your platform from GitHub Releases (each release includes `SHA256SUMS.txt` checksums):

- **[Download Latest Stable Release](https://github.com/YunZiA/xiaomi-interconnect/releases/latest)** — Recommended for daily use
- **[Download Nightly Preview](https://github.com/YunZiA/xiaomi-interconnect/releases/tag/nightly)** — Try the latest features and fixes from `main`

| Platform | Recommended Package | Installation & First-Run Notes |
| :--- | :--- | :--- |
| **macOS** (13.0+) | Apple Silicon: `*-macos-arm64.dmg`<br>Intel: `*-macos-x86_64.dmg` | Open the `.dmg` and drag `XiaomiInterconnect.app` into `/Applications`. Because community builds are not Apple-notarized, if Gatekeeper blocks the first launch, click **Open Anyway** in **System Settings → Privacy & Security**, or run the command below in Terminal. |
| **Windows** (10/11 x64) | `*-windows-x64.zip` | Extract and run the single-file `xiaomi_interconnect.exe` (all assets are embedded; no installer required). If Windows Firewall prompts on first launch, allow communication on **Private networks**. |
| **Linux** (x64) | Portable: `*-linux-amd64.AppImage`<br>Debian / Ubuntu: `*-linux-amd64.deb`<br>Fedora: `*-linux-amd64.rpm`<br>Generic archive: `*-linux-amd64.tar.gz` | Make the AppImage executable to run directly; `.deb` and `.rpm` provide system-wide installation; `.tar.gz` bundles a single-user `install.sh` that configures the desktop entry and autostart. |
| **Linux** (ARM64 / AArch64) | Debian / Ubuntu: `*-linux-arm64.deb`<br>Fedora: `*-linux-arm64.rpm`<br>Generic archive: `*-linux-arm64.tar.gz`<br>Portable: `*-linux-arm64.AppImage` (when available) | For 64-bit ARM Linux desktops. If a release does not include ARM64 assets, you can [package natively from source](#building-from-source). |

On Linux, check your architecture with `uname -m`. Choose `linux-arm64` for `aarch64` or `arm64`, and `linux-amd64` for `x86_64`. 32-bit ARM systems (such as `armv7l`) cannot use ARM64 packages.

<details>
<summary>Show common installation & Gatekeeper commands by platform</summary>

**macOS first-launch Gatekeeper clearance:**

```bash
xattr -cr /Applications/XiaomiInterconnect.app
```

**Linux installation and uninstallation**

The examples below use ARM64; on `x86_64`, replace `arm64` with `amd64` in the filename. Run the command for your package format in your download directory.

```bash
# Debian / Ubuntu system-wide installation (apt resolves dependencies)
sudo apt install ./xiaomi-interconnect-*-linux-arm64.deb
```

```bash
# Fedora system-wide installation or upgrade. When installed via RPM, in-app updates download the matching RPM architecture.
sudo dnf install ./xiaomi-interconnect-*-linux-arm64.rpm
```

```bash
# Single-file portable AppImage (no root required)
chmod +x xiaomi-interconnect-*-linux-arm64.AppImage
./xiaomi-interconnect-*-linux-arm64.AppImage
```

```bash
# Single-user tar.gz installation (no sudo required)
tar -xzf xiaomi-interconnect-*-linux-arm64.tar.gz
./xiaomi-interconnect-*-linux-arm64/install.sh
```

To uninstall a `.tar.gz` single-user installation, run `~/.local/opt/xiaomi-interconnect/uninstall.sh`.

AppImage and `.tar.gz` still depend on system graphics libraries. If launch fails with a missing `libxkbcommon-x11.so.0`, Debian / Ubuntu users can run `sudo apt install libxkbcommon-x11-0`, or install the `.deb` package so `apt` pulls dependencies automatically. If the system glibc version is too old, [build from source](#building-from-source) on the target machine.

</details>

---

## Quick Start

1. **Prepare Your Phone**<br>
   Use a Xiaomi/Redmi phone or tablet (Xiaomi HyperOS recommended). Turn on both **WLAN and Bluetooth**, sign in to your Xiaomi Account, and enable Cross-Device Clipboard, MiShare, and related continuity toggles under **Settings → More connectivity options / Interconnectivity**.
2. **Sign In and Grant Permissions on Desktop**<br>
   Launch the desktop client, sign in with the **same Xiaomi Account**, and complete two-factor verification. When prompted on first launch, allow **Bluetooth** and **Local Network** permissions. Online devices should appear in the **Interconnect** view within a few seconds.
3. **Xiaomi PC LAN-Only Receiving (Experimental)**
   - Keep the **Xiaomi PC** identity and enable **LAN-only receiving** under **Settings → Interconnect → Advanced Network**. You will be asked to confirm requesting a separate device certificate the first time. When sharing from your phone, pick the target whose name ends with `（局域网）`. The primary PC target continues using the existing direct-connection policy. [Usage & verification notes (Chinese)](docs/modules/02_mishare_file_transfer.md#小米电脑双身份局域网接收)
4. **Other PC Primary Identity (Experimental)**
   - Select **Other PC** under **Settings → Interconnect → Primary** to use LAN MiShare and try cross-device clipboard sync and Remote Files. The app reuses your existing LAN-only receiving certificate if available. [Usage & verification notes (Chinese)](docs/modules/15_other_pc_identity.md)
5. **Per-Service Identity Assignments (Experimental)**
   - Choose a secondary identity under **Settings → Interconnect → Service Assignments**. Pick any two of **Xiaomi PC**, **MacBook**, and **Other PC**, and assign individual services to either identity. The secondary identity uses LAN only. Changing assignments disconnects active sessions. Click **Restore Default** to return to the previous receiving setup. [Combinations & limitations (Chinese)](docs/modules/16_identity_routing.md)
   - **Network & Direct** settings apply only to the primary identity; secondary identities always use LAN. [Network settings (Chinese)](docs/modules/16_identity_routing.md#网络策略)
6. **Recommended macOS Setup**
   - **Switch to the standalone `MacBook` identity**: Open **Settings → Interconnect**, follow the prompt to request a standalone certificate for the first time, and switch to `MacBook` mode (prefers LAN and prevents automatic Wi-Fi switching by default for smoother same-network MiShare and Screen Mirroring reverse control).
   - **Enable Finder right-click sending**: Open macOS **System Settings → General → Login Items & Extensions → Finder Extensions** and enable the Xiaomi Interconnect extension to get **Send with MiShare** in Finder's right-click menu.
7. **Windows Right-Click MiShare Menu (Optional)**
   - Open **Settings → General → Explorer Menu** to toggle the per-user **File Context Menu** (top-level on Windows 10; under **Show more options** on Windows 11) or the **"Send to" Menu** shortcut without administrator privileges. Moving the portable executable or switching the UI language automatically refreshes the registered paths and labels.

---

## Features and Platform Support

| Feature | macOS | Windows | Linux | Notes |
| :--- | :---: | :---: | :---: | :--- |
| **Bidirectional Clipboard Sync** | ✅ | ✅ | ✅ | Text, rich text, and images over LAN; offline short text over BLE works on all three platforms; BLE long-text pull verified on Windows |
| **MiShare File Transfer** | ✅ | ✅ | ✅ | High-speed same-LAN transfers on all three platforms; macOS same-LAN and phone hotspot bidirectional transfers verified (prefers LAN and blocks automatic Wi-Fi switching by default); Linux supports Wi-Fi P2P direct transfer |
| **Phone Notification Relay** | ✅ | ✅ | ✅ | Dual LAN + Xiaomi Cloud MiPush channels, with one-click verification code copy and automatic media-control filtering |
| **Screen State & Ring to Find** | ✅ | ✅ | ✅ | Live phone screen on/off, battery level, and charging status sync, plus remote ring to locate your phone |
| **Screen Mirroring & Reverse Control** | ⚠️ | ⚠️ | ⚠️ | Standalone hardware-rendered window and mouse touch reverse control verified on macOS over LAN under the `MacBook` identity; cross-platform and multi-device compatibility is ongoing |
| **MacBook Standalone Identity & QR Pairing** | ✅ | ✅ | ✅ | On-demand standalone certificate enrollment with identity isolation, QR pairing entry, and automatic Wi-Fi restoration after disconnecting from a phone hotspot on macOS |
| **Remote Files & Xiaomi Cloud** | ⚠️ | ⚠️ | ⚠️ | Browse/download remote phone files and access Xiaomi Cloud Photos, Notes, Tasks, and Find Device; cross-device compatibility is still being validated |
| **Zero-GPU Background Daemon & Built-In Updates** | ✅ | ✅ | ✅ | Closing the window releases all graphics memory; supports system tray controls, launch at login, and stable/nightly update checks |

> **Planned / Not Yet Enabled**: App handoff, keyboard/mouse sharing, cross-device camera, call relay, and network sharing currently have only underlying protocol stubs and are not yet exposed to users. See [Core Module Technical Docs (Chinese)](docs/modules/README.md) for per-module verification boundaries.

---

## Privacy and Security

- **Direct Connections, No Third-Party Servers**: Account login and Xiaomi Cloud sync connect directly to official Xiaomi endpoints. Device-to-device clipboard sync, file transfers, notification relay, and screen mirroring are end-to-end encrypted over LAN or BLE using X.509 device certificates and D2D negotiated keys, with no third-party relay servers.
- **OS-Native Credential Storage**: Login tokens are encrypted using each operating system's native secret store (macOS Keychain / Windows DPAPI / Linux Secret Service) and are never stored on disk in plaintext.
- **Minimal Outbound Metadata & Redacted Diagnostics**: App notification icons are resolved by package name only and cached locally for 30 days; notification and clipboard bodies are never sent to external servers. Diagnostic exports automatically redact accounts, device identifiers, and content payloads.

---

## FAQ and Feedback

<details>
<summary>How do I verify a trusted device and sync Xiaomi Cloud when Advanced Data Protection is enabled?</summary>

**Experimental feature — not yet end-to-end tested against a live account.** Trigger a sync on the **Notes**, **Tasks**, or **Photos** page. When the end-to-end encryption prompt appears, click **Send Code**, enter the 6-digit code from your trusted device notification inside the app, and click **Verify & Sync**. Never attach verification codes or keys to issue reports. You do not need to disable Advanced Data Protection.

Authorization is valid only for the current daemon login session. Signing out, restarting the daemon, or rotating cloud keys requires re-verification. Protected content and thumbnails are not written to the regular cache; photos and videos you explicitly download are saved as directly readable files in your chosen folder. Following the reference client's field scope, metadata such as note titles, filenames, and folders is outside content encryption. Cloud storage quota and Find Device sync independently.

Currently supported: decrypting note bodies, summaries, sub-notes, tasks, and cloud photos, as well as encrypted writes for standard notes, simple tasks, note images, and original gallery items. Records with sub-notes cannot yet be edited; composite tasks whose body and summary differ can toggle completion state but cannot edit the body. When a note's summary differs from its body, writes leave the summary empty for the client to derive from the body. Videos and images that cannot be decoded locally do not generate uploaded thumbnails. [Protocol scope & verification notes (Chinese)](docs/modules/08_storage_and_ui_boundaries.md#小米云内容写入与账号代次)

</details>

<details>
<summary>My phone does not appear after signing in, or the device stays "Disconnected". What should I check?</summary>

1. Confirm both your phone and computer are signed in to the **same Xiaomi Account**, with both **Bluetooth** and **WLAN** enabled.
2. Confirm both devices are on the same LAN subnet and that your router does not have **AP isolation / guest network isolation** enabled.
3. Check OS permissions: on macOS, allow **Bluetooth** and **Local Network** in **System Settings → Privacy & Security**; on Windows, allow `xiaomi_interconnect.exe` in Windows Firewall; if you use a global proxy or TUN virtual adapter, bypass local LAN subnets for direct connections.

</details>

<details>
<summary>macOS says the app "cannot be opened / is damaged", or "Send with MiShare" is missing from Finder?</summary>

- **Gatekeeper block**: Community builds are not Apple-notarized. On first launch, click **Open Anyway** in **System Settings → Privacy & Security**, or run `xattr -cr /Applications/XiaomiInterconnect.app` in Terminal.
- **Finder extension missing**: Move `XiaomiInterconnect.app` to `/Applications`, launch it at least once, and then enable the Xiaomi Interconnect extension in **System Settings → General → Login Items & Extensions → Finder Extensions**.

</details>

<details>
<summary>Does syncing continue after I close the main window? How do I quit completely?</summary>

Yes. Closing the main window exits only the UI child process to release GPU memory; the lightweight background daemon stays in the system tray (macOS menu bar) to keep clipboard sync and device connections active. To stop the service completely, right-click the system tray icon and choose **Quit**, or click **Stop and Quit** under **Settings → About**.

</details>

<details>
<summary>How do I troubleshoot clipboard, Bluetooth, or keyring issues on Linux?</summary>

Make sure `bluetoothd` (BlueZ), `avahi-daemon` (mDNS LAN discovery), and a desktop Secret Service keyring (such as GNOME Keyring or KWallet) are running. On headless or minimal desktop environments, export a diagnostic bundle to inspect driver initialization logs.

</details>

### Reporting an Issue

If you run into connection, file transfer, or screen mirroring issues, open **Settings → Diagnostics**, click **Export Diagnostic Bundle** to save a redacted `.json.gz` file, and attach it to a [GitHub Issue](https://github.com/YunZiA/xiaomi-interconnect/issues) along with your OS version and public phone model name.

---

## Building from Source

On an **ARM64 Linux desktop**, once Rust and the [Linux build dependencies](docs/build.md#1-system-dependencies-first-time-setup) are installed, run the native packaging script from the repository root:

```bash
./scripts/package_release.sh
```

This generates `*-linux-arm64.deb`, `*-linux-arm64.tar.gz`, and `.sha256` checksum files in `dist/`. When `appimagetool` and its runtime are available, `*-linux-arm64.AppImage` is also generated. For cross-packaging from x86_64 Linux, see the [Linux ARM64 cross-packaging guide](docs/build.md#linux-arm64-cross-packaging).

<details>
<summary>Quick build from source (requires the Rust toolchain)</summary>

```bash
git clone https://github.com/YunZiA/xiaomi-interconnect.git
cd xiaomi-interconnect
cargo run --release
```

See the [Contributing Guide](CONTRIBUTING.md) and [Build and Packaging Guide](docs/build.md) for per-platform dependencies, architecture gates, and release scripts.

</details>

- [**Contributing Guide (`CONTRIBUTING.md`)**](CONTRIBUTING.md) — Issues, Pull Requests, coding guidelines, privacy rules, and pre-submission checks
- [**Project Architecture (`docs/architecture.md`)**](docs/architecture.md) — 5-layer architecture diagram, process model, and source tree layout
- [**Build and Packaging (`docs/build.md`)**](docs/build.md) — Platform build dependencies, packaging pipelines, and regression verification
- [**Core Module Technical Docs (`docs/modules/`) (Chinese)**](docs/modules/README.md) — Detailed implementation and verification records for clipboard, MiShare, notifications, auth, mirroring, and MacBook identity
- [**Cross-Platform Interconnect SDK (`interconnect-sdk/`)**](interconnect-sdk/README.md) — UI-free protocol core and native platform driver Cargo workspace
- [**Continuity Wire Protocol Spec (`docs/xiaomi_protocol.md`) (Chinese)**](docs/xiaomi_protocol.md) — Reverse-engineered Xiaomi Continuity frame layouts and handshake specs

---

## License

This project (including the desktop client and [`interconnect-sdk`](interconnect-sdk/README.md)) is licensed under the [**GNU Affero General Public License v3.0 only (`AGPL-3.0-only`)**](LICENSE).
