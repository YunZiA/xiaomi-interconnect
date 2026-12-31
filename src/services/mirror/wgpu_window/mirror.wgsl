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
    native_titlebar_height: f32,
    toolbar_scale: f32,
    show_unlock: u32,
    unlock_busy: u32,
    is_nv12: u32,
    _pad1: u32,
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

// 左侧工具图标都按约 12 个逻辑像素的外框绘制，返回到笔画中线的距离。
fn pin_distance(p: vec2<f32>) -> f32 {
    // 图钉倾斜 45 度，沿针杆折叠，只需绘制一侧。
    let q = vec2<f32>(abs(p.x + p.y), p.y - p.x) * 0.70710678;
    let head = sd_segment(q, vec2<f32>(0.0, -4.6), vec2<f32>(3.1, -4.6));
    let side = sd_segment(q, vec2<f32>(2.1, -4.6), vec2<f32>(2.6, -0.3));
    let shoulder = sd_segment(q, vec2<f32>(2.6, -0.3), vec2<f32>(4.5, 1.6));
    let base = sd_segment(q, vec2<f32>(0.0, 1.6), vec2<f32>(4.5, 1.6));
    let needle = sd_segment(q, vec2<f32>(0.0, 1.6), vec2<f32>(0.0, 7.7));
    return min(min(head, side), min(shoulder, min(base, needle)));
}

// 请求刷新 IDR 的双框图标，前框内部遮住后框。
fn refresh_distance(p: vec2<f32>) -> f32 {
    let offset = vec2<f32>(1.6, -1.6);
    let front = sd_rounded_box(p + offset, vec2<f32>(3.8), 1.5);
    let back = sd_rounded_box(p - offset, vec2<f32>(3.8), 1.5);
    return abs(min(front, abs(back)));
}

// p 已折叠到下半平面，超过 45 度时取到弧端的距离，让声波以圆头收尾。
fn sd_sound_wave(p: vec2<f32>, radius: f32) -> f32 {
    if (p.y > p.x) {
        return length(p - radius * normalize(vec2<f32>(1.0, 1.0)));
    }
    return abs(length(p) - radius);
}

fn speaker_distance(rel: vec2<f32>, audio_on: bool) -> f32 {
    let p = vec2<f32>(rel.x, abs(rel.y));
    let neck = vec2<f32>(-3.0, 2.5);
    let tip = vec2<f32>(-0.6, 5.3);
    let edge = vec2<f32>(0.0, 5.0);
    // 箱体只用圆角矩形的左半边，和锥盆共用开口。
    let back = abs(sd_rounded_box(p - vec2<f32>(neck.x, 0.0), vec2<f32>(2.5, neck.y), 1.0));
    let rim = sd_segment(p, vec2<f32>(edge.x, 0.0), edge);
    let cone = min(sd_segment(p, neck, tip), sd_segment(p, tip, edge));
    let body = min(select(rim, back, p.x < neck.x), cone);

    var mark: f32;
    if (audio_on) {
        mark = sd_sound_wave(p, 5.4);
    } else {
        let mute = vec2<f32>(abs(p.x - 4.05), p.y);
        mark = sd_segment(mute, vec2<f32>(0.0), vec2<f32>(1.6));
    }
    return min(body, mark);
}

// 锁屏快捷解锁按钮的挂锁图标（约 12 逻辑像素外框）。
fn lock_distance(p: vec2<f32>) -> f32 {
    let body = abs(sd_rounded_box(p - vec2<f32>(0.0, 2.0), vec2<f32>(4.2, 3.4), 1.2));
    let keyhole = sd_segment(p, vec2<f32>(0.0, 1.3), vec2<f32>(0.0, 2.9));
    let arch_center = vec2<f32>(0.0, -2.5);
    let q = vec2<f32>(abs(p.x), p.y);
    let shackle_leg = sd_segment(q, vec2<f32>(2.5, -2.5), vec2<f32>(2.5, -1.4));
    let shackle_arc = select(
        length(q - vec2<f32>(2.5, -2.5)),
        abs(length(p - arch_center) - 2.5),
        p.y <= -2.5,
    );
    return min(min(body, keyhole), min(shackle_arc, shackle_leg));
}

