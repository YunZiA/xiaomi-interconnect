//! 设备状态、查找与云端命令。

use super::*;

impl MiCloudAccountClient {
    pub async fn list_find_devices(&self) -> anyhow::Result<Vec<CloudFindDeviceView>> {
        let mut all_devices = Vec::new();
        let mut next_token: Option<String> = None;
        for _page in 0..10 {
            let mut q = BTreeMap::new();
            q.insert("ts".to_string(), now_ms().to_string());
            if let Some(ref tok) = next_token {
                q.insert("token".to_string(), tok.clone());
            }
            let data = self
                .imicom_request("GET", "/find/v2/apple/device/status/list", &q, None)
                .await?;
            if let Some(arr) = data.get("deviceList").and_then(Value::as_array) {
                for item in arr {
                    if let Some(dev) = parse_find_device_item(item) {
                        all_devices.push(dev);
                    }
                }
            }
            let has_more = data
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let tok = data
                .get("nextToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !has_more || tok.is_none() {
                break;
            }
            next_token = tok;
        }
        Ok(all_devices)
    }

    pub async fn get_find_device_status(
        &self,
        target_user_id: &str,
        target_fid: &str,
        force_refresh: bool,
    ) -> anyhow::Result<CloudFindDeviceView> {
        let mut q = BTreeMap::new();
        q.insert("ts".to_string(), now_ms().to_string());
        q.insert("targetUserId".to_string(), target_user_id.to_string());
        q.insert("targetFid".to_string(), target_fid.to_string());
        q.insert(
            "syncMode".to_string(),
            if force_refresh { "2" } else { "0" }.to_string(),
        );
        let data = self
            .imicom_request("GET", "/find/v3/device/status", &q, None)
            .await?;
        parse_find_device_item(&data).context("解析查找设备状态响应失败")
    }

    pub async fn send_find_device_command(
        &self,
        target_user_id: &str,
        target_fid: &str,
        component_id: i32,
        command_type: i32,
    ) -> anyhow::Result<()> {
        self.submit_find_command(target_user_id, target_fid, component_id, command_type)
            .await.map(|_| ())
    }

    /// 云端接收命令并不代表手机执行成功，返回的消息标识只用于关联后续回执。
    pub(crate) async fn submit_find_command(
        &self,
        target_user_id: &str,
        target_fid: &str,
        component_id: i32,
        command_type: i32,
    ) -> anyhow::Result<Option<String>> {
        let mut form = BTreeMap::new();
        form.insert("targetUserId".to_string(), target_user_id.to_string());
        form.insert("targetFid".to_string(), target_fid.to_string());
        form.insert("targetComponentId".to_string(), component_id.to_string());
        form.insert("commandType".to_string(), command_type.to_string());
        form.insert(
            "fromDeviceName".to_string(),
            "XiaomiInterconnect".to_string(),
        );
        let result = self
            .imicom_request(
                "POST",
                "/find/v2/device/command/send",
                &BTreeMap::new(),
                Some(&form),
            )
            .await?;
        let id = json_val_to_string(result.get("msgId"));
        Ok((!id.trim().is_empty() && id != "0").then_some(id))
    }
}

// Mac 4.0.5 静态字段有 msgId、noiseInfo、noiseStatus、noiseLeftDuration。
// Web 接口未必返回这些字段，不猜测数字枚举，不用在线状态代替命令回执。
fn component_id(value: &Value) -> Option<i32> {
    i32::try_from(value.get("componentId")?.as_u64()?).ok()
}

fn ring_receipt(value: &Value) -> Option<FindRingReceipt> {
    let noise = value.get("noiseInfo")?;
    // 顶层 noiseInfo 必须明确给出归属，不能借用当前支持响铃的默认组件。
    let component_id = match (component_id(value), component_id(noise)) {
        (Some(parent), Some(child)) if parent != child => return None,
        (Some(parent), _) => parent,
        (None, Some(child)) => child,
        (None, None) => return None,
    };
    let message_id = json_val_to_string(noise.get("msgId").or_else(|| value.get("msgId")));
    if message_id.trim().is_empty() || message_id == "0" {
        return None;
    }
    let remaining = noise.get("noiseLeftDuration").and_then(Value::as_u64);
    let ringing = match (noise.get("noiseStatus"), remaining) {
        (Some(state), left) if state == "ringing" && left != Some(0) => true,
        (Some(state), None | Some(0)) if state == "idle" || state == "stopped" => false,
        (None, Some(n)) if n > 0 => true,
        _ => return None,
    };
    Some(FindRingReceipt { message_id, component_id, ringing })
}

