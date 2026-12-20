//! A single in-flight frame. The surface is locked lazily on the first draw so
//! a frame that draws nothing never touches the window system.

use std::sync::atomic::Ordering;
use std::time::Instant;

use gfx_2d::{DamageTracker, DisplayList};
use gfx_3d::{Camera, FrameParams, Scene};
use gfx_core::{
    GfxError, InputEvent, Rect, Result, Rgba8, Stats, Surface, SurfaceBuffer, SurfaceFormat, Vec3,
};
use gfx_raster::{RasterStats, TILE, TileTarget};
use gfx_shade::ShadeResources;

use crate::device::Device;
use crate::target::{SharedTarget, TargetBuffer, present_scaled};

/// A frame being recorded. Consume it with [`Frame::present`].
pub struct Frame<'a, S: Surface> {
    pub(crate) device: &'a mut Device<S>,
    target: Option<TargetBuffer>,
    surface_buf: Option<SurfaceBuffer>,
    damage: DamageTracker,
    camera: Option<Camera>,
    error: Option<GfxError>,
    start: Instant,
    raster_ms: f32,
    bin_ms: f32,
    update_ms: f32,
    present_ms: f32,
    draws: u32,
}

impl<'a, S: Surface> Frame<'a, S> {
    pub(crate) fn new(device: &'a mut Device<S>, start: Instant) -> Self {
        Self {
            device,
            target: None,
            surface_buf: None,
            damage: DamageTracker::new(),
            camera: None,
            error: None,
            start,
            raster_ms: 0.0,
            bin_ms: 0.0,
            update_ms: 0.0,
            present_ms: 0.0,
            draws: 0,
        }
    }

