#![forbid(unsafe_code)]

use std::borrow::Cow;

use eframe::egui;
use eframe::egui_wgpu;
use eframe::wgpu;
use jhdesk_core::protocol::FitMode;

use crate::input::ViewportRect;
use crate::video::{DecodedFrame, PixelFormat};
use crate::ClientError;

/// WGSL shader performing zero-CPU-copy BT.709 limited-range NV12 (`R8Unorm` Y + `Rg8Unorm` UV)
/// to linear `Rgba8UnormSrgb` conversion on the GPU.
///
/// `egui-wgpu`'s shader unconditionally applies `gamma_from_linear_rgba(textureSample(...))`,
/// so the output attachment is `Rgba8UnormSrgb` and this fragment shader converts BT.709 gamma
/// R'G'B' to linear RGB before returning.
pub const NV12_TO_RGBA_WGSL: &str = r#"
struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    let x = f32(i32(idx & 1u) * 4 - 1);
    let y = f32(i32(idx & 2u) * 2 - 1);
    var out: VertexOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
    return out;
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.x),
        srgb_to_linear_channel(rgb.y),
        srgb_to_linear_channel(rgb.z),
    );
}

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var tex_sampler: sampler;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let y_raw = textureSample(y_tex, tex_sampler, in.uv).r;
    let uv_raw = textureSample(uv_tex, tex_sampler, in.uv).rg;
    let y = max(0.0, (y_raw - (16.0 / 255.0)) * (255.0 / 219.0));
    let u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
    let v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    let r = clamp(y + 1.5748 * v, 0.0, 1.0);
    let g = clamp(y - 0.187324 * u - 0.468124 * v, 0.0, 1.0);
    let b = clamp(y + 1.8556 * u, 0.0, 1.0);
    return vec4<f32>(srgb_to_linear(vec3<f32>(r, g, b)), 1.0);
}
"#;

/// WGSL shader blitting a `Bgra8UnormSrgb` texture into the registered `Rgba8UnormSrgb` target.
/// Hardware sampling handles BGRA -> RGBA swizzling and sRGB -> linear decode, and the sRGB
/// render target encodes back to sRGB with zero CPU conversion.
pub const BGRA_TO_RGBA_WGSL: &str = r#"
struct VertexOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    let x = f32(i32(idx & 1u) * 4 - 1);
    let y = f32(i32(idx & 2u) * 2 - 1);
    var out: VertexOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    out.uv = vec2<f32>((x + 1.0) * 0.5, 1.0 - (y + 1.0) * 0.5);
    return out;
}

@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var tex_sampler: sampler;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let color = textureSample(src_tex, tex_sampler, in.uv);
    return vec4<f32>(color.rgb, 1.0);
}
"#;

/// Target format registered with `egui_wgpu::Renderer` (must be sRGB for `egui.wgsl`).
pub const OUTPUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// Input texture format for BGRA frames (hardware sRGB -> linear decode on sample).
pub const BGRA_INPUT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

/// Validated byte layout for uploading a `DecodedFrame` to GPU plane textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidatedFrameLayout {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y_plane_len: usize,
    pub uv_plane_len: usize,
}

/// Validates decoded frame dimensions against the active GPU device's `max_texture_dimension_2d`.
pub fn validate_frame_dimensions(
    width: u32,
    height: u32,
    max_dim: u32,
) -> Result<(), ClientError> {
    if width == 0 || height == 0 {
        return Err(ClientError::Decoder(
            "decoded frame has zero dimensions".to_owned(),
        ));
    }
    if width > max_dim || height > max_dim {
        return Err(ClientError::Decoder(format!(
            "decoded frame dimensions {width}x{height} exceed GPU max_texture_dimension_2d ({max_dim})"
        )));
    }
    Ok(())
}

