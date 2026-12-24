use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use iced::wgpu;
use iced::widget::shader;
use iced::Rectangle;

use crate::{FramePixels, ViewId};

#[cfg(feature = "blitz")]
use crate::engines::{GpuFrame, GpuFrameHandle};

/// How many frames in a row a view may go undrawn before its texture is dropped. Windows share
/// the pipeline, and each of them counts its frames.
const MAX_IDLE: u8 = 60;

/// Draws a frame through a texture of its own instead of iced's image cache, which would
/// allocate a new one for every frame and flicker while scrolling.
pub struct WebViewPrimitive {
    pub(crate) id: ViewId,
    pub(crate) pixels: FramePixels,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale_observer: Arc<AtomicU32>,
    /// The view's width in the pixels of the frame, without the rounding.
    pub(crate) frame_width: f32,
    /// Where the view starts in the window. `prepare` learns it, `draw` needs it.
    pub(crate) origin: AtomicU32,
    #[cfg(feature = "blitz")]
    pub(crate) gpu_frame: Option<GpuFrameHandle>,
}

impl std::fmt::Debug for WebViewPrimitive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebViewPrimitive")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

struct Entry<T> {
    texture: T,
    size: (u32, u32),
    generation: Option<u64>,
    idle: u8,
}

/// One texture per view.
struct Textures<T>(HashMap<ViewId, Entry<T>>);

impl<T> Textures<T> {
    /// The texture of a view if it lacks the frame of this generation. The caller draws it.
    fn outdated(
        &mut self,
        id: ViewId,
        size: (u32, u32),
        generation: u64,
        create: impl FnOnce() -> T,
    ) -> Option<&T> {
        if self.0.get(&id).is_none_or(|entry| entry.size != size) {
            let entry = Entry {
                texture: create(),
                size,
                generation: None,
                idle: 0,
            };
            self.0.insert(id, entry);
        }
        let entry = self.0.get_mut(&id)?;
        entry.idle = 0;
        let drawn = entry.generation.replace(generation);
        (drawn != Some(generation)).then_some(&entry.texture)
    }

    fn trim(&mut self) {
        self.0.retain(|_, entry| {
            entry.idle += 1;
            entry.idle <= MAX_IDLE
        });
    }
}

pub struct WebViewPipeline {
    textures: Textures<(wgpu::Texture, wgpu::BindGroup)>,
    bind_group_layout: wgpu::BindGroupLayout,
    render_pipeline: wgpu::RenderPipeline,
    texture_format: wgpu::TextureFormat,
    /// Vello renderer bound to iced's wgpu device, or why there is none. `Mutex` is needed
    /// because iced's `Pipeline` trait requires `Sync` and `vello::Renderer` contains
    /// internal `RefCell`s. It is never locked.
    #[cfg(feature = "blitz")]
    vello: std::sync::Mutex<Option<Result<vello::Renderer, vello::Error>>>,
}

impl WebViewPipeline {
    /// See [`Textures::outdated`]. A new texture is transparent, which the shader shows as white.
    fn outdated_texture(
        &mut self,
        device: &wgpu::Device,
        id: ViewId,
        (width, height): (u32, u32),
        generation: u64,
    ) -> Option<wgpu::Texture> {
        let create = || {
            let texture = create_texture(device, width, height, self.texture_format);
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("webview_bind_group"),
                layout: &self.bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            (texture, bind_group)
        };
        self.textures
            .outdated(id, (width, height), generation, create)
            .map(|(texture, _)| texture.clone())
    }

    #[cfg(feature = "blitz")]
    fn render_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        id: ViewId,
        generation: u64,
        frame: &GpuFrame,
    ) {
        let size = (frame.width, frame.height);
        let Some(texture) = self.outdated_texture(device, id, size, generation) else {
            return;
        };
        let vello = self.vello.get_mut().unwrap();
        let renderer = vello.get_or_insert_with(|| {
            vello::Renderer::new(
                device,
                vello::RendererOptions {
                    use_cpu: false,
                    num_init_threads: std::num::NonZeroUsize::new(1),
                    antialiasing_support: vello::AaSupport::area_only(),
                    pipeline_cache: None,
                },
            )
            .inspect_err(|err| log::error!("iced_webview: vello renderer init failed: {err}"))
        });
        let Ok(renderer) = renderer else {
            return;
        };
        if let Err(err) = renderer.render_to_texture(
            device,
            queue,
            &frame.scene,
            &texture.create_view(&wgpu::TextureViewDescriptor::default()),
            &vello::RenderParams {
                base_color: vello::peniko::Color::WHITE,
                width: frame.width,
                height: frame.height,
                antialiasing_method: vello::AaConfig::Area,
            },
        ) {
            log::warn!("iced_webview: vello render_to_texture failed: {err}");
        }
    }
}

/// Instead of an origin: stretch the frame over the view.
const STRETCH: u32 = 0;

