# Xiaomi Continuity / HyperOS Wire Invariants & Anti-Regression Specification

> **Purpose**: Authoritative protocol & byte-level invariant specification derived from `decompiled/com.xiaomi.mi_connect_service` (`libmicontinuity.so`), `decompiled/com.milink.service`, and `decompiled/com.miui.mishare.connectivity`, verified on live HyperOS 2 (Xiaomi 13) and HyperOS 3 (Xiaomi 17) hardware.
>
> **Rule**: Every field, constant, and sequence rule below is enforced by phone-side native C++ (`libmicontinuity.so`) or Java/Kotlin (`com.milink.service`). **NEVER** alter these values without verifying all callers listed in this specification.

---

## 1. Device Identity & `device_type` Invariants

### 1.1 `device_type` MUST Always Be `4` (`PC`), NEVER `21` (`OTHER_PC`)

| Field / Location | Required Value | Phone-Side Enforcer | Consequence of Using `21` (`0x15`) |
|---|---|---|---|
| `X.509` Leaf CSR Subject (`identity/cert_enrol.rs`) | `CN=lyra.<uidHash>.<did>.4` | `IConnectionAuth::CheckDeviceCred` (`libmicontinuity.so`) | Certificate chain subject/type mismatch |
| `PhysConnSyncDeviceInfoRequestFrame.device_info.device_type` | `4` | `PhysConnServerHandler::OnPhysConnConnected` | Phone records physical link peer as `OTHER_PC` (`21`) |
| `TrustedDeviceInfoFrame.device_type` (`sync/mod.rs`, `inbound/identity.rs`, `outbound/helpers.rs`) | `4` | `FilterHelper.java:56-64` & `SharedChannelImpl.java:990` | `SharedChannelImpl` filters `onServiceOnline` by `device_type in (1, 2, 4, 16777280)`. `21` is silently dropped, leaving `activeSharedServices.get(deviceId) == null` so `shared_channel` (`RingFind`) hangs forever |
| `ChannelUserInfo.system_data` bytes `[14..=15]` (`channel_rpc/client.rs:147`) | `0x00, 0x04` | `ChannelServerHandler::HandleServerConnect` | Mismatched platform/device type in `ConfirmInfoV2` |
| BLE `0x038F` / `0xFCC0` Advertisement Tag 5 (`ble_advertiser.rs`) | `4` (`(4 << 4) \| 5 = 0x45`) | `XiaomiBleAdvertisement` parser | Phone ignores PC advertisement |

### 1.2 `device_id` vs `device_id_short` Format (`8-Char Uppercase Hex`)

| Field | Format | Example | Why |
|---|---|---|---|
| `DeviceInfo.device_id` (in `PhysConnSyncDeviceInfoRequestFrame`) | 8-char uppercase hex (4 bytes) | `"442F39E7"` | Phone `NetBus` indexes physical connections by this 8-char hex ID |
| `TrustedDeviceInfoFrame.device_id` (tag 3) | 8-char uppercase hex (4 bytes) | `"442F39E7"` | Must match `DeviceInfo.device_id` so `SharedChannelImpl.activeSharedServices` (`NetworkingManager.getDeviceId()`) and `NetBus` (`createChannel`) resolve the same key; mismatch causes error `15011` (`logical conn no device link addr`) |
| `TrustedDeviceInfoFrame.device_id_short` (tag 4) | First 6 chars of `SHA256(device_id)` uppercase hex (or 8-char short ID) | `"442F39"` / `"442F39E7"` | Used by `DeviceUtils::ToShortDid` (`libmicontinuity.so`) for short-ID indexing |

