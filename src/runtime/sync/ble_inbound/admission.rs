//! BLE 剪贴板主动连接的候选准入与对端拒连冷却。广播证据按端点不透明标识保存，不从名称或系统连接态继承。

use crate::bluetooth::{
    ble_scanner::XiaomiBleAdvertisement,
    driver_api::{BleEndpoint, BlePeripheralId},
};
use crate::continuity::discovery::mdns::supports_ble_automatic_session_type;
use crate::runtime::sync::devices::peer_did_for_short_id_in_account;
use crate::runtime::Runtime;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// 与广播长文本状态的有效期一致；停播后只有同端点的认证设备信息交换才能续期。
const OBSERVATION_TTL: Duration = Duration::from_secs(600);
const PEER_DISCONNECT_COOLDOWN: Duration = Duration::from_secs(120);

pub(super) fn clipboard_source_device_type(device_type: Option<u8>) -> &'static str {
    crate::continuity::device_type::source_label(u32::from(device_type.unwrap_or(0)))
}

#[derive(Clone)]
struct Observation {
    short_id: String,
    device_type: Option<u8>,
    uid_hash: Option<[u8; 2]>,
    account_generation: u64,
    seen_at: Instant,
}

fn is_valid_canonical_short_id(id: &str) -> bool {
    id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_legacy_short_id(id: &str) -> bool {
    id.len() == 6 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Observation {
    fn admitted_type(
        &self,
        local_id: &str,
        current_generation: u64,
        expected_hash: Option<[u8; 2]>,
        now: Instant,
        known_peer: impl FnOnce() -> bool,
    ) -> Option<u8> {
        let device_type = self.device_type?;
        if !supports_ble_automatic_session_type(u32::from(device_type))
            || self.short_id.eq_ignore_ascii_case(local_id)
            || self.account_generation != current_generation
            || now.saturating_duration_since(self.seen_at) >= OBSERVATION_TTL
        {
            return None;
        }
        // 3 字节（6 位 hex）旧版广播仅允许严格命中当前账号 2 字节哈希，禁止无哈希兜底。
        let allowed = if self.short_id.len() == 6 {
            expected_hash.is_some_and(|hash| self.uid_hash == Some(hash))
        } else if self.short_id.len() == 8 {
            // 两字节账号哈希只筛选候选，真正信任仍须由 GATT 应用层认证确认。
            expected_hash.is_some_and(|hash| self.uid_hash == Some(hash)) || known_peer()
        } else {
            false
        };
        allowed.then_some(device_type)
    }
}

#[derive(Default)]
struct AdmissionState {
    endpoints: HashMap<BlePeripheralId, Observation>,
    refused_until: HashMap<String, (u64, Instant)>,
    /// 单源已认证别名表：`6 位大写旧广播 ID -> (account_generation, 8 位大写规范短 ID)`。
    verified_aliases: HashMap<String, (u64, String)>,
}

impl AdmissionState {
    fn resolve_id(&self, raw_id: &str, generation: u64) -> String {
        let upper = raw_id.trim().to_ascii_uppercase();
        if let Some((owner_gen, canonical)) = self.verified_aliases.get(&upper) {
            if *owner_gen == generation {
                return canonical.clone();
            }
        }
        upper
    }

    fn observe(&mut self, adv: &XiaomiBleAdvertisement, generation: u64, now: Instant) {
        let Some(endpoint) = adv.endpoint.as_ref() else {
            return;
        };
        let Some(id) = adv
            .id_hash
            .as_deref()
            .filter(|id| id.len() == 4 || id.len() == 3)
        else {
            self.endpoints.remove(&endpoint.peripheral_id);
            return;
        };
        let raw_id = hex::encode_upper(id);
        let short_id = if id.len() == 3 {
            let resolved = self.resolve_id(&raw_id, generation);
            if resolved.len() == 8 {
                resolved
            } else {
                // 同一端点已有新鲜且同账号/同哈希/同类型的 8 位观测时，不被 3 字节旧广播降级。
                if let Some(existing) = self.endpoints.get_mut(&endpoint.peripheral_id) {
                    if existing.short_id.len() == 8
                        && existing.account_generation == generation
                        && now.saturating_duration_since(existing.seen_at) < OBSERVATION_TTL
                        && existing.uid_hash == adv.uid_hash
                        && existing.device_type == adv.device_type
                    {
                        existing.seen_at = now;
                        return;
                    }
                }
                raw_id
            }
        } else {
            raw_id
        };
        self.endpoints.insert(
            endpoint.peripheral_id.clone(),
            Observation {
                short_id,
                device_type: adv.device_type,
                uid_hash: adv.uid_hash,
                account_generation: generation,
                seen_at: now,
            },
        );
    }

    fn observation(&self, device_id: &str, endpoint: &BleEndpoint) -> Option<&Observation> {
        self.endpoints
            .get(&endpoint.peripheral_id)
            .filter(|entry| entry.short_id.eq_ignore_ascii_case(device_id))
    }

    fn bind_verified_alias(
        &mut self,
        legacy_id: &str,
        canonical_id: &str,
        target_endpoint: &BleEndpoint,
        actual_endpoint: &BleEndpoint,
        generation: u64,
        device_type: u8,
        now: Instant,
    ) {
        let canonical_upper = canonical_id.trim().to_ascii_uppercase();
        if !is_valid_canonical_short_id(&canonical_upper) {
            return;
        }
        let legacy_upper = legacy_id.trim().to_ascii_uppercase();
        if is_valid_legacy_short_id(&legacy_upper) && legacy_upper != canonical_upper {
            self.verified_aliases
                .insert(legacy_upper.clone(), (generation, canonical_upper.clone()));
        }
        for ep in [target_endpoint, actual_endpoint] {
            if let Some(entry) = self.endpoints.get_mut(&ep.peripheral_id) {
                if entry.account_generation == generation
                    && entry.device_type == Some(device_type)
                    && (entry.short_id.eq_ignore_ascii_case(&legacy_upper)
                        || entry.short_id.eq_ignore_ascii_case(&canonical_upper))
                {
                    entry.short_id = canonical_upper.clone();
                    entry.seen_at = now;
                }
            }
        }
    }

    fn confirm_activity(
        &mut self,
        device_id: &str,
        endpoint: &BleEndpoint,
        generation: u64,
        device_type: u8,
        now: Instant,
    ) {
        let resolved = self.resolve_id(device_id, generation);
        if let Some(entry) = self.endpoints.get_mut(&endpoint.peripheral_id) {
            if entry.short_id.eq_ignore_ascii_case(&resolved)
                && entry.account_generation == generation
                && entry.device_type == Some(device_type)
            {
                entry.seen_at = now;
            }
        }
    }

    fn cooling_down(&self, device_id: &str, generation: u64, now: Instant) -> bool {
        let resolved = self.resolve_id(device_id, generation);
        self.refused_until
            .get(&resolved)
            .is_some_and(|(owner, until)| *owner == generation && now < *until)
    }

    fn refuse(&mut self, device_id: &str, generation: u64, now: Instant) {
        let resolved = self.resolve_id(device_id, generation);
        self.refused_until
            .insert(resolved, (generation, now + PEER_DISCONNECT_COOLDOWN));
    }

    fn expire(&mut self, generation: u64, now: Instant) {
        self.endpoints.retain(|_, entry| {
            entry.account_generation == generation
                && now.saturating_duration_since(entry.seen_at) < OBSERVATION_TTL
        });
        self.refused_until
            .retain(|_, (owner, until)| *owner == generation && now < *until);
        self.verified_aliases
            .retain(|_, (owner, _)| *owner == generation);
    }
}

#[derive(Clone)]
pub(in crate::runtime) struct BleAdmission {
    state: Arc<Mutex<AdmissionState>>,
    run_generation: u64,
    sdk_generation: u64,
}

impl BleAdmission {
    pub(super) fn new(run_generation: u64, sdk_generation: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(AdmissionState::default())),
            run_generation,
            sdk_generation,
        }
    }

    pub(super) fn observe(&self, runtime: &Runtime, adv: &XiaomiBleAdvertisement, observed_at: Instant) {
        if let Ok(mut state) = self.state.lock() {
            state.observe(adv, runtime.account_session_generation(), observed_at);
        }
    }

    /// 将观测到的 3 字节旧广播 ID 按当前账号已认证别名表归一为 8 位规范短 ID。
    pub(super) fn resolve_device_id(&self, runtime: &Runtime, raw_device_id: &str) -> String {
        let generation = runtime.account_session_generation();
        self.state.lock().map_or_else(
            |_| raw_device_id.trim().to_ascii_uppercase(),
            |state| state.resolve_id(raw_device_id, generation),
        )
    }

    /// 绑定经 X.509/D2D 认证确认的 6 位旧广播 ID 到 8 位规范短 ID，并原地提升端点观测身份。
    pub(super) fn bind_verified_alias(
        &self,
        legacy_id: &str,
        canonical_id: &str,
        target_endpoint: &BleEndpoint,
        actual_endpoint: &BleEndpoint,
        generation: u64,
        device_type: u8,
    ) {
        if let Ok(mut state) = self.state.lock() {
            state.bind_verified_alias(
                legacy_id,
                canonical_id,
                target_endpoint,
                actual_endpoint,
                generation,
                device_type,
                Instant::now(),
            );
        }
    }

    /// 在入队及实际建链前检查同一设备、同一端点的广播证据及当前账号。
    /// 已知对端的密钥记录也必须属于当前账号，退登后不能复用旧账号凭据。
    pub(in crate::runtime) fn admitted_type(
        &self,
        runtime: &Runtime,
        device_id: &str,
        endpoint: &BleEndpoint,
    ) -> Option<u8> {
        let generation = runtime.account_session_generation();
        let (resolved_id, observation) = {
            let state = self.state.lock().ok()?;
            let resolved = state.resolve_id(device_id, generation);
            let obs = state.observation(&resolved, endpoint)?.clone();
            (resolved, obs)
        };
        let uid = runtime
            .account
            .credential
            .lock()
            .ok()?
            .as_ref()
            .filter(|token| {
                token.sid == crate::continuity::identity::account::XIAOMI_ACCOUNT_SID
                    && !token.user_id.is_empty()
                    && !token.service_token.is_empty()
                    && token.service_token != "EXPIRED"
            })?
            .user_id
            .clone();
        let expected_hash = *runtime.account.same_account_hash.lock().ok()?;
        let device_type = observation.admitted_type(
            &hex::encode_upper(runtime.local_ble_short_id()),
            generation,
            expected_hash,
            Instant::now(),
            || {
                peer_did_for_short_id_in_account(&runtime.identity_data_dir(), &resolved_id, &uid)
                    .is_some()
            },
        )?;
        (runtime.account_session_generation() == generation
            && runtime
                .transport
                .ble_run_state
                .is_current(self.run_generation)
            && runtime.transport.ble_roles.generation() == Some(self.sdk_generation)
            && !runtime.is_closed())
        .then_some(device_type)
    }

    pub(super) fn can_connect(
        &self,
        runtime: &Runtime,
        device_id: &str,
        endpoint: &BleEndpoint,
    ) -> bool {
        let generation = runtime.account_session_generation();
        let cooling_down = self.state.lock().map_or(true, |state| {
            state.cooling_down(device_id, generation, Instant::now())
        });
        !cooling_down && self.admitted_type(runtime, device_id, endpoint).is_some()
    }

    /// 认证后的同设备信息交换可证明已有端点仍然有效，但不能凭此创建未知端点或推断类型。
    pub(super) fn confirm_activity(
        &self,
        device_id: &str,
        endpoint: &BleEndpoint,
        generation: u64,
        device_type: u8,
    ) {
        if let Ok(mut state) = self.state.lock() {
            state.confirm_activity(device_id, endpoint, generation, device_type, Instant::now());
        }
    }

    /// 对端主动结束会话时按设备冷却，新的广告或 RPA 轮换不应绕过冷却。
    pub(super) fn peer_disconnected(&self, account_generation: u64, device_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.refuse(device_id, account_generation, Instant::now());
        }
    }

    pub(super) fn expire(&self, runtime: &Runtime, now: Instant) {
        if let Ok(mut state) = self.state.lock() {
            state.expire(runtime.account_session_generation(), now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(
        device_type: Option<u8>,
        uid_hash: Option<[u8; 2]>,
        now: Instant,
    ) -> Observation {
        Observation {
            short_id: "AABBCCDD".into(),
            device_type,
            uid_hash,
            account_generation: 1,
            seen_at: now,
        }
    }

    #[test]
    fn only_mobile_types_with_current_account_or_known_peer_are_admitted() {
        let now = Instant::now();
        for device_type in [
            None,
            Some(0),
            Some(3),
            Some(4),
            Some(5),
            Some(19),
            Some(255),
        ] {
            assert_eq!(
                observation(device_type, Some([1, 2]), now).admitted_type(
                    "11223344",
                    1,
                    Some([1, 2]),
                    now,
                    || true
                ),
                None
            );
        }
        for device_type in [1, 2] {
            let phone = observation(Some(device_type), Some([1, 2]), now);
            assert_eq!(
                phone.admitted_type("11223344", 1, Some([1, 2]), now, || false),
                Some(device_type)
            );
            assert_eq!(
                phone.admitted_type("11223344", 1, Some([1, 3]), now, || false),
                None
            );
            assert_eq!(
                phone.admitted_type("11223344", 1, None, now, || false),
                None
            );
            assert_eq!(
                phone.admitted_type("11223344", 1, None, now, || true),
                Some(device_type)
            );
            assert_eq!(
                phone.admitted_type("AABBCCDD", 1, Some([1, 2]), now, || true),
                None
            );
            assert_eq!(
                phone.admitted_type("11223344", 2, Some([1, 2]), now, || true),
                None
            );
            assert_eq!(
                phone.admitted_type("11223344", 1, Some([1, 2]), now + OBSERVATION_TTL, || true),
                None
            );
        }
        assert_eq!(
            observation(Some(1), None, now).admitted_type("11223344", 1, None, now, || false),
            None
        );
    }

    #[test]
    fn refusal_cooldown_is_per_device_and_account_generation() {
        let now = Instant::now();
        let mut state = AdmissionState::default();
        state.refuse("AABBCCDD", 1, now);
        assert!(state.cooling_down("aabbccdd", 1, now + Duration::from_secs(119)));
        assert!(!state.cooling_down("11223344", 1, now));
        assert!(!state.cooling_down("AABBCCDD", 2, now));
        assert!(!state.cooling_down("AABBCCDD", 1, now + PEER_DISCONNECT_COOLDOWN));
    }

    #[test]
    fn endpoint_replacement_and_expiration_do_not_inherit_old_identity() {
        use crate::bluetooth::driver_api::{BleAddress, BleAddressKind, BleEndpointScope};

        let now = Instant::now();
        let mut state = AdmissionState::default();
        let scope = BleEndpointScope::default();
        let address = BleAddress::default();
        let endpoint = scope.address_endpoint(address, BleAddressKind::Random);
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [5, 6],
            "示例设备",
            &[],
        );
        bytes[2] = 1;
        let mut adv = XiaomiBleAdvertisement::parse_fcc0(address, None, &bytes).unwrap();
        adv.endpoint = Some(endpoint.clone());
        state.observe(&adv, 1, now);
        assert!(state.observation("01020304", &endpoint).is_some());
        adv.id_hash = Some(vec![4, 3, 2, 1]);
        adv.device_type = None;
        state.observe(&adv, 1, now);
        assert!(state.observation("01020304", &endpoint).is_none());
        assert_eq!(
            state.observation("04030201", &endpoint).unwrap().device_type,
            None
        );
        state.expire(2, now);
        assert!(state.observation("04030201", &endpoint).is_none());
        state.observe(&adv, 2, now);
        state.expire(2, now + OBSERVATION_TTL);
        assert!(state.observation("04030201", &endpoint).is_none());
    }

    #[test]
    fn confirmed_device_info_renews_only_the_matching_current_endpoint() {
        use crate::bluetooth::driver_api::{BleAddress, BleAddressKind, BleEndpointScope};

        let now = Instant::now();
        let scope = BleEndpointScope::default();
        let address = BleAddress::default();
        let endpoint = scope.address_endpoint(address, BleAddressKind::Random);
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [5, 6],
            "示例设备",
            &[],
        );
        bytes[2] = 1;
        let mut adv = XiaomiBleAdvertisement::parse_fcc0(address, None, &bytes).unwrap();
        adv.endpoint = Some(endpoint.clone());
        let mut state = AdmissionState::default();
        state.observe(&adv, 1, now);
        let later = now + Duration::from_secs(100);
        state.confirm_activity("01020304", &endpoint, 2, 1, later);
        state.confirm_activity("01020304", &endpoint, 1, 4, later);
        state.confirm_activity("04030201", &endpoint, 1, 1, later);
        assert_eq!(state.observation("01020304", &endpoint).unwrap().seen_at, now);
        state.confirm_activity("01020304", &endpoint, 1, 1, later);
        state.expire(1, now + OBSERVATION_TTL);
        assert_eq!(
            state.observation("01020304", &endpoint).unwrap().seen_at,
            later
        );
    }

    #[test]
    fn opaque_macos_endpoint_without_address_is_admitted_and_isolated_by_scope() {
        use crate::bluetooth::driver_api::{BleAddress, BleAddressKind, BleEndpointScope};

        let now = Instant::now();
        let scope_a = BleEndpointScope::default();
        let scope_b = BleEndpointScope::default();
        let native_uuid = vec![0xAA; 16];
        let endpoint_a = scope_a.issue(native_uuid.clone(), None, BleAddressKind::Unknown);
        let endpoint_b = scope_b.issue(native_uuid, None, BleAddressKind::Unknown);
        assert_eq!(endpoint_a.address, None);

        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [5, 6],
            "示例手机",
            &[],
        );
        bytes[2] = 1;
        let mut adv = XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes).unwrap();
        adv.endpoint = Some(endpoint_a.clone());

        let mut state = AdmissionState::default();
        state.observe(&adv, 1, now);
        assert!(state.observation("01020304", &endpoint_a).is_some());
        // 不同签发域即便使用相同原生字节，也不能查询或续期另一域的观测记录。
        assert!(state.observation("01020304", &endpoint_b).is_none());

        let later = now + Duration::from_secs(120);
        state.confirm_activity("01020304", &endpoint_b, 1, 1, later);
        assert_eq!(state.observation("01020304", &endpoint_a).unwrap().seen_at, now);

        state.confirm_activity("01020304", &endpoint_a, 1, 1, later);
        assert_eq!(
            state.observation("01020304", &endpoint_a).unwrap().seen_at,
            later
        );
    }

    #[test]
    fn legacy_three_byte_adv_requires_strict_uid_hash_and_mobile_type() {
        let now = Instant::now();
        let legacy_phone = Observation {
            short_id: "A1B2C3".into(),
            device_type: Some(1),
            uid_hash: Some([0x12, 0x34]),
            account_generation: 1,
            seen_at: now,
        };
        // 同账号哈希匹配且为手机类型 -> 允许作为候选准入。
        assert_eq!(
            legacy_phone.admitted_type("11223344", 1, Some([0x12, 0x34]), now, || false),
            Some(1)
        );
        // 哈希不匹配或缺少哈希时，即便 known_peer 为真也绝不允许 3 字节旧广播通过。
        assert_eq!(
            legacy_phone.admitted_type("11223344", 1, Some([0x99, 0x88]), now, || true),
            None
        );
        assert_eq!(
            legacy_phone.admitted_type("11223344", 1, None, now, || true),
            None
        );
        let no_hash = Observation {
            uid_hash: None,
            ..legacy_phone.clone()
        };
        assert_eq!(
            no_hash.admitted_type("11223344", 1, Some([0x12, 0x34]), now, || true),
            None
        );
        // 非手机/平板类型拒绝。
        let pc_type = Observation {
            device_type: Some(3),
            ..legacy_phone
        };
        assert_eq!(
            pc_type.admitted_type("11223344", 1, Some([0x12, 0x34]), now, || true),
            None
        );
    }

    #[test]
    fn verified_alias_promotes_legacy_endpoint_and_expires_on_account_change() {
        use crate::bluetooth::driver_api::{BleAddress, BleAddressKind, BleEndpointScope};

        let now = Instant::now();
        let scope = BleEndpointScope::default();
        let endpoint = scope.issue(vec![0xCC; 16], None, BleAddressKind::Unknown);
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [0x55, 0x66],
            "示例手机",
            &[],
        );
        bytes[2] = 1;
        let mut adv = XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes).unwrap();
        adv.id_hash = Some(vec![0xAA, 0xBB, 0xCC]);
        adv.endpoint = Some(endpoint.clone());

        let mut state = AdmissionState::default();
        state.observe(&adv, 1, now);
        assert!(state.observation("AABBCC", &endpoint).is_some());
        assert!(state.observation("DEADBEEF", &endpoint).is_none());

        let promoted_at = now + Duration::from_secs(10);
        state.bind_verified_alias("aabbcc", "deadbeef", &endpoint, &endpoint, 1, 1, promoted_at);
        assert_eq!(state.resolve_id("aabbcc", 1), "DEADBEEF");
        assert!(state.observation("DEADBEEF", &endpoint).is_some());
        assert!(state.observation("AABBCC", &endpoint).is_none());

        // 绑定别名后再次收到 3 字节旧广播仍保持 8 位规范短 ID，不降级。
        let next_tick = promoted_at + Duration::from_secs(5);
        state.observe(&adv, 1, next_tick);
        assert_eq!(
            state.observation("DEADBEEF", &endpoint).unwrap().seen_at,
            next_tick
        );

        // 拒连冷却按别名归一化生效，3 字节旧 ID 无法绕过冷却。
        state.refuse("DEADBEEF", 1, next_tick);
        assert!(state.cooling_down("AABBCC", 1, next_tick + Duration::from_secs(1)));

        // 账号切换后旧代次别名失效并被 expire 清理。
        assert_eq!(state.resolve_id("AABBCC", 2), "AABBCC");
        state.expire(2, next_tick);
        assert!(state.observation("DEADBEEF", &endpoint).is_none());
    }

    #[test]
    fn legacy_three_byte_packet_does_not_downgrade_fresh_four_byte_observation() {
        use crate::bluetooth::driver_api::{BleAddress, BleAddressKind, BleEndpointScope};

        let now = Instant::now();
        let scope = BleEndpointScope::default();
        let endpoint = scope.issue(vec![0xDD; 16], None, BleAddressKind::Unknown);
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [0x11, 0x22, 0x33, 0x44],
            [0x77, 0x88],
            "示例手机",
            &[],
        );
        bytes[2] = 1;
        let mut adv_v2 = XiaomiBleAdvertisement::parse_fcc0(BleAddress::default(), None, &bytes).unwrap();
        adv_v2.endpoint = Some(endpoint.clone());

        let mut state = AdmissionState::default();
        state.observe(&adv_v2, 1, now);
        assert!(state.observation("11223344", &endpoint).is_some());

        // 同一端点随后收到 3 字节旧包（同账号代次、同哈希、同类型）只续期，不降级为 6 位。
        let mut adv_legacy = adv_v2.clone();
        adv_legacy.id_hash = Some(vec![0xAA, 0xBB, 0xCC]);
        let later = now + Duration::from_secs(30);
        state.observe(&adv_legacy, 1, later);
        assert!(state.observation("AABBCC", &endpoint).is_none());
        assert_eq!(
            state.observation("11223344", &endpoint).unwrap().seen_at,
            later
        );
    }
}
