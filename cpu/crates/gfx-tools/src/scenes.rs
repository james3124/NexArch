//! Reproducible demo scenes used by `bench`, `golden`, and the integration
//! tests.
//!
//! Every scene is built from procedural geometry and a display list, so it
//! needs no asset files and is identical on host and device. Animation is
//! driven by [`Demo::step`] with an explicit `dt`; nothing reads the wall
//! clock, which keeps golden frames deterministic.

use gfx_2d::{DisplayList, DrawOp, Path};
use gfx_3d::{Camera, Instance, Mesh, Scene};
use gfx_core::{Mat4, Rect, Rgba8, Surface, Vec2, Vec3};
use gfx_engine::Frame;
use gfx_shade::{DirectionalLight, MaterialKey, Variant};

/// The five scenes named in `docs/ARCHITECTURE.md` §17.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SceneId {
    MenuStatic,
    Platformer2d,
    Corridor3d,
    Outdoor3d,
    ParticlesStress,
}

impl SceneId {
    /// Every scene, in report order.
    pub const ALL: [Self; 5] = [
        Self::MenuStatic,
        Self::Platformer2d,
        Self::Corridor3d,
        Self::Outdoor3d,
        Self::ParticlesStress,
    ];

    /// Stable identifier used in reports and file names.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MenuStatic => "menu_static",
            Self::Platformer2d => "2d_platformer",
            Self::Corridor3d => "3d_corridor",
            Self::Outdoor3d => "3d_outdoor",
            Self::ParticlesStress => "particles_stress",
        }
    }

    /// Parse an identifier, accepting `-` for `_`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let normalized = s.replace('-', "_");
        Self::ALL.into_iter().find(|id| id.as_str() == normalized)
    }

    /// True when the scene has no animation and should present nothing after
    /// the first frame.
    #[must_use]
    pub const fn is_static(self) -> bool {
        matches!(self, Self::MenuStatic)
    }

    /// One-line description for `--help` and reports.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::MenuStatic => "static UI menu: idle cost and zero-present gate",
            Self::Platformer2d => "scrolling 2D platformer: damage-tracked UI fill",
            Self::Corridor3d => "textured-look 3D corridor: ~40k triangles, LitVtxColor",
            Self::Outdoor3d => "3D outdoor scene: ~60k triangles, orbiting camera",
            Self::ParticlesStress => "600 blended 2D particles: overdraw pressure",
        }
    }
}

impl core::fmt::Display for SceneId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

fn lit() -> MaterialKey {
    MaterialKey::new(Variant::LitVtxColor, 0)
}

fn tint(mut mesh: Mesh, color: Rgba8) -> Mesh {
    for v in &mut mesh.vertices {
        v.color = color;
    }
    mesh
}

fn boxed(size: f32, color: Rgba8) -> Mesh {
    tint(Mesh::cube(size), color)
}

fn plane(size: f32, subdiv: u32, color: Rgba8) -> Mesh {
    tint(Mesh::plane(size, subdiv), color)
}

fn sphere(radius: f32, segments: u32, rings: u32, color: Rgba8) -> Mesh {
    tint(Mesh::sphere(radius, segments, rings), color)
}

/// Deterministic 32-bit LCG so scenes do not need an RNG dependency.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }

    fn unit(&mut self) -> f32 {
        self.next_u32() as f32 / u32::MAX as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }
}

struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    size: i32,
}

/// A built scene plus its animation state.
pub struct Demo {
    id: SceneId,
    width: u32,
    height: u32,
    /// 3D geometry; empty for the 2D scenes.
    pub scene: Scene,
    pub camera: Camera,
    /// Display lists, drawn in order. Layer 0 is normally the background.
    layers: Vec<DisplayList>,
    particles: Vec<Particle>,
    time: f32,
    scroll_frac: f32,
    aspect: f32,
}