> **CRITICAL (`DevRepo` Cache Behavior in `libmicontinuity.so`)**:
> Native `DeviceUtils::Merge` updates `device_name`, `state_version`, `business_services`, `ip`, `ssid`, and `kcp_port` in-place, but **does NOT overwrite `device_type` in-place** on an existing `DevRepo` entry.
> - If a phone ever caches a wrong `device_type` (such as `21`), only `build_device_offline_notify` (`SyncCommand::ChangeNotify = 3, change_type = 7`) followed by `build_device_info_sync` (`SyncCommand::SyncDeviceInfo = 1, sync_type = 1`) evicts and recreates the `DevRepo` entry.
> - **NEVER** send `build_device_offline_notify` during normal periodic polling, inside `DeviceInfoExchange::Request` handlers, or inside `send_ringfind_command_inner` / `send_mishare_file_inner`, because `build_device_offline_notify` triggers asynchronous `onServiceOffline` on the phone (`SharedChannelImpl.activeSharedServices.remove(deviceId)`), racing against channel confirmation.

---

## 2. `ChannelUserInfo.system_data` Byte Layout (`channel_rpc/client.rs`)

**NEVER** confuse byte `[7]` (`0x15` = 21-byte payload length) with `device_type` (`21`)!

```text
Offset  Hex Bytes                 Meaning
------  ------------------------  ---------------------------------------------------------------
0..=1   0x01, 0x00                SystemData header version (u16 BE = 1)
2..=3   0xFF, 0xFF                SystemData magic / mask (u16 BE = 0xFFFF)
4..=7   0x00, 0x00, 0x00, 0x15    Total TLV body length in bytes (u32 BE = 0x15 = 21 bytes!)
                                  *** DO NOT CHANGE 0x15 TO 0x04! ***
8..=9   0x00, 0x03                TLV Tag 0x0003 (DeviceType)
10..=13 0x00, 0x00, 0x00, 0x02    TLV Length (u32 BE = 2 bytes)
14..=15 0x00, 0x04                TLV Value: device_type = 4 (PC)  <-- THIS is device_type = 4!
16..=17 0x00, 0x00                Flags / padding
18      0xFF                      Capability mask
19..=20 0x00, 0x00                Reserved
21..=22 0x06, 0x00                TLV Tag (Channel feature)
23..=26 0x01, 0x00, 0x00, 0x00    Length
27..=28 0x01, 0x01                Value
```

- Total slice length = `8` (header) + `21` (`0x15` body) = `29` bytes.
- Changing byte `[7]` from `0x15` to anything else corrupts the `SystemData` parser in `ChannelServerHandler::HandleServerConnect` (`libmicontinuity.so`), causing `Xiaomi 17` to silently drop all subsequent `EXTERNAL_DATA` packets on the opened proxy channel.

---

## 3. `LogiConnSyncInfoFrame.encrypted_cred` Envelope Invariant

### 3.1 Must Be `TrustedGroupInfoFrame`, NEVER Raw `CredentialFeatureFrame`

In `libmicontinuity.so`:
- `LogiStateResponseIdle::HandleReceiveConnectData` (`0x5a9bb0`) decrypts `LogiConnSyncInfoFrame.encrypted_cred` (tag 6) using the D2D session key and passes the plaintext to `IConnectionAuth::CheckDeviceCred` (`0x748cf4`).
- `IConnectionAuth::CheckDeviceCred` parses the plaintext as **`MiConnectProto.TrustedGroupInfoFrame`**:

```protobuf
message TrustedGroupInfoFrame {
  uint32 trusted_types = 1;            // Bitmask: 1 = SAME_ACCOUNT, 2 = TRUST_GROUP, 8 = SHARED_ACCOUNT
  bytes  p2p_group_credential = 2;
  bytes  same_account_credential = 3;  // Serialized CredentialFeatureFrame (tag 1 = 3, tag 4 = CertificateCredentialFrame)
  bytes  reserved_credential = 4;
  bytes  shared_account_credential = 5;
}
```