// delta 是相对按钮中心的物理像素偏移，图标与底色共用缩放和状态样式。
fn toolbar_button(bg: vec3<f32>, delta: vec2<f32>, s: f32, id: i32) -> vec3<f32> {
    let d = length(delta) - 11.5 * s;
    if (d >= 0.6) {
        return bg;
    }
    let hovered = u.hover_id == id;
    let pressed = u.pressed_id == id;
    let selected = (id == 21 && u.is_pinned != 0u) || (id == 22 && u.is_audio_on != 0u);
    var fill = vec3<f32>(select(0.882, 0.83, hovered));
    var ink = vec3<f32>(0.18, 0.18, 0.20);
    if (id == 23) {
        let busy = u.unlock_busy != 0u;
        fill = select(
            vec3<f32>(0.83, 0.89, 0.98),
            vec3<f32>(0.76, 0.84, 0.96),
            hovered || pressed || busy,
        );
        ink = select(vec3<f32>(0.08, 0.38, 0.88), vec3<f32>(0.05, 0.28, 0.72), busy);
    } else if (selected) {
        fill = select(vec3<f32>(0.83, 0.88, 0.96), vec3<f32>(0.78, 0.84, 0.94), hovered || pressed);
        ink = vec3<f32>(0.08, 0.38, 0.88);
    } else if (id == 10 && (hovered || pressed)) {
        fill = select(vec3<f32>(0.898, 0.224, 0.208), vec3<f32>(0.78, 0.20, 0.20), pressed);
        ink = vec3<f32>(1.0);
    } else if (pressed) {
        fill = vec3<f32>(0.78);
    }

    let p = delta / s;
    var stroke: f32;
    switch id {
        case 21: { stroke = pin_distance(p); }
        case 20: { stroke = refresh_distance(p); }
        // 主屏切换发声端，应用窗口仅切换本地静音。
        case 22: { stroke = speaker_distance(p, selected); }
        case 23: { stroke = lock_distance(p); }
        case 11: { stroke = sd_segment(p, vec2<f32>(-4.2, 1.0), vec2<f32>(4.2, 1.0)); }
        case 12: { stroke = abs(sd_rounded_box(p, vec2<f32>(3.8), 0.8)); }
        case 10: { stroke = sd_segment(abs(p), vec2<f32>(0.0), vec2<f32>(3.6)); }
        default: { return bg; }
    }
    let button = mix(bg, fill, 1.0 - smoothstep(-0.6, 0.6, d));
    let half_width = select(0.75, 0.8, id == 11 || id == 10);
    return mix(button, ink, 1.0 - smoothstep(-0.45 / s, 0.55 / s, stroke - half_width));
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

    // AppKit 绘制左侧标准按钮和窗口外框。工具随原生按钮淡入淡出，不参与滑动。
    if (u.native_titlebar_height > 0.0 && py < vy0) {
        let scale = u.native_titlebar_height / 42.0;
        let cy = u.native_titlebar_height * 0.5;
        let top = vec2<f32>(px - u.win_width, py - cy);
        if (u.show_unlock != 0u) {
            col = toolbar_button(col, top + vec2<f32>(126.0 * scale, 0.0), scale, 23);
        }
        col = toolbar_button(col, top + vec2<f32>(92.0 * scale, 0.0), scale, 21);
        col = toolbar_button(col, top + vec2<f32>(58.0 * scale, 0.0), scale, 20);
        col = toolbar_button(col, top + vec2<f32>(24.0 * scale, 0.0), scale, 22);
        return format_shell_pixel_anim(col, -2.0, ease_alpha);
    }

    // 自绘顶部控制栏位于视频上方（sy0 .. vy0）。
    if (py < vy0) {
        let top_py = (py - sy0) - slide_px;
        if (py < sy0 || px < sx0 || px > sx1 || ease_alpha <= 0.002 || top_py < 0.0 || outer_d > 0.9) {
            return vec4<f32>(0.0, 0.0, 0.0, 0.0);
        }
        let cy = (vy0 - sy0) * 0.52;
        let scale = u.toolbar_scale;
        // 中心与按钮编号对应 input.rs 的 hit_test_chrome_with_rect。
        let top = vec2<f32>(px, top_py);
        // 置顶、刷新 IDR、声音、以及锁屏态的快捷解锁。
        col = toolbar_button(col, top - vec2<f32>(sx0 + 24.0 * scale, cy), scale, 21);
        col = toolbar_button(col, top - vec2<f32>(sx0 + 58.0 * scale, cy), scale, 20);
        col = toolbar_button(col, top - vec2<f32>(sx0 + 92.0 * scale, cy), scale, 22);
        if (u.show_unlock != 0u) {
            col = toolbar_button(col, top - vec2<f32>(sx0 + 126.0 * scale, cy), scale, 23);
        }
        // 最小化、缩放、关闭。
        col = toolbar_button(col, top - vec2<f32>(sx1 - 92.0 * scale, cy), scale, 11);
        col = toolbar_button(col, top - vec2<f32>(sx1 - 58.0 * scale, cy), scale, 12);
        col = toolbar_button(col, top - vec2<f32>(sx1 - 24.0 * scale, cy), scale, 10);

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
        var u_raw: f32;
        var v_raw: f32;
        if (u.is_nv12 != 0u) {
            let uv_sample = textureSampleLevel(tex_u, samp, v_uv, 0.0);
            u_raw = uv_sample.r - 0.5;
            v_raw = uv_sample.g - 0.5;
        } else {
            u_raw = textureSampleLevel(tex_u, samp, v_uv, 0.0).r - 0.5;
            v_raw = textureSampleLevel(tex_v, samp, v_uv, 0.0).r - 0.5;
        }

        // BT.709 YUV（I420 / NV12）转 sRGB。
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
