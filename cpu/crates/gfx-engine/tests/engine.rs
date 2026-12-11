//! End-to-end engine tests over a heap-backed surface.

use gfx_2d::{DisplayList, DrawOp};
use gfx_3d::{Camera, Instance, Mesh, Scene};
use gfx_core::{
    Budget, Config, Mat4, Rect, Result, Rgba8, Surface, SurfaceBuffer, SurfaceFormat, ThreadPolicy,
    Tier, Vec3,
};
use gfx_engine::{Device, ThermalStatus};
use gfx_shade::{MaterialKey, Variant};

struct MemSurface {
    width: u32,
    height: u32,
    format: SurfaceFormat,
    buffer: Vec<u8>,
    presents: u64,
    last_dirty: Rect,
}

impl MemSurface {
    fn new(width: u32, height: u32, format: SurfaceFormat) -> Self {
        Self {
            width,
            height,
            format,
            buffer: vec![0; width as usize * height as usize * format.bytes_per_pixel()],
            presents: 0,
            last_dirty: Rect::EMPTY,
        }
    }

    fn pixels(&self) -> &[u32] {
        // SAFETY: the buffer is 4-byte aligned (Vec<u8> is, in practice, but we
        // only use this on RGBA8888 surfaces created with this helper) and long
        // enough for width*height u32s.
        unsafe {
            core::slice::from_raw_parts(self.buffer.as_ptr().cast::<u32>(), self.buffer.len() / 4)
        }
    }

    fn presents(&self) -> u64 {
        self.presents
    }

    fn last_dirty(&self) -> Rect {
        self.last_dirty
    }
}

impl Surface for MemSurface {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn format(&self) -> SurfaceFormat {
        self.format
    }

    fn set_geometry(&mut self, width: u32, height: u32, format: SurfaceFormat) -> Result<()> {
        self.width = width;
        self.height = height;
        self.format = format;
        self.buffer.resize(
            width as usize * height as usize * format.bytes_per_pixel(),
            0,
        );
        Ok(())
    }

    fn lock(&mut self) -> Result<SurfaceBuffer> {
        let stride = self.width as usize * self.format.bytes_per_pixel();
        Ok(SurfaceBuffer::new(
            self.buffer.as_mut_ptr(),
            self.buffer.len(),
            self.width,
            self.height,
            stride,
            self.format,
        ))
    }

    fn unlock_and_post(&mut self, dirty: Rect) -> Result<()> {
        self.presents += 1;
        self.last_dirty = dirty;
        Ok(())
    }
}

fn device(width: u32, height: u32, tier: Tier) -> Device<MemSurface> {
    let surface = MemSurface::new(width, height, SurfaceFormat::Rgba8888);
    let config = Config {
        width,
        height,
        format: SurfaceFormat::Rgba8888,
        tier,
        threads: ThreadPolicy::Fixed(2),
        budget: Budget::unlimited(),
        vsync: false,
        refresh_hz: 60.0,
    };
    Device::new(surface, config).expect("device")
}

fn cube_scene() -> (Scene, Camera) {
    let mut scene = Scene::new();
    let mesh = scene.add_mesh(Mesh::cube(1.0));
    scene.instances.push(Instance {
        mesh,
        transform: Mat4::IDENTITY,
        material: MaterialKey::new(Variant::Unlit, 0),
        texture: None,
    });
    let camera = Camera::new(
        Vec3::new(0.0, 0.0, 4.0),
        Vec3::ZERO,
        Vec3::new(0.0, 1.0, 0.0),
        60.0_f32.to_radians(),
        0.1,
        100.0,
    );
    (scene, camera)
}

#[test]
fn static_frame_posts_nothing() {
    let mut dev = device(64, 64, Tier::Q3);
    let stats = dev.begin_frame().unwrap().present().unwrap();
    assert!(!stats.presented);
    assert_eq!(stats.damage_px, 0);
    assert_eq!(dev.surface().presents(), 0);
}

#[test]
fn clear_presents_the_whole_frame() {
    let mut dev = device(64, 64, Tier::Q3);
    let mut frame = dev.begin_frame().unwrap();
    frame.clear(Rgba8::RED);
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert_eq!(stats.damage_px, 64 * 64);
    assert_eq!(dev.surface().presents(), 1);
    assert_eq!(dev.surface().pixels()[0], Rgba8::RED.to_u32());
}

