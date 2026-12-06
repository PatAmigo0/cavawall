//! One monitor's share: its layer surface, where the figure sits on it, and
//! the state each frame there needs. A view draws its look

use crate::*;
use crate::gpu::Gpu;
use crate::look::Look;
use crate::scene::{Format, Texture, Uniform, Value};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;

pub struct View {
    /// Stable while other views come and go
    pub id: u32,
    pub output: String,
    pub look: usize,
    /// Logical size of the output it was built for, and the surface pixels
    /// per logical one: the monitor's own when drawing sharp, else 1
    pub placed_size: (i32, i32),
    pub scale: f64,
    pub surface: WlSurface,
    pub layer: LayerSurface,
    pub viewport: Option<WpViewport>,
    /// The surface in its own pixels
    pub width: u32,
    pub height: u32,
    /// Where the surface's top left sits on the output, in its own pixels
    pub surface_origin: (u32, u32),
    /// Curve mode: the output in surface pixels, which stops being the
    /// surface once that is only the path's box, and the box itself
    pub curve_output: (u32, u32),
    pub curve_box: Option<(u32, u32, u32, u32)>,
    /// Every bar, built for this output's shape: normals are perpendicular in
    /// pixel space and the crop follows the aspect
    pub curve_bars: Vec<curve::Bar>,
    /// How high the occluders every bar tests reach, per bucket
    pub curve_horizon: Vec<f32>,
    /// The curve's storage buffers as uploaded: bars, widths, palettes
    pub curve_buffers: [Vec<u8>; 3],
    pub damage_map: DamageMap,
    pub curve_damage: CurveDamage,
    /// Raw height change that moves a bar a whole pixel here
    pub pixel_step: u16,
    /// The frame on screen, for damage and to skip one that draws the same
    pub prev_frame: Box<[u16]>,
    /// A frame has arrived since this view last drew
    pub fresh: bool,
    /// A frame is owed: a callback arrived or a configure changed the surface
    pub redraw: bool,
    /// A frame callback is out
    pub frame_pending: bool,
    /// The next frame declares the whole surface
    pub force_full_damage: bool,
    /// Frames made in a row while this view's last callback was out
    pub unanswered: u32,
    /// A configure changed the scene; the plugin hears once the batch is in
    pub scene_owed: bool,
    /// A configure changed the surface, so the occluder mask is made again
    /// at the next draw, once for the whole batch
    pub mask_owed: bool,
    /// The monitor is off, as the plugin or the compositor says
    pub dark: bool,
    /// The uniforms that follow the surface: its sizes, the curve's map and
    /// the reveal crop
    pub uniforms: Vec<Uniform>,
    pub link: Option<plugin::Link>,
    /// Its monitor's power state, listened to where the compositor tells
    pub power: Option<wayland_protocols_wlr::output_power_management::v1::client::zwlr_output_power_v1::ZwlrOutputPowerV1>,
    pub gl: Option<ViewGl>,
}

/// A view's GL objects
pub struct ViewGl {
    pub wl_egl: WlEglSurface,
    pub egl_surface: egl::Surface,
    pub vao: u32,
    pub height_vbo: u32,
    /// The heights, persistently mapped; None on a context too old for it
    pub ring: Option<HeightRing>,
    /// Curve mode: bars, widths and per-bar palettes, then the occluder mask
    pub storage: [u32; 3],
    pub mask_texture: u32,
}

impl View {
    pub fn new(id: u32, output: String, look_index: usize, look: &Look, (surface, layer): (WlSurface, LayerSurface), placed_size: (i32, i32), scale: f64) -> Self {
        let frame = vec![0u16; look.frame.len()].into_boxed_slice();
        Self {
            id,
            output,
            look: look_index,
            placed_size,
            scale,
            surface,
            layer,
            viewport: None,
            width: placed_size.0.max(1) as u32,
            height: placed_size.1.max(1) as u32,
            surface_origin: (0, 0),
            curve_output: (1, 1),
            curve_box: None,
            curve_bars: Vec::new(),
            curve_horizon: Vec::new(),
            curve_buffers: Default::default(),
            damage_map: DamageMap::new(look.bar_count, look.bar_width, look.bar_stride, (1, 1), look.damage_shape),
            curve_damage: CurveDamage::default(),
            // Every change counts until a configure says how big a pixel is
            pixel_step: 1,
            prev_frame: frame,
            fresh: false,
            redraw: false,
            frame_pending: false,
            force_full_damage: true,
            unanswered: 0,
            scene_owed: false,
            mask_owed: false,
            dark: false,
            uniforms: Vec::new(),
            link: None,
            power: None,
            gl: None,
        }
    }

