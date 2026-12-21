//! 地图 Web Mercator 投影换算、比例尺计算与 GCJ-02/WGS-84 坐标纠偏工具。
//!
//! 坐标系约定：
//! - 小米云查找设备接口返回的 `autonavi` 坐标及高德地图瓦片均使用 GCJ-02 坐标系；
//! - 投影采用标准球面 Web Mercator（EPSG:3857），单张标准瓦片尺寸为 `256.0` 逻辑像素。

use std::f64::consts::PI;

/// 单张标准 Web Mercator 瓦片的边长（逻辑像素）。
pub const TILE_SIZE: f64 = 256.0;

/// 地图允许的最小缩放级别。
pub const MIN_ZOOM: f64 = 3.0;

/// 地图允许的最大缩放级别。
pub const MAX_ZOOM: f64 = 18.0;

/// Web Mercator 投影支持的最大有效纬度绝对值（约 `85.05112878°`）。
pub const MAX_MERCATOR_LAT: f64 = 85.051_128_78;

/// 无设备定位时使用的默认中心点纬度（公开城市中心占位坐标）。
pub const DEFAULT_CENTER_LAT: f64 = 39.9042;

/// 无设备定位时使用的默认中心点经度（公开城市中心占位坐标）。
pub const DEFAULT_CENTER_LNG: f64 = 116.4074;

/// 无设备定位时使用的默认城市级缩放级别。
pub const DEFAULT_CITY_ZOOM: f64 = 11.0;

/// 聚焦单个已定位设备时使用的街道级缩放级别。
pub const DEFAULT_DEVICE_ZOOM: f64 = 16.0;

/// 校验经纬度是否为有限数值且处于合法地理范围内（纬度 `[-90, 90]`，经度 `[-180, 180]`）。
pub fn is_valid_lat_lng(lat: f64, lng: f64) -> bool {
    lat.is_finite()
        && lng.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lng)
}

/// 将纬度夹紧到 Web Mercator 可投影范围 `[-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT]`。
pub fn clamp_lat(lat: f64) -> f64 {
    if !lat.is_finite() {
        return 0.0;
    }
    lat.clamp(-MAX_MERCATOR_LAT, MAX_MERCATOR_LAT)
}

/// 将经度归一化到 `[-180.0, 180.0)` 区间。
pub fn wrap_lng(lng: f64) -> f64 {
    if !lng.is_finite() {
        return 0.0;
    }
    let wrapped = (lng + 180.0).rem_euclid(360.0) - 180.0;
    if wrapped == 180.0 { -180.0 } else { wrapped }
}