impl Demo {
    /// Build the scene for a `width x height` target.
    #[must_use]
    pub fn new(id: SceneId, width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        let aspect = width as f32 / height as f32;
        let mut demo = Self {
            id,
            width,
            height,
            scene: Scene::new(),
            camera: Camera::new(
                Vec3::new(0.0, 0.0, 4.0),
                Vec3::ZERO,
                Vec3::new(0.0, 1.0, 0.0),
                60.0_f32.to_radians(),
                0.1,
                200.0,
            ),
            layers: Vec::new(),
            particles: Vec::new(),
            time: 0.0,
            scroll_frac: 0.0,
            aspect,
        };
        match id {
            SceneId::MenuStatic => demo.build_menu(),
            SceneId::Platformer2d => demo.build_platformer(),
            SceneId::Corridor3d => demo.build_corridor(),
            SceneId::Outdoor3d => demo.build_outdoor(),
            SceneId::ParticlesStress => demo.build_particles(),
        }
        demo
    }

    #[must_use]
    pub const fn id(&self) -> SceneId {
        self.id
    }

    #[must_use]
    pub const fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// True when nothing changes between frames.
    #[must_use]
    pub const fn is_static(&self) -> bool {
        self.id.is_static()
    }

    /// Clear colour used before drawing.
    #[must_use]
    pub const fn background(&self) -> Rgba8 {
        match self.id {
            SceneId::MenuStatic => Rgba8::rgb(10, 12, 20),
            SceneId::Platformer2d => Rgba8::rgb(82, 150, 214),
            SceneId::Corridor3d => Rgba8::rgb(6, 8, 12),
            SceneId::Outdoor3d => Rgba8::rgb(126, 176, 224),
            SceneId::ParticlesStress => Rgba8::rgb(8, 6, 16),
        }
    }

    /// Total triangles submitted by every instance (before culling).
    #[must_use]
    pub fn instance_triangles(&self) -> usize {
        self.scene
            .instances
            .iter()
            .filter_map(|inst| self.scene.meshes.get(inst.mesh))
            .map(Mesh::triangle_count)
            .sum()
    }

    /// Number of display-list operations across all layers.
    #[must_use]
    pub fn ui_ops(&self) -> usize {
        self.layers.iter().map(DisplayList::len).sum()
    }

    /// Advance animation by `dt` seconds. Static scenes ignore this.
    pub fn step(&mut self, dt: f32) {
        let dt = dt.clamp(0.0, 0.1);
        self.time += dt;
        match self.id {
            SceneId::MenuStatic => {}
            SceneId::Corridor3d => self.step_corridor(),
            SceneId::Outdoor3d => self.step_outdoor(),
            SceneId::Platformer2d => self.step_platformer(dt),
            SceneId::ParticlesStress => self.step_particles(dt),
        }
    }

    /// Draw the scene into an engine frame.
    ///
    /// The caller clears first; a static demo can be drawn once and then
    /// skipped while still presenting empty frames.
    pub fn draw<S: Surface>(&self, frame: &mut Frame<'_, S>) {
        if !self.scene.instances.is_empty() {
            frame.set_camera(&self.camera);
            frame.draw_scene(&self.scene);
        }
        for layer in &self.layers {
            if !layer.is_empty() {
                frame.draw_ui(layer);
            }
        }
    }

    // -- menu_static --------------------------------------------------------

