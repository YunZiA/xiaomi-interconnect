//! 将 Media Foundation 的连续 YUV 缓冲区按有效显示区域拷成紧密排列的 I420。

use super::DecodedYuvFrame;

/// 每次输出类型改变都要重建。平面起点按整帧行数计算，不能用裁剪后的高度。
pub(super) struct MfLayout {
    /// 亮度平面的每行字节数，NV12 的交错色度行同宽，IYUV 的色度行减半。
    stride: usize,
    frame_height: usize,
    /// 以整帧左上角为原点的像素矩形，四边向内收齐至完整的 2×2 色度采样块。
    visible: [usize; 4],
    nv12: bool,
}

impl MfLayout {
    /// 没有显示区域时使用整帧。按优先级跳过越界或空矩形，不从画面颜色猜测填充宽度。
    pub(super) fn new(
        width: u32,
        height: u32,
        stride: Option<i32>,
        nv12: bool,
        apertures: impl IntoIterator<Item = [i32; 4]>,
    ) -> Option<Self> {
        let stride = match stride {
            Some(bytes) => u32::try_from(bytes).ok()?,
            None => width,
        };
        if width < 2 || height < 2 || stride < width || (width | height | stride) & 1 != 0 {
            return None;
        }
        // IMFMediaBuffer 的长度为 DWORD，且整个切片不能超出平台的地址偏移上限。
        let y_bytes = stride.checked_mul(height)?;
        isize::try_from(y_bytes.checked_add(y_bytes / 2)?).ok()?;
        let visible = apertures
            .into_iter()
            .find_map(|[x, y, w, h]| {
                let axis = |origin: i32, size: i32, limit: u32| {
                    let start = u32::try_from(origin).ok()?;
                    let end = start.checked_add(u32::try_from(size).ok()?)?;
                    if end > limit {
                        return None;
                    }
                    let first = (start + 1) & !1;
                    let last = end & !1;
                    (first < last).then(|| (first, last - first))
                };
                let (left, w) = axis(x, w, width)?;
                let (top, h) = axis(y, h, height)?;
                Some([left, top, w, h])
            })
            .unwrap_or([0, 0, width, height]);
        Some(Self {
            stride: stride as usize,
            frame_height: height as usize,
            visible: visible.map(|n| n as usize),
            nv12,
        })
    }

    pub(super) fn buffer_size(&self) -> u32 {
        let y_bytes = self.stride * self.frame_height;
        (y_bytes + y_bytes / 2) as u32
    }

    /// 只接受覆盖整帧的缓冲区，忽略解码器在各行末尾和帧尾留下的额外字节。
    pub(super) fn copy_frame(&self, bytes: &[u8]) -> Option<DecodedYuvFrame> {
        let bytes = bytes.get(..self.buffer_size() as usize)?;
        let [x, y, w, h] = self.visible;
        let (luma, chroma) = bytes.split_at(self.stride * self.frame_height);
        let copy_plane = |plane: &[u8], scale: usize| {
            let mut dst = Vec::with_capacity((w / scale) * (h / scale));
            for row in plane
                .chunks_exact(self.stride / scale)
                .skip(y / scale)
                .take(h / scale)
            {
                dst.extend_from_slice(&row[x / scale..(x + w) / scale]);
            }
            dst
        };
        let (u_plane, v_plane) = if self.nv12 {
            let mut u = Vec::with_capacity(w * h / 4);
            let mut v = Vec::with_capacity(w * h / 4);
            for row in chroma.chunks_exact(self.stride).skip(y / 2).take(h / 2) {
                for pair in row[x..x + w].chunks_exact(2) {
                    u.push(pair[0]);
                    v.push(pair[1]);
                }
            }
            (u, v)
        } else {
            let (u, v) = chroma.split_at(chroma.len() / 2);
            (copy_plane(u, 2), copy_plane(v, 2))
        };
        Some(DecodedYuvFrame::yuv420p(
            w as u32,
            h as u32,
            copy_plane(luma, 1),
            u_plane,
            v_plane,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::MfLayout;

    #[test]
    fn nv12_discards_zero_columns_and_stride_padding_before_rendering() {
        let layout = MfLayout::new(8, 4, Some(10), true, [[0, 0, 6, 4], [0, 0, 8, 4]]).unwrap();
        let mut bytes = [0; 60];
        for row in bytes[..40].chunks_exact_mut(10) {
            row[..6].fill(32);
        }
        bytes[40..46].copy_from_slice(&[81, 91, 82, 92, 83, 93]);
        bytes[50..56].copy_from_slice(&[84, 94, 85, 95, 86, 96]);
        let frame = layout.copy_frame(&bytes).unwrap();
        assert_eq!((frame.width, frame.height), (6, 4));
        assert_eq!(frame.y_plane, [32; 24]);
        let (u_plane, v_plane) = frame.yuv420p_planes().unwrap();
        assert_eq!(u_plane, [81, 82, 83, 84, 85, 86]);
        assert_eq!(v_plane, [91, 92, 93, 94, 95, 96]);
    }

    #[test]
    fn iyuv_uses_full_plane_offsets_and_half_chroma_stride() {
        let layout = MfLayout::new(8, 8, Some(10), false, [[2, 2, 4, 4]]).unwrap();
        let bytes: Vec<u8> = (0..120).collect();
        let frame = layout.copy_frame(&bytes).unwrap();
        assert_eq!((frame.width, frame.height), (4, 4));
        assert_eq!(
            frame.y_plane,
            [22, 23, 24, 25, 32, 33, 34, 35, 42, 43, 44, 45, 52, 53, 54, 55]
        );
        let (u_plane, v_plane) = frame.yuv420p_planes().unwrap();
        assert_eq!(u_plane, [86, 87, 91, 92]);
        assert_eq!(v_plane, [106, 107, 111, 112]);
    }

    #[test]
    fn invalid_aperture_falls_back_and_preserves_complete_chroma_blocks() {
        let areas = [[-2, 0, 6, 6], [0, 0, 10, 6], [1, 1, 6, 6]];
        let layout = MfLayout::new(8, 8, None, false, areas).unwrap();
        assert_eq!(layout.visible, [2, 2, 4, 4]);
        let whole = MfLayout::new(4, 8, None, true, []).unwrap();
        assert_eq!(whole.visible, [0, 0, 4, 8]);
        assert_eq!(whole.buffer_size(), 48);
        assert!(whole.copy_frame(&[0; 47]).is_none());
        assert_eq!(whole.copy_frame(&[0; 48]).unwrap().y_plane.len(), 32);
    }

    #[test]
    fn malformed_layouts_cannot_overrun_the_locked_buffer() {
        for stride in [-8, 0, 6, 9] {
            assert!(MfLayout::new(8, 4, Some(stride), true, []).is_none());
        }
        for (w, h) in [
            (0, 2),
            (5, 6),
            (4, 1),
            (1 << 16, 1 << 16),
            (1 << 16, 3 << 14),
        ] {
            assert!(MfLayout::new(w, h, None, false, []).is_none());
        }
    }
}
