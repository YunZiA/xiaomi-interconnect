struct Uniforms {
    win_width: f32,
    win_height: f32,
    bar_height: f32,
    has_video: u32,
    video_rect: vec4<f32>,
    corner_radii: vec4<f32>,
    hover_id: i32,
    pressed_id: i32,
    is_srgb_surface: u32,
    is_pinned: u32,
    chrome_anim: f32,
    is_audio_on: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;
@group(0) @binding(4) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var uv = vec2<f32>(f32((vid << 1u) & 2u), f32(vid & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
    out.uv = uv;
    return out;
}

fn sd_rounded_box(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r, r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - r;
}

fn sd_rounded_box4(p: vec2<f32>, b: vec2<f32>, r: vec4<f32>) -> f32 {
    let rx = select(r.x, r.y, p.x > 0.0);
    let rw = select(r.z, r.w, p.x > 0.0);
    let rad = select(rx, rw, p.y > 0.0);
    let q = abs(p) - b + vec2<f32>(rad, rad);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - rad;
}

fn sd_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    return pow(max(c, vec3<f32>(0.0)), vec3<f32>(2.2));
}

fn format_shell_pixel_anim(srgb: vec3<f32>, outer_d: f32, anim_alpha: f32) -> vec4<f32> {
    if (outer_d > 0.9 || anim_alpha <= 0.001) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let outer_alpha = (1.0 - smoothstep(-0.75, 0.75, outer_d)) * clamp(anim_alpha, 0.0, 1.0);
    // 圆角窗口外缘的一像素细边框（#C8C8C8）。
    let border_mix = smoothstep(-1.5, -0.35, outer_d);
    let bordered_srgb = mix(srgb, vec3<f32>(0.78, 0.78, 0.79), border_mix * 0.75);
    var linear_or_srgb = bordered_srgb;
    if (u.is_srgb_surface != 0u) {
        linear_or_srgb = srgb_to_linear(bordered_srgb);
    }
    return vec4<f32>(linear_or_srgb * outer_alpha, outer_alpha);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let px = in.uv.x * u.win_width;
    let py = in.uv.y * u.win_height;
    let s = clamp(u.bar_height / 42.0, 1.0, 2.2);
    let is_pinned = u.is_pinned != 0u;
    let pos = clamp(u.chrome_anim, 0.0, 1.0);
    let ease_alpha = smoothstep(0.02, 0.92, pos);
    let slide_px = (1.0 - pos) * (u.bar_height * 0.58);

    let vx0 = u.video_rect.x;
    let vy0 = u.video_rect.y;
    let vw = max(1.0, u.video_rect.z);
    let vh = max(1.0, u.video_rect.w);

    // 外壳包围视频和上下控制栏，避免分离的空白区域。
    let sx0 = max(0.0, vx0 - 2.0);
    let sx1 = min(u.win_width, vx0 + vw + 2.0);
    let sw = max(1.0, sx1 - sx0);
    let sy0 = max(0.0, vy0 - u.bar_height);
    let sy1 = min(u.win_height, vy0 + vh + u.bar_height);
    let sh = max(1.0, sy1 - sy0);
    let shell_center = vec2<f32>(sx0 + sw * 0.5, sy0 + sh * 0.5);

    let outer_r = clamp(min(sw, sh) * 0.055, 18.0, 38.0);
    // 按 slide_px 移动上下边界，实现控制栏滑入滑出。
    let py_shell = select(py + slide_px, py - slide_px, py < shell_center.y);
    let outer_d = sd_rounded_box(
        vec2<f32>(px, py_shell) - shell_center,
        vec2<f32>(sw * 0.5 - 1.0, sh * 0.5 - 1.0),
        outer_r,
    );

    // 浅银灰色窗口外壳（#EDEDED）。
    let shell_bg = vec3<f32>(0.929, 0.929, 0.929);
    var col = shell_bg;

    // 顶部控制栏位于视频上方（sy0 .. vy0）。
    if (py < vy0) {
        let top_py = (py - sy0) - slide_px;
        if (py < sy0 || px < sx0 || px > sx1 || ease_alpha <= 0.002 || top_py < 0.0 || outer_d > 0.9) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let cy = (vy0 - sy0) * 0.52;
        // 左侧按钮 21：置顶开关，倾斜 45 度图钉。
        let c_pin = vec2<f32>(sx0 + 24.0 * s, cy);
        let rel_pin0 = (vec2<f32>(px, top_py) - c_pin) / s;
        if (abs(rel_pin0.x) < 16.0 && abs(rel_pin0.y) < 14.0) {
            if (u.hover_id == 21 || u.pressed_id == 21 || is_pinned) {
                let pill = sd_rounded_box(rel_pin0, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    col = select(vec3<f32>(0.85, 0.85, 0.85), vec3<f32>(0.80, 0.85, 0.94), is_pinned);
                }
            }
            let k = 0.70710678;
            let rp = vec2<f32>(rel_pin0.x * k + rel_pin0.y * k, -rel_pin0.x * k + rel_pin0.y * k);
            let d_head = sd_segment(rp, vec2<f32>(-3.6, -5.8), vec2<f32>(3.6, -5.8)) - 0.75;
            let d_left = sd_segment(rp, vec2<f32>(-2.4, -5.8), vec2<f32>(-3.4, 1.0)) - 0.7;
            let d_right = sd_segment(rp, vec2<f32>(2.4, -5.8), vec2<f32>(3.4, 1.0)) - 0.7;
            let d_base = sd_segment(rp, vec2<f32>(-4.8, 1.0), vec2<f32>(4.8, 1.0)) - 0.75;
            let d_needle = sd_segment(rp, vec2<f32>(0.0, 1.0), vec2<f32>(0.0, 7.2)) - 0.75;
            let d_pin = min(min(min(d_head, d_left), min(d_right, d_base)), d_needle);
            let a_pin = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_pin);
            var pin_c = vec3<f32>(0.24, 0.24, 0.26);
            if (is_pinned) {
                pin_c = vec3<f32>(0.08, 0.38, 0.88);
            }
            col = mix(col, pin_c, a_pin);
        }

        // 左侧按钮 20：刷新 IDR，重叠圆角方块。
        let c_sq = vec2<f32>(sx0 + 58.0 * s, cy);
        let rel_sq = (vec2<f32>(px, top_py) - c_sq) / s;
        if (abs(rel_sq.x) < 16.0 && abs(rel_sq.y) < 14.0) {
            if (u.hover_id == 20 || u.pressed_id == 20) {
                let pill = sd_rounded_box(rel_sq, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    col = vec3<f32>(0.85, 0.85, 0.85);
                }
            }
            let front_box = sd_rounded_box(rel_sq - vec2<f32>(-1.8, 1.8), vec2<f32>(5.6, 5.6), 2.0);
            let front_stroke = abs(front_box) - 0.75;
            let back_box = sd_rounded_box(rel_sq - vec2<f32>(2.2, -2.2), vec2<f32>(5.4, 5.4), 2.0);
            let back_stroke = max(abs(back_box) - 0.75, -front_box - 0.8);
            let d_icon = min(front_stroke, back_stroke);
            let a_icon = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_icon);
            let icon_c = select(vec3<f32>(0.42, 0.42, 0.45), vec3<f32>(0.18, 0.18, 0.20), u.hover_id == 20);
            col = mix(col, icon_c, a_icon);
        }

        // 左侧按钮 22 切换主屏发声端或应用窗口的本地静音状态。
        let is_audio_on = u.is_audio_on != 0u;
        let c_spk = vec2<f32>(sx0 + 92.0 * s, cy);
        let rel_spk = (vec2<f32>(px, top_py) - c_spk) / s;
        if (abs(rel_spk.x) < 16.0 && abs(rel_spk.y) < 14.0) {
            if (u.hover_id == 22 || u.pressed_id == 22 || is_audio_on) {
                let pill = sd_rounded_box(rel_spk, vec2<f32>(13.0, 11.0), 5.0);
                if (pill < 0.0) {
                    if (is_audio_on) {
                        col = select(vec3<f32>(0.83, 0.88, 0.96), vec3<f32>(0.78, 0.84, 0.94), u.hover_id == 22);
                    } else {
                        col = vec3<f32>(0.85, 0.85, 0.85);
                    }
                }
            }
            // 扬声器箱体 + 锥盆轮廓
            let d_box = abs(sd_rounded_box(rel_spk - vec2<f32>(-5.0, 0.0), vec2<f32>(1.8, 2.5), 0.6)) - 0.72;
            let d_cone_t = sd_segment(rel_spk, vec2<f32>(-3.4, -2.3), vec2<f32>(0.4, -5.2)) - 0.72;
            let d_cone_b = sd_segment(rel_spk, vec2<f32>(-3.4, 2.3), vec2<f32>(0.4, 5.2)) - 0.72;
            let d_cone_r = sd_segment(rel_spk, vec2<f32>(0.4, -5.2), vec2<f32>(0.4, 5.2)) - 0.72;
            var d_spk = min(min(d_box, d_cone_t), min(d_cone_b, d_cone_r));
            if (is_audio_on) {
                let arc_c = rel_spk - vec2<f32>(0.2, 0.0);
                let r1 = length(arc_c);
                var d_w1 = 99.0;
                if (arc_c.x > 1.0 && abs(arc_c.y) < 3.1) {
                    d_w1 = abs(r1 - 3.6) - 0.68;
                }
                var d_w2 = 99.0;
                if (arc_c.x > 1.8 && abs(arc_c.y) < 5.2) {
                    d_w2 = abs(r1 - 6.2) - 0.68;
                }
                d_spk = min(d_spk, min(d_w1, d_w2));
            } else {
                let d_x1 = sd_segment(rel_spk, vec2<f32>(2.8, -2.5), vec2<f32>(6.8, 2.5)) - 0.72;
                let d_x2 = sd_segment(rel_spk, vec2<f32>(2.8, 2.5), vec2<f32>(6.8, -2.5)) - 0.72;
                d_spk = min(d_spk, min(d_x1, d_x2));
            }
            let a_spk = 1.0 - smoothstep(-0.45 / s, 0.55 / s, d_spk);
            var spk_c = vec3<f32>(0.44, 0.44, 0.47);
            if (is_audio_on) {
                spk_c = vec3<f32>(0.08, 0.38, 0.88);
            } else if (u.hover_id == 22) {
                spk_c = vec3<f32>(0.20, 0.20, 0.22);
            }
            col = mix(col, spk_c, a_spk);
        }

        // 右侧窗口控制：最小化（11）、缩放（12）、关闭（10）。
        let r_btn = 11.5 * s;

        // 按钮 11：最小化（─）。
        let c_min = vec2<f32>(sx1 - 92.0 * s, cy);
        let d_min = length(vec2<f32>(px, top_py) - c_min) - r_btn;
        if (d_min < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            if (u.pressed_id == 11) {
                btn_bg = vec3<f32>(0.78, 0.78, 0.78);
            } else if (u.hover_id == 11) {
                btn_bg = vec3<f32>(0.83, 0.83, 0.83);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_min));
            let rel = (vec2<f32>(px, top_py) - c_min) / s;
            let m_d = sd_segment(rel, vec2<f32>(-4.2, 1.0), vec2<f32>(4.2, 1.0)) - 0.8;
            let m_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, m_d);
            col = mix(col, vec3<f32>(0.18, 0.18, 0.20), m_a);
        }

        // 按钮 12：缩放（□）。
        let c_max = vec2<f32>(sx1 - 58.0 * s, cy);
        let d_max = length(vec2<f32>(px, top_py) - c_max) - r_btn;
        if (d_max < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            if (u.pressed_id == 12) {
                btn_bg = vec3<f32>(0.78, 0.78, 0.78);
            } else if (u.hover_id == 12) {
                btn_bg = vec3<f32>(0.83, 0.83, 0.83);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_max));
            let rel = (vec2<f32>(px, top_py) - c_max) / s;
            let b_d = abs(sd_rounded_box(rel, vec2<f32>(3.8, 3.8), 0.8)) - 0.75;
            let b_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, b_d);
            col = mix(col, vec3<f32>(0.18, 0.18, 0.20), b_a);
        }

        // 按钮 10：关闭（×）。
        let c_cls = vec2<f32>(sx1 - 24.0 * s, cy);
        let d_cls = length(vec2<f32>(px, top_py) - c_cls) - r_btn;
        if (d_cls < 1.0) {
            var btn_bg = vec3<f32>(0.882, 0.882, 0.882);
            var fg_col = vec3<f32>(0.18, 0.18, 0.20);
            if (u.pressed_id == 10) {
                btn_bg = vec3<f32>(0.78, 0.20, 0.20);
                fg_col = vec3<f32>(1.0, 1.0, 1.0);
            } else if (u.hover_id == 10) {
                btn_bg = vec3<f32>(0.898, 0.224, 0.208);
                fg_col = vec3<f32>(1.0, 1.0, 1.0);
            }
            col = mix(col, btn_bg, 1.0 - smoothstep(-0.6, 0.6, d_cls));
            let rel = (vec2<f32>(px, top_py) - c_cls) / s;
            let x_d = min(
                sd_segment(rel, vec2<f32>(-3.6, -3.6), vec2<f32>(3.6, 3.6)),
                sd_segment(rel, vec2<f32>(-3.6, 3.6), vec2<f32>(3.6, -3.6))
            ) - 0.8;
            let x_a = 1.0 - smoothstep(-0.45 / s, 0.55 / s, x_d);
            col = mix(col, fg_col, x_a);
        }

        return format_shell_pixel_anim(col, outer_d, ease_alpha);
    }

    // Android 底部导航栏，位于视频下方（vy0 + vh .. sy1）。
    let bottom_y0 = vy0 + vh;
    if (py >= bottom_y0) {
        let bot_py = py + slide_px;
        if (py > sy1 || px < sx0 || px > sx1 || ease_alpha <= 0.002 || bot_py >= sy1 || outer_d > 0.9) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let local_y = bot_py - bottom_y0;
        let third_w = sw / 3.0;
        let btn_idx = i32(clamp(floor((px - sx0) / third_w), 0.0, 2.0));
        let btn_cx = sx0 + (f32(btn_idx) + 0.5) * third_w;
        let btn_cy = (sy1 - bottom_y0) * 0.5;
        let rel = (vec2<f32>(px - btn_cx, local_y - btn_cy)) / s;

        // 导航栏悬停和按下反馈。
        let pill_d = sd_rounded_box(rel, vec2<f32>(min((third_w / s) * 0.36, 48.0), 14.0), 7.0);
        if (pill_d < 0.0) {
            if (u.pressed_id == btn_idx) {
                col = vec3<f32>(0.82, 0.82, 0.82);
            } else if (u.hover_id == btn_idx) {
                col = vec3<f32>(0.875, 0.875, 0.875);
            }
        }

        var icon_d = 100.0;
        if (btn_idx == 0) {
            // 左侧：最近任务（≡）。
            let l1 = sd_segment(rel, vec2<f32>(-6.2, -4.6), vec2<f32>(6.2, -4.6)) - 0.85;
            let l2 = sd_segment(rel, vec2<f32>(-6.2, 0.0), vec2<f32>(6.2, 0.0)) - 0.85;
            let l3 = sd_segment(rel, vec2<f32>(-6.2, 4.6), vec2<f32>(6.2, 4.6)) - 0.85;
            icon_d = min(min(l1, l2), l3);
        } else if (btn_idx == 1) {
            // 中间：主页（▢）。
            icon_d = abs(sd_rounded_box(rel, vec2<f32>(6.0, 6.0), 2.2)) - 0.9;
        } else {
            // 右侧：返回（<）。
            let d1 = sd_segment(rel, vec2<f32>(3.2, -6.0), vec2<f32>(-3.2, 0.0)) - 0.9;
            let d2 = sd_segment(rel, vec2<f32>(-3.2, 0.0), vec2<f32>(3.2, 6.0)) - 0.9;
            icon_d = min(d1, d2);
        }

        let icon_alpha = 1.0 - smoothstep(-0.45 / s, 0.55 / s, icon_d);
        let icon_col = vec3<f32>(0.20, 0.20, 0.22);
        col = mix(col, icon_col, icon_alpha);
        return format_shell_pixel_anim(col, outer_d, ease_alpha);
    }

    // 带设备圆角的中间视频区域。
    let screen_center = vec2<f32>(vx0 + vw * 0.5, vy0 + vh * 0.5);
    let screen_d = sd_rounded_box4(
        vec2<f32>(px, py) - screen_center,
        vec2<f32>(vw * 0.5, vh * 0.5),
        u.corner_radii,
    );

    if (screen_d > 1.8) {
        if (ease_alpha > 0.002 && outer_d <= 0.9) {
            return format_shell_pixel_anim(shell_bg, outer_d, ease_alpha);
        }
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }

    var screen_rgb = vec3<f32>(0.08, 0.09, 0.11);
    if (u.has_video == 0u) {
        let ph_half = select(vec2<f32>(36.0 * s, 64.0 * s), vec2<f32>(64.0 * s, 36.0 * s), vw > vh);
        let d = abs(sd_rounded_box(vec2<f32>(px, py) - screen_center, ph_half, 8.0 * s)) - 1.5;
        let a = 1.0 - smoothstep(-0.5, 0.8, d);
        screen_rgb = mix(vec3<f32>(0.09, 0.10, 0.12), vec3<f32>(0.32, 0.36, 0.44), a);
    } else {
        let v_uv = clamp(vec2<f32>((px - vx0) / vw, (py - vy0) / vh), vec2<f32>(0.0), vec2<f32>(1.0));
        let y_raw = textureSampleLevel(tex_y, samp, v_uv, 0.0).r;
        let u_raw = textureSampleLevel(tex_u, samp, v_uv, 0.0).r - 0.5;
        let v_raw = textureSampleLevel(tex_v, samp, v_uv, 0.0).r - 0.5;

        // BT.709 YUV420P 转 sRGB。
        let y_val = max(0.0, (y_raw - 0.062745) * 1.164384);
        let r = y_val + 1.792741 * v_raw;
        let g = y_val - 0.213249 * u_raw - 0.532909 * v_raw;
        let b = y_val + 2.112402 * u_raw;
        screen_rgb = clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    let bezel_col = vec3<f32>(0.83, 0.83, 0.83);
    let inner_edge = smoothstep(-0.7, 0.5, screen_d);
    let with_bezel = mix(screen_rgb, bezel_col, inner_edge);

    let outer_edge = smoothstep(0.5, 1.6, screen_d);
    let screen_alpha = 1.0 - outer_edge;
    let spandrel_alpha = clamp((1.0 - smoothstep(-0.75, 0.75, outer_d)) * ease_alpha, 0.0, 1.0);
    let final_alpha = mix(screen_alpha, spandrel_alpha, outer_edge);
    let final_srgb = mix(with_bezel, shell_bg, outer_edge * ease_alpha);
    var c = final_srgb;
    if (u.is_srgb_surface != 0u) {
        c = srgb_to_linear(final_srgb);
    }
    return vec4<f32>(c * final_alpha, final_alpha);
}