/// Validates frame dimensions, strides, and backing buffer lengths using checked arithmetic.
pub fn validate_frame_buffer(frame: &DecodedFrame) -> Result<ValidatedFrameLayout, ClientError> {
    if frame.width == 0 || frame.height == 0 {
        return Err(ClientError::Decoder(
            "decoded frame has zero dimensions".to_owned(),
        ));
    }
    let width_usize = usize::try_from(frame.width)
        .map_err(|_| ClientError::Decoder("frame width overflow".to_owned()))?;
    let height_usize = usize::try_from(frame.height)
        .map_err(|_| ClientError::Decoder("frame height overflow".to_owned()))?;
    let y_stride_usize = usize::try_from(frame.y_stride)
        .map_err(|_| ClientError::Decoder("frame y_stride overflow".to_owned()))?;

    match frame.format {
        PixelFormat::Nv12 => {
            let uv_width = width_usize.div_ceil(2);
            let uv_height = height_usize.div_ceil(2);
            let min_uv_stride = uv_width
                .checked_mul(2)
                .ok_or_else(|| ClientError::Decoder("NV12 UV row width overflow".to_owned()))?;
            let uv_stride_usize = usize::try_from(frame.uv_stride)
                .map_err(|_| ClientError::Decoder("frame uv_stride overflow".to_owned()))?;
            if y_stride_usize < width_usize {
                return Err(ClientError::Decoder(format!(
                    "NV12 y_stride {} smaller than width {}",
                    frame.y_stride, frame.width
                )));
            }
            if uv_stride_usize < min_uv_stride {
                return Err(ClientError::Decoder(format!(
                    "NV12 uv_stride {} smaller than required {}",
                    frame.uv_stride, min_uv_stride
                )));
            }
            let y_plane_len = y_stride_usize
                .checked_mul(height_usize)
                .ok_or_else(|| ClientError::Decoder("NV12 Y plane size overflow".to_owned()))?;
            let uv_plane_len = uv_stride_usize
                .checked_mul(uv_height)
                .ok_or_else(|| ClientError::Decoder("NV12 UV plane size overflow".to_owned()))?;
            let total = y_plane_len
                .checked_add(uv_plane_len)
                .ok_or_else(|| ClientError::Decoder("NV12 buffer size overflow".to_owned()))?;
            if frame.data.len() < total {
                return Err(ClientError::Decoder(format!(
                    "NV12 frame buffer too small: got {}, need {total}",
                    frame.data.len()
                )));
            }
            Ok(ValidatedFrameLayout {
                width: frame.width,
                height: frame.height,
                y_stride: frame.y_stride,
                uv_stride: frame.uv_stride,
                y_plane_len,
                uv_plane_len,
            })
        }
        PixelFormat::Bgra8 => {
            let min_stride = width_usize
                .checked_mul(4)
                .ok_or_else(|| ClientError::Decoder("BGRA row width overflow".to_owned()))?;
            if y_stride_usize < min_stride {
                return Err(ClientError::Decoder(format!(
                    "BGRA y_stride {} smaller than required {min_stride}",
                    frame.y_stride
                )));
            }
            let total = y_stride_usize
                .checked_mul(height_usize)
                .ok_or_else(|| ClientError::Decoder("BGRA buffer size overflow".to_owned()))?;
            if frame.data.len() < total {
                return Err(ClientError::Decoder(format!(
                    "BGRA frame buffer too small: got {}, need {total}",
                    frame.data.len()
                )));
            }
            Ok(ValidatedFrameLayout {
                width: frame.width,
                height: frame.height,
                y_stride: frame.y_stride,
                uv_stride: 0,
                y_plane_len: total,
                uv_plane_len: 0,
            })
        }
    }
}

/// Computes the unclipped content rectangle where the remote video frame is drawn inside
/// `viewport`, matching `input::project_window_pointer_to_normalized` verbatim.
///
/// For `FitMode::Fill` (and oversized `FitMode::Actual`), the returned rectangle may extend
/// beyond `viewport`; callers should clip painting to `viewport`.
pub fn compute_video_draw_rect(
    viewport: ViewportRect,
    video_size: (u32, u32),
    fit_mode: FitMode,
) -> Option<ViewportRect> {
    if !viewport.x.is_finite()
        || !viewport.y.is_finite()
        || !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
        || video_size.0 == 0
        || video_size.1 == 0
    {
        return None;
    }

    let fw = video_size.0 as f32;
    let fh = video_size.1 as f32;
    let scale = match fit_mode {
        FitMode::Fit => (viewport.width / fw).min(viewport.height / fh),
        FitMode::Fill => (viewport.width / fw).max(viewport.height / fh),
        FitMode::Actual => 1.0,
    };

    let content_w = fw * scale;
    let content_h = fh * scale;
    if !content_w.is_finite() || !content_h.is_finite() || content_w <= 0.0 || content_h <= 0.0 {
        return None;
    }

    Some(ViewportRect {
        x: viewport.x + (viewport.width - content_w) * 0.5,
        y: viewport.y + (viewport.height - content_h) * 0.5,
        width: content_w,
        height: content_h,
    })
}

