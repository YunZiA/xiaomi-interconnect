//! BLE 剪贴板主动连接的候选准入与对端拒连冷却。广播证据按地址保存，不从名称或系统连接态继承。

use crate::bluetooth::{ble_scanner::XiaomiBleAdvertisement, driver_api::BleAddress as Address};
use crate::continuity::discovery::mdns::supports_automatic_session_type;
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
        if !supports_automatic_session_type(u32::from(device_type))
            || self.short_id.eq_ignore_ascii_case(local_id)
            || self.account_generation != current_generation
            || now.saturating_duration_since(self.seen_at) >= OBSERVATION_TTL
        {
            return None;
        }
        // 两字节账号哈希只筛选候选，真正信任仍须由 GATT 应用层认证确认。
        (expected_hash.is_some_and(|hash| self.uid_hash == Some(hash)) || known_peer())
            .then_some(device_type)
    }
}

#[derive(Default)]
struct AdmissionState {
    endpoints: HashMap<Address, Observation>,
    refused_until: HashMap<String, (u64, Instant)>,
}

impl AdmissionState {
    fn observe(&mut self, adv: &XiaomiBleAdvertisement, generation: u64, now: Instant) {
        let Some(id) = adv.id_hash.as_deref().filter(|id| id.len() == 4) else {
            self.endpoints.remove(&adv.address);
            return;
        };
        self.endpoints.insert(
            adv.address,
            Observation {
                short_id: hex::encode_upper(id),
                device_type: adv.device_type,
                uid_hash: adv.uid_hash,
                account_generation: generation,
                seen_at: now,
            },
        );
    }

    fn observation(&self, device_id: &str, address: Address) -> Option<&Observation> {
        self.endpoints
            .get(&address)
            .filter(|entry| entry.short_id.eq_ignore_ascii_case(device_id))
    }

    fn confirm_activity(
        &mut self,
        device_id: &str,
        address: Address,
        generation: u64,
        device_type: u8,
        now: Instant,
    ) {
        if let Some(entry) = self.endpoints.get_mut(&address) {
            if entry.short_id.eq_ignore_ascii_case(device_id)
                && entry.account_generation == generation
                && entry.device_type == Some(device_type)
            {
                entry.seen_at = now;
            }
        }
    }

    fn cooling_down(&self, device_id: &str, generation: u64, now: Instant) -> bool {
        self.refused_until
            .get(&device_id.to_ascii_uppercase())
            .is_some_and(|(owner, until)| *owner == generation && now < *until)
    }

    fn refuse(&mut self, device_id: &str, generation: u64, now: Instant) {
        self.refused_until.insert(
            device_id.to_ascii_uppercase(),
            (generation, now + PEER_DISCONNECT_COOLDOWN),
        );
    }

    fn expire(&mut self, generation: u64, now: Instant) {
        self.endpoints.retain(|_, entry| {
            entry.account_generation == generation
                && now.saturating_duration_since(entry.seen_at) < OBSERVATION_TTL
        });
        self.refused_until
            .retain(|_, (owner, until)| *owner == generation && now < *until);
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

    /// 在入队及实际建链前检查同一设备、同一地址的广播证据及当前账号。
    /// 已知对端的密钥记录也必须属于当前账号，退登后不能复用旧账号凭据。
    pub(in crate::runtime) fn admitted_type(
        &self,
        runtime: &Runtime,
        device_id: &str,
        address: Address,
    ) -> Option<u8> {
        let generation = runtime.account_session_generation();
        let observation = self
            .state
            .lock()
            .ok()?
            .observation(device_id, address)?
            .clone();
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
                peer_did_for_short_id_in_account(&runtime.config.data_dir, device_id, &uid)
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

    pub(super) fn can_connect(&self, runtime: &Runtime, device_id: &str, address: Address) -> bool {
        let generation = runtime.account_session_generation();
        let cooling_down = self.state.lock().map_or(true, |state| {
            state.cooling_down(device_id, generation, Instant::now())
        });
        !cooling_down && self.admitted_type(runtime, device_id, address).is_some()
    }

    /// 认证后的同设备信息交换可证明已有端点仍然有效，但不能凭此创建未知端点或推断类型。
    pub(super) fn confirm_activity(
        &self,
        device_id: &str,
        address: Address,
        generation: u64,
        device_type: u8,
    ) {
        if let Ok(mut state) = self.state.lock() {
            state.confirm_activity(device_id, address, generation, device_type, Instant::now());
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
        let now = Instant::now();
        let mut state = AdmissionState::default();
        let address = Address::default();
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [5, 6],
            "示例设备",
            &[],
        );
        bytes[2] = 1;
        let mut adv = XiaomiBleAdvertisement::parse_fcc0(address, None, &bytes).unwrap();
        state.observe(&adv, 1, now);
        assert!(state.observation("01020304", address).is_some());
        adv.id_hash = Some(vec![4, 3, 2, 1]);
        adv.device_type = None;
        state.observe(&adv, 1, now);
        assert!(state.observation("01020304", address).is_none());
        assert_eq!(
            state.observation("04030201", address).unwrap().device_type,
            None
        );
        state.expire(2, now);
        assert!(state.observation("04030201", address).is_none());
        state.observe(&adv, 2, now);
        state.expire(2, now + OBSERVATION_TTL);
        assert!(state.observation("04030201", address).is_none());
    }

    #[test]
    fn confirmed_device_info_renews_only_the_matching_current_endpoint() {
        let now = Instant::now();
        let address = Address::default();
        let mut bytes = interconnect_core::sdk::ble::build_fcc0_service_data(
            [1, 2, 3, 4],
            [5, 6],
            "示例设备",
            &[],
        );
        bytes[2] = 1;
        let adv = XiaomiBleAdvertisement::parse_fcc0(address, None, &bytes).unwrap();
        let mut state = AdmissionState::default();
        state.observe(&adv, 1, now);
        let later = now + Duration::from_secs(100);
        state.confirm_activity("01020304", address, 2, 1, later);
        state.confirm_activity("01020304", address, 1, 4, later);
        state.confirm_activity("04030201", address, 1, 1, later);
        assert_eq!(state.observation("01020304", address).unwrap().seen_at, now);
        state.confirm_activity("01020304", address, 1, 1, later);
        state.expire(1, now + OBSERVATION_TTL);
        assert_eq!(
            state.observation("01020304", address).unwrap().seen_at,
            later
        );
    }
}