    pub fn px(&self, v: u32) -> u32 {
        geometry::to_px(v, self.scale)
    }

    pub fn logical(&self, v: u32) -> u32 {
        geometry::to_logical(v, self.scale)
    }

    /// Size and anchor the layer for `look` on the output it was made for,
    /// and commit. Only the band the bars can reach is asked for: Hyprland
    /// recomposites a layer by its geometry, whatever damage a client declares
    pub fn lay_out(&mut self, look: &Look) {
        // Logical pixels, as the compositor takes them; the surface's own
        // follow at the end
        self.width = self.placed_size.0.max(1) as u32;
        self.height = self.placed_size.1.max(1) as u32;
        self.layer.set_exclusive_zone(-1);
        let requested = match look.mode {
            Mode::Bars => {
                let band = bar_band(&look.bars_at, self.width, self.height);
                self.surface_origin = (band.left, band.top);
                self.layer.set_size(band.width, band.height);
                if band.bottom_row {
                    self.layer.set_anchor(Anchor::BOTTOM);
                } else {
                    self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
                    self.layer.set_margin(band.top as i32, 0, 0, band.left as i32);
                }
                (band.width, band.height)
            }
            // The path is authored against the output, so the surface can be
            // any box as long as the shader maps output NDC into it
            Mode::Curve => {
                self.curve_output = (self.width, self.height);
                // Both depend on the output's shape, because the crop does
                let fit = look.fit_for(self.curve_output);
                let aspect = self.width as f32 / self.height.max(1) as f32;
                curve::build_into(&mut self.curve_bars, &look.curve_paths, look.bar_count, aspect, fit);
                self.curve_buffers = if self.curve_bars.is_empty() { Default::default() } else { curve_buffers(&self.curve_bars, look) };
                let mut scratch = Vec::new();
                curve::occluder_floor_into(&mut self.curve_horizon, &mut scratch, &look.occluders, look.common_mask, fit);
                self.curve_box = self.curve_bbox(look.bars_at.mirror);
                if let Some((left, top, w, h)) = self.curve_box {
                    self.surface_origin = (left, top);
                    self.layer.set_size(w, h);
                    self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
                    self.layer.set_margin(top as i32, 0, 0, left as i32);
                    (w, h)
                } else {
                    self.surface_origin = (0, 0);
                    self.layer.set_size(self.width, self.height);
                    self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
                    (self.width, self.height)
                }
            }
            // A square surface keeps NDC square and the circle round, placed
            // with margins so offsets have somewhere to apply
            Mode::Circle => {
                let d = look.circle.diameter.min(self.width).min(self.height).max(1);
                let (top, left) = look.circle.margins_for(d, self.width, self.height);
                self.surface_origin = (left.max(0) as u32, top.max(0) as u32);
                self.layer.set_size(d, d);
                self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
                self.layer.set_margin(top, 0, 0, left);
                (d, d)
            }
        };
        self.surface.commit();
        // From here on in the surface's own pixels
        (self.width, self.height) = (self.px(requested.0), self.px(requested.1));
        self.surface_origin = (self.px(self.surface_origin.0), self.px(self.surface_origin.1));
        if look.mode == Mode::Curve {
            self.curve_output = (self.px(self.curve_output.0), self.px(self.curve_output.1));
            self.curve_box = self.curve_box.map(|(left, top, w, h)| (self.px(left), self.px(top), self.px(w), self.px(h)));
        }
    }

    /// The path's bounding box in output pixels, or None to keep the whole
    /// output. Bars are angled, so it is the hull of every bar at full
    /// volume; a box saving less than a fifth is not worth the mapping
    fn curve_bbox(&self, mirror: bool) -> Option<(u32, u32, u32, u32)> {
        if self.curve_bars.is_empty() {
            return None;
        }
        let (ow, oh) = (self.width as f32, self.height as f32);
        let (x0, y0, x1, y1) = curve::bounds(&self.curve_bars, ow / oh.max(1.0), mirror);
        // NDC -> pixels, y flipped: NDC counts up, a margin counts down
        let (pad, hw, hh) = (2.0, ow * 0.5, oh * 0.5);
        let left = fma(x0, hw, hw - pad).floor().clamp(0.0, ow);
        let right = fma(x1, hw, hw + pad).ceil().clamp(0.0, ow);
        let top = fma(y1, -hh, hh - pad).floor().clamp(0.0, oh);
        let bottom = fma(y0, -hh, hh + pad).ceil().clamp(0.0, oh);
        // Every fragment below the ridge is discarded, so the surface never
        // has to reach down there
        let bottom = self
            .horizon_floor(left / ow, right / ow)
            .map_or(bottom, |h| bottom.min(fma(h, -oh, oh + pad).ceil().clamp(0.0, oh)));
        let (w, h) = ((right - left).max(1.0), (bottom - top).max(1.0));
        if w * h > ow * oh * 0.8 {
            return None;
        }
        Some((left as u32, top as u32, w as u32, h as u32))
    }

