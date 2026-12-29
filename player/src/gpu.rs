//! `wgpu` (Metal on macOS) presentation: the guest
//! framebuffer blit with Pixel/Scanlines/CRT shader modes, plus the
//! `egui-wgpu` overlay pass in the same command encoder.

use std::sync::Arc;

use winit::window::Window;

use crate::runtime::FrameBufferSnapshot;

/// Framebuffer scaling / shading mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderMode {
    /// Crisp nearest-neighbor scaling, zero blur.
    #[default]
    Pixel,
    /// Flat nearest-neighbor image with source-row scanlines:
    /// no curvature, grille, or vignette; brightness-matched
    /// to Pixel.
    Scanlines,
    /// Gentle curvature, source-row scanlines, aperture
    /// grille, vignette; brightness-matched to Pixel.
    Crt,
}

impl ShaderMode {
    /// WGSL uniform value.
    pub fn uniform_value(&self) -> u32 {
        match self {
            ShaderMode::Pixel => 0,
            ShaderMode::Scanlines => 1,
            ShaderMode::Crt => 2,
        }
    }
}

/// Where and how to present the guest frame this frame. All
/// rects are `[x, y, w, h]` in physical surface pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Presentation {
    pub mode: ShaderMode,
    /// Central viewport: matte letterbox fills it.
    pub viewport: [f32; 4],
    /// Aspect-preserved game rect inside `viewport`.
    pub fitted: [f32; 4],
    /// Frame line width around `fitted`.
    pub frame_px: f32,
}

/// sRGB-encoded 8-bit channel to linear light. The surface is
/// an sRGB format, so clear colours and shader outputs are
/// linear and the palette hex values land on screen exactly.
fn srgb_to_linear(c: u8) -> f32 {
    let c = c as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_rgba(c: egui::Color32) -> [f32; 4] {
    [
        srgb_to_linear(c.r()),
        srgb_to_linear(c.g()),
        srgb_to_linear(c.b()),
        1.0,
    ]
}

/// Owns the wgpu surface, device, guest blit pipeline, and
/// egui renderer for one window.
pub struct GpuState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    fb_texture: Option<wgpu::Texture>,
    fb_bind_group: Option<wgpu::BindGroup>,
    fb_dims: (u32, u32),
    uploaded_generation: u64,
    /// egui texture ids freed on a skipped (surface-error)
    /// frame, drained right after the next successful render.
    pending_texture_free: Vec<egui::TextureId>,
    pub egui_renderer: egui_wgpu::Renderer,
    pub surface_size: (u32, u32),
}

