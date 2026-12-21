# Xiaomi Continuity / Mi Connect interoperability notes


> Wire invariants & anti-regression specification: [`xiaomi_continuity_wire_invariants.md`](xiaomi_continuity_wire_invariants.md)
> Remaining implementation plan: [`xiaomi_linux_remaining_implementation.md`](xiaomi_linux_remaining_implementation.md)

This document records protocol facts recovered for the Linux implementation in
this repository. It intentionally excludes Xiaomi account tokens, device IDs,
advertising keys, clipboard contents, and other runtime secrets.

## Scope and safety boundary

The implementation is for an account owner to make their own Linux machine
participate as a Xiaomi Continuity PC. It does not import credentials from an
Android system image, bypass Xiaomi account ownership, or accept unauthenticated
peers. Unknown extensions and unverified identities fail closed.

## Confirmed components

### Discovery

- Xiaomi devices advertise `_lyra-mdns._udp.local.` over mDNS/UDP.
- Discovery is only an observation signal. A discovered endpoint is not trusted
  until the certificate-backed handshake succeeds.
- The short account hash in `AppData` is used only to discard other-account
  LAN advertisements before display or connection attempts; it is not an
  authentication credential.
- Short clipboard messages use MessageCenter advertising; long clipboard/file
  transfer uses NetBus `shared_channel`.

### Account and device identity

- Passport service ID: `miconnect`.
- Linux identifies as Xiaomi generic PC `deviceType = 4`.
- The certificate key is P-256 (`prime256v1`).
- Leaf CSR subject: `CN=lyra.<uidHash>.<did>.<deviceType>` (with `idm.` accepted on peer validation).
- CSR signature: ECDSA with SHA-256.
- `didHash` is Xiaomi's hardware identity hash, not the cloud DID.
- Identity key material is persisted with private file modes. The runtime does
  not retain a cloud-device index.

#### Passport credential pairing and refresh

`serviceToken` and `ssecurity` form one cryptographic credential pair. They
must be obtained from the **same** `serviceLogin`/STS exchange. In particular,
the two-factor verification redirect may leave a `serviceToken` cookie in the
cookie jar before a later `serviceLoginAuth2` response supplies a new
`ssecurity`. Pairing those two values makes the IDM signature invalid and the
server returns HTTP 401 with API code `11`.

The implemented login/refresh rules are therefore:

1. keep the account session cookies needed to finish two-factor verification;
2. discard any existing `serviceToken` before redeeming a newly returned
   `location`;
3. calculate `clientSign = Base64(SHA1("nonce=<nonce>&<ssecurity>"))`;
4. follow only HTTPS redirects whose host is exactly `account.xiaomi.com` or
   `sts-idm.api.io.mi.com`;
5. accept only the `serviceToken` set while following that signed location;
6. persist that token together with the `ssecurity` from the same response.

Xiaomi account JSON is not type-stable for every scalar: `nonce` and sometimes
`userId` may be encoded as either a JSON string or a JSON integer. The parser
must support both forms without converting booleans or compound values.

When an encrypted IDM request returns HTTP 401 with API code `2`, `3`, or `11`,
the Linux bootstrap may perform one bounded refresh using the stored
`passToken` and `userId`, retry the failed operation once, and persist the
replacement credential only after the bootstrap succeeds. A refreshed response
whose `userId` differs from the installed account is rejected.

### Encrypted Xiaomi HTTP transport

- API origin: `https://idm.api.io.mi.com`.
- Request nonce is 12 bytes: 8 random bytes followed by epoch minutes as a
  big-endian 32-bit integer, then Base64 encoded.
- Session key is `SHA256(base64decode(ssecurity) || nonceRaw)`.
- JSON request data uses AES-256-GCM with a random 12-byte nonce and is encoded
  as `Base64(nonce || ciphertext || 16-byte tag)`.
- Form fields: `_nonce`, `signature`, `rc4_hash__`, `data`.
- Cookie fields: `cUserId`, `serviceToken`.
- Certificate routes use SHA-1 request signatures; device-manager routes use
  SHA-256 request signatures.

Certificate routes:

- `/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert`
- `/app/appgateway/miot/miconnect_server/MiconnectService/common/lyra/getCert`

