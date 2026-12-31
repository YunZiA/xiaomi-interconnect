//! wgpu 设备、YUV 纹理、窗口合成及渲染参数。

use super::geometry::{chrome_bar_height_for_window, toolbar_scale, video_rect_for_window};
use super::init_telemetry::{self, WgpuInitError};
use super::session_control::{
    compute_screen_corner_radii, query_mirror_audio_enabled, query_mirror_phone_locked,
    query_mirror_unlock_in_progress, MirrorWindowBackend,
};
use super::super::window_ipc::MirrorInitStage;
use super::DecodedYuvFrame;
use bytemuck::{Pod, Zeroable};
use std::time::{Duration, Instant};

/// 冷启动首帧到达前的最小占位纹理尺寸，避免分配首帧必然被替换的高分辨率 GPU 纹理。
const INITIAL_PLACEHOLDER_TEX_SIZE: (u32, u32) = (2, 2);

/// 判断当前 GPU 纹理是否需要因分辨率或像素格式（I420 / NV12）变化而重建。
#[inline]
fn needs_texture_rebuild(
    cur_width: u32,
    cur_height: u32,
    cur_is_nv12: bool,
    next_width: u32,
    next_height: u32,
    next_is_nv12: bool,
) -> bool {
    cur_width != next_width || cur_height != next_height || cur_is_nv12 != next_is_nv12
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct MirrorUniforms {
    win_width: f32,
    win_height: f32,
    bar_height: f32,
    has_video: u32,
    video_rect: [f32; 4],   // [x0, y0, 宽, 高]，物理窗口像素
    corner_radii: [f32; 4], // [左上、右上、左下、右下]，物理窗口像素
    hover_id: i32, // -1 = 无；0..2 = 底部导航键（菜单/主页/返回）；10..12 = 窗口控制；20 = 刷新；21 = 置顶；22 = 声音；23 = 快捷解锁
    pressed_id: i32,
    is_srgb_surface: u32,
    is_pinned: u32,
    chrome_anim: f32, // 0.0 = 完全收起，1.0 = 完全展开
    is_audio_on: u32, // 1 表示电脑端播放，0 表示主屏切回手机或应用窗口本地静音。
    native_titlebar_height: f32, // 物理像素，0 表示由着色器绘制窗口控制键。
    toolbar_scale: f32,
    show_unlock: u32, // 1 表示手机处于锁屏态且本机身份支持快捷解锁
    unlock_busy: u32, // 1 表示当前正在进行跨端解锁认证
    is_nv12: u32,     // 1 表示双平面 NV12（tex_u 为 Rg8Unorm），0 表示三平面 YUV420P
    _pad1: u32,
}

const MIRROR_WGSL_SHADER: &str = include_str!("mirror.wgsl");

/// 单帧渲染提交结果，用于通知平台窗口层是否需要重新同步色彩空间等表面属性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderOutcome {
    /// 已成功上传待渲染帧、提交命令缓冲并呈现至交换链。
    Presented,
    /// 当前表面不可绘制（如被遮挡 `Occluded` 或超时），跳过本次 GPU 写入与提交，
    /// 避免在未调用 `queue.submit` 时堆积 `pending_writes` 暂存缓冲。
    Skipped,
    /// 表面已过期/次优并完成 `surface.configure` 重建，调用方需重新锁定平台层色彩空间。
    Reconfigured,
}

