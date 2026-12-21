//! Bluetooth communication and discovery module for Xiaomi HyperOS Interconnection.

pub mod ble_advertiser;
pub mod ble_clipboard_sync;
pub mod ble_scanner;
pub mod bluez_adapter;
pub mod capabilities;
pub mod constants;
pub mod gatt_client;
pub mod gatt_server;
#[cfg(target_os = "windows")]
pub mod winrt;