pub(super) fn parse_find_device_item(item: &Value) -> Option<CloudFindDeviceView> {
    let fid = json_val_to_string(item.get("fid"));
    let user_id = json_val_to_string(item.get("userId"));
    if fid.is_empty() || user_id.is_empty() {
        return None;
    }
    let device_type = item
        .get("deviceType")
        .and_then(Value::as_str)
        .unwrap_or("phone")
        .to_string();
    let device_category = item
        .get("deviceCategory")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let (model_name, display_name) = parse_find_device_model_info(item);

    let mut online = false;
    let mut best_battery_ts = i64::MIN;
    let mut battery_level = None;
    let mut battery_charging = false;
    let mut charging_known = false;
    let mut ring_receipts = Vec::new();
    let mut ring_component_online = false;
    let mut stop_ring_component_id = None;
    let mut best_loc_ts = i64::MIN;
    let mut address = String::new();
    let mut area = String::new();
    let mut latitude = None;
    let mut longitude = None;
    let mut accuracy = None;
    let mut location_update_time = 0i64;
    let mut can_ring = false;
    let mut can_stop_ring = false;
    let mut can_locate = false;
    let mut can_lost_mode = false;
    let mut default_component_id = 0i32;

    if let Some(components) = item.get("componentList").and_then(Value::as_array) {
        for (idx, comp) in components.iter().enumerate() {
            let Some(cid) = component_id(comp) else { continue };
            if let Some(status) = ring_receipt(comp) {
                ring_receipts.push(status);
            }
            if idx == 0 {
                default_component_id = cid;
            }
            let is_online = comp.get("online").and_then(Value::as_bool).unwrap_or(false);
            online |= is_online;
            if let Some(cmds) = comp.get("supportCmds").and_then(Value::as_array) {
                let mut supports_stop = false;
                for cmd in cmds {
                    match cmd.as_i64().and_then(|n| i32::try_from(n).ok()).unwrap_or(-1) {
                        FIND_CMD_RING => {
                            if !can_ring || (!ring_component_online && is_online) {
                                default_component_id = cid;
                                ring_component_online = is_online;
                            }
                            can_ring = true;
                        }
                        FIND_CMD_STOP_RING => supports_stop = true,
                        FIND_CMD_LOCATE => can_locate = true,
                        FIND_CMD_LOST_MODE => can_lost_mode = true,
                        _ => {}
                    }
                }
                if supports_stop {
                    can_stop_ring = true;
                    if stop_ring_component_id.is_none() || cid == default_component_id {
                        stop_ring_component_id = Some(cid);
                    }
                }
            }
            if let Some(bat) = comp.get("batteryInfo") {
                let ts = bat
                    .get("clientUpdateTime")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(lvl) = bat.get("level").and_then(Value::as_i64) {
                    if (0..=100).contains(&lvl) && ts >= best_battery_ts {
                        best_battery_ts = ts;
                        battery_level = Some(lvl as i32);
                        charging_known = bat.get("charging").is_some_and(Value::is_boolean);
                        battery_charging = bat
                            .get("charging")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    }
                }
            }
            if let Some(locs) = comp.get("locationList").and_then(Value::as_array) {
                for loc in locs {
                    let ts = loc
                        .get("clientUpdateTime")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if ts >= best_loc_ts {
                        if let Some(gps_arr) =
                            loc.get("gpsInfoTransformed").and_then(Value::as_array)
                        {
                            let chosen = gps_arr
                                .iter()
                                .find(|g| {
                                    g.get("coordinateType").and_then(Value::as_str)
                                        == Some("autonavi")
                                })
                                .or_else(|| gps_arr.first());
                            if let Some(gps) = chosen {
                                best_loc_ts = ts;
                                location_update_time = ts;
                                address = gps
                                    .get("address")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                area = gps
                                    .get("area")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                latitude = gps.get("latitude").and_then(Value::as_f64);
                                longitude = gps.get("longitude").and_then(Value::as_f64);
                                accuracy = gps.get("accuracy").and_then(Value::as_f64);
                            }
                        }
                    }
                }
            }
        }
    }

    let fallback_name = if !display_name.is_empty() {
        display_name
    } else if !model_name.is_empty() {
        model_name.clone()
    } else {
        format!("小米设备 ({})", fid.chars().take(8).collect::<String>())
    };

    if let Some(receipt) = ring_receipt(item) {
        ring_receipts.push(receipt);
    }
    Some(CloudFindDeviceView {
        fid,
        user_id,
        device_type,
        device_category,
        model_name: if model_name.is_empty() {
            fallback_name.clone()
        } else {
            model_name
        },
        display_name: fallback_name,
        online,
        battery_level,
        battery_charging,
        battery_update_time: (best_battery_ts > 0).then_some(best_battery_ts),
        charging_known,
        ring_receipts,
        ring_component_online,
        stop_ring_component_id,
        address,
        area,
        latitude,
        longitude,
        accuracy,
        location_update_time,
        can_ring,
        can_stop_ring,
        can_locate,
        can_lost_mode,
        default_component_id,
    })
}