impl GpuState {
    /// Initialize wgpu on `window` (blocks briefly on adapter
    /// and device requests via `pollster`).
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            flags: wgpu::InstanceFlags::from_build_config(),
            backend_options: wgpu::BackendOptions::from_env_or_default(),
        });
        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("wgpu surface: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .ok_or_else(|| "no compatible wgpu adapter found".to_string())?;
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("uplcrane-player"),
                required_features: wgpu::Features::empty(),
                required_limits: adapter.limits(),
                ..Default::default()
            },
            None,
        ))
        .map_err(|e| format!("wgpu device: {e}"))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8UnormSrgb)
            .or_else(|| caps.formats.iter().copied().find(|f| f.is_srgb()))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| "surface exposes no texture formats".to_string())?;
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            wgpu::PresentMode::Fifo
        } else {
            caps.present_modes.first().copied().unwrap_or(wgpu::PresentMode::Fifo)
        };
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: 1,
            height: 1,
            present_mode,
            alpha_mode,
            view_formats: vec![format],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("guest-blit"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("guest-blit-layout"),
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
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: std::num::NonZeroU64::new(64),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("guest-blit-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("guest-blit"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("guest-nearest"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("guest-blit-uniforms"),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group_layout,
            sampler,
            uniform_buffer,
            fb_texture: None,
            fb_bind_group: None,
            fb_dims: (0, 0),
            uploaded_generation: u64::MAX,
            pending_texture_free: Vec::new(),
            egui_renderer,
            surface_size: (1, 1),
        })
    }

    /// Resize the surface (no-op for zero dimensions).
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        self.surface_size = (width, height);
    }

    /// Upload a new guest frame when its generation changed.
    pub fn upload_frame(&mut self, fb: &FrameBufferSnapshot) {
        if fb.rgba.is_empty() || fb.width == 0 || fb.height == 0 {
            self.fb_texture = None;
            self.fb_bind_group = None;
            self.fb_dims = (0, 0);
            self.uploaded_generation = fb.generation;
            return;
        }
        if fb.generation == self.uploaded_generation
            && self.fb_dims == (fb.width, fb.height)
            && self.fb_texture.is_some()
        {
            return;
        }
        if self.fb_dims != (fb.width, fb.height) || self.fb_texture.is_none() {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("guest-framebuffer"),
                size: wgpu::Extent3d {
                    width: fb.width,
                    height: fb.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[wgpu::TextureFormat::Rgba8UnormSrgb],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.fb_bind_group = Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("guest-framebuffer-binding"),
                layout: &self.bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: self.uniform_buffer.as_entire_binding(),
                    },
                ],
            }));
            self.fb_texture = Some(texture);
            self.fb_dims = (fb.width, fb.height);
        }
        let Some(texture) = &self.fb_texture else {
            return;
        };
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &fb.rgba[..],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(fb.width * 4),
                rows_per_image: Some(fb.height),
            },
            wgpu::Extent3d {
                width: fb.width,
                height: fb.height,
                depth_or_array_layers: 1,
            },
        );
        self.uploaded_generation = fb.generation;
    }

    fn write_uniforms(&self, present: &Presentation) {
        use crate::theme::palette::{HAIRLINE, MATTE};
        let mut words = [0u32; 16];
        words[0] = present.mode.uniform_value();
        words[1] = present.frame_px.to_bits();
        words[2] = self.fb_dims.0;
        words[3] = self.fb_dims.1;
        let (matte, frame) = (linear_rgba(MATTE), linear_rgba(HAIRLINE));
        let floats = present.fitted.iter().chain(&matte).chain(&frame);
        for (slot, v) in words[4..].iter_mut().zip(floats) {
            *slot = v.to_bits();
        }
        let mut bytes = [0u8; 64];
        for (chunk, w) in bytes.chunks_exact_mut(4).zip(words) {
            chunk.copy_from_slice(&w.to_le_bytes());
        }
        self.queue.write_buffer(&self.uniform_buffer, 0, &bytes);
    }

    /// Render one frame: canvas clear, guest blit (when
    /// `present` is set and a frame is uploaded), then the
    /// egui overlay. Returns false on surface loss so the
    /// caller can resize/retry next frame.
    pub fn render(
        &mut self,
        present: Option<Presentation>,
        output: &egui::FullOutput,
        paint_jobs: &[egui::epaint::ClippedPrimitive],
        pixels_per_point: f32,
    ) -> bool {
        let (sw, sh) = self.surface_size;
        let blit = match (present, &self.fb_bind_group) {
            (Some(p), Some(_)) => scissor_rect(p.viewport, (sw, sh)).map(|r| (p, r)),
            _ => None,
        };
        if let Some((p, _)) = &blit {
            self.write_uniforms(p);
        }

        // Upload egui atlas updates BEFORE acquiring the
        // surface texture: a transient Outdated/Lost/Timeout
        // frame must never drop texture deltas (egui will not
        // re-send them). Frees are queued and drained after
        // the next successful submission.
        for (id, delta) in &output.textures_delta.set {
            self.egui_renderer
                .update_texture(&self.device, &self.queue, *id, delta);
        }
        self.pending_texture_free
            .extend(output.textures_delta.free.iter().copied());
        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                return false;
            }
            Err(_) => return false,
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("uplcrane-player-frame"),
            });

        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [sw, sh],
            pixels_per_point,
        };
        let callback_buffers = self.egui_renderer.update_buffers(
            &self.device,
            &self.queue,
            &mut encoder,
            paint_jobs,
            &screen_descriptor,
        );

        let [r, g, b, a] = linear_rgba(crate::theme::palette::CANVAS);
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("guest-framebuffer"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: r as f64,
                            g: g as f64,
                            b: b as f64,
                            a: a as f64,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let (Some((_, [x, y, w, h])), Some(bind_group)) = (blit, &self.fb_bind_group) {
                pass.set_scissor_rect(x, y, w, h);
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            self.egui_renderer
                .render(&mut pass.forget_lifetime(), paint_jobs, &screen_descriptor);
        }

        self.queue
            .submit(std::iter::once(encoder.finish()).chain(callback_buffers));
        frame.present();
        for id in std::mem::take(&mut self.pending_texture_free) {
            self.egui_renderer.free_texture(&id);
        }
        true
    }
}