    /// The lowest any silhouette drops across `x0..x1`, as a height above the
    /// bottom of the output, or None when none of them do
    fn horizon_floor(&self, x0: f32, x1: f32) -> Option<f32> {
        let n = self.curve_horizon.len();
        if n < 2 {
            return None;
        }
        let last = n - 1;
        let lo = (x0.clamp(0.0, 1.0) * last as f32).floor() as usize;
        let hi = (x1.clamp(0.0, 1.0) * last as f32).ceil() as usize;
        self.curve_horizon[lo.min(last)..=hi.min(last)].iter().copied().reduce(f32::min)
    }

    const fn is_curve(&self, look: &Look) -> bool {
        matches!(look.mode, Mode::Curve) && !self.curve_bars.is_empty()
    }

    /// What moved since the last frame, as boxes in this view's pixels from
    /// its top left; None for all of it
    pub fn moved_rects(&self, look: &Look, out: &mut [[i32; 4]; render::DAMAGE_BUCKETS]) -> Option<usize> {
        match look.mode {
            Mode::Bars => {
                let mut flat = [0; render::DAMAGE_BUCKETS * 4];
                let n = damage_rects(&look.frame, &self.prev_frame, &self.damage_map, &mut flat) / 4;
                // EGL counts rows from the bottom
                for (o, r) in out.iter_mut().zip(flat.as_chunks::<4>().0).take(n) {
                    *o = [r[0], self.height as i32 - r[1] - r[3], r[2], r[3]];
                }
                Some(n)
            }
            Mode::Curve => curve_damage_rects(&look.frame, &self.prev_frame, &self.curve_damage, out),
            Mode::Circle => None,
        }
    }

    /// The compositor granted `granted` logical pixels: size everything to
    /// it. The GL side is the caller's
    pub fn configure(&mut self, look: &Look, granted: (u32, u32)) {
        (self.width, self.height) = (self.px(granted.0).max(1), self.px(granted.1).max(1));
        // With the next buffer: the monitor's pixels, laid over the logical size
        if let Some(view) = &self.viewport {
            view.set_destination(granted.0 as i32, granted.1 as i32);
        }
        // The compositor holds nothing at the new size
        self.force_full_damage = true;
        self.mask_owed = true;
        self.damage_map = DamageMap::new(look.bar_count, look.bar_width, look.bar_stride, (self.width, self.height), look.damage_shape);
        if look.mode == Mode::Curve {
            let origin = self.curve_box.map_or((0, 0), |(left, top, _, _)| (left, top));
            let aspect = self.curve_output.0 as f32 / self.curve_output.1.max(1) as f32;
            self.curve_damage = CurveDamage::new(&self.curve_bars, aspect, self.curve_output, origin, (self.width, self.height), look.damage_shape);
        }
        // The longest full-volume bar: a change that moves it no whole pixel
        // moves no other bar one either
        let extent = match look.mode {
            Mode::Bars => self.height,
            Mode::Circle => circle_extent(look.circle.inner_radius, self.width.min(self.height)),
            Mode::Curve => curve_extent(self.curve_bars.iter().map(|b| b.reach).fold(0.0, f32::max), self.curve_output.1),
        };
        self.pixel_step = pixel_step(extent);
        self.uniforms = self.surface_uniforms(look);
    }

    /// The curve's map from output NDC into this surface's
    fn path_map(&self) -> ([f32; 2], [f32; 2]) {
        let (left, top) = self.curve_box.map_or((0, 0), |(left, top, _, _)| (left, top));
        let (scale, offset, _) = surface_map(self.curve_output, (left, top, self.width, self.height));
        (scale, offset)
    }