fn parse_find_device_model_info(item: &Value) -> (String, String) {
    let Some(comp0) = item.get("componentModelInfo").and_then(|m| m.get("0")) else {
        return (String::new(), String::new());
    };
    let Some(model_obj) = comp0.get("modelName") else {
        return (String::new(), String::new());
    };
    let raw_str = model_obj
        .get("zhCN")
        .or_else(|| model_obj.get("defaultName"))
        .and_then(Value::as_str)
        .or_else(|| {
            model_obj
                .as_object()
                .and_then(|o| o.values().next())
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if raw_str.is_empty() {
        return (String::new(), String::new());
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw_str) {
        let m = parsed
            .get("modelName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let d = parsed
            .get("deviceName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        return (m, d);
    }
    (raw_str.trim().to_string(), raw_str.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn latest_valid_battery_keeps_its_own_timestamp_and_charging_state() {
        let device = parse_find_device_item(&json!({
            "userId": "sample", "fid": "fixture", "componentList": [
                {"componentId": 0, "batteryInfo": {"level": 15, "clientUpdateTime": 50, "charging": true}},
                {"componentId": 1, "batteryInfo": {"level": 40, "clientUpdateTime": 100}},
                {"componentId": 2, "batteryInfo": {"level": 200, "clientUpdateTime": 110},
                 "locationList": [{"clientUpdateTime": 150}]}
            ]
        })).unwrap();
        assert_eq!((device.battery_level, device.battery_update_time), (Some(40), Some(100)));
        assert!(!device.charging_known);
        let old = parse_find_device_item(&json!({
            "userId": "sample", "fid": "old", "componentList": [
                {"componentId": 0, "batteryInfo": {"level": 0, "charging": false}}
            ]
        })).unwrap();
        assert_eq!((old.battery_level, old.battery_update_time), (Some(0), None));
        assert!(old.charging_known && !old.battery_charging);
    }

    #[test]
    fn online_and_stop_are_checked_per_component_and_receipts_are_ephemeral() {
        let mut item = json!({
            "userId": "sample", "fid": "fixture",
            "noiseInfo": {"msgId": "no-component", "noiseStatus": "stopped"},
            "componentList": [
                {"componentId": 2, "online": false, "supportCmds": [FIND_CMD_RING],
                 "noiseInfo": {"msgId": "old", "noiseLeftDuration": 3}},
                {"componentId": 8, "online": true, "supportCmds": [FIND_CMD_STOP_RING],
                 "noiseInfo": {"msgId": "current", "noiseStatus": "stopped"}}
            ]
        });
        let device = parse_find_device_item(&item).unwrap();
        assert!(device.online && device.can_ring && !device.ring_component_online);
        assert_eq!(device.default_component_id, 2);
        assert_eq!(device.stop_ring_component_id, Some(8));
        assert_eq!(device.ring_receipts.len(), 2);
        let cached: CloudFindDeviceView = serde_json::from_value(serde_json::to_value(device).unwrap()).unwrap();
        assert!(cached.ring_receipts.is_empty());
        item["componentList"][1]["supportCmds"] = json!([FIND_CMD_STOP_RING, FIND_CMD_RING]);
        let refreshed = parse_find_device_item(&item).unwrap();
        assert!(refreshed.ring_component_online);
        assert_eq!(refreshed.default_component_id, 8);
    }

    #[test]
    fn malformed_conflicting_and_ambiguous_noise_status_are_never_acknowledgements() {
        for noise in [
            json!({"noiseStatus": "ringing"}),
            json!({"msgId": "x", "noiseStatus": 1}),
            json!({"msgId": "x", "noiseStatus": "error", "noiseLeftDuration": 10}),
            json!({"msgId": "x", "noiseStatus": "idle", "noiseLeftDuration": 10}),
            json!({"msgId": "x", "noiseStatus": "ringing", "componentId": 3}),
            json!({"msgId": 0, "noiseLeftDuration": 1}),
        ] {
            assert!(ring_receipt(&json!({"componentId": 1, "noiseInfo": noise})).is_none());
        }
    }
}