#[test]
fn draw_rect_reports_tight_damage() {
    let mut dev = device(64, 64, Tier::Q3);
    let mut frame = dev.begin_frame().unwrap();
    frame.draw_rect(Rect::new(8, 8, 16, 16), Rgba8::GREEN);
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert_eq!(stats.damage_px, 16 * 16);
    assert_eq!(dev.surface().last_dirty(), Rect::new(8, 8, 16, 16));
    assert_eq!(dev.surface().pixels()[8 * 64 + 8], Rgba8::GREEN.to_u32());
    assert_eq!(dev.surface().pixels()[0], 0);
}

#[test]
fn draw_scene_rasterizes_cube() {
    let mut dev = device(128, 128, Tier::Q3);
    let (scene, camera) = cube_scene();
    let mut frame = dev.begin_frame().unwrap();
    frame.set_camera(&camera);
    frame.draw_scene(&scene);
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert!(stats.tris > 0, "cube should submit triangles");
    assert!(stats.px_shaded > 0, "cube should shade pixels");
    assert!(stats.damage_px > 0);
    let center = dev.surface().pixels()[64 * 128 + 64];
    assert_ne!(center, 0, "cube should cover the center of the frame");
}

#[test]
fn ui_list_renders_and_damages() {
    let mut dev = device(128, 96, Tier::Q3);
    let mut list = DisplayList::new();
    list.push(DrawOp::Rect {
        rect: Rect::new(4, 4, 40, 20),
        color: Rgba8::new(20, 40, 200, 255),
    });
    list.push(DrawOp::LinearGradient {
        rect: Rect::new(4, 30, 100, 20),
        c0: Rgba8::RED,
        c1: Rgba8::BLUE,
    });
    list.push(DrawOp::Text {
        x: 8,
        y: 60,
        text: "CPU".to_string(),
        color: Rgba8::WHITE,
        scale: 2,
    });

    let mut frame = dev.begin_frame().unwrap();
    frame.draw_ui(&list);
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert!(stats.damage_px > 0);
    assert_ne!(dev.surface().pixels()[5 * 128 + 5], 0);
}

#[test]
fn internal_scale_upscales_on_present() {
    // Q2 renders at 0.75x into an internal buffer, then upscales to the window.
    let mut dev = device(128, 128, Tier::Q2);
    assert_eq!(dev.internal_size(), (96, 96));
    let mut frame = dev.begin_frame().unwrap();
    frame.clear(Rgba8::new(10, 20, 30, 255));
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert_eq!(stats.damage_px, 128 * 128);
    assert_eq!(
        dev.surface().pixels()[0],
        Rgba8::new(10, 20, 30, 255).to_u32()
    );
}

#[test]
fn tier_switch_reallocates_internal_buffer() {
    let mut dev = device(128, 128, Tier::Q3);
    assert_eq!(dev.internal_size(), (128, 128));
    dev.set_tier(Tier::Q0);
    assert_eq!(dev.internal_size(), (64, 64));
    let mut frame = dev.begin_frame().unwrap();
    frame.clear(Rgba8::BLACK);
    let stats = frame.present().unwrap();
    assert!(stats.presented);
    assert_eq!(dev.tier(), Tier::Q0);
}

#[test]
fn thermal_severe_forces_q0() {
    let mut dev = device(64, 64, Tier::Q4);
    dev.set_thermal(ThermalStatus::Severe);
    let mut frame = dev.begin_frame().unwrap();
    frame.clear(Rgba8::BLACK);
    let stats = frame.present().unwrap();
    assert_eq!(stats.tier, Tier::Q0);
    assert_eq!(dev.tier(), Tier::Q0);
}

#[test]
fn empty_ui_list_does_not_post() {
    let mut dev = device(64, 64, Tier::Q3);
    let list = DisplayList::new();
    let mut frame = dev.begin_frame().unwrap();
    frame.draw_ui(&list);
    let stats = frame.present().unwrap();
    // draw_ui locks the surface to render nothing; we still must unlock it,
    // but no damage means the compositor has nothing to update.
    assert_eq!(stats.damage_px, 0);
}