    fn surface_uniforms(&self, look: &Look) -> Vec<Uniform> {
        let mut u = Vec::new();
        if self.is_curve(look) {
            let (ow, oh) = (self.curve_output.0 as f32, self.curve_output.1 as f32);
            // The aspect and its reciprocal: the shader multiplies by both
            let aspect = ow / oh.max(1.0);
            u.push(Uniform::new(c"Aspect", Value::Vec2([aspect, 1.0 / aspect])));
            let (scale, offset) = self.path_map();
            u.push(Uniform::new(c"PathScale", Value::Vec2(scale)));
            u.push(Uniform::new(c"PathOffset", Value::Vec2(offset)));
        }
        let output = (self.px(self.placed_size.0.max(1) as u32), self.px(self.placed_size.1.max(1) as u32));
        u.push(Uniform::new(c"SurfacePx", Value::Vec2([self.width as f32, self.height as f32])));
        u.push(Uniform::new(c"OutputPx", Value::Vec2([output.0 as f32, output.1 as f32])));
        if let Some(r) = &look.reveal {
            u.push(Uniform::new(c"RevealMap", Value::Vec4(reveal_map(r.size, output, self.surface_origin, self.height))));
        }
        u
    }

    /// The occluder mask for this surface and its size, in curve mode;
    /// without occluders it is one texel of nothing, which the shader still
    /// samples
    pub fn mask(&self, look: &Look) -> Option<(curve::Mask, (u32, u32))> {
        if look.mode != Mode::Curve {
            return None;
        }
        if look.occluders.is_empty() || !self.is_curve(look) {
            return Some((curve::Mask::Narrow(vec![0]), (1, 1)));
        }
        let mask = curve::occluder_mask(&look.occluders, look.fit_for(self.curve_output), (self.width, self.height), self.path_map());
        Some((mask, (self.width, self.height)))
    }

    /// What the plugin needs to draw this view, given the mask and reveal
    /// pixels made for it
    pub fn scene<'a>(&'a self, look: &'a Look, mask: Option<&'a (curve::Mask, (u32, u32))>, reveal: Option<&'a cavawall::wallpaper::qoi::Image>) -> Option<plugin::Scene<'a>> {
        let sources = look.es_sources.as_ref()?;
        let o = self.surface_origin;
        // Placed in logical pixels; the shaders count in the surface's own
        let region = [o.0, o.1, self.width, self.height].map(|v| self.logical(v) as i32);
        let mut buffers = vec![(0, look.gradient.as_slice())];
        buffers.extend([1, 3, 4].into_iter().zip(&self.curve_buffers).filter(|(_, b)| !b.is_empty()).map(|(i, b)| (i, b.as_slice())));
        let mut textures = Vec::new();
        if let Some((bits, size)) = mask {
            let format = if matches!(bits, curve::Mask::Wide(_)) { Format::R16ui } else { Format::R8ui };
            textures.push(Texture { unit: 0, format, size: *size, data: bits.bytes() });
        }
        if let Some(img) = reveal {
            textures.push(Texture { unit: 1, format: Format::Rgba8, size: (img.width, img.height), data: &img.rgba });
        }
        Some(plugin::Scene {
            monitor: &self.output,
            region,
            pixels: [self.width, self.height],
            sources,
            bars: look.bar_count,
            uniforms: look.uniforms.iter().chain(&self.uniforms).copied().collect(),
            buffers,
            textures,
        })
    }
}

/// The curve's three storage buffers: one vec4 of base and unit normal a
/// bar, one of width, reach and occluder mask, and with paths of their own
/// palettes, one saying which palette and where along it
fn curve_buffers(bars: &[curve::Bar], look: &Look) -> [Vec<u8>; 3] {
    let packed: Vec<[f32; 4]> = bars.iter().map(|b| [b.pos[0], b.pos[1], b.normal[0], b.normal[1]]).collect();
    let geom: Vec<[f32; 4]> = bars.iter().map(|b| [b.width, b.reach, f32::from(b.mask), 0.0]).collect();
    let palettes = if look.palettes.len() > 1 { curve::bar_palettes(bars, &look.palette_slots) } else { Vec::new() };
    [packed, geom, palettes].map(|v| scene::f32x4_bytes(&v).to_vec())
}

