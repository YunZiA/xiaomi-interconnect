//! 设备列表、地图标记和位置操作共用同一套坐标校验与选择规则。

use crate::application_api::CloudFindDeviceView;
use crate::gpui_app::components::{tile_map::projection, MapMarker};
use crate::gpui_app::views::micloud::format_timestamp_ms;
use crate::i18n::{current_locale, tr, Locale};

fn coordinates(dev: &CloudFindDeviceView) -> Option<(f64, f64)> {
    dev.latitude
        .zip(dev.longitude)
        .filter(|&(lat, lng)| projection::is_valid_lat_lng(lat, lng))
}

fn accuracy(dev: &CloudFindDeviceView) -> Option<f64> {
    dev.accuracy.filter(|m| m.is_finite() && *m > 0.0)
}

/// 重排时按 ID 保留用户选择，包括暂时缺少定位的设备。
/// 首次进入或目标消失时优先选择有定位的设备，其次才是列表首项。
pub(super) fn map_selection(
    devices: &[CloudFindDeviceView],
    previous: Option<&str>,
) -> (Vec<MapMarker>, Option<String>) {
    let markers: Vec<_> = devices
        .iter()
        .filter_map(|dev| {
            let (lat, lng) = coordinates(dev)?;
            Some(MapMarker {
                id: dev.fid.clone(),
                label: dev.display_name.clone(),
                lat,
                lng,
                accuracy: accuracy(dev),
                online: dev.online,
            })
        })
        .collect();
    let selected = previous
        .filter(|&id| devices.iter().any(|dev| dev.fid == id))
        .or_else(|| markers.first().map(|m| m.id.as_str()))
        .or_else(|| devices.first().map(|dev| dev.fid.as_str()))
        .map(str::to_owned);
    (markers, selected)
}

pub(super) struct LocationDetails {
    pub address_line: String,
    /// 云端未提供位置更新时间时不显示时间，避免误报为刚刚定位。
    pub updated_at: Option<String>,
    pub copy_str: String,
    /// 无有效坐标时隐藏外部地图入口。
    pub map_url: Option<String>,
}

impl LocationDetails {
    pub(super) fn new(dev: &CloudFindDeviceView) -> Self {
        let position = coordinates(dev);
        let map_url = position.map(|(lat, lng)| {
            format!(
                "https://uri.amap.com/marker?position={lng},{lat}&name={}",
                urlencoding::encode(&dev.display_name)
            )
        });
        let coords = position.map(|(lat, lng)| match current_locale() {
            Locale::ZhCn => format!("坐标 {lat:.5}, {lng:.5}"),
            Locale::EnUs => format!("Coords {lat:.5}, {lng:.5}"),
        });
        let address = dev.address.trim();
        let address_line = if address.is_empty() {
            coords
                .clone()
                .unwrap_or_else(|| tr("暂无定位记录", "No location available").into())
        } else {
            address.to_string()
        };
        let updated_at =
            (dev.location_update_time > 0).then(|| format_timestamp_ms(dev.location_update_time));
        let mut copy_str = format!("{} · {address_line}", dev.display_name);
        if let Some(time) = &updated_at {
            copy_str.push_str(&format!(" · {time}"));
        }
        if let Some(coords) = coords {
            if !address.is_empty() {
                copy_str.push_str(&format!(" · {coords}"));
            }
            if let Some(meters) = accuracy(dev) {
                copy_str.push_str(&match current_locale() {
                    Locale::ZhCn => format!(" · 精度 ±{meters:.0}m"),
                    Locale::EnUs => format!(" · Accuracy ±{meters:.0}m"),
                });
            }
        }
        Self {
            address_line,
            updated_at,
            copy_str,
            map_url,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, latitude: Option<f64>) -> CloudFindDeviceView {
        CloudFindDeviceView {
            fid: id.into(),
            display_name: format!("示例设备 {id}"),
            latitude,
            longitude: Some(0.0),
            ..Default::default()
        }
    }

    #[test]
    fn selection_survives_reordering_and_recovers_when_device_is_removed() {
        let a = device("a", None);
        let b = device("b", Some(1.0));
        let devices = [a.clone(), b.clone()];
        assert_eq!(map_selection(&devices, None).1.as_deref(), Some("b"));
        assert_eq!(
            map_selection(&[b.clone(), a], Some("a")).1.as_deref(),
            Some("a")
        );
        assert_eq!(map_selection(&[b], Some("a")).1.as_deref(), Some("b"));
        assert_eq!(map_selection(&[], Some("b")).1, None);
    }

    #[test]
    fn invalid_coordinates_and_unknown_accuracy_are_not_exported() {
        let invalid = device("a", Some(95.0));
        assert!(LocationDetails::new(&invalid).map_url.is_none());
        assert!(map_selection(&[invalid], None).0.is_empty());
        let details = LocationDetails::new(&device("b", Some(1.0)));
        assert!(details.map_url.unwrap().contains("position=0,1&"));
        assert!(details.updated_at.is_none());
        assert_eq!(details.copy_str, "示例设备 b · 坐标 1.00000, 0.00000");
    }

    #[test]
    fn separate_timestamp_is_still_included_in_copied_location() {
        let mut dev = device("a", Some(1.0));
        dev.address = "示例路".into();
        dev.location_update_time = 1_700_000_000_000;
        dev.accuracy = Some(25.0);
        let details = LocationDetails::new(&dev);
        let time = format_timestamp_ms(dev.location_update_time);
        assert_eq!(details.address_line, "示例路");
        assert_eq!(details.updated_at.as_deref(), Some(time.as_str()));
        assert_eq!(
            details.copy_str,
            format!("示例设备 a · 示例路 · {time} · 坐标 1.00000, 0.00000 · 精度 ±25m")
        );
    }
}
