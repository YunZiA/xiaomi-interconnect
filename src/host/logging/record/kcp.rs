//! 采集、读取和展示共用同一份数值白名单。不解析格式化的 Debug 文本，也不接受任意键名。

use super::{Field, Metrics, Visit};
use serde::{Deserialize, Serialize};

macro_rules! kcp_metrics {
    ($($capture:ident, $iter:ident, $ty:ty { $($field:ident),+ $(,)? })+) => {
        #[derive(Clone, Debug, Default, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(crate) struct KcpMetrics {
            $($(
                #[serde(skip_serializing_if = "Option::is_none")]
                pub(crate) $field: Option<$ty>,
            )+)+
        }

        impl Metrics {
            $(pub(super) fn $capture(&mut self, field: &Field, value: $ty) {
                match field.name() {
                    $(stringify!($field) => self.kcp.get_or_insert_with(Box::default).$field = Some(value),)+
                    _ => self.record_debug(field, &value),
                }
            })+
        }

        impl KcpMetrics {
            $(pub(crate) fn $iter(&self) -> impl Iterator<Item = (&'static str, $ty)> {
                [$( (stringify!($field), self.$field) ),+]
                    .into_iter()
                    .filter_map(|(key, value)| value.map(|v| (key, v)))
            })+
        }
    };
}

kcp_metrics! {
    record_kcp_counter, counters, u64 {
        kcp_file_id, kcp_session_id, stream_elapsed_ms, sample_ms, sample_bytes,
        quota_pct, min_quota_pct, effective_watermark,
        window_shrinks, burst_loss_shrinks, loss_shrinks, queue_shrinks,
        expected_bytes, attempted_datagrams, attempted_udp_bytes,
        sent_datagrams, sent_udp_bytes, received_datagrams, received_udp_bytes, send_errors,
        sent_push, sent_ack, sent_other, retransmits, pending_send_segments,
        watermark, peak_watermark, rmt_wnd, rcv_wnd,
    }
    record_kcp_sample, samples, f64 {
        throughput_mb_s, min_rtt_ms, srtt_ms, ack_gap_ms,
        token_wait_ms, slot_wait_ms, pacing_wait_ms,
    }
}
