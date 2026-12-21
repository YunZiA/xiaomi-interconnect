//! Peer link-layer addressing, mirroring `com.xiaomi.continuity.netbus.LinkAddress`
//! and its `Ip` / `P2p` / `Bt` / `WifiAware` parcel subtypes.

use crate::bluetooth::constants::netbus_medium;
use std::fmt;

/// Concrete link address for a peer, tagged by `netbus_medium` medium type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkAddress {
    /// `IpLinkAddress` — mediums WIFI_HOTSPOT(64), WIFI_LAN(128/256/512),
    /// ETHERNET(8192), WLAN_ON_P2P(16384), WLAN_ON_WIFI_AWARE(1048576).
    Ip(IpLinkAddress),
    /// `P2pLinkAddress` — medium WIFI_P2P(32).
    P2p(P2pLinkAddress),
    /// `BtLinkAddress` — medium BLUETOOTH(1).
    Bt(BtLinkAddress),
    /// `WifiAwareLinkAddress` — medium WIFI_AWARE(4096).
    WifiAware(WifiAwareLinkAddress),
}

impl LinkAddress {
    /// NetBus `MediumType` bitmask bit for this address family.
    pub fn medium_type(&self) -> u32 {
        match self {
            LinkAddress::Ip(a) => a.medium_type,
            LinkAddress::P2p(_) => netbus_medium::WIFI_P2P,
            LinkAddress::Bt(_) => netbus_medium::BLUETOOTH,
            LinkAddress::WifiAware(_) => netbus_medium::WIFI_AWARE,
        }
    }

    /// Whether `medium` is one of the IP-carried medium types.
    pub fn is_ip_medium(medium: u32) -> bool {
        matches!(
            medium,
            netbus_medium::WIFI_HOTSPOT
                | netbus_medium::WIFI_LAN
                | netbus_medium::WIFI_LAN_ALT1
                | netbus_medium::WIFI_LAN_ALT2
                | netbus_medium::ETHERNET
                | netbus_medium::WLAN_ON_P2P
                | netbus_medium::WLAN_ON_WIFI_AWARE
        )
    }
}

/// `IpLinkAddress.Ip` — IP endpoint on a LAN/Hotspot/P2P-tunnel medium.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IpLinkAddress {
    pub medium_type: u32,
    pub ip: String,
    pub port: i32,
}

/// `P2pLinkAddress.P2p` — Wi-Fi Direct group endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct P2pLinkAddress {
    pub mac: String,
    pub ssid: String,
    pub pwd: String,
    pub channel: i32,
    pub ip: String,
    pub port: i32,
}

/// `BtLinkAddress.Bt` — classic Bluetooth MAC endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BtLinkAddress {
    pub mac: String,
}

/// `WifiAwareLinkAddress.WifiAware` — NAN publish/subscribe endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiAwareLinkAddress {
    pub conn_token: String,
    pub peer_id: i32,
    pub ip: String,
    pub port: i32,
}

impl fmt::Display for LinkAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkAddress::Ip(a) => {
                write!(f, "IpLinkAddress{{mMediumType={}, mIp={}:{}}}", a.medium_type, a.ip, a.port)
            }
            LinkAddress::P2p(a) => write!(f, "P2pLinkAddress{{mMac={}, mIp={}:{}}}", a.mac, a.ip, a.port),
            LinkAddress::Bt(a) => write!(f, "BtLinkAddress{{mMac={}}}", a.mac),
            LinkAddress::WifiAware(a) => write!(
                f,
                "WifiAwareLinkAddress{{mPeerId={}, mIp={}:{}}}",
                a.peer_id, a.ip, a.port
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn medium_types_match_netbus() {
        let ip = LinkAddress::Ip(IpLinkAddress {
            medium_type: netbus_medium::WIFI_LAN,
            ip: "192.168.1.2".into(),
            port: 9710,
        });
        assert_eq!(ip.medium_type(), 128);

        let bt = LinkAddress::Bt(BtLinkAddress { mac: "aa:bb".into() });
        assert_eq!(bt.medium_type(), netbus_medium::BLUETOOTH);

        let wa = LinkAddress::WifiAware(WifiAwareLinkAddress {
            conn_token: "t".into(),
            peer_id: 3,
            ip: "fe80::1".into(),
            port: 0,
        });
        assert_eq!(wa.medium_type(), netbus_medium::WIFI_AWARE);
    }

    #[test]
    fn ip_medium_classification() {
        assert!(LinkAddress::is_ip_medium(netbus_medium::WIFI_LAN));
        assert!(LinkAddress::is_ip_medium(netbus_medium::ETHERNET));
        assert!(LinkAddress::is_ip_medium(netbus_medium::WLAN_ON_P2P));
        assert!(!LinkAddress::is_ip_medium(netbus_medium::BLUETOOTH));
        assert!(!LinkAddress::is_ip_medium(netbus_medium::WIFI_AWARE));
    }
}