    fn fail(&mut self, error: GfxError) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }

    /// Lock the surface (direct path) or borrow the internal buffer on first
    /// use. Repeated calls are free.
    fn ensure_target(&mut self) -> Result<TargetBuffer> {
        if let Some(target) = self.target {
            return Ok(target);
        }
        if self.device.use_internal {
            let target = TargetBuffer {
                ptr: self.device.internal.as_mut_ptr(),
                stride: self.device.internal_w as usize,
                width: self.device.internal_w,
                height: self.device.internal_h,
            };
            self.target = Some(target);
            Ok(target)
        } else {
            let buf = self.device.surface.lock()?;
            if buf.format != SurfaceFormat::Rgba8888 {
                return Err(GfxError::Unsupported("direct target requires RGBA8888"));
            }
            let target = TargetBuffer {
                ptr: buf.ptr.cast::<u32>(),
                stride: buf.stride / 4,
                width: buf.width,
                height: buf.height,
            };
            self.surface_buf = Some(buf);
            self.target = Some(target);
            Ok(target)
        }
    }

    /// Clear the whole render target.
    pub fn clear(&mut self, color: Rgba8) {
        let target = match self.ensure_target() {
            Ok(t) => t,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        // SAFETY: `target` is valid for this frame; no other writer exists.
        let pixels = unsafe { target.as_slice_mut() };
        gfx_simd::fill_u32(pixels, color.to_u32());
        self.damage.add(target.rect());
    }

    /// Record the camera used by subsequent [`Frame::draw_scene`] calls.
    pub fn set_camera(&mut self, camera: &Camera) {
        self.camera = Some(copy_camera(camera));
    }

    /// Draw a 3D scene: cull, transform, bin, then rasterize tiles in parallel.
    pub fn draw_scene(&mut self, scene: &Scene) {
        let target = match self.ensure_target() {
            Ok(t) => t,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        let aspect = target.width as f32 / target.height.max(1) as f32;
        let mut camera = self
            .camera
            .as_ref()
            .map_or_else(default_camera, copy_camera);
        camera.update(aspect);

        let params = FrameParams {
            viewport: target.rect(),
            width: target.width,
            height: target.height,
            tier: self.device.tier,
        };

        let t0 = Instant::now();
        self.device.tris.clear();
        let render_stats = gfx_3d::build_triangles(scene, &camera, &params, &mut self.device.tris);
        let t1 = Instant::now();
        self.update_ms += (t1 - t0).as_secs_f32() * 1000.0;

        self.device.binner.reserve(self.device.tris.len());
        let _bin_stats = self.device.binner.bin(&self.device.tris);
        let t2 = Instant::now();
        self.bin_ms += (t2 - t1).as_secs_f32() * 1000.0;

        self.device
            .counters
            .tris
            .store(u64::from(render_stats.tris), Ordering::Relaxed);

        if render_stats.tris > 0 {
            // Capture scalar fields, not the raw pointer, so the closure is
            // `Sync` (raw pointers are neither `Send` nor `Sync`).
            let base = target.ptr as usize;
            let target_stride = target.stride;
            let target_width = target.width;
            let target_height = target.height;
            let tiles_x = self.device.binner.tiles_x();
            let tiles_y = self.device.binner.tiles_y();
            let bins = self.device.binner.bins();
            let refs = self.device.binner.refs();
            let tris = &self.device.tris;
            let resources = ShadeResources {
                textures: self.device.textures.arena(),
                lighting: self.device.lighting,
                cb_tint: self.device.cb_tint,
                ps_programs: self.device.ps_programs.as_slice(),
            };
            let counters = &self.device.counters;
            let total_tiles = (tiles_x as usize) * (tiles_y as usize);

            self.device
                .pool
                .parallel_for(total_tiles, 4, move |start, end| {
                    let mut local = RasterStats::default();
                    for tile_index in start..end {
                        let bin = bins[tile_index];
                        if bin.count == 0 {
                            continue;
                        }
                        let tx = tile_index as u32 % tiles_x;
                        let ty = tile_index as u32 / tiles_x;
                        let px = tx * TILE;
                        let py = ty * TILE;
                        // Edge tiles are smaller than `TILE` when the framebuffer
                        // is not a multiple of the tile size.
                        let tw = target_width.saturating_sub(px).min(TILE);
                        let th = target_height.saturating_sub(py).min(TILE);
                        // SAFETY: tile pixels are disjoint across workers, and the
                        // target is valid for the whole frame. `(px, py)` is the
                        // tile's pixel origin and `[px, px+tw) x [py, py+th)` is
                        // clipped to the framebuffer.
                        let mut tile = unsafe {
                            TileTarget::new(base as *mut u32, target_stride, px, py, tw, th)
                        };
                        let lo = bin.offset as usize;
                        let hi = lo + bin.count as usize;
                        gfx_shade::rasterize_bin(
                            &refs[lo..hi],
                            tris,
                            &resources,
                            &mut tile,
                            &mut local,
                        );
                        counters.tiles.fetch_add(1, Ordering::Relaxed);
                    }
                    if local.px_tested > 0 || local.px_shaded > 0 {
                        counters.add(&local);
                    }
                });

            // Conservative damage: every tile that has at least one triangle.
            let mut touched = Rect::EMPTY;
            for (i, bin) in bins.iter().enumerate() {
                if bin.count == 0 {
                    continue;
                }
                let tx = (i as u32) % tiles_x;
                let ty = (i as u32) / tiles_x;
                let x = (tx * TILE) as i32;
                let y = (ty * TILE) as i32;
                let w = target.width.saturating_sub(tx * TILE).min(TILE) as i32;
                let h = target.height.saturating_sub(ty * TILE).min(TILE) as i32;
                if w > 0 && h > 0 {
                    touched = touched.union(Rect::new(x, y, w, h));
                }
            }
            if !touched.is_empty() {
                self.damage.add(touched);
            }
        }

        self.raster_ms += (Instant::now() - t2).as_secs_f32() * 1000.0;
        self.draws += 1;
    }

    /// Draw a 2D display list. Returns the union of touched rects as damage.
    pub fn draw_ui(&mut self, list: &DisplayList) {
        let target = match self.ensure_target() {
            Ok(t) => t,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        let t0 = Instant::now();
        // SAFETY: target is valid for the frame and this thread is the only
        // writer of the 2D layer.
        let pixels = unsafe { target.as_slice_mut() };
        let rect = self.device.renderer2d.render(
            list,
            self.device.textures.arena(),
            pixels,
            target.stride,
            target.width,
            target.height,
        );
        self.raster_ms += (Instant::now() - t0).as_secs_f32() * 1000.0;
        if !rect.is_empty() {
            self.damage.add(rect);
        }
        self.draws += 1;
    }

    /// Draw one solid rectangle (a convenience over a display list).
    pub fn draw_rect(&mut self, rect: Rect, color: Rgba8) {
        let target = match self.ensure_target() {
            Ok(t) => t,
            Err(e) => {
                self.fail(e);
                return;
            }
        };
        let clipped = rect.clamp_to(target.rect());
        if clipped.is_empty() {
            return;
        }
        // SAFETY: target is valid for the frame.
        let pixels = unsafe { target.as_slice_mut() };
        gfx_simd::fill_rect_u32(pixels, target.stride, clipped, color.to_u32());
        self.damage.add(clipped);
        self.draws += 1;
    }

    /// Input events drained at the start of the frame.
    #[must_use]
    pub fn events(&self) -> &[InputEvent] {
        &self.device.input_events
    }

    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.device.internal_w, self.device.internal_h)
    }

    #[must_use]
    pub const fn tier(&self) -> gfx_core::Tier {
        self.device.tier
    }

    /// Finish the frame: present the damage, run the governor, and return
    /// telemetry. A frame that drew nothing does not lock or post.
    pub fn present(mut self) -> Result<Stats> {
        if let Some(error) = self.error.take() {
            if self.surface_buf.is_some() {
                let _ = self.device.surface.unlock_and_post(Rect::EMPTY);
            }
            return Err(error);
        }

        let mut stats = Stats::default();
        stats.frame_index = self.device.frame_index;
        stats.update_ms = self.update_ms;
        stats.bin_ms = self.bin_ms;
        stats.raster_ms = self.raster_ms;
        stats.draws = self.draws;
        stats.tris = self.device.counters.tris.load(Ordering::Relaxed) as u32;
        stats.px_tested = self.device.counters.px_tested.load(Ordering::Relaxed);
        stats.px_shaded = self.device.counters.px_shaded.load(Ordering::Relaxed);
        stats.tex_fetches = self.device.counters.tex_fetches.load(Ordering::Relaxed);
        stats.tiles = self.device.counters.tiles.load(Ordering::Relaxed) as u32;
        stats.bytes_written = stats.px_shaded.saturating_mul(4);

        let dirty_internal = self.damage.merged().unwrap_or(Rect::EMPTY);
        let present_start = Instant::now();
        if let Some(target) = self.target {
            if self.device.use_internal {
                let mut buf = self.device.surface.lock()?;
                let full = present_scaled(
                    &mut buf,
                    target,
                    self.device.config.width,
                    self.device.config.height,
                    self.device.config.format,
                )?;
                self.device.surface.unlock_and_post(full)?;
                stats.damage_px = full.area() as u64;
                stats.presented = true;
            } else {
                let dirty = dirty_internal.clamp_to(target.rect());
                self.device.surface.unlock_and_post(dirty)?;
                stats.damage_px = dirty.area() as u64;
                stats.presented = !dirty.is_empty();
            }
        } else {
            stats.presented = false;
            stats.damage_px = 0;
        }
        stats.present_ms = (Instant::now() - present_start).as_secs_f32() * 1000.0;
        stats.frame_ms = self.start.elapsed().as_secs_f32() * 1000.0;
        stats.frame_allocations = 0;

        let config = self.device.config;
        let thermal = self.device.thermal;
        let frame_ms = stats.frame_ms;
        let adaptive = self.device.adaptive;
        let new_tier = if adaptive {
            self.device
                .governor
                .update(&mut stats, &config, thermal, frame_ms)
        } else {
            None
        };
        if let Some(tier) = new_tier {
            self.device.set_tier(tier);
        }
        stats.tier = self.device.tier;
        self.device.stats = stats;
        Ok(stats)
    }
}

fn copy_camera(c: &Camera) -> Camera {
    Camera {
        position: c.position,
        target: c.target,
        up: c.up,
        fov_y: c.fov_y,
        near: c.near,
        far: c.far,
        view: c.view,
        proj: c.proj,
        view_proj: c.view_proj,
        frustum: c.frustum,
    }
}

fn default_camera() -> Camera {
    Camera::new(
        Vec3::new(0.0, 0.0, 5.0),
        Vec3::ZERO,
        Vec3::new(0.0, 1.0, 0.0),
        60.0_f32.to_radians(),
        0.1,
        100.0,
    )
}