Device-manager routes:

- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/updateDevice`
- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/pullDeviceInfo`
- `/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/deleteDevice`

### Linux runtime validation (2026-07-27)

The current build was tested with the account owner’s existing local login,
without printing or exporting any credential, certificate, key, device ID, IP
address, or clipboard content:

- the previously mixed credential reproduced HTTP 401 / API code `11`;
- the native bootstrap detected that error, refreshed the `miconnect`
  credential through `passToken`, and retried certificate enrolment;
- both Xiaomi level-2 and level-3 certificates were enrolled and persisted;
- a cold restart successfully reused the persisted replacement credential
  without fetching or storing a cloud-device list;
- passive discovery discarded advertisements whose short account hash did not
  match the enrolled account;
- passive `_lyra-mdns._udp.local.` discovery observed two local devices during
  this test;
- Flutter reported no runtime exception.

This validates account identity, certificate enrolment, credential persistence,
and passive device recognition. It does **not** yet
validate a trusted AccountPair/Auth session, NetBus/MessageCenter transport, or
actual clipboard delivery.

### Framing

Signaling header is 16 bytes:

- magic: `ff 00 ff 10`
- packet ID: big-endian u32
- counter: big-endian u32
- payload length: big-endian u16
- fragment index: u8
- fragment count: u8

Transport header is 4 bytes:

- byte 0: `0x01 | ((type & 0x1f) << 3)`
- byte 1: `0x04`
- bytes 2..3: total length, big-endian u16

### Base key agreement

Outer `HandshakeFrame` fields:

- field 1: handshake implementation type
- field 2: handshake message family
- field 8: KeyAgree payload

For KeyAgree, implementation type is `5`, family is `6`, cipher is `2`, base
protocol is `0x20`, and public keys are 65-byte uncompressed P-256 points.

Flow:

1. ClientNotify
2. ServerNotify
3. ClientFinished
4. ServerFinished

The raw secret is P-256 ECDH. The session key is HKDF-SHA256 over the raw
secret, with context `clientRandom || serverRandom` and salt:

```
5ed5a3f836f6b54f7b1efad02714d5177b8a1f0f19e369cc0be8d98ba6297317
```

ServerFinished authenticates the exact marker
`key agree handshake finished` with AES-256-GCM.

### Same-account AccountPair

For same-account pairing:

- outer implementation type: `2`
- outer family: `4` (`ACCOUNT_PAIR`)
- AccountPair protobuf payload: outer field `6`
- cipher: `8`
- protocol: `0x10`
- base auth type: same-account (`4`)

Flow is ClientNotify, ServerNotify, ClientFinished, ServerFinished.

Both sides use ephemeral P-256 ECDH. `AccountCredMessage` has five byte fields:

1. leaf certificate DER
2. ECDSA/SHA-256 DER signature
3. optional extension credential
4. optional extension credential
5. optional IoT certificate

The baseline Linux path rejects non-empty fields 3-5. The signature transcript
is always `senderEphemeralPublic || receiverEphemeralPublic`. The credential is
serialized and encrypted directly with the raw ECDH secret using the standard
Xiaomi AES-GCM envelope `nonce || ciphertext || tag`.

The final session key and D2D session key use HKDF-SHA256 with salt
`329bfc53393655d75ab08398ca9191effaa337f2e0beb573b1f9a3d015576480` and context
`clientRandom || serverRandom`.

ClientFinished:

- field 1: encrypted client AccountCredMessage
- field 2: optional private handshake data encrypted with the final session key

ServerFinished:

- field 1: AES-GCM(final key,
  `rawECDH || serverEphemeralPublic`)
- field 2: optional private handshake data encrypted with the final session key

A peer leaf certificate is accepted only when its ECDSA signature validates
under the locally enrolled Xiaomi level-2 certificate, its validity interval is
current, its public key matches the certificate credential signature, and its
subject has the expected `lyra.<uid>.<did>.<deviceType>` (or `idm.`) shape with the same UID.

### MessageCenter advertising encryption

Advertising encryption envelope:

- byte 0: plaintext advertisement type
- bytes 1..2: two-byte IV
- bytes 3..6: four-byte truncated AES-GCM tag
- bytes 7..: ciphertext
- AAD is empty