### 3.2 What Happens If Raw `CredentialFeatureFrame` Is Passed Instead
`build_same_account_certificate_credential(id)` returns the inner **`CredentialFeatureFrame`** (`tag 1 = 3`, `tag 4 = CertificateCredentialFrame`):
- If that inner `CredentialFeatureFrame` is encrypted directly into `LogiConnSyncInfoFrame.encrypted_cred` without wrapping in `TrustedGroupInfoFrame`:
  - Protobuf decodes `CredentialFeatureFrame.credential_type` (`tag 1 = 3`) as `TrustedGroupInfoFrame.trusted_types = 3`,
  - Protobuf decodes `CredentialFeatureFrame.certificate` (`tag 4`) as `TrustedGroupInfoFrame.reserved_credential` (`tag 4`),
  - **`TrustedGroupInfoFrame.same_account_credential` (`tag 3`) is EMPTY (`""`)!**
- `IConnectionAuth::CheckDeviceCred` fails (`auth reuse failed: cred check failed`), causing:
  1. Quick-connect D2D key reuse on `local_id = 1` to fail and fall back to a slow 4-step `SameAccount DeviceAuth` handshake;
  2. Secondary logical routes (`local_id = 2` for `com.milink.service:shared_channel`) to fail `ChannelServer::HandleConfirmRequired` (`0x65432c`) with **`LogiConnResponse.status = 52019` (`"channel mismatch trust_level"`)**.

### 3.3 Mandatory Construction Pattern
Every caller constructing `local_cred` and `local_device_info` (`src/runtime/sync/{ble_inbound.rs, mishare.rs, ringfind.rs}`) MUST follow:
1. `raw_cred = build_same_account_certificate_credential(id)` (inner `CredentialFeatureFrame`).
2. `local_cred` (for `LogiConnSyncInfoFrame.encrypted_cred`) = `TrustedGroupInfoFrame { trusted_types: SAME_ACCOUNT_TRUSTED_TYPE (1), same_account_credential: raw_cred.clone(), ..Default::default() }.encode_to_vec()`.
3. `local_device_info` (for `TrustedDeviceInfoFrame`) = `build_local_trusted_device_info(id, raw_cred)` (which wraps `raw_cred` in `TrustedDeviceInfoFrame.trusted_group`).

---

## 4. NetBus Physical & Logical Channel State Machine Invariants

### 4.1 `PhysConn` `InitialConnectedState` Re-Entry (`libmicontinuity.so` `0x5dc04c`)
- When a BLE GATT connection is first established, the phone's `PhysConnServerHandler` starts in `InitialResponseSyncDeviceInfoState`, accepts `PhysConnFrameType::SyncDeviceInfoRequest` (`frame_type = 1`), replies with `SyncDeviceInfoResponse` (`frame_type = 2`), and transitions to **`InitialConnectedState`**.
- While the BLE link remains connected, `PhysConnServerHandler` stays in `InitialConnectedState`.
- In `InitialConnectedState::OnReceiveData` (`0x5dc04c..0x5dc058`):
  ```armasm
  ldr w2, [x27, #20]   ; w2 = PhysConnFrame.frame_type
  sub w8, w2, #3       ; only frame_type 3..10 handled
  cmp w8, #7
  b.hi 0x5dc238        ; frame_type == 1 (SyncDeviceInfoRequest) is IGNORED!
  ```
- **Invariant**: After sending `PhysConnSyncDeviceInfoRequestFrame` over BLE GATT, if `SyncDeviceInfoResponse` (`frame_type = 2`) does not arrive within `450ms` (because `PhysConn` is already in `InitialConnectedState` on an active BLE link), the client MUST immediately proceed to send the logical `LogiConnSyncInfoFrame` (`TRANS_DATA_TYPE_LOGICAL_PROTOCOL = 2`).

### 4.2 Logical Channel IDs (`logi_conn_id`) Must Be Fresh Per Session
- **NEVER** use hardcoded constants (like `200`/`201` or `210`/`211`) for `logi_conn_id_mc` or `logi_conn_id`.
- Always generate a fresh random `u32` (`OsRng.next_u32() & 0x7FFF_FFFF`, `> 100`) per GATT session (`clipboard.rs`, `mishare.rs`, `ringfind.rs`). Reusing a hardcoded `logi_conn_id` collides with previous sessions in the phone's `LogiConnManager`.