struct Nv12GpuState {
    size: (u32, u32),
    _y_texture: wgpu::Texture,
    _uv_texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct BgraGpuState {
    size: (u32, u32),
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

/// GPU video texture uploader and WGSL color-conversion renderer registered with `egui_wgpu`.
pub struct VideoTextureRenderer {
    sampler: wgpu::Sampler,
    nv12_bind_group_layout: wgpu::BindGroupLayout,
    nv12_pipeline: wgpu::RenderPipeline,
    bgra_bind_group_layout: wgpu::BindGroupLayout,
    bgra_pipeline: wgpu::RenderPipeline,
    output_texture: Option<wgpu::Texture>,
    output_view: Option<wgpu::TextureView>,
    output_size: Option<(u32, u32)>,
    texture_id: Option<egui::TextureId>,
    nv12_state: Option<Nv12GpuState>,
    bgra_state: Option<BgraGpuState>,
}

impl VideoTextureRenderer {
    pub fn new(render_state: &egui_wgpu::RenderState) -> Result<Self, ClientError> {
        let device = &render_state.device;
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("jhdesk-video-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let nv12_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("jhdesk-nv12-bgl"),
                entries: &[
                    texture_entry(0),
                    texture_entry(1),
                    sampler_entry(2),
                ],
            });
        let nv12_pipeline = create_fullscreen_pipeline(
            device,
            "jhdesk-nv12-pipeline",
            NV12_TO_RGBA_WGSL,
            &nv12_bind_group_layout,
        );

        let bgra_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("jhdesk-bgra-bgl"),
                entries: &[texture_entry(0), sampler_entry(1)],
            });
        let bgra_pipeline = create_fullscreen_pipeline(
            device,
            "jhdesk-bgra-pipeline",
            BGRA_TO_RGBA_WGSL,
            &bgra_bind_group_layout,
        );