pub(super) struct WgpuMirrorRenderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pub(super) surface_config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    tex_width: u32,
    tex_height: u32,
    tex_is_nv12: bool,
    tex_y: wgpu::Texture,
    tex_u: wgpu::Texture,
    tex_v: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    /// 暂存的最新待上传 YUV 帧；仅在成功获取可呈现表面纹理后才执行 `queue.write_texture`。
    pending_frame: Option<DecodedYuvFrame>,
    /// 渲染器初始化起始时间，用于计算到首个有效视频帧呈现的耗时。
    created_at: Instant,
    /// 首次收到有效解码帧的时间，用于区分窗口等待首帧与首帧上传/呈现耗时。
    first_video_staged_at: Option<Instant>,
    /// 是否已记录首个有效视频帧呈现日志。
    first_video_frame_logged: bool,
    pub(super) has_video: bool,
    is_srgb_surface: bool,
    pub(super) source_ip: String,
    pub(super) context: MirrorWindowBackend,
    pub(super) video_aspect: f32,
    pub(super) last_corner_radii: [f32; 4],
    pub(super) hover_id: i32,
    pub(super) pressed_id: i32,
    pub(super) is_pinned: bool,
    last_audio_on: bool,
    last_phone_locked: bool,
    last_unlock_busy: bool,
    pub(super) chrome_anim: f32,
    /// AppKit 标题栏占用的物理像素高度，其他平台为 0。
    pub(super) native_titlebar_height: f32,
}