impl ViewGl {
    /// The EGL surface, vertex array, height buffer and, in curve mode, the
    /// storage and mask a view draws with
    ///
    /// # Safety
    /// A GL context is current on `gpu`
    pub unsafe fn new(gpu: &Gpu, surface: &WlSurface, (w, h): (u32, u32), look: &Look) -> Self {
        let wl_egl = WlEglSurface::new(surface.id(), w.max(1) as i32, h.max(1) as i32).unwrap_or_else(|e| fatal!("cannot create the EGL window for a surface ({e})"));
        // SAFETY: the window was just made for a live wl_surface and outlives
        // the EGL surface, which is destroyed first
        let egl_surface = unsafe { egl.create_window_surface(gpu.display, gpu.config, wl_egl.ptr() as egl::NativeWindowType, None) }
            .unwrap_or_else(|e| fatal!("cannot create the EGL surface for a monitor ({e})"));
        let frame_bytes = std::mem::size_of_val(&*look.frame) as GLsizeiptr;
        let (mut vao, mut height_vbo, mut storage, mut mask_texture) = (0, 0, [0u32; 3], 0);
        let ring;
        // SAFETY: the caller guarantees the context; every name used is made here
        unsafe {
            gl::GenVertexArrays(1, &raw mut vao);
            gl::BindVertexArray(vao);
            // Attribute 0: the unit quad every bar is drawn from
            gl::BindBuffer(gl::ARRAY_BUFFER, gpu.quad_vbo);
            gl::VertexAttribPointer(0, 2, gl::FLOAT, gl::FALSE, 8, std::ptr::null());
            gl::EnableVertexAttribArray(0);
            // Attribute 1: one height per bar. The divisor makes it per instance
            gl::GenBuffers(1, &raw mut height_vbo);
            gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
            ring = if gpu.persistent { HeightRing::map(frame_bytes) } else { None };
            if ring.is_none() {
                // A failed mapping leaves immutable storage behind, which cannot
                // be respecified: start over on a fresh name
                gl::DeleteBuffers(1, &raw const height_vbo);
                gl::GenBuffers(1, &raw mut height_vbo);
                gl::BindBuffer(gl::ARRAY_BUFFER, height_vbo);
                gl::BufferData(gl::ARRAY_BUFFER, frame_bytes, std::ptr::null(), gl::DYNAMIC_DRAW);
            }
            gl::VertexAttribPointer(1, 1, gl::UNSIGNED_SHORT, gl::TRUE, 2, std::ptr::null());
            gl::EnableVertexAttribArray(1);
            gl::VertexAttribDivisor(1, 1);
            if look.mode == Mode::Curve {
                // Bars, widths, and per-bar palettes only when paths have their own
                let count = if look.palettes.len() > 1 { 3 } else { 2 };
                gl::GenBuffers(count, storage.as_mut_ptr());
                gl::GenTextures(1, &raw mut mask_texture);
                gl::BindTexture(gl::TEXTURE_2D, mask_texture);
                // Integer textures cannot be filtered, and a filtered one is
                // incomplete: nearest in both directions, no mipmaps
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
                gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);
                upload_mask(mask_texture, &curve::Mask::Narrow(vec![0]), (1, 1));
                // One bar of nothing until a configure, so a draw reads real buffers
                for (buffer, binding) in storage.iter().zip([1, 3, 4]).filter(|(b, _)| **b != 0) {
                    look::upload_storage(*buffer, binding, &[0u8; 16]);
                }
            }
        }
        Self { wl_egl, egl_surface, vao, height_vbo, ring, storage, mask_texture }
    }

    /// Delete the GL objects and the EGL surface. The surface must not be
    /// current: NVIDIA leaves a destroyed current surface poisoning the next
    ///
    /// # Safety
    /// A GL context is current, on another surface
    pub unsafe fn destroy(self, gpu: &Gpu) {
        // SAFETY: the caller guarantees the context; the names are this view's
        unsafe {
            gl::DeleteVertexArrays(1, &raw const self.vao);
            gl::DeleteBuffers(1, &raw const self.height_vbo);
            let storage: Vec<u32> = self.storage.into_iter().filter(|b| *b != 0).collect();
            gl::DeleteBuffers(storage.len() as GLsizei, storage.as_ptr());
            if self.mask_texture != 0 {
                gl::DeleteTextures(1, &raw const self.mask_texture);
            }
        }
        egl.destroy_surface(gpu.display, self.egl_surface).ok();
        drop(self.wl_egl);
    }

    /// Bind this view's own state: its vertex array, heights, storage,
    /// mask, uniforms and viewport. The look's program is in use
    ///
    /// # Safety
    /// A GL context is current and `program` is the view's look's
    pub unsafe fn bind(&self, program: u32, uniforms: &[Uniform], (w, h): (u32, u32)) {
        // SAFETY: the caller guarantees the context; the names are live
        unsafe {
            gl::BindVertexArray(self.vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, self.height_vbo);
            for (buffer, binding) in self.storage.iter().zip([1, 3, 4]).filter(|(b, _)| **b != 0) {
                gl::BindBufferBase(gl::SHADER_STORAGE_BUFFER, binding, *buffer);
            }
            if self.mask_texture != 0 {
                gl::ActiveTexture(gl::TEXTURE0);
                gl::BindTexture(gl::TEXTURE_2D, self.mask_texture);
            }
            for u in uniforms {
                scene::set(program, u);
            }
            gl::Viewport(0, 0, w as GLsizei, h as GLsizei);
        }
    }
}