### 4.3 Multi-Route `LogiConnFrame` Routing (`local_id` vs `remote_id`)
In `MiConnectProto.LogiConnFrame`:
- `local_id` (tag 1) is the **sender's** logical channel ID.
- `remote_id` (tag 2) is the **receiver's** logical channel ID (`0` on the peer's initial `LogiConnSyncInfoFrame` before it knows our `local_id`, or equal to our `local_id` on `LogiConnResponse`).
- `logi_conn_id` (tag 3) is the 32-bit connection ID.
- When opening two logical routes on one BLE GATT connection (`local_id = 1` for `com.xiaomi.continuity.messagecenter` and `local_id = 2` for `com.milink.service:shared_channel` or `com.miui.mishare.connectivity:miShareBasic`):
  - Classify incoming frames as `MessageCenter` iff `open_mc_first && (logi.remote_id == 1 || logi.logi_conn_id == logi_conn_id_mc || (logi.remote_id == 0 && !second_route_requested))`.
  - **NEVER** drop frames with `logi.remote_id == 0` (`LogiConnSyncInfoFrame` from the phone often has `remote_id == 0`!).
  - Only update `mc_peer_logical_id = logi.local_id as u8` / `peer_logical_id = logi.local_id as u8` when `logi.local_id != 0 && logi.remote_id != 0`.
  - Once `LogiConnResponse` with `status == 0` is received on the business route, set `sc_confirmed = true` so a trailing `LogiConnSyncInfoFrame` cannot re-arm the retry timer.

---

## 5. `com.milink.service:shared_channel` & RingFind Invariants

### 5.1 Prerequisites for `SharedChannelImpl.confirmChannel` on the Phone
In `decompiled/com.milink.service/sources/com/miui/circulate/channel/SharedChannelImpl.java`:
1. `SharedChannelReceiver` starts `SharedChannelService` (`SharedChannelImpl`) on demand when `mi_connect_service` receives a connection request for `"shared_channel"` (`notifyConnect="true"` in `shared_channel_service_list.xml`).
2. `SharedChannelImpl.onChannelConfirm` checks:
   - `checkSKUwithLocal(deviceId)`: compares `PropBuildRegion` (`build_region: "cn"`). `TrustedDeviceInfoFrame.build_region` MUST be `"cn"`.
   - `f0 f0Var = this.activeSharedServices.get(targetDeviceId)`: populated by `onServiceOnline` when `TrustedDeviceInfoFrame` is synced over `com.xiaomi.continuity.messagecenter` with:
     - `device_type = 4` (`PC`),
     - `business_services` containing `com.milink.service:shared_channel` (`serviceData = "[1]"`),
     - `trusted_group` containing `SAME_ACCOUNT_TRUSTED_TYPE` (`1`).
   - Therefore, over BLE GATT (when no prior KCP session is active), `send_ringfind_command_inner` MUST open `com.xiaomi.continuity.messagecenter` (`local_id = 1`) and exchange `TrustedDeviceInfoFrame` (`build_device_info_sync` + `build_device_info_reply`) **before** opening `com.milink.service:shared_channel` (`local_id = 2`).

### 5.2 RingFind Wire Framing (`CALLER_RINGFIND = 3`, `CALLER_RINGFIND_RESPONSE = 6`)
- Outbound payload on `shared_channel`:
  - Byte `0`: `0x03` (`CALLER_RINGFIND`)
  - Byte `1`: `0x01` (version `1`)
  - Byte `2`: `0x01` (`StartRing`), `0x02` (`StopRing`), or `0x03` (`GetStatus`)
  - Body: UTF-8 JSON (`{"userName":...,"deviceName":...,"timeStamp":...}` for `StartRing`, `{"timeStamp":...}` for `StopRing`)