The 32-byte `adv_key` is randomly generated and distributed through trusted
SyncFrame / ReplySyncFrame messages. It is not derived from the UID.

### Universal Clipboard payload

- service: `universalClipboard`
- topic: `topic.name:universalClipboard`
- base byte 0: `(sequence << 1) | advanced`
- MIME values: text `0xec`, HTML `0xed`, bitmap `0xee`, text+HTML `0xef`
- maximum item count: 7
- a single text item is direct UTF-8 extension data
- multiple items use repeated little-endian `(index:u32, length:u32, data)`
- direct extension cap: 2048 bytes
- text/HTML over 20480 bytes uses the advanced path
- sequence range: 0..126

Verified MIME table (indexes verified against `MimeUtils.mMimeMap`
in `com.milink.service` 17.2.4.1, 2026-08-12; the byte value is the
insertion index of the MIME string in the class's `LinkedHashMap`,
`getMimeCodeFromString` / `getMimeStringFromCode`):

| Index | MIME | | Index | MIME |
|------:|---|------:|----|
| `0x00` | `application/octet-stream` | `0x9A` | `image/ief` |
| `0x0B` | `application/pdf` | `0x9B` | `image/jpeg` |
| `0x12` | `application/zip` | `0x9C` | `image/pcx` |
| `0x13` | `application/vnd.android.package-archive` | `0x9D` | `image/png` |
| `0x97` | `image/bmp` | `0x9E` | `image/svg+xml` |
| `0x98` | `image/gif` | `0x9F` | `image/tiff` |
| `0x99` | `image/ico` | `0xD8` | `video/3gpp` |
| `0xD9` | `video/dl` | `0xE3` | `video/x-ms-asf` |
| `0xDA` | `video/dv` | `0xE4` | `video/x-ms-wm` |
| `0xDB` | `video/fli` | `0xE5` | `video/x-ms-wmv` |
| `0xDC` | `video/m4v` | `0xE6` | `video/x-ms-wmx` |
| `0xDD` | `video/mpeg` | `0xE7` | `video/x-ms-wvx` |
| `0xDE` | `video/mp4` | `0xE8` | `video/x-msvideo` |
| `0xDF` | `video/quicktime` | `0xE9` | `video/x-sgi-movie` |
| `0xE0` | `video/vnd.mpegurl` | `0xEC` | `text/universal` |
| `0xE1` | `video/x-la-asf` | `0xED` | `text/universal-html` |
| `0xE2` | `video/x-mng` | `0xEE` | `image/universal-bmp` |
| `0xEF` | `text/universal-both-text-html` | `0xF1` | `image/heic` |
| `0xF0` | `image/*` | `0xF2` | `image/heif` |

The table has no `video/webm` or `video/x-matroska` entries; those types
fall back to `application/octet-stream` on the phone as well.

Advanced protobuf envelope fields:

1. messageType
2. requestTextContent
3. requestFileInfo
4. responseTextContent
5. responseFileInfo
6. requestFileContent
7. responseFileContent
8. requestThumbnailInfo
9. responseThumbnailInfo

## Still pending confirmation / implementation

- The exact NetBus connection preface and handshake-chain wrapper around
  KeyAgree/Auth/AccountPair.
- The complete AuthHandshake credential format used on already trusted devices.
- MessageCenter's Linux radio/transport binding and trusted advertisement
  scheduling.
- Exact `deviceInfo` cloud blob required for a safe `updateDevice` call. The
  current client only pulls and caches opaque records; it does not fabricate an
  update payload.
- End-to-end MessageCenter clipboard exchange with a real phone after the user
  signs in through this app and Xiaomi issues this Linux identity's certificates.

## Phone-initiated connection flows (verified on real HyperOS phones, 2026-07-31)

Live capture + phone logcat evidence from Xiaomi 13 (0A0B0C0D, HyperOS,
mi_connect 5.1.143.10) and Xiaomi 17 (01020304):

### Physical layer
- The phone caches our advertised `wifi_lan1` link address and KEEPS retrying
  stale ports after our listener restarts (`physical conn timeout` 16006).
  A FIXED listener port + SO_REUSEADDR per-session sockets (responses must
  come from the advertised port, the phone drops responses from other source
  ports) is required for reliable inbound sessions.