/// Fill the occluder mask texture with `mask`, `w` by `h` texels from the
/// bottom row up: a byte or two a texel, as many as its occluders need
///
/// # Safety
/// A GL context must be current and `texture` a live texture name
pub unsafe fn upload_mask(texture: u32, mask: &curve::Mask, (w, h): (u32, u32)) {
    let (format, kind, texel) = match mask {
        curve::Mask::Narrow(_) => (gl::R8UI, gl::UNSIGNED_BYTE, 1),
        curve::Mask::Wide(_) => (gl::R16UI, gl::UNSIGNED_SHORT, 2),
    };
    let bytes = mask.bytes();
    debug_assert_eq!(bytes.len(), w as usize * h as usize * texel as usize);
    // SAFETY: the caller guarantees the context and the name; `bytes` holds
    // exactly the texels GL reads, rows packed at `texel` bytes a texel
    unsafe {
        gl::ActiveTexture(gl::TEXTURE0);
        gl::BindTexture(gl::TEXTURE_2D, texture);
        gl::PixelStorei(gl::UNPACK_ALIGNMENT, texel);
        gl::TexImage2D(gl::TEXTURE_2D, 0, format as i32, w.max(1) as GLsizei, h.max(1) as GLsizei, 0, gl::RED_INTEGER, kind, bytes.as_ptr().cast());
        gl::PixelStorei(gl::UNPACK_ALIGNMENT, 4);
    }
}

/// Slots in the height ring. A slot is rewritten two frames after the GPU last
/// read it: only one frame callback is ever in flight per surface, and a
/// callback arrives once the compositor has presented that frame
const RING_SLOTS: u32 = 3;

/// The per-bar heights in a persistently mapped, coherent buffer: a frame
/// costs a memcpy, and no driver call allocates, orphans or copies anything
pub struct HeightRing {
    /// Mapped for the life of the buffer; write-only, never read back
    ptr: std::ptr::NonNull<u8>,
    frame: usize,
    next: u32,
}

impl HeightRing {
    /// Give the bound ARRAY_BUFFER immutable storage for every slot and map
    /// it. None if the driver refuses the mapping
    ///
    /// # Safety
    /// A GL 4.4 context must be current, with the target buffer bound to
    /// ARRAY_BUFFER and no storage yet
    unsafe fn map(frame_bytes: GLsizeiptr) -> Option<Self> {
        let flags = gl::MAP_WRITE_BIT | gl::MAP_PERSISTENT_BIT | gl::MAP_COHERENT_BIT;
        let size = frame_bytes * RING_SLOTS as GLsizeiptr;
        // SAFETY: the caller guarantees the context and the binding
        let ptr = unsafe {
            gl::BufferStorage(gl::ARRAY_BUFFER, size, std::ptr::null(), flags);
            gl::MapBufferRange(gl::ARRAY_BUFFER, 0, size, flags)
        };
        let ptr = std::ptr::NonNull::new(ptr.cast::<u8>())?;
        Some(Self { ptr, frame: usize::try_from(frame_bytes).ok()?, next: 0 })
    }

    /// Copy one frame into the next slot; returns the base instance that
    /// reads it
    pub fn write(&mut self, frame: &[u16]) -> u32 {
        let slot = self.next;
        self.next = (slot + 1) % RING_SLOTS;
        let bytes = scene::u16_bytes(frame);
        debug_assert_eq!(bytes.len(), self.frame);
        // SAFETY: the mapping is persistent and covers RING_SLOTS frames, so
        // slot * frame + frame is in bounds; coherent, so no flush is needed
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.as_ptr().add(slot as usize * self.frame), self.frame);
        }
        // Heights are two bytes per bar, one per instance
        slot * (self.frame / 2) as u32
    }
}