impl WgpuMirrorRenderer {
    pub(super) unsafe fn new(
        raw_display: raw_window_handle::RawDisplayHandle,
        raw_window: raw_window_handle::RawWindowHandle,
        win_width: u32,
        win_height: u32,
    ) -> Result<Self, WgpuInitError> {
        // Windows 投屏窗口使用 WS_EX_NOREDIRECTIONBITMAP，通过 DX12 DirectComposition 视觉对象
        // （CreateSwapChainForComposition）提供每像素预乘透明合成，避免误选不走 DirectComposition 的后端。
        #[cfg(target_os = "windows")]
        let (backends, backend_options) = {
            let mut opts = wgpu::BackendOptions::default();
            opts.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
            (wgpu::Backends::DX12, opts)
        };
        #[cfg(not(target_os = "windows"))]
        let (backends, backend_options) = (
            wgpu::Backends::VULKAN
                | wgpu::Backends::DX12
                | wgpu::Backends::METAL
                | wgpu::Backends::GL,
            wgpu::BackendOptions::default(),
        );

        let created_at = Instant::now();
        let t_surface = created_at;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            flags: wgpu::InstanceFlags::default(),
            backend_options,
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            display: None,
        });

        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(raw_display),
            raw_window_handle: raw_window,
        };
        // SAFETY: 调用方保证 `raw_display` 与 `raw_window` 在 `WgpuMirrorRenderer` 整个生命周期内保持有效，
        // 且平台窗口在释放本渲染器之后才销毁底层原生窗口句柄。
        let surface = match unsafe { instance.create_surface_unsafe(target) } {
            Ok(surface) => {
                init_telemetry::log_stage_ok(MirrorInitStage::Surface, t_surface.elapsed());
                surface
            }
            Err(err) => {
                init_telemetry::log_stage_failed(
                    MirrorInitStage::Surface,
                    t_surface.elapsed(),
                    "internal",
                    &err,
                );
                return Err(WgpuInitError::new(MirrorInitStage::Surface, err));
            }
        };

        let t_adapter = Instant::now();
        let request_adapter = |force_fallback_adapter| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter,
                apply_limit_buckets: false,
            }))
        };
        let adapter = match request_adapter(false) {
            Ok(adapter) => {
                let info = adapter.get_info();
                init_telemetry::log_adapter_selected(false, info.backend, t_adapter.elapsed());
                adapter
            }
            Err(primary_err) => {
                // 没有可用硬件适配器时仍尝试 WGPU 的软件适配器，保持窗口外壳和交互由本项目绘制。
                tracing::warn!(
                    elapsed_ms = init_telemetry::duration_ms(t_adapter.elapsed()),
                    code = "service_unavailable",
                    %primary_err,
                    "硬件 WGPU 适配器不可用，尝试软件适配器"
                );
                match request_adapter(true) {
                    Ok(adapter) => {
                        let info = adapter.get_info();
                        init_telemetry::log_adapter_selected(
                            true,
                            info.backend,
                            t_adapter.elapsed(),
                        );
                        adapter
                    }
                    Err(fallback_err) => {
                        let err = anyhow::anyhow!(
                            "WGPU 硬件与软件适配器均不可用: hardware={primary_err}; software={fallback_err}"
                        );
                        init_telemetry::log_stage_failed(
                            MirrorInitStage::Adapter,
                            t_adapter.elapsed(),
                            "service_unavailable",
                            &err,
                        );
                        return Err(WgpuInitError::new(MirrorInitStage::Adapter, err));
                    }
                }
            }
        };

        let t_device = Instant::now();
        let (device, queue) = match pollster::block_on(
            adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("mirror_wgpu_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults()
                    .using_resolution(adapter.limits())
                    .using_alignment(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
            }),
        ) {
            Ok(pair) => {
                init_telemetry::log_stage_ok(MirrorInitStage::Device, t_device.elapsed());
                pair
            }
            Err(err) => {
                init_telemetry::log_stage_failed(
                    MirrorInitStage::Device,
                    t_device.elapsed(),
                    "service_unavailable",
                    &err,
                );
                return Err(WgpuInitError::new(MirrorInitStage::Device, err));
            }
        };

        let t_cfg = Instant::now();
        let caps = surface.get_capabilities(&adapter);
        if caps.formats.is_empty() {
            let err = anyhow::anyhow!("wgpu surface reported no supported texture formats");
            init_telemetry::log_stage_failed(
                MirrorInitStage::SurfaceConfigure,
                t_cfg.elapsed(),
                "not_supported",
                &err,
            );
            return Err(WgpuInitError::new(MirrorInitStage::SurfaceConfigure, err));
        }
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .unwrap_or(caps.formats[0]);
        let is_srgb_surface = format.is_srgb();

        // Windows DirectComposition 组合交换链优先选用 `Mailbox`（Present(0, 0) 无撕裂标志且免等待 VBlank），
        // 避免 `Immediate` 携带 `DXGI_PRESENT_ALLOW_TEARING` 与组合交换链冲突；其余平台优先 `Immediate`。
        #[cfg(target_os = "windows")]
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            wgpu::PresentMode::Immediate
        };
        #[cfg(not(target_os = "windows"))]
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
            wgpu::PresentMode::Immediate
        } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };

        let alpha_mode = [
            wgpu::CompositeAlphaMode::PreMultiplied,
            wgpu::CompositeAlphaMode::PostMultiplied,
            wgpu::CompositeAlphaMode::Inherit,
        ]
        .into_iter()
        .find(|m| caps.alpha_modes.contains(m))
        .unwrap_or(caps.alpha_modes[0]);

        // 优先显式声明 sRGB 色彩空间（`mirror.wgsl` 视频与控制栏均按 sRGB 编码），
        // 避免在 macOS Display P3 广色域屏幕上按未管理色域直出导致画面偏艳丽。
        let color_space = if caps.format_capabilities.iter().any(|fc| {
            fc.format == format && fc.color_spaces.contains(wgpu::SurfaceColorSpaces::SRGB)
        }) {
            wgpu::SurfaceColorSpace::Srgb
        } else {
            wgpu::SurfaceColorSpace::Auto
        };

        let surface_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space,
            width: win_width.max(1),
            height: win_height.max(1),
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &surface_config);
        init_telemetry::log_stage_ok(MirrorInitStage::SurfaceConfigure, t_cfg.elapsed());

        let t_pipe = Instant::now();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mirror_yuv_shader"),
            source: wgpu::ShaderSource::Wgsl(MIRROR_WGSL_SHADER.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mirror_yuv_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mirror_yuv_pl"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mirror_yuv_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mirror_yuv_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mirror_uniforms"),
            size: std::mem::size_of::<MirrorUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let (init_w, init_h) = INITIAL_PLACEHOLDER_TEX_SIZE;
        let (tex_y, tex_u, tex_v, bind_group) = Self::create_yuv_textures(
            &device,
            &bind_group_layout,
            &sampler,
            &uniform_buf,
            init_w,
            init_h,
            false,
        );
        init_telemetry::log_stage_ok(MirrorInitStage::Pipeline, t_pipe.elapsed());

        Ok(Self {
            surface,
            device,
            queue,
            surface_config,
            pipeline,
            bind_group_layout,
            sampler,
            uniform_buf,
            tex_width: init_w,
            tex_height: init_h,
            tex_is_nv12: false,
            tex_y,
            tex_u,
            tex_v,
            bind_group,
            pending_frame: None,
            created_at,
            first_video_staged_at: None,
            first_video_frame_logged: false,
            has_video: false,
            is_srgb_surface,
            source_ip: String::new(),
            context: MirrorWindowBackend::default(),
            video_aspect: 9.0 / 20.0,
            last_corner_radii: [0.0; 4],
            hover_id: -1,
            pressed_id: -1,
            is_pinned: false,
            last_audio_on: true,
            last_phone_locked: false,
            last_unlock_busy: false,
            chrome_anim: 1.0,
            native_titlebar_height: 0.0,
        })
    }

    fn create_yuv_textures(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        uniform_buf: &wgpu::Buffer,
        width: u32,
        height: u32,
        is_nv12: bool,
    ) -> (wgpu::Texture, wgpu::Texture, wgpu::Texture, wgpu::BindGroup) {
        let mk_tex = |label: &str, w: u32, h: u32, format: wgpu::TextureFormat| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w.max(2),
                    height: h.max(2),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };

        let tex_y = mk_tex("mirror_tex_y", width, height, wgpu::TextureFormat::R8Unorm);
        let (tex_u, tex_v) = if is_nv12 {
            // NV12：tex_u 承载交织 UV（Rg8Unorm，cw × ch），tex_v 保留 2×2 占位以复用单一管线与 BindGroupLayout。
            (
                mk_tex(
                    "mirror_tex_uv",
                    width / 2,
                    height / 2,
                    wgpu::TextureFormat::Rg8Unorm,
                ),
                mk_tex("mirror_tex_v_placeholder", 2, 2, wgpu::TextureFormat::R8Unorm),
            )
        } else {
            (
                mk_tex(
                    "mirror_tex_u",
                    width / 2,
                    height / 2,
                    wgpu::TextureFormat::R8Unorm,
                ),
                mk_tex(
                    "mirror_tex_v",
                    width / 2,
                    height / 2,
                    wgpu::TextureFormat::R8Unorm,
                ),
            )
        };

        let view_y = tex_y.create_view(&wgpu::TextureViewDescriptor::default());
        let view_u = tex_u.create_view(&wgpu::TextureViewDescriptor::default());
        let view_v = tex_v.create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("mirror_yuv_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view_y),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view_u),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view_v),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniform_buf.as_entire_binding(),
                },
            ],
        });

        (tex_y, tex_u, tex_v, bind_group)
    }

    pub(super) fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.surface_config.width == width && self.surface_config.height == height {
            return;
        }
        self.surface_config.width = width;
        self.surface_config.height = height;
        self.surface.configure(&self.device, &self.surface_config);
    }

    /// 暂存最新解码帧并更新视频宽高比；不在获取可呈现纹理前写入 GPU 队列，
    /// 避免窗口被遮挡跳过提交时累积 `wgpu` 暂存缓冲导致内存泄漏。
    pub(super) fn stage_frame(&mut self, frame: DecodedYuvFrame) {
        if frame.width < 2 || frame.height < 2 {
            return;
        }
        if self.first_video_staged_at.is_none() {
            self.first_video_staged_at = Some(Instant::now());
        }
        self.video_aspect = (frame.width as f32) / (frame.height as f32);
        self.has_video = true;
        self.pending_frame = Some(frame);
    }

    fn upload_staged_frame_to_gpu(&mut self, frame: &DecodedYuvFrame) {
        if frame.width < 2 || frame.height < 2 {
            return;
        }
        let is_nv12 = frame.is_nv12();
        if needs_texture_rebuild(
            self.tex_width,
            self.tex_height,
            self.tex_is_nv12,
            frame.width,
            frame.height,
            is_nv12,
        ) {
            let (ty, tu, tv, bg) = Self::create_yuv_textures(
                &self.device,
                &self.bind_group_layout,
                &self.sampler,
                &self.uniform_buf,
                frame.width,
                frame.height,
                is_nv12,
            );
            self.tex_y = ty;
            self.tex_u = tu;
            self.tex_v = tv;
            self.bind_group = bg;
            self.tex_width = frame.width;
            self.tex_height = frame.height;
            self.tex_is_nv12 = is_nv12;
        }
        self.video_aspect = (frame.width as f32) / (frame.height as f32);

        let cw = frame.width / 2;
        let ch = frame.height / 2;

        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex_y,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &frame.y_plane,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(frame.width),
                rows_per_image: Some(frame.height),
            },
            wgpu::Extent3d {
                width: frame.width,
                height: frame.height,
                depth_or_array_layers: 1,
            },
        );
        if let Some(uv_plane) = frame.nv12_uv_plane() {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.tex_u,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                uv_plane,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(cw * 2),
                    rows_per_image: Some(ch),
                },
                wgpu::Extent3d {
                    width: cw,
                    height: ch,
                    depth_or_array_layers: 1,
                },
            );
        } else if let Some((u_plane, v_plane)) = frame.yuv420p_planes() {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.tex_u,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                u_plane,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(cw),
                    rows_per_image: Some(ch),
                },
                wgpu::Extent3d {
                    width: cw,
                    height: ch,
                    depth_or_array_layers: 1,
                },
            );
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.tex_v,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                v_plane,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(cw),
                    rows_per_image: Some(ch),
                },
                wgpu::Extent3d {
                    width: cw,
                    height: ch,
                    depth_or_array_layers: 1,
                },
            );
        }
        self.has_video = true;
    }

    pub(super) fn compute_video_rect(&self) -> [f32; 4] {
        video_rect_for_window(
            [
                self.surface_config.width as f32,
                self.surface_config.height as f32,
            ],
            self.video_aspect,
            self.native_titlebar_height,
        )
    }

    fn current_corner_radii(&self, video_rect: [f32; 4]) -> [f32; 4] {
        compute_screen_corner_radii(&self.context, &self.source_ip, video_rect[2], video_rect[3])
    }

    pub(super) fn poll_corner_radii_changed(&self) -> bool {
        let rect = self.compute_video_rect();
        let next = self.current_corner_radii(rect);
        let audio_changed = query_mirror_audio_enabled(&self.context, &self.source_ip) != self.last_audio_on;
        let lock_changed =
            query_mirror_phone_locked(&self.context, &self.source_ip) != self.last_phone_locked;
        let busy_changed = query_mirror_unlock_in_progress(&self.context, &self.source_ip)
            != self.last_unlock_busy;
        audio_changed
            || lock_changed
            || busy_changed
            || next
                .iter()
                .zip(self.last_corner_radii.iter())
                .any(|(a, b)| (a - b).abs() > 0.25)
    }

    pub(super) fn render_frame(&mut self) -> RenderOutcome {
        // 先获取可呈现的表面纹理；若被遮挡或表面失效则立即返回，绝不在未提交前执行任何 queue 写入。
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) => f,
            wgpu::CurrentSurfaceTexture::Suboptimal(f) => {
                drop(f);
                self.surface.configure(&self.device, &self.surface_config);
                return RenderOutcome::Reconfigured;
            }
            wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.surface_config);
                return RenderOutcome::Reconfigured;
            }
            _ => return RenderOutcome::Skipped,
        };

        if let Some(yuv) = self.pending_frame.take() {
            self.upload_staged_frame_to_gpu(&yuv);
        }

        let video_rect = self.compute_video_rect();
        let corner_radii = self.current_corner_radii(video_rect);
        let audio_on = query_mirror_audio_enabled(&self.context, &self.source_ip);
        let phone_locked = query_mirror_phone_locked(&self.context, &self.source_ip);
        let unlock_busy = query_mirror_unlock_in_progress(&self.context, &self.source_ip);
        self.last_corner_radii = corner_radii;
        self.last_audio_on = audio_on;
        self.last_phone_locked = phone_locked;
        self.last_unlock_busy = unlock_busy;
        let win_width = self.surface_config.width as f32;
        let win_height = self.surface_config.height as f32;
        let bar_height = chrome_bar_height_for_window(win_height);
        let uniforms = MirrorUniforms {
            win_width,
            win_height,
            bar_height,
            has_video: u32::from(self.has_video),
            video_rect,
            corner_radii,
            hover_id: self.hover_id,
            pressed_id: self.pressed_id,
            is_srgb_surface: u32::from(self.is_srgb_surface),
            is_pinned: u32::from(self.is_pinned),
            chrome_anim: self.chrome_anim,
            is_audio_on: u32::from(audio_on),
            native_titlebar_height: self.native_titlebar_height,
            toolbar_scale: toolbar_scale(win_width, bar_height, video_rect, phone_locked),
            show_unlock: u32::from(phone_locked),
            unlock_busy: u32::from(unlock_busy),
            is_nv12: u32::from(self.tex_is_nv12),
            _pad1: 0,
        };
        self.queue
            .write_buffer(&self.uniform_buf, 0, bytemuck::bytes_of(&uniforms));

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mirror_render_encoder"),
            });

        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("mirror_render_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            rpass.set_pipeline(&self.pipeline);
            rpass.set_bind_group(0, &self.bind_group, &[]);
            rpass.draw(0..3, 0..1);
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(frame);
        if self.has_video && !self.first_video_frame_logged {
            self.first_video_frame_logged = true;
            let since_init = self.created_at.elapsed();
            let since_first_stage = self
                .first_video_staged_at
                .map(|t| t.elapsed())
                .unwrap_or(Duration::ZERO);
            init_telemetry::log_first_valid_video_frame(
                since_init,
                since_first_stage,
                self.tex_is_nv12,
            );
        }
        RenderOutcome::Presented
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_uniforms_alignment_and_placeholder_size_invariants() {
        assert_eq!(
            std::mem::size_of::<MirrorUniforms>() % 16,
            0,
            "MirrorUniforms 必须满足 WGSL 16 字节对齐要求"
        );
        assert_eq!(INITIAL_PLACEHOLDER_TEX_SIZE, (2, 2));
    }

    #[test]
    fn texture_rebuild_triggers_on_resolution_or_pixel_format_change() {
        // 相同分辨率与像素格式无需重建。
        assert!(!needs_texture_rebuild(1080, 2400, true, 1080, 2400, true));
        assert!(!needs_texture_rebuild(1080, 2400, false, 1080, 2400, false));
        // 从初始 2x2 占位切换到首帧需要重建。
        assert!(needs_texture_rebuild(2, 2, false, 1080, 2400, true));
        // 分辨率变化（如横竖屏旋转）需要重建。
        assert!(needs_texture_rebuild(1080, 2400, true, 2400, 1080, true));
        // 同分辨率下 NV12 <-> I420 切换（如硬件解码器回退到软件解码器）需要重建。
        assert!(needs_texture_rebuild(1080, 2400, true, 1080, 2400, false));
        assert!(needs_texture_rebuild(1080, 2400, false, 1080, 2400, true));
    }

    #[test]
    fn metal_or_wgpu_nv12_and_yuv420p_render_identical_pixels() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL
                | wgpu::Backends::VULKAN
                | wgpu::Backends::DX12
                | wgpu::Backends::GL,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })) else {
            return;
        };
        let Ok((device, queue)) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("mirror_nv12_parity_test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults()
                .using_resolution(adapter.limits())
                .using_alignment(adapter.limits()),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
        })) else {
            return;
        };

        let width = 64u32;
        let height = 64u32;
        let cw = width / 2;
        let ch = height / 2;
        let mut y_plane = vec![0u8; (width * height) as usize];
        let mut u_plane = vec![0u8; (cw * ch) as usize];
        let mut v_plane = vec![0u8; (cw * ch) as usize];
        let mut uv_plane = vec![0u8; (cw * ch * 2) as usize];
        for row in 0..height as usize {
            for col in 0..width as usize {
                y_plane[row * width as usize + col] = (24 + ((row * 3 + col * 2) % 200)) as u8;
            }
        }
        for row in 0..ch as usize {
            for col in 0..cw as usize {
                let idx = row * cw as usize + col;
                let u_val = (40 + (col * 5) % 180) as u8;
                let v_val = (40 + (row * 5) % 180) as u8;
                u_plane[idx] = u_val;
                v_plane[idx] = v_val;
                uv_plane[idx * 2] = u_val;
                uv_plane[idx * 2 + 1] = v_val;
            }
        }

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mirror_yuv_shader_test"),
            source: wgpu::ShaderSource::Wgsl(MIRROR_WGSL_SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("mirror_yuv_bgl_test"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mirror_yuv_pl_test"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("mirror_yuv_pipeline_test"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("mirror_yuv_sampler_test"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("mirror_uniforms_test"),
            size: std::mem::size_of::<MirrorUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let render_once = |is_nv12: bool| -> Vec<u8> {
            let (tex_y, tex_u, tex_v, bind_group) = WgpuMirrorRenderer::create_yuv_textures(
                &device,
                &layout,
                &sampler,
                &uniform_buf,
                width,
                height,
                is_nv12,
            );
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex_y,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &y_plane,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            if is_nv12 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex_u,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &uv_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(cw * 2),
                        rows_per_image: Some(ch),
                    },
                    wgpu::Extent3d {
                        width: cw,
                        height: ch,
                        depth_or_array_layers: 1,
                    },
                );
            } else {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex_u,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &u_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(cw),
                        rows_per_image: Some(ch),
                    },
                    wgpu::Extent3d {
                        width: cw,
                        height: ch,
                        depth_or_array_layers: 1,
                    },
                );
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tex_v,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &v_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(cw),
                        rows_per_image: Some(ch),
                    },
                    wgpu::Extent3d {
                        width: cw,
                        height: ch,
                        depth_or_array_layers: 1,
                    },
                );
            }

            let uniforms = MirrorUniforms {
                win_width: width as f32,
                win_height: height as f32,
                bar_height: 0.0,
                has_video: 1,
                video_rect: [0.0, 0.0, width as f32, height as f32],
                corner_radii: [0.0; 4],
                hover_id: -1,
                pressed_id: -1,
                is_srgb_surface: 0,
                is_pinned: 0,
                chrome_anim: 0.0,
                is_audio_on: 1,
                native_titlebar_height: 0.0,
                toolbar_scale: 1.0,
                show_unlock: 0,
                unlock_busy: 0,
                is_nv12: u32::from(is_nv12),
                _pad1: 0,
            };
            queue.write_buffer(&uniform_buf, 0, bytemuck::bytes_of(&uniforms));

            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("mirror_offscreen_target"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());
            let bytes_per_row = width * 4;
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("mirror_readback"),
                size: (bytes_per_row * height) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("mirror_test_encoder"),
            });
            {
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("mirror_test_pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rpass.set_pipeline(&pipeline);
                rpass.set_bind_group(0, &bind_group, &[]);
                rpass.draw(0..3, 0..1);
            }
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height),
                    },
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(std::iter::once(encoder.finish()));

            let slice = readback.slice(..);
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            slice.map_async(wgpu::MapMode::Read, move |res| {
                let _ = tx.send(res);
            });
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            rx.recv().unwrap().unwrap();
            let pixels = slice
                .get_mapped_range()
                .expect("映射 GPU 回读缓冲区失败")
                .to_vec();
            readback.unmap();
            pixels
        };

        let i420_pixels = render_once(false);
        let nv12_pixels = render_once(true);
        assert_eq!(i420_pixels.len(), nv12_pixels.len());
        assert!(
            nv12_pixels.iter().any(|&b| b > 0),
            "离屏渲染输出不应全黑/全透明"
        );
        let max_diff = i420_pixels
            .iter()
            .zip(nv12_pixels.iter())
            .map(|(&a, &b)| a.abs_diff(b))
            .max()
            .unwrap_or(0);
        assert_eq!(
            max_diff, 0,
            "真实 GPU 上 NV12 双平面直接采样与 YUV420P 三平面渲染像素必须逐字节一致"
        );
    }
}