        Ok(Self {
            sampler,
            nv12_bind_group_layout,
            nv12_pipeline,
            bgra_bind_group_layout,
            bgra_pipeline,
            output_texture: None,
            output_view: None,
            output_size: None,
            texture_id: None,
            nv12_state: None,
            bgra_state: None,
        })
    }

    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.texture_id
    }

    pub fn video_size(&self) -> Option<(u32, u32)> {
        self.output_size
    }

    /// Uploads a decoded NV12 or BGRA frame to GPU textures, executes the WGSL render pass into
    /// the registered `Rgba8UnormSrgb` texture, and returns its `egui::TextureId`.
    pub fn upload_frame(
        &mut self,
        render_state: &egui_wgpu::RenderState,
        frame: &DecodedFrame,
    ) -> Result<egui::TextureId, ClientError> {
        let layout = validate_frame_buffer(frame)?;
        let device = &render_state.device;
        let queue = &render_state.queue;
        let max_dim = device.limits().max_texture_dimension_2d;
        validate_frame_dimensions(layout.width, layout.height, max_dim)?;
        let frame_size = (layout.width, layout.height);

        self.ensure_output_target(render_state, frame_size);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("jhdesk-video-convert-encoder"),
        });

        match frame.format {
            PixelFormat::Nv12 => {
                self.bgra_state = None;
                self.ensure_nv12_inputs(device, frame_size);
                let Some(output_view) = self.output_view.as_ref() else {
                    return Err(ClientError::Decoder(
                        "video output texture view missing after allocation".to_owned(),
                    ));
                };
                let Some(state) = self.nv12_state.as_ref() else {
                    return Err(ClientError::Decoder(
                        "NV12 GPU input state missing after allocation".to_owned(),
                    ));
                };
                let Some(y_slice) = frame.data.get(..layout.y_plane_len) else {
                    return Err(ClientError::Decoder("NV12 Y plane out of bounds".to_owned()));
                };
                let uv_end = layout
                    .y_plane_len
                    .checked_add(layout.uv_plane_len)
                    .ok_or_else(|| ClientError::Decoder("NV12 UV plane end overflow".to_owned()))?;
                let Some(uv_slice) = frame.data.get(layout.y_plane_len..uv_end) else {
                    return Err(ClientError::Decoder("NV12 UV plane out of bounds".to_owned()));
                };
                let uv_width = layout.width.div_ceil(2);
                let uv_height = layout.height.div_ceil(2);

                write_texture_plane(
                    queue,
                    &state._y_texture,
                    y_slice,
                    layout.y_stride,
                    layout.height,
                    wgpu::Extent3d {
                        width: layout.width,
                        height: layout.height,
                        depth_or_array_layers: 1,
                    },
                );
                write_texture_plane(
                    queue,
                    &state._uv_texture,
                    uv_slice,
                    layout.uv_stride,
                    uv_height,
                    wgpu::Extent3d {
                        width: uv_width,
                        height: uv_height,
                        depth_or_array_layers: 1,
                    },
                );
                encode_fullscreen_pass(
                    &mut encoder,
                    output_view,
                    &self.nv12_pipeline,
                    &state.bind_group,
                );
            }
            PixelFormat::Bgra8 => {
                self.nv12_state = None;
                self.ensure_bgra_input(device, frame_size);
                let Some(output_view) = self.output_view.as_ref() else {
                    return Err(ClientError::Decoder(
                        "video output texture view missing after allocation".to_owned(),
                    ));
                };
                let Some(state) = self.bgra_state.as_ref() else {
                    return Err(ClientError::Decoder(
                        "BGRA GPU input state missing after allocation".to_owned(),
                    ));
                };
                let Some(bgra_slice) = frame.data.get(..layout.y_plane_len) else {
                    return Err(ClientError::Decoder("BGRA frame slice out of bounds".to_owned()));
                };
                write_texture_plane(
                    queue,
                    &state._texture,
                    bgra_slice,
                    layout.y_stride,
                    layout.height,
                    wgpu::Extent3d {
                        width: layout.width,
                        height: layout.height,
                        depth_or_array_layers: 1,
                    },
                );
                encode_fullscreen_pass(
                    &mut encoder,
                    output_view,
                    &self.bgra_pipeline,
                    &state.bind_group,
                );
            }
        }

        queue.submit(std::iter::once(encoder.finish()));

        self.texture_id.ok_or_else(|| {
            ClientError::Decoder("egui video texture ID missing after registration".to_owned())
        })
    }

    /// Releases GPU textures and unregisters the texture ID from `egui_wgpu::Renderer`.
    pub fn clear(&mut self, render_state: &egui_wgpu::RenderState) {
        if let Some(id) = self.texture_id.take() {
            render_state.renderer.write().free_texture(&id);
        }
        self.output_view = None;
        self.output_texture = None;
        self.output_size = None;
        self.nv12_state = None;
        self.bgra_state = None;
    }

    fn ensure_output_target(
        &mut self,
        render_state: &egui_wgpu::RenderState,
        size: (u32, u32),
    ) {
        if self.output_size == Some(size) && self.output_view.is_some() && self.texture_id.is_some()
        {
            return;
        }

        let texture = render_state.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("jhdesk-video-output-rgba"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: OUTPUT_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let mut renderer = render_state.renderer.write();
        match self.texture_id {
            Some(id) => {
                renderer.update_egui_texture_from_wgpu_texture(
                    &render_state.device,
                    &view,
                    wgpu::FilterMode::Linear,
                    id,
                );
            }
            None => {
                let id = renderer.register_native_texture(
                    &render_state.device,
                    &view,
                    wgpu::FilterMode::Linear,
                );
                self.texture_id = Some(id);
            }
        }
        drop(renderer);

        self.output_texture = Some(texture);
        self.output_view = Some(view);
        self.output_size = Some(size);
    }

    fn ensure_nv12_inputs(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        if self
            .nv12_state
            .as_ref()
            .is_some_and(|state| state.size == size)
        {
            return;
        }

        let y_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("jhdesk-video-nv12-y"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let uv_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("jhdesk-video-nv12-uv"),
            size: wgpu::Extent3d {
                width: size.0.div_ceil(2),
                height: size.1.div_ceil(2),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rg8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = uv_texture.create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("jhdesk-nv12-bg"),
            layout: &self.nv12_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });

        self.nv12_state = Some(Nv12GpuState {
            size,
            _y_texture: y_texture,
            _uv_texture: uv_texture,
            bind_group,
        });
    }

    fn ensure_bgra_input(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        if self
            .bgra_state
            .as_ref()
            .is_some_and(|state| state.size == size)
        {
            return;
        }

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("jhdesk-video-bgra"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: BGRA_INPUT_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("jhdesk-bgra-bg"),
            layout: &self.bgra_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
            ],
        });

        self.bgra_state = Some(BgraGpuState {
            size,
            _texture: texture,
            bind_group,
        });
    }
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

fn create_fullscreen_pipeline(
    device: &wgpu::Device,
    label: &str,
    wgsl_source: &str,
    bind_group_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(wgsl_source)),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(label),
        bind_group_layouts: &[bind_group_layout],
        push_constant_ranges: &[],
    });

    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: OUTPUT_FORMAT,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            strip_index_format: None,
            front_face: wgpu::FrontFace::Ccw,
            cull_mode: None,
            unclipped_depth: false,
            polygon_mode: wgpu::PolygonMode::Fill,
            conservative: false,
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview: None,
        cache: None,
    })
}

fn write_texture_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    data: &[u8],
    bytes_per_row: u32,
    rows_per_image: u32,
    size: wgpu::Extent3d,
) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(bytes_per_row),
            rows_per_image: Some(rows_per_image),
        },
        size,
    );
}

fn encode_fullscreen_pass(
    encoder: &mut wgpu::CommandEncoder,
    output_view: &wgpu::TextureView,
    pipeline: &wgpu::RenderPipeline,
    bind_group: &wgpu::BindGroup,
) {
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("jhdesk-video-convert-pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: output_view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        occlusion_query_set: None,
        timestamp_writes: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, bind_group, &[]);
    pass.draw(0..3, 0..1);
}
