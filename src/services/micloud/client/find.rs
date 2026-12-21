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
        let mut form = BTreeMap::new();
        form.insert("targetUserId".to_string(), target_user_id.to_string());
        form.insert("targetFid".to_string(), target_fid.to_string());
        form.insert("targetComponentId".to_string(), component_id.to_string());
        form.insert("commandType".to_string(), command_type.to_string());
        form.insert(
            "fromDeviceName".to_string(),
            "XiaomiInterconnect".to_string(),
        );
        let _ = self
            .imicom_request(
                "POST",
                "/find/v2/device/command/send",
                &BTreeMap::new(),
                Some(&form),
            )
            .await?;
        Ok(())
    }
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
            let cid = comp.get("componentId").and_then(Value::as_i64).unwrap_or(0) as i32;
            if idx == 0 {
                default_component_id = cid;
            }
            if comp.get("online").and_then(Value::as_bool).unwrap_or(false) {
                online = true;
            }
            if let Some(cmds) = comp.get("supportCmds").and_then(Value::as_array) {
                for cmd in cmds {
                    match cmd.as_i64().unwrap_or(-1) as i32 {
                        FIND_CMD_RING => {
                            can_ring = true;
                            default_component_id = cid;
                        }
                        FIND_CMD_STOP_RING => can_stop_ring = true,
                        FIND_CMD_LOCATE => can_locate = true,
                        FIND_CMD_LOST_MODE => can_lost_mode = true,
                        _ => {}
                    }
                }
            }
            if let Some(bat) = comp.get("batteryInfo") {
                let ts = bat
                    .get("clientUpdateTime")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(lvl) = bat.get("level").and_then(Value::as_i64) {
                    if ts >= best_battery_ts {
                        best_battery_ts = ts;
                        battery_level = Some(lvl as i32);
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
        format!("小米设备 ({})", &fid[..fid.len().min(8)])
    };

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