/// Aspect-preserved fitted rect (physical pixels) of a
/// `fb_w`x`fb_h` frame inside viewport `rect` ([x, y, w, h]),
/// snapped to whole pixels so the image edges stay crisp.
pub fn fit_rect(viewport: [f32; 4], fb_w: u32, fb_h: u32) -> [f32; 4] {
    let [vx, vy, vw, vh] = viewport;
    if vw <= 1.0 || vh <= 1.0 || fb_w == 0 || fb_h == 0 {
        return [vx, vy, vw.max(0.0), vh.max(0.0)];
    }
    let fb_aspect = fb_w as f32 / fb_h as f32;
    let vp_aspect = vw / vh;
    let (w, h) = if vp_aspect > fb_aspect {
        (vh * fb_aspect, vh)
    } else {
        (vw, vw / fb_aspect)
    };
    let (w, h) = (w.round(), h.round());
    [
        (vx + (vw - w) / 2.0).round(),
        (vy + (vh - h) / 2.0).round(),
        w,
        h,
    ]
}

/// Integer scissor for `rect` clipped to the surface; `None`
/// when nothing of it is visible.
fn scissor_rect(rect: [f32; 4], surface: (u32, u32)) -> Option<[u32; 4]> {
    let [x, y, w, h] = rect;
    let x0 = x.round().clamp(0.0, surface.0 as f32) as u32;
    let y0 = y.round().clamp(0.0, surface.1 as f32) as u32;
    let x1 = (x + w).round().clamp(0.0, surface.0 as f32) as u32;
    let y1 = (y + h).round().clamp(0.0, surface.1 as f32) as u32;
    (x1 > x0 && y1 > y0).then(|| [x0, y0, x1 - x0, y1 - y0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_rect_preserves_aspect() {
        // 320x200 into a square viewport: width-limited.
        let r = fit_rect([0.0, 0.0, 400.0, 400.0], 320, 200);
        assert_eq!(r, [0.0, 75.0, 400.0, 250.0]);
        // 256x224 into a wide viewport: height-limited.
        let r = fit_rect([10.0, 20.0, 800.0, 224.0], 256, 224);
        assert_eq!(r[1], 20.0);
        assert_eq!(r[3], 224.0);
        assert!((r[2] - 256.0).abs() < 0.01);
        assert!((r[0] - (10.0 + (800.0 - 256.0) / 2.0)).abs() < 0.01);
        // Fractional fits snap to whole physical pixels.
        let r = fit_rect([0.5, 0.0, 1001.0, 700.0], 320, 200);
        assert!(r.iter().all(|v| v.fract() == 0.0), "{r:?}");
    }

    #[test]
    fn scissor_clips_to_surface() {
        assert_eq!(
            scissor_rect([-4.0, 10.0, 100.0, 50.0], (80, 40)),
            Some([0, 10, 80, 30])
        );
        assert_eq!(scissor_rect([90.0, 0.0, 10.0, 10.0], (80, 40)), None);
    }

    #[test]
    fn shader_modes_match_wgsl_and_validate() {
        // `shader.wgsl` branches on 0 = Pixel, 1 = Scanlines,
        // 2 = CRT.
        assert_eq!(ShaderMode::Pixel.uniform_value(), 0);
        assert_eq!(ShaderMode::Scanlines.uniform_value(), 1);
        assert_eq!(ShaderMode::Crt.uniform_value(), 2);
        use wgpu::naga;
        let module = naga::front::wgsl::parse_str(include_str!("shader.wgsl"))
            .unwrap_or_else(|e| panic!("shader.wgsl: {e}"));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap_or_else(|e| panic!("shader.wgsl: {e:?}"));
    }

    #[test]
    fn palette_srgb_round_trip() {
        // Linear values must re-encode to the same 8-bit sRGB.
        for c in [0x0Bu8, 0x11, 0x2C, 0xE8] {
            let l = srgb_to_linear(c);
            let s = if l <= 0.0031308 {
                l * 12.92
            } else {
                1.055 * l.powf(1.0 / 2.4) - 0.055
            };
            assert_eq!((s * 255.0).round() as u8, c);
        }
    }
}