/// The first physical pixel of a view, which can lie outside the window, as one number.
/// `STRETCH` if the frame has another scale, as with two windows that differ in it.
fn pack_origin(bounds: Rectangle, scale: f32, frame_width: f32) -> u32 {
    if (bounds.width * scale - frame_width).abs() > 1.0 {
        return STRETCH;
    }
    // iced adds this before rounding the clip bounds.
    const NUDGE: f32 = 0.001;
    let pack = |start: f32| {
        let pixel = (start * scale + NUDGE).round();
        (pixel.clamp(-32767.0, 32766.0) + 32768.0) as u32
    };
    pack(bounds.x) | pack(bounds.y) << 16
}

// Blitz on the GPU path writes via vello (a compute pipeline), which requires
// STORAGE_BINDING and rules out sRGB-suffixed formats. The pipeline shares one
// texture between the vello and CPU-pixel paths, so with blitz compiled in we
// always use linear Rgba8Unorm; the CPU path loses sRGB matching there.
#[cfg(feature = "blitz")]
fn pick_texture_format(_surface: wgpu::TextureFormat) -> wgpu::TextureFormat {
    wgpu::TextureFormat::Rgba8Unorm
}

// Without vello, the CPU-pixel upload holds sRGB-encoded bytes: match the
// surface so sampling decodes and the render target re-encodes correctly.
#[cfg(not(feature = "blitz"))]
fn pick_texture_format(surface: wgpu::TextureFormat) -> wgpu::TextureFormat {
    if surface.is_srgb() {
        wgpu::TextureFormat::Rgba8UnormSrgb
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    }
}

fn create_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("webview_texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: {
            #[allow(unused_mut)]
            let mut usage = wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST;
            // vello needs STORAGE_BINDING, which sRGB formats don't support.
            #[cfg(feature = "blitz")]
            {
                usage |= wgpu::TextureUsages::STORAGE_BINDING;
            }
            usage
        },
        view_formats: &[],
    })
}

// -- Primitive ----------------------------------------------------------------

impl shader::Primitive for WebViewPrimitive {
    type Pipeline = WebViewPipeline;

    fn prepare(
        &self,
        pipeline: &mut Self::Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        bounds: &Rectangle,
        viewport: &shader::Viewport,
    ) {
        let scale = viewport.scale_factor();
        self.scale_observer
            .store(scale.to_bits(), Ordering::Relaxed);
        let origin = pack_origin(*bounds, scale, self.frame_width);
        self.origin.store(origin, Ordering::Relaxed);

        #[cfg(feature = "blitz")]
        if let Some(handle) = &self.gpu_frame {
            if let Some(frame) = handle.lock().unwrap().as_ref() {
                pipeline.render_scene(device, queue, self.id, self.pixels.generation, frame);
                return;
            }
        }

        let expected_len = 4 * self.width as usize * self.height as usize;
        if expected_len == 0 || self.pixels.data().len() != expected_len {
            return;
        }
        let size = (self.width, self.height);
        if let Some(texture) =
            pipeline.outdated_texture(device, self.id, size, self.pixels.generation)
        {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                self.pixels.data(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * self.width),
                    rows_per_image: Some(self.height),
                },
                wgpu::Extent3d {
                    width: self.width,
                    height: self.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }

    fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        if let Some(Entry { texture, .. }) = pipeline.textures.0.get(&self.id) {
            let origin = self.origin.load(Ordering::Relaxed);
            render_pass.set_pipeline(&pipeline.render_pipeline);
            render_pass.set_bind_group(0, &texture.1, &[]);
            // The instance index carries the origin, which saves a buffer per drawn view.
            render_pass.draw(0..3, origin..origin + 1);
        }
        true
    }
}

// -- Pipeline -----------------------------------------------------------------

impl shader::Pipeline for WebViewPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("webview_bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });

        let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("webview_shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_SOURCE.into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("webview_pipeline_layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("webview_render_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader_module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader_module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Self {
            textures: Textures(HashMap::new()),
            bind_group_layout,
            render_pipeline,
            texture_format: pick_texture_format(format),
            #[cfg(feature = "blitz")]
            vello: std::sync::Mutex::new(None),
        }
    }

    fn trim(&mut self) {
        self.textures.trim();
    }
}

// -- WGSL Shader --------------------------------------------------------------

const SHADER_SOURCE: &str = r#"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) origin: vec2<i32>,
    @location(1) @interpolate(flat) stretch: u32,
    @location(2) uv: vec2<f32>,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vi: u32,
    @builtin(instance_index) origin: u32,
) -> VertexOutput {
    // Fullscreen triangle: 3 vertices covering [-1,3] in clip space
    var out: VertexOutput;
    let x = f32(i32(vi & 1u)) * 4.0 - 1.0;
    let y = f32(i32(vi >> 1u)) * 4.0 - 1.0;
    out.position = vec4<f32>(x, y, 0.0, 1.0);
    out.origin = vec2<i32>(i32(origin & 0xffffu), i32(origin >> 16u)) - 32768;
    out.stretch = u32(origin == 0u);
    out.uv = vec2<f32>(x + 1.0, 1.0 - y) / 2.0;
    return out;
}