- The phone re-merges our mDNS advertisement on its ~30 s discovery cycle and
  only queues a fresh device-info sync task when the TrustedDeviceInfo state
  version changes (`PushSyncTaskInner "remove old task and retry new"`).
  Re-registering the advertisement with a fresh state version every ~30 s both
  keeps the phone's cache current and resets its retry backoff
  (`retry_delay` grows exponentially, e.g. 656100 ms after repeated failures).

### Phone-initiated DeviceAuth (first-contact / trusted Auth)
1. Phone connects (KCP) and embeds its Auth-4 first flight in the physical
   sync-info (`LogiConnSyncInfoFrame`: trust_level=16, device_key=0,
   service_name="00150323", field8 = plaintext `AuthHandshake` with the
   phone's D2D key index).
2. Server answers: reciprocal plaintext SyncInfo (trust_level MUST be 16,
   not 40 — a shared-account value is rejected) + Auth ServerNotify.
3. Phone's client Auth completes (`ClientAuthHandler::OnDeviceAuthFinished
   success`), then the phone opens a NEW logical connection (fresh
   logi_conn_id, same local/remote network ids) and sends the AccountPair
   continuation as an `AuthHandshake` frame carrying the key index it will
   reuse for D2D quick-connect. The server must adopt the new connection id
   and update its recorded peer key index.
4. If the server does not answer the AccountPair continuation, the phone
   aborts with `15033` = "logical conn remote confirm timeout".
5. After the full chain, the phone sends the channel Request on the adopted
   connection; the server responds with the Response; the phone acks
   (ResponseAck) and the logical channel is connected.

### Phone-initiated quick-connect
- The phone sends `LogiConnSyncInfoFrame` with `device_key` = its stored D2D
  key index for us, `encrypted_cred` (its device credential sealed with that
  key) and `field8` (the encrypted channel Request). The server must decrypt
  with the matching stored key.
- The phone persists its D2D key as soon as its CLIENT-side Auth completes
  (even if the AccountPair stage fails on the server), and reuses that key
  for subsequent quick connects. The server therefore records the Auth-stage
  session key (with the peer key index from the AccountPair continuation)
  in addition to the final AccountPair key.
- A quick request whose key we do not have should be answered with the
  plaintext DeviceAuth-style reciprocal SyncInfo so the phone's client falls
  back to a fresh DeviceAuth instead of timing out.

### Receiver gate for universalClipboard (why TX may be silently dropped)
`UniversalClipDataReceiver.processMessageData(deviceId, messageData)` drops
the publication unless `NetworkingManager.getTrustedDeviceInfo(deviceId)` is
non-null (and same-region). The phone only creates that full record (with
adv_key, build_region, device_type) when its own device-info sync over an
authenticated channel merges our `TrustedDeviceInfoFrame`. mDNS discovery
alone creates only a partial record. Therefore Linux must complete at least
one phone-initiated authenticated session before the phone will apply
clipboard publications sent over Linux-initiated channels.

### Error codes
- 16006: "physical conn timeout" — stale advertised port or response from a
  different source port.
- 15033: "logical conn remote confirm timeout" — server did not answer the
  channel/AccountPair confirmation.
- 15035-family: P2P/hotspot conflicts (channel confirm codes).

### Business services in TrustedDeviceInfo (verified 2026-08-01)

A phone's device-info record carries `business_services` (TrustedDeviceInfoFrame
field 14) with 42 entries on a HyperOS phone. Entry schema (recovered from a
live exchange):

```
BusinessServiceInfoFrame {
  1: service_name   (string)
  2: package_name   (string)
  3: service_data   (bytes, e.g. [0x01] for universalClipboard)
  4: flag           (optional varint)
}
```

The phone's UniversalClipboardService only treats a peer as a clipboard target
when its merged record contains `universalClipboard` under the peer-type
package: `com.milink.service` for Android devices, `pcmanager` for PCs. A
Linux PC must therefore include at least:

```
{ service_name: "universalClipboard", package_name: "pcmanager",
  service_data: [1] }
```

in every TrustedDeviceInfoFrame it sends (both directions). The phone's filter
evaluation (`pcmanager:universalClipboard`) then matches, and its
UniversalClipboardService opens a channel to the PC (observed
`LogiConnClient::RequestConnection ... service_name=pcmanager:universalClipboard`).

The phone's service records also carry `sync_cloud` and `trusted_types`
fields; the service map itself is built from the device-info merge (the
AppData 0x26 TLVs alone do not populate it for a PC).

### Listener persistence requirement

The phone's SyncManager retries grow to ~11 minutes (`retry_delay=656100`)
after failures and its sync task exhausts ("no need retry") after repeated
fails. A short-lived KCP listener whose advertisement disappears mid-backoff
never sees the phone again. The inbound listener must stay up indefinitely
and re-register the Lyra advertisement with a fresh state version every
~30 seconds so the phone's merge and sync task re-arm.

### Device-info merge acceptance (verified 2026-08-01)

The phone merged our TrustedDeviceInfoInner (observed `PrintServicesInfo`
with `key=pcmanager:universalClipboard, app_name='pcmanager',
service_data='01'`) and its UniversalClipboardService reported us online
(`onServiceOnline:BusinessServiceInfo{universalClipboard, pcmanager, [1]}`)
after ALL of the following were in place:

1. `business_services` populated in our TrustedDeviceInfoFrame
   (`{universalClipboard, pcmanager, [1]}` at minimum).
2. The inbound server pushes its own device-info REQUEST after the channel
   connects (`send_initial_networking`), completing the bidirectional
   exchange (the phone's SyncManager merges our record only then).
3. `kcp_port` and `ip` fields of the TrustedDeviceInfoFrame filled: the
   phone's channel layer resolves the peer address from these; empty values
   make its channel request fail with 15011 ("logical conn no device link
   addr").
4. The reciprocal SyncInfo echoes the peer's REQUEST service name (not the
   sync-info's), and request validation accepts both `00150323` and
   `pcmanager:universalClipboard`.

### Channel-layer address resolution (resolved)

The phone's `UniversalClipboardService` (`Client.java` / `ClientChannelManager.java`)
opens a channel using `trustedDeviceInfo.getDeviceId()`, which NetBus resolves
against the 8-character uppercase hex discovery device ID (`device_id_short_hex`).
`TrustedDeviceInfoFrame.device_id` (tag 3) and `PhysConn` `DeviceInfo.device_id`
must both carry this 8-character uppercase hex ID (`profile.device_id_short_hex()`)
with `device_type = 4` (`PC`). Sending a 36-character UUID in `TrustedDeviceInfoFrame`
caused the phone's `LogiConnClient::RequestConnection` lookup to miss the mDNS
`wifi_lan1` link address (`15011 "logical conn no device link addr"`).

### D2D key persistence across Auth and AccountPair stages (resolved)

During phone-initiated `DeviceAuth` (`Auth4 -> AccountPair4`), the phone's
`ClientAuthHandler::OnDeviceAuthFinished` persists the Auth-stage session key
immediately upon `Auth` completion. The inbound server records the Auth-stage
session key right after `handle_client_payload` completes `WaitAuthClientFinished`
(preserving the Auth-stage `peer_key_index` separately from the subsequent
`AccountPair` `peer_key_index`), and falls back across all stored `D2dKeyRecord`s
for the peer during quick-connect decryption.

## Business services implemented on the Linux peer (2026-10)

All of the following are recovered from `com.milink.service` and
`com.miui.mishare.connectivity` and implemented under `rust/src/services`:

### Legacy PC MiShare HTTP API (`file_transfer::pc_http`)

Recovered from `com.miui.mishare.connectivity.pc.send.b` / `g` and
`p079n1.a`:

| Request | Method | Required parameters | Reply |
| --- | --- | --- | --- |
| `/api/1.0/fileinfo` | GET | `user`, `task` | `{status:0,version:"1",data:[{name,size,id,md5,type}]}` |
| `/api/1.0/file` | GET | `user`, `task`, `id` | file bytes with `content-disposition: attachment;filename=…` |
| `/api/1.0/report` | POST | `user`, `task` | `{status:0,data:{action:0,…}}`; body `{code,id,cur,total,…}` |
| `/api/1.0/taskcomplete` | POST | `user`, `task` | `{status:0,data:{action,nexttaskid,nexttaskfilecnt}}` |
| `/api/1.0/fileverify` | POST | `user`, `task` | `{status:0}` or `status:9` (md5 mismatch) |

Status codes (`p079n1.a`): 0 ok, 1 HTTP method error, 2 lack necessary info,
3 user or task wrong (HTTP 404), 4 permission deny, 5 file opened, 6 file
not exist (404), 7 file operate fail, 8 user canceled (404), 9 md5 verify
fail (HTTP 200). A second concurrent task is rejected with `127`, matching
`b.java`. POST bodies are the `model.e<T>` envelope `{status, data:{…}}`
(report `data.code` = 2/3/4/5/8, verify `data:{id,md5}`, complete uses the
envelope `status`). `fileinfo` is flat: `{status, version, data:[…]}`.

Netty push endpoints (`D1/l.java`): `/download?taskId=…` (file bytes),
`/thumbnail?taskId=…` (`application/octet-stream`). `/websocket` is RFC 6455
with **action/ack text frames**, not JSON:
`action:<seq>:<name>?<json>` from the sender (`versionNegotiation`,
`sendRequest`, `status`) and `ack:<seq>:<name>?<json>` from the PC. Client
`status.type` 1 = completed, 2 = error, 3 = canceled; the server ACKs every
client action.

Pull direction follows `pc.receive.e`: fileinfo → file → report →
fileverify → taskcomplete.

### MiShare control-frame policy

`FileSendRequest` (tag 1), `PreCheck` (9), `SendVerify` (11),
`CancelResponse.session_count` (4) and `BackgroundWait` (15) consult the
process-wide `TransferPolicy`, so a host can answer busy (`127`), timeout
(`5`) or reject instead of always accepting.

### `notifi_trans` (notification forwarding)

Named MessageCenter topic (`0xFE` dynamic record, name in `baseData`).
Payload is Gson `MessageEntity{className, methodName, data}`; methods
`sub`/`un_sub`/`query`/`exc_key`/`ack_key`/`handle`/`trans`.
`app_list` items are `SubscriptionAppInfo{packageName, firstInstallTime}`
objects. `sub_callback`/`un_sub_callback`/`query_callback` use
`methodName="result"` with `data={code, result:[…]}` (query result items are
`{packageName}`). `key_callback` success uses `methodName="success"` with
`data={result:{encryptionKey, encryptionNumber}}`; failure uses
`methodName="error"` with `{code, error}`. `ack_key`, `handle` and
`trans` are fire-and-forget, and `handle`/`trans` carry a
`NotificationMessage` (category/content/title/packageName/deviceName/
senderDeviceId/targetDeviceId/notificationId/notificationKey/verifyCode/
timestamp…). BLE-capable peers send an empty `baseData` and
`msgDataType=1` (SUPPORT_LINK), which the fragment reassembler handles.

### `shared_channel` businesses

`shared_channel` (`ServerChannelOptions(48)`) fans payloads to registered
businesses. On the wire (`SharedChannelImpl.java`), `resolvePacket` prepends a
1-byte caller ID (`1` = `headset`, `2` = `deviceprofile`, `3` = `ringfind`,
`4` = `headsetResponse`, `5` = `deviceprofileResponse`, `6` = `ringfindResponse`,
`7` = `open_note`, `8` = `open_camera_sharing`) before `Packet.fromBytes(data)`,
and `buildIntent` strips `data[0]` before populating `EXTRA_SHARE_CHANNEL_DATA`.
Confirmed business payloads (after the 1-byte caller ID):

* **deviceprofile** (ServiceType 128): request `[0x00, serviceType]`,
  response `[0x01, serviceType, battery, chargingState, 0, 0, 0, 0, 0, 0]` (10
  bytes on Android when `serviceType & 0x80` is set; 4- and 10-byte forms are
  both accepted). `InitialSync` gates callers with a timeout.
* **ringfind**: start/stop/getStatus command bytes plus status codes
  (100 ringing/started, 101 idle/stopped, 300 failed, 301 focus lost,
  302 timeout, 303 aborted, 304 stop-service; `STOP_SERVICE` stops silently
  without sending a response packet).

### Channel resource lock and virtual paste

`ResourceLockManager` reproduces `RequireChannelLockTask` (5 s timeout,
`universalClipboard` resource per device, revoke notifications).
`VirtualPasteEvent` pulls a remote history item over the existing channel
RPC with a 20 s timeout and start/progress/finish callbacks.
`ThumbnailSyncController` serialises remote thumbnail-list syncs (one in
flight per device, queue capacity 256, WLAN/P2P inline, BLE background).

### Messenger, handoff, KV sync, AI actions

* `CrossDeviceMessenger` (`miMessenger`): `Packet{protoVersion, fromDevice,
  timestamp, category, seqId, type, responseCode, content}` with a category
  router.
* `miHandoff`: `MessagePacket{path, message_data}` carrying start-task,
  start-cast, cast-result, link-info, transfer-result and state-data
  payloads.
* `DistDatabaseService`: distributed KV `Packet`/`SyncData` with
  last-write-wins tombstones and per-device watermarks.
* `aiAction`: aiot-spec-v3 URNs (`start/stop-mirror-cast`,
  `start-scan-mirror-device`, `start/stop-audio-cast`,
  `start-scan-audio-device`), JSON results `{status,msg[,devices]}`.
* MIUI+ capability entry `pc=mpa` (audio-to-PC) is only advertised when an
  audio receiver is wired. The phone-side MiPlay audio transport
  (`CMD_TYPE_*`/`DATATYPE_*` in `MiPlayAudioService`) is a separate protocol;
  the local receiver is a host PCM sink and the action reports the real bind
  result instead of a speculative success.
* Cast (`MirrorCastManager`): the APK reports `cast_protocol`
  (`lyra_lan`, `miplay`, AirPlay, Miracast, DLNA) and delegates media to the
  bundled standard-protocol receivers. The Linux peer therefore models
  protocol selection plus a host-injected `CastSink`; start fails with
  `NoSink` when no AirPlay/Miracast/DLNA receiver is wired. There is no Xiaomi
  protobuf cast negotiation.
* Cross-screen input (`SynergyController`/`MiuiSynergySdk`) is an Android
  Binder service with no LAN wire format in the decompiled APK. The Linux
  input-injection API (uinput) is host-side only and is not registered as an
  interconnect service.
* Lyra team-upgrade sessions persist `/session.json` with dispatcher and
  handler roles (`session://mi.com/team_upgrade`).

### IDM RPC channels

`AppRpcChannel` TCP (1) and CoAP (3) are implemented: `continuity::idm::coap`
carries RFC 7252 confirmable requests with `Uri-Path`/`Content-Format`
options, and `continuity::idm::rmi` decodes `RMIBasicDataType` wrappers
(Boolean/Double/Float/Integer/Long/String) and dispatches by method id.
MPP (2) is Xiaomi-proprietary and has no published framing.

Local interface classification (`transport::local_medium`) maps Linux
interface names to `MediumType` bits (WLAN/ETHERNET/USB/P2P/CELLULAR/REMOTE),
so the advertised medium mask reflects the host instead of assuming Wi-Fi.

### Hardware-limited surfaces (not implementable on a stock Linux desktop)

* AirDrop (`sharop/awdl`): requires the `xos0` AWDL interface, channel 149
  and Apple's TLS/plist endpoints. Linux has no AWDL; the equivalent would
  be a separate AFP/AirDrop bridge.
* NFC one-tap (`UnionT3T`/`UnionT4T` HCE): needs an NFC controller with host
  card emulation.
* UWB / BLE channel-sounding ranging: needs UWB hardware; the constants and
  `Endpoint` fields are modelled but never populated.
* DFS data channel: `SambaUserInfo` negotiation and the `smb://` share model
  are implemented (`services::dfs`), but remote file access itself is SMB2 to
  the phone's Samba share; this crate has no SMB stack, so the data channel
  is an injected backend and lists report `NoDataChannel` until one is
  provided.
* ANCS notification source and Xiaomi cloud relay require a wearable
  pairing / cloud session respectively.
* Android AppFunction endpoints (`MiLink*AppFunctions`) are Binder services
  with no wire protocol; the Linux peer exposes the same operations through
  the JSON service API instead.