- Inbound payload on `shared_channel`:
  - `[0x06, 0x01, 0x01, 0x00]` / `[0x06, 0x01, 0x01, 0x64]`: `StartRing` response (`0` = accepted, `100` = ringing)
  - `[0x06, 0x01, 0x04, 0x64]`: Notify status `100` (`RINGING`)
  - `[0x06, 0x01, 0x04, 0x65]` or `[0x06, 0x01, 0x04, 0x01, 0x2f]`: Notify status `101` (`STOPPED`) or `303` (`0x012f` = user closed popup / unlocked screen on phone)
  - `[0x06, 0x01, 0x02, 0x00]`: `StopRing` response

---

## 6. BLE RPA Address Resolution & Concurrency Invariants

1. **Preserve Connected RPA (`ble_inbound.rs`)**:
   - Xiaomi phones advertise both `0xFCC0` and `0xFDAA` and periodically rotate BLE Resolvable Private Addresses (RPAs).
   - When an incoming `0xFCC0` advertisement arrives with a different address `adv.address` than `ble_device_addresses[device_id]`, check whether the existing address is currently connected in BlueZ (`adapter.device(prev).is_connected()`). Never overwrite an actively connected RPA with an unconnected address.
2. **Sibling RPA Fallback (`gatt_client/mod.rs`)**:
   - In `GattClient::connect`, if `preferred_addr` fails to connect, scan BlueZ `adapter.device_addresses()` for any sibling device with the same `alias()` that is already connected or connectable.
3. **Mutex & Priority Guard (`GATT_SESSION_MUTEX` & `HighPriorityGattGuard`)**:
   - Interactive BLE GATT operations (`send_ringfind_command`, `send_mishare_file`) acquire `HighPriorityGattGuard` before waiting on `GATT_SESSION_MUTEX` so background clipboard pulls yield immediately.
4. **No Duplicate WLAN + BLE RingFind (`sync/ringfind.rs`)**:
   - If `target_device_id` is in `connected_xiaomi_devices` (active authenticated WLAN KCP session) and the command was written to `xiaomi_inbound_probe`, do NOT spawn a duplicate BLE GATT RingFind task.

---

## 7. Native `libmicontinuity.so` Error Code Reference (`52001..52025`)

| Error Code | Hex | Official `libmicontinuity.so` String | Root Cause |
|---:|---|---|---|
| `52001` | `0xCB21` | `"channel invalid data"` | Malformed protobuf in channel frame |
| `52005` | `0xCB25` | `"channel server conflict"` | Duplicate server registration |
| `52007` | `0xCB27` | `"channel not connected"` | Channel closed before payload send |
| `52011` | `0xCB2B` | `"tunnel session error"` | TCP/KCP socket tunnel closed by peer |
| `52014` | `0xCB2E` | `"channel destroy manually"` | Peer called `destroyChannel` |
| `52015` | `0xCB2F` | `"channel not init"` | ChannelManager not initialized |
| `52016` | `0xCB30` | `"channel remove server"` | Server unregistered listener |
| `52017` | `0xCB31` | `"channel invalid service"` | Service name not in `proxy_server_map` or `server_map` |
| `52018` | `0xCB32` | `"channel invalid key"` | Key derivation / security key mismatch |
| `52019` | `0xCB33` | `"channel mismatch trust_level"` | `LogiConnSyncInfoFrame.encrypted_cred` failed `CheckDeviceCred` (e.g. not wrapped in `TrustedGroupInfoFrame`) or `server_record.trust_level < info.trust_level` |
| `52020` | `0xCB34` | `"channel not support"` | Unsupported channel type |
| `52021` | `0xCB35` | `"channel msg too big"` | Payload exceeds channel limit |
| `52022` | `0xCB36` | `"channel not support remote connection"` | Remote connection flag not supported |
| `52023` | `0xCB37` | `"channel not support wifi aware connection"` | Wi-Fi Aware not supported by SDK |
| `52024` | `0xCB38` | `"channel not support tcp tunnel"` | TCP tunnel not supported by SDK |
| `52025` | `0xCB39` | `"channel not support udp tunnel"` | UDP tunnel not supported by SDK |