@group(0) @binding(0) var t_texture: texture_2d<f32>;

// One texel per pixel, on white. The texture can be larger or smaller than the view.
@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let size = vec2<i32>(textureDimensions(t_texture));
    var texel = vec2<i32>(in.position.xy) - in.origin;
    if in.stretch != 0u {
        texel = clamp(vec2<i32>(in.uv * vec2<f32>(size)), vec2<i32>(0), size - 1);
    }
    if any(texel < vec2<i32>(0)) || any(texel >= size) {
        return vec4<f32>(1.0);
    }
    let color = textureLoad(t_texture, texel, 0);
    return vec4<f32>(color.rgb + 1.0 - color.a, 1.0);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_gets_a_texture_of_its_own() {
        let mut textures = Textures(HashMap::new());
        assert_eq!(textures.outdated(1, (8, 8), 5, || "a"), Some(&"a"));
        assert_eq!(textures.outdated(2, (8, 8), 6, || "b"), Some(&"b"));
        // Neither switching back nor a second window draws it again.
        assert_eq!(textures.outdated(1, (8, 8), 5, || "c"), None);
        assert_eq!(textures.0[&1].texture, "a");

        assert_eq!(textures.outdated(1, (8, 8), 7, || "c"), Some(&"a"));
        assert_eq!(textures.outdated(1, (9, 8), 7, || "d"), Some(&"d"));
    }

    #[test]
    fn unused_texture_is_dropped() {
        let mut textures = Textures(HashMap::new());
        textures.outdated(1, (8, 8), 5, || ());
        textures.outdated(2, (8, 8), 6, || ());
        for _ in 0..MAX_IDLE {
            textures.outdated(2, (8, 8), 6, || ());
            textures.trim();
        }
        assert!(textures.0.contains_key(&1));
        textures.trim();
        assert!(!textures.0.contains_key(&1));
        assert!(textures.0.contains_key(&2));
        // The frame is still there, so the view can be drawn again.
        assert!(textures.outdated(1, (8, 8), 5, || ()).is_some());
    }

    #[test]
    fn origin_survives_packing() {
        let unpack = |origin: u32| {
            let part = |bits: u32| bits as i32 - 32768;
            (part(origin & 0xffff), part(origin >> 16))
        };
        for (x, y, scale, expected) in [
            (0.0, 0.0, 1.0, (0, 0)),
            (188.0, 7.0, 1.25, (235, 9)),
            (187.0, 7.0, 1.5, (281, 11)),
            (-1.0, -1.0, 1.0, (-1, -1)),
            (10.0, -9000.0, 2.0, (20, -18000)),
            (5.2499, 10.4998, 2.0, (11, 21)),
            (10.4998, 10.498, 1.0, (11, 10)),
        ] {
            let bounds = Rectangle::new(iced::Point::new(x, y), iced::Size::new(9.0, 9.0));
            assert_eq!(unpack(pack_origin(bounds, scale, 9.0 * scale)), expected);
        }
    }

    #[test]
    fn frame_of_another_scale_is_stretched() {
        let bounds = Rectangle::new(iced::Point::new(-1e9, -1e9), iced::Size::new(400.0, 9.0));
        for (scale, frame_scale, stretch) in [(1.0, 1.0, false), (1.0, 2.0, true), (2.0, 1.0, true)]
        {
            let origin = pack_origin(bounds, scale, 400.0 * frame_scale);
            assert_eq!(origin == STRETCH, stretch, "{scale} {frame_scale}");
        }
    }

    #[cfg(feature = "blitz")]
    #[test]
    fn texture_format_is_linear_for_vello_storage() {
        for surface in [
            wgpu::TextureFormat::Bgra8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Bgra8Unorm,
        ] {
            assert_eq!(
                pick_texture_format(surface),
                wgpu::TextureFormat::Rgba8Unorm
            );
        }
    }

    #[cfg(not(feature = "blitz"))]
    #[test]
    fn texture_format_matches_surface_srgbness() {
        assert_eq!(
            pick_texture_format(wgpu::TextureFormat::Bgra8UnormSrgb),
            wgpu::TextureFormat::Rgba8UnormSrgb
        );
        assert_eq!(
            pick_texture_format(wgpu::TextureFormat::Rgba8UnormSrgb),
            wgpu::TextureFormat::Rgba8UnormSrgb
        );
        assert_eq!(
            pick_texture_format(wgpu::TextureFormat::Bgra8Unorm),
            wgpu::TextureFormat::Rgba8Unorm
        );
    }
}