    fn build_menu(&mut self) {
        let (w, h) = (self.width as f32, self.height as f32);
        let mut ui = DisplayList::new();
        ui.linear_gradient(
            Rect::new(0, 0, w as i32, h as i32),
            Rgba8::rgb(12, 16, 34),
            Rgba8::rgb(40, 18, 52),
        );
        let sun_center = Vec2::new(w * 0.82, h * 0.18);
        ui.radial_gradient(
            Rect::new(0, 0, w as i32, h as i32),
            sun_center,
            h * 0.45,
            Rgba8::new(255, 170, 90, 90),
            Rgba8::new(255, 60, 120, 0),
        );

        // Decorative rings behind the title.
        for i in 0..3 {
            let r = h * (0.20 + 0.07 * i as f32);
            let mut ring = Path::new();
            ring.circle(Vec2::new(w * 0.18, h * 0.62), r);
            ui.path(ring, Rgba8::new(90, 210, 255, 26));
        }

        let title_scale = (h / 160.0).round().max(2.0) as u32;
        ui.text(
            (w * 0.10) as i32,
            (h * 0.30) as i32,
            "CPU-GFX",
            Rgba8::rgb(238, 246, 255),
            title_scale,
        );
        ui.text(
            (w * 0.10) as i32,
            (h * 0.30) as i32 + 14 * title_scale as i32,
            "A CPU-ONLY GRAPHICS ENGINE",
            Rgba8::rgb(140, 200, 220),
            1,
        );

        let buttons = ["START", "OPTIONS", "QUIT"];
        for (i, label) in buttons.iter().enumerate() {
            let bw = (w * 0.42) as i32;
            let bh = (h * 0.09).max(18.0) as i32;
            let x = (w * 0.10) as i32;
            let y = (h * 0.50) as i32 + i as i32 * (bh + (h * 0.035) as i32);
            ui.round_rect(
                Rect::new(x, y, bw, bh),
                (bh as f32 * 0.28).max(3.0),
                Rgba8::new(28, 38, 64, 235),
            );
            ui.round_rect(
                Rect::new(x + 2, y + 2, bw - 4, 2),
                (bh as f32 * 0.28).max(3.0),
                Rgba8::new(90, 190, 255, 170),
            );
            ui.text(
                x + bh / 2,
                y + bh / 2 - 5,
                *label,
                Rgba8::rgb(224, 238, 250),
                (bh as f32 / 18.0).round().max(1.0) as u32,
            );
        }

        ui.text(
            (w * 0.10) as i32,
            (h * 0.92) as i32,
            "60 FPS  -  0 PRESENTS WHEN IDLE",
            Rgba8::new(120, 150, 170, 220),
            1,
        );

        // A small logo on the right, clear of the menu column.
        let mut logo = Path::new();
        logo.circle(Vec2::new(w * 0.78, h * 0.60), h * 0.13);
        ui.path(logo, Rgba8::rgb(28, 190, 220));
        let mut notch = Path::new();
        notch.circle(
            Vec2::new(w * 0.78 + h * 0.035, h * 0.60 - h * 0.015),
            h * 0.058,
        );
        ui.path(notch, Rgba8::rgb(10, 12, 20));
        let mut orbit = Path::new();
        orbit.circle(Vec2::new(w * 0.78, h * 0.60), h * 0.18);
        ui.path(orbit, Rgba8::new(28, 190, 220, 70));

        self.layers.push(ui);
    }

    // -- 2d_platformer ------------------------------------------------------

