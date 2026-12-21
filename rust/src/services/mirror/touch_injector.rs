//! Reverse touch and pointer event injection for Cast / Screen Mirroring.
//!
//! Transforms local desktop mouse clicks and gestures into normalized Android `MotionEvent`
//! packets streamed back to the phone for reverse control.

use anyhow::{Context, Result};
use prost::Message;

/// Android MotionEvent action constants from <android/input.h>.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionAction {
    Down = 0,
    Up = 1,
    Move = 2,
    Cancel = 3,
}

impl From<i32> for MotionAction {
    fn from(val: i32) -> Self {
        match val {
            0 => Self::Down,
            1 => Self::Up,
            2 => Self::Move,
            _ => Self::Cancel,
        }
    }
}

/// Reverse touch event packet sent from PC to phone.
#[derive(Clone, PartialEq, Message)]
pub struct AndroidMotionEvent {
    #[prost(int32, tag = "1")]
    pub action: i32,
    #[prost(float, tag = "2")]
    pub x_normalized: f32, // [0.0, 1.0]
    #[prost(float, tag = "3")]
    pub y_normalized: f32, // [0.0, 1.0]
    #[prost(int32, tag = "4")]
    pub pointer_id: i32,
    #[prost(float, tag = "5")]
    pub pressure: f32,
    #[prost(int64, tag = "6")]
    pub event_time_ms: i64,
}

/// Normalizer and builder for touch injection events.
pub struct TouchInjector {
    window_width: f32,
    window_height: f32,
    #[allow(dead_code)]
    phone_aspect_ratio: f32,
}

impl TouchInjector {
    pub fn new(window_width: f32, window_height: f32, phone_aspect_ratio: f32) -> Self {
        Self {
            window_width,
            window_height,
            phone_aspect_ratio,
        }
    }

    /// Update rendering window dimensions.
    pub fn update_window_geometry(&mut self, width: f32, height: f32) {
        self.window_width = width;
        self.window_height = height;
    }

    /// Convert local window pixel coordinate to normalized [0.0, 1.0] phone coordinate.
    pub fn normalize_coordinates(&self, local_x: f32, local_y: f32) -> (f32, f32) {
        let norm_x = (local_x / self.window_width).clamp(0.0, 1.0);
        let norm_y = (local_y / self.window_height).clamp(0.0, 1.0);
        (norm_x, norm_y)
    }

    /// Build a touch down event.
    pub fn pointer_down(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Down as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 1.0,
            event_time_ms: now,
        }
    }

    /// Build a touch move event.
    pub fn pointer_move(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Move as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 1.0,
            event_time_ms: now,
        }
    }

    /// Build a touch up event.
    pub fn pointer_up(&self, local_x: f32, local_y: f32) -> AndroidMotionEvent {
        let (x, y) = self.normalize_coordinates(local_x, local_y);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;

        AndroidMotionEvent {
            action: MotionAction::Up as i32,
            x_normalized: x,
            y_normalized: y,
            pointer_id: 0,
            pressure: 0.0,
            event_time_ms: now,
        }
    }

    pub fn encode_event(event: &AndroidMotionEvent) -> Vec<u8> {
        event.encode_to_vec()
    }

    pub fn decode_event(bytes: &[u8]) -> Result<AndroidMotionEvent> {
        AndroidMotionEvent::decode(bytes).context("Failed to decode AndroidMotionEvent")
    }
}