/// 将缩放级别夹紧到 `[MIN_ZOOM, MAX_ZOOM]`。
pub fn clamp_zoom(zoom: f64) -> f64 {
    if !zoom.is_finite() {
        return DEFAULT_CITY_ZOOM;
    }
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

/// 计算指定缩放级别下的全球 Web Mercator 像素总边长。
#[inline]
pub fn world_pixel_size(zoom: f64) -> f64 {
    TILE_SIZE * 2.0_f64.powf(clamp_zoom(zoom))
}

/// 将地理坐标 `(lat, lng)` 投影为缩放级别 `zoom` 下的世界像素坐标 `(wx, wy)`。
pub fn lat_lng_to_world_px(lat: f64, lng: f64, zoom: f64) -> (f64, f64) {
    let world_px = world_pixel_size(zoom);
    let clamped_lat = clamp_lat(lat);
    let wrapped_lng = wrap_lng(lng);

    let x = (wrapped_lng + 180.0) / 360.0 * world_px;
    let lat_rad = clamped_lat.to_radians();
    let merc_y = (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI;
    let y = (1.0 - merc_y) * 0.5 * world_px;
    (x, y)
}

/// 将世界像素坐标 `(wx, wy)` 反投影为地理坐标 `(lat, lng)`。
///
/// `wy` 会被夹紧到 `[0.0, world_px]`；`wx` 会自动跨越国际日界线周期性环绕。
pub fn world_px_to_lat_lng(wx: f64, wy: f64, zoom: f64) -> (f64, f64) {
    let world_px = world_pixel_size(zoom);
    let norm_x = wx.rem_euclid(world_px) / world_px;
    let norm_y = (wy.clamp(0.0, world_px)) / world_px;

    let lng = wrap_lng(norm_x * 360.0 - 180.0);
    let merc_n = PI * (1.0 - 2.0 * norm_y);
    let lat = merc_n.sinh().atan().to_degrees();
    (clamp_lat(lat), lng)
}

/// 计算纬度 `lat` 在缩放级别 `zoom` 下每逻辑像素对应的地面米数。
pub fn meters_per_pixel(lat: f64, zoom: f64) -> f64 {
    const EQUATOR_METERS_PER_PX_Z0: f64 = 156_543.033_92;
    let cos_lat = clamp_lat(lat).to_radians().cos().abs().max(0.01);
    EQUATOR_METERS_PER_PX_Z0 * cos_lat / 2.0_f64.powf(clamp_zoom(zoom))
}

/// 将定位精度半径（单位：米）换算为当前缩放级别下的屏幕像素半径。
///
/// 传入非正或非有限精度值时返回 `0.0`。
pub fn accuracy_meters_to_px(accuracy_m: f64, lat: f64, zoom: f64) -> f32 {
    if !accuracy_m.is_finite() || accuracy_m <= 0.0 {
        return 0.0;
    }
    let mpp = meters_per_pixel(lat, zoom);
    if mpp <= 0.0 || !mpp.is_finite() {
        return 0.0;
    }
    (accuracy_m / mpp) as f32
}

/// 判断坐标是否位于中国大陆及周边矩形粗筛区域之外（用于 GCJ-02 偏移判定）。
#[allow(dead_code)]
fn out_of_china(lat: f64, lng: f64) -> bool {
    !(72.004..=137.8347).contains(&lng) || !(0.8293..=55.8271).contains(&lat)
}

#[allow(dead_code)]
fn transform_lat(x: f64, y: f64) -> f64 {
    let mut ret =
        -100.0 + 2.0 * x + 3.0 * y + 0.2 * y * y + 0.1 * x * y + 0.2 * x.abs().sqrt();
    ret += (20.0 * (6.0 * x * PI).sin() + 20.0 * (2.0 * x * PI).sin()) * 2.0 / 3.0;
    ret += (20.0 * (y * PI).sin() + 40.0 * (y / 3.0 * PI).sin()) * 2.0 / 3.0;
    ret += (160.0 * (y / 12.0 * PI).sin() + 320.0 * (y * PI / 30.0).sin()) * 2.0 / 3.0;
    ret
}

#[allow(dead_code)]
fn transform_lng(x: f64, y: f64) -> f64 {
    let mut ret =
        300.0 + x + 2.0 * y + 0.1 * x * x + 0.1 * x * y + 0.1 * x.abs().sqrt();
    ret += (20.0 * (6.0 * x * PI).sin() + 20.0 * (2.0 * x * PI).sin()) * 2.0 / 3.0;
    ret += (20.0 * (x * PI).sin() + 40.0 * (x / 3.0 * PI).sin()) * 2.0 / 3.0;
    ret += (150.0 * (x / 12.0 * PI).sin() + 300.0 * (x / 30.0 * PI).sin()) * 2.0 / 3.0;
    ret
}

#[allow(dead_code)]
fn gcj02_delta(lat: f64, lng: f64) -> (f64, f64) {
    const KRASOVSKY_A: f64 = 6_378_245.0;
    const KRASOVSKY_EE: f64 = 0.006_693_421_622_965_943;

    let d_lat = transform_lat(lng - 105.0, lat - 35.0);
    let d_lng = transform_lng(lng - 105.0, lat - 35.0);
    let rad_lat = lat / 180.0 * PI;
    let mut magic = rad_lat.sin();
    magic = 1.0 - KRASOVSKY_EE * magic * magic;
    let sqrt_magic = magic.sqrt();
    let d_lat = (d_lat * 180.0) / ((KRASOVSKY_A * (1.0 - KRASOVSKY_EE)) / (magic * sqrt_magic) * PI);
    let d_lng = (d_lng * 180.0) / (KRASOVSKY_A / sqrt_magic * rad_lat.cos() * PI);
    (d_lat, d_lng)
}

/// 将 WGS-84 坐标转换为 GCJ-02 火星坐标；中国境外范围保持原样返回。
#[allow(dead_code)]
pub fn wgs84_to_gcj02(lat: f64, lng: f64) -> (f64, f64) {
    if !is_valid_lat_lng(lat, lng) || out_of_china(lat, lng) {
        return (lat, lng);
    }
    let (d_lat, d_lng) = gcj02_delta(lat, lng);
    (lat + d_lat, lng + d_lng)
}

/// 将 GCJ-02 火星坐标反解为 WGS-84 坐标（供接入 WGS-84 瓦片源时纠偏）；境外坐标原样返回。
#[allow(dead_code)]
pub fn gcj02_to_wgs84(lat: f64, lng: f64) -> (f64, f64) {
    if !is_valid_lat_lng(lat, lng) || out_of_china(lat, lng) {
        return (lat, lng);
    }
    // 使用两次迭代近似反解，确保精度优于 1e-6 度（亚米级）。
    let mut wgs_lat = lat;
    let mut wgs_lng = lng;
    for _ in 0..2 {
        let (d_lat, d_lng) = gcj02_delta(wgs_lat, wgs_lng);
        wgs_lat = lat - d_lat;
        wgs_lng = lng - d_lng;
    }
    (wgs_lat, wgs_lng)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mercator_roundtrip() {
        let samples = [
            (39.9042, 116.4074, 16.0),
            (31.2304, 121.4737, 12.5),
            (-33.8688, 151.2093, 8.25),
            (51.5074, -0.1278, 15.0),
            (0.0, 0.0, 3.0),
        ];
        for (lat, lng, zoom) in samples {
            let (wx, wy) = lat_lng_to_world_px(lat, lng, zoom);
            let (lat2, lng2) = world_px_to_lat_lng(wx, wy, zoom);
            assert!(
                (lat - lat2).abs() < 1e-6 && (lng - lng2).abs() < 1e-6,
                "roundtrip mismatch for ({lat}, {lng}, z={zoom}): got ({lat2}, {lng2})"
            );
        }
    }

    #[test]
    fn test_meters_per_pixel_halves_per_zoom() {
        let mpp_10 = meters_per_pixel(39.9042, 10.0);
        let mpp_11 = meters_per_pixel(39.9042, 11.0);
        assert!((mpp_10 / mpp_11 - 2.0).abs() < 1e-9);

        let r10 = accuracy_meters_to_px(100.0, 39.9042, 10.0);
        let r11 = accuracy_meters_to_px(100.0, 39.9042, 11.0);
        assert!((r11 / r10 - 2.0).abs() < 1e-5);
        assert_eq!(accuracy_meters_to_px(-5.0, 39.9042, 10.0), 0.0);
    }

    #[test]
    fn test_gcj02_wgs84_roundtrip_and_overseas_noop() {
        let (g_lat, g_lng) = wgs84_to_gcj02(39.9042, 116.4074);
        assert!((g_lat - 39.9042).abs() > 1e-4);
        assert!((g_lng - 116.4074).abs() > 1e-4);

        let (w_lat, w_lng) = gcj02_to_wgs84(g_lat, g_lng);
        assert!(
            (w_lat - 39.9042).abs() < 1e-5 && (w_lng - 116.4074).abs() < 1e-5,
            "gcj02 roundtrip error too large: ({w_lat}, {w_lng})"
        );

        let overseas = (37.7749, -122.4194);
        assert_eq!(wgs84_to_gcj02(overseas.0, overseas.1), overseas);
        assert_eq!(gcj02_to_wgs84(overseas.0, overseas.1), overseas);
    }
}