    fn build_platformer(&mut self) {
        let (w, h) = (self.width as f32, self.height as f32);
        let wi = w as i32;
        let hi = h as i32;

        // Layer 0: sky, sun and parallax hills.
        let mut sky = DisplayList::new();
        sky.linear_gradient(
            Rect::new(0, 0, wi, hi),
            Rgba8::rgb(96, 170, 230),
            Rgba8::rgb(212, 232, 246),
        );
        sky.radial_gradient(
            Rect::new(0, 0, wi, hi),
            Vec2::new(w * 0.78, h * 0.20),
            h * 0.30,
            Rgba8::new(255, 250, 210, 235),
            Rgba8::new(255, 246, 190, 0),
        );
        for i in 0..5 {
            let mut hill = Path::new();
            let cx = w * (0.1 + 0.22 * i as f32);
            hill.circle(Vec2::new(cx, h * 0.78), h * 0.26);
            let shade = 96 - i as u8 * 9;
            sky.path(hill, Rgba8::rgb(shade / 2, shade + 24, shade + 34));
        }
        // Clouds.
        for (cx, cy, s) in [
            (w * 0.18, h * 0.16, h * 0.06),
            (w * 0.50, h * 0.10, h * 0.08),
            (w * 0.86, h * 0.24, h * 0.05),
        ] {
            let mut cloud = Path::new();
            cloud.circle(Vec2::new(cx, cy), s);
            cloud.circle(Vec2::new(cx + s * 0.9, cy + s * 0.15), s * 0.8);
            cloud.circle(Vec2::new(cx - s * 0.9, cy + s * 0.2), s * 0.7);
            sky.path(cloud, Rgba8::new(255, 255, 255, 205));
        }
        self.layers.push(sky);

        // Layer 1: scrolling ground, platforms and coins. Built across two
        // screen widths so wrapping is seamless.
        let mut world = DisplayList::new();
        world.rect(
            Rect::new(0, (h * 0.78) as i32, wi * 2, hi),
            Rgba8::rgb(66, 128, 70),
        );
        world.rect(
            Rect::new(0, (h * 0.78) as i32, wi * 2, (h * 0.03) as i32),
            Rgba8::rgb(112, 186, 96),
        );
        for i in 0..8 {
            let x = (i as f32 * 0.26 * w) as i32;
            let y = (h * 0.46) as i32 - (i % 3) as i32 * (h * 0.06) as i32;
            let pw = (w * 0.12).max(24.0) as i32;
            let ph = (h * 0.035).max(8.0) as i32;
            world.round_rect(Rect::new(x, y, pw, ph), 3.0, Rgba8::rgb(126, 92, 58));
            world.rect(Rect::new(x, y, pw, 2), Rgba8::rgb(170, 132, 88));
            // Coin above the platform.
            let cs = (h * 0.030).max(8.0) as i32;
            world.rect(
                Rect::new(x + pw / 2 - cs, y - cs * 2 - 6, cs * 2, cs * 2),
                Rgba8::rgb(250, 206, 64),
            );
            world.rect(
                Rect::new(x + pw / 2 - cs / 2, y - cs * 2 - 6 + cs / 2, cs, cs),
                Rgba8::rgb(255, 238, 150),
            );
        }
        self.layers.push(world);

        // Layer 2: the player and HUD.
        let mut actor = DisplayList::new();
        let pw = (w * 0.035).max(10.0) as i32;
        let ph = (h * 0.08).max(14.0) as i32;
        actor.round_rect(
            Rect::new((w * 0.28) as i32, (h * 0.66) as i32, pw, ph),
            (pw as f32 * 0.3).max(2.0),
            Rgba8::rgb(238, 84, 92),
        );
        actor.rect(
            Rect::new((w * 0.28) as i32 + pw / 4, (h * 0.66) as i32 + ph / 4, 3, 3),
            Rgba8::rgb(255, 244, 220),
        );
        let hud_scale = ((w / 300.0).round() as u32).clamp(1, 3);
        actor.text(
            16,
            16,
            "SCORE 001240   LIVES 3   WORLD 2-1",
            Rgba8::new(18, 30, 44, 240),
            hud_scale,
        );
        self.layers.push(actor);
    }

    fn step_platformer(&mut self, dt: f32) {
        let speed = self.width as f32 * 0.18;
        self.scroll_frac += speed * dt;
        let dx = self.scroll_frac.floor() as i32;
        if dx != 0 {
            self.scroll_frac -= dx as f32;
            let wrap = self.width as i32 * 2;
            if let Some(world) = self.layers.get_mut(1) {
                for op in world.ops_mut() {
                    let r = match op {
                        DrawOp::Rect { rect, .. } | DrawOp::RoundRect { rect, .. } => rect,
                        _ => continue,
                    };
                    r.x -= dx;
                    if r.right() < 0 {
                        r.x += wrap;
                    }
                }
            }
        }
        // Bob the player.
        if let Some(actor) = self.layers.get_mut(2) {
            let base = (self.height as f32 * 0.66) as i32;
            let bob = ((self.time * 7.0).sin() * 3.0).round() as i32;
            let ops = actor.ops_mut();
            if let Some(DrawOp::RoundRect { rect, .. }) = ops.first_mut() {
                rect.y = base + bob;
            }
        }
    }

    // -- 3d_corridor --------------------------------------------------------

    fn build_corridor(&mut self) {
        self.scene.lighting.light = DirectionalLight {
            direction: Vec3::new(0.35, -0.85, -0.4).normalize(),
            color: Rgba8::rgb(228, 232, 240),
            ambient: Rgba8::rgb(24, 30, 40),
        };

        let floor = self.scene.add_mesh(plane(80.0, 64, Rgba8::rgb(58, 62, 74)));
        let ceiling = self.scene.add_mesh(plane(80.0, 64, Rgba8::rgb(40, 44, 54)));
        let wall_l = self.scene.add_mesh(plane(80.0, 64, Rgba8::rgb(74, 66, 62)));
        let wall_r = self.scene.add_mesh(plane(80.0, 64, Rgba8::rgb(62, 68, 76)));

        self.scene.instances.push(
            Instance::new(floor, Mat4::translation(Vec3::new(0.0, -1.6, 0.0))).with_material(lit()),
        );
        self.scene.instances.push(
            Instance::new(
                ceiling,
                Mat4::translation(Vec3::new(0.0, 1.6, 0.0))
                    .mul_mat(Mat4::rotation_x(core::f32::consts::PI)),
            )
            .with_material(lit()),
        );
        self.scene.instances.push(
            Instance::new(
                wall_l,
                Mat4::translation(Vec3::new(-2.2, 0.0, 0.0))
                    .mul_mat(Mat4::rotation_z(-core::f32::consts::FRAC_PI_2)),
            )
            .with_material(lit()),
        );
        self.scene.instances.push(
            Instance::new(
                wall_r,
                Mat4::translation(Vec3::new(2.2, 0.0, 0.0))
                    .mul_mat(Mat4::rotation_z(core::f32::consts::FRAC_PI_2)),
            )
            .with_material(lit()),
        );

        let pillar = self.scene.add_mesh(boxed(1.0, Rgba8::rgb(120, 96, 78)));
        let trim = self.scene.add_mesh(boxed(1.0, Rgba8::rgb(176, 146, 104)));
        let lamp = self
            .scene
            .add_mesh(sphere(0.42, 16, 8, Rgba8::rgb(255, 232, 160)));

        for i in 0..16 {
            let z = 30.0 - i as f32 * 4.0;
            for side in [-1.0_f32, 1.0] {
                let x = 1.96 * side;
                let scale = Mat4::scaling(Vec3::new(0.28, 1.55, 0.28));
                self.scene.instances.push(
                    Instance::new(
                        pillar,
                        Mat4::translation(Vec3::new(x, 0.0, z)).mul_mat(scale),
                    )
                    .with_material(lit()),
                );
                let cap = Mat4::scaling(Vec3::new(0.42, 0.12, 0.42));
                self.scene.instances.push(
                    Instance::new(trim, Mat4::translation(Vec3::new(x, 1.5, z)).mul_mat(cap))
                        .with_material(lit()),
                );
            }
        }
        for i in 0..11 {
            let z = 28.0 - i as f32 * 6.0;
            self.scene.instances.push(
                Instance::new(lamp, Mat4::translation(Vec3::new(0.0, 1.18, z)))
                    .with_material(lit()),
            );
        }

        // A few crates break up the floor.
        let crate_mesh = self.scene.add_mesh(boxed(0.9, Rgba8::rgb(96, 120, 84)));
        let mut rng = Lcg::new(0xC0FF_EE01);
        for i in 0..14 {
            let z = 26.0 - i as f32 * 4.0 + rng.range(-0.6, 0.6);
            let x = rng.range(-1.2, 1.2);
            self.scene.instances.push(
                Instance::new(crate_mesh, Mat4::translation(Vec3::new(x, -1.1, z)))
                    .with_material(lit()),
            );
        }

        self.camera = Camera::new(
            Vec3::new(0.0, -0.15, 9.0),
            Vec3::new(0.0, -0.1, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            68.0_f32.to_radians(),
            0.08,
            160.0,
        );
        self.camera.update(self.aspect);

        let mut hud = DisplayList::new();
        let hud_scale = ((self.width as f32 / 340.0).round() as u32).clamp(1, 2);
        hud.text(
            18,
            18,
            "Q2  CORRIDOR  CPU-ONLY",
            Rgba8::new(200, 230, 245, 200),
            hud_scale,
        );
        self.layers.push(hud);
    }

    fn step_corridor(&mut self) {
        let z = 9.0 - 17.0 * (0.5 - 0.5 * (self.time * 0.35).cos());
        let sway = (self.time * 0.45).sin() * 0.35;
        self.camera.position = Vec3::new(sway, -0.15 + (self.time * 0.9).sin() * 0.05, z);
        self.camera.target = Vec3::new(sway * 0.4, -0.1, z - 4.0);
        self.camera.update(self.aspect);
    }

    // -- 3d_outdoor ---------------------------------------------------------

    fn build_outdoor(&mut self) {
        self.scene.lighting.light = DirectionalLight {
            direction: Vec3::new(-0.55, -0.62, -0.35).normalize(),
            color: Rgba8::rgb(255, 244, 218),
            ambient: Rgba8::rgb(58, 66, 78),
        };

        let terrain = self
            .scene
            .add_mesh(plane(140.0, 80, Rgba8::rgb(78, 124, 66)));
        self.scene.instances.push(
            Instance::new(terrain, Mat4::translation(Vec3::new(0.0, -2.5, 0.0)))
                .with_material(lit()),
        );

        let trunk = self.scene.add_mesh(boxed(1.0, Rgba8::rgb(92, 66, 46)));
        let canopy = self
            .scene
            .add_mesh(sphere(1.0, 12, 8, Rgba8::rgb(44, 120, 58)));
        let rock = self
            .scene
            .add_mesh(sphere(1.0, 8, 6, Rgba8::rgb(112, 112, 118)));

        let mut rng = Lcg::new(0x51A7_E123);
        for _ in 0..200 {
            let x = rng.range(-62.0, 62.0);
            let z = rng.range(-62.0, 62.0);
            if x.hypot(z) < 7.0 {
                continue;
            }
            let h = rng.range(1.2, 2.6);
            self.scene.instances.push(
                Instance::new(
                    trunk,
                    Mat4::translation(Vec3::new(x, -2.5 + h * 0.5, z))
                        .mul_mat(Mat4::scaling(Vec3::new(0.22, h, 0.22))),
                )
                .with_material(lit()),
            );
            let r = rng.range(1.6, 2.9);
            self.scene.instances.push(
                Instance::new(
                    canopy,
                    Mat4::translation(Vec3::new(x, -2.5 + h + r * 0.55, z))
                        .mul_mat(Mat4::scaling(Vec3::new(r, r * 0.8, r))),
                )
                .with_material(lit()),
            );
        }
        for _ in 0..70 {
            let x = rng.range(-60.0, 60.0);
            let z = rng.range(-60.0, 60.0);
            if x.hypot(z) < 5.0 {
                continue;
            }
            let r = rng.range(0.35, 1.1);
            self.scene.instances.push(
                Instance::new(
                    rock,
                    Mat4::translation(Vec3::new(x, -2.5 + r * 0.35, z))
                        .mul_mat(Mat4::scaling(Vec3::new(r, r * 0.6, r))),
                )
                .with_material(lit()),
            );
        }

        self.camera = Camera::new(
            Vec3::new(0.0, 8.0, 30.0),
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            58.0_f32.to_radians(),
            0.1,
            320.0,
        );
        self.camera.update(self.aspect);

        let mut hud = DisplayList::new();
        let hud_scale = ((self.width as f32 / 340.0).round() as u32).clamp(1, 2);
        hud.text(
            18,
            18,
            "Q2  OUTDOOR  ORBIT",
            Rgba8::new(245, 250, 255, 210),
            hud_scale,
        );
        self.layers.push(hud);
    }

    fn step_outdoor(&mut self) {
        let a = self.time * 0.16;
        let radius = 30.0;
        self.camera.position = Vec3::new(
            a.cos() * radius,
            7.5 + (self.time * 0.31).sin() * 1.5,
            a.sin() * radius,
        );
        self.camera.target = Vec3::new(0.0, -0.5, 0.0);
        self.camera.update(self.aspect);
    }

    // -- particles_stress ---------------------------------------------------

    fn build_particles(&mut self) {
        let (w, h) = (self.width as f32, self.height as f32);
        let mut bg = DisplayList::new();
        bg.linear_gradient(
            Rect::new(0, 0, w as i32, h as i32),
            Rgba8::rgb(8, 6, 22),
            Rgba8::rgb(38, 12, 54),
        );
        bg.radial_gradient(
            Rect::new(0, 0, w as i32, h as i32),
            Vec2::new(w * 0.5, h * 0.5),
            h * 0.55,
            Rgba8::new(90, 40, 160, 70),
            Rgba8::new(0, 0, 0, 0),
        );
        self.layers.push(bg);

        let mut layer = DisplayList::new();
        let mut rng = Lcg::new(0xBEEF_0042);
        for _ in 0..600 {
            let x = rng.range(0.0, w);
            let y = rng.range(0.0, h);
            let vx = rng.range(-34.0, 34.0);
            let vy = rng.range(-26.0, 26.0);
            let size = rng.range(3.0, 12.0).round() as i32;
            let hue = rng.unit();
            let color = Rgba8::new(
                60 + (hue * 180.0) as u8,
                100 + ((1.0 - hue) * 120.0) as u8,
                180 + (hue * 70.0) as u8,
                110,
            );
            layer.rect(Rect::new(x as i32, y as i32, size, size), color);
            self.particles.push(Particle { x, y, vx, vy, size });
        }
        self.layers.push(layer);
    }

    fn step_particles(&mut self, dt: f32) {
        let (w, h) = (self.width as f32, self.height as f32);
        let Some(layer) = self.layers.get_mut(1) else {
            return;
        };
        for (op, p) in layer.ops_mut().iter_mut().zip(self.particles.iter_mut()) {
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            if p.x < 0.0 {
                p.x += w;
            } else if p.x >= w {
                p.x -= w;
            }
            if p.y < 0.0 {
                p.y += h;
            } else if p.y >= h {
                p.y -= h;
            }
            if let DrawOp::Rect { rect, .. } = op {
                rect.x = p.x as i32;
                rect.y = p.y as i32;
                rect.w = p.size;
                rect.h = p.size;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_scene_builds_with_geometry_or_ui() {
        for id in SceneId::ALL {
            let demo = Demo::new(id, 320, 180);
            assert_eq!(demo.id(), id);
            assert!(
                demo.instance_triangles() > 0 || demo.ui_ops() > 0,
                "{id} is empty"
            );
        }
    }

    #[test]
    fn identifier_round_trip() {
        for id in SceneId::ALL {
            assert_eq!(SceneId::parse(id.as_str()), Some(id));
        }
        assert_eq!(SceneId::parse("3d-corridor"), Some(SceneId::Corridor3d));
        assert_eq!(SceneId::parse("nope"), None);
    }

    #[test]
    fn scenes_meet_the_documented_triangle_scale() {
        let corridor = Demo::new(SceneId::Corridor3d, 320, 180);
        assert!(corridor.instance_triangles() >= 30_000);
        let outdoor = Demo::new(SceneId::Outdoor3d, 320, 180);
        assert!(outdoor.instance_triangles() >= 50_000);
    }

    #[test]
    fn menu_is_static_and_others_animate() {
        assert!(Demo::new(SceneId::MenuStatic, 320, 180).is_static());
        let mut demo = Demo::new(SceneId::Corridor3d, 320, 180);
        let before = demo.camera.position;
        demo.step(0.5);
        assert_ne!(before, demo.camera.position);
    }

    #[test]
    fn platformer_scroll_wraps_in_place() {
        let mut demo = Demo::new(SceneId::Platformer2d, 320, 180);
        let ops_before = demo.ui_ops();
        for _ in 0..600 {
            demo.step(1.0 / 60.0);
        }
        assert_eq!(demo.ui_ops(), ops_before);
        // The whole scrolling layer still lies within one wrap width of the
        // screen after ten seconds.
        let world = &demo.layers[1];
        for op in world.ops() {
            if let DrawOp::Rect { rect, .. } | DrawOp::RoundRect { rect, .. } = op {
                assert!(rect.w > 0 && rect.h > 0);
                assert!(rect.right() >= 0);
                assert!(rect.x < 640);
            }
        }
    }

    #[test]
    fn particles_stay_on_screen() {
        let mut demo = Demo::new(SceneId::ParticlesStress, 320, 180);
        for _ in 0..200 {
            demo.step(1.0 / 30.0);
        }
        for op in demo.layers[1].ops() {
            if let DrawOp::Rect { rect, .. } = op {
                assert!(rect.x >= 0 && rect.x < 320);
                assert!(rect.y >= 0 && rect.y < 180);
            }
        }
    }
}
