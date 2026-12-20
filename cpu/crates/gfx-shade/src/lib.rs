//! `gfx-shade` — material variants and the per-variant pixel microkernels.
//!
//! A material is a compile-time [`Variant`], selected once per triangle by
//! [`rasterize_bin`]/[`rasterize_tri`] and then monomorphised through
//! `gfx_raster::rasterize_tri::<Shader>`. There is no per-pixel dynamic
//! dispatch: the only branch is the single `match` on the material key before
//! the triangle is rasterized.
//!
//! Lighting is one directional light plus ambient. Lambert is evaluated per
//! fragment from `TriRec::normal`; the specular variant adds Blinn-Phong with a
//! fixed view direction (the engine has no camera vector in `Fragment`).

use std::sync::Arc;

use gfx_core::{Handle, HandleArena, Rgba8, Vec3};
use gfx_raster::{Fragment, NO_TEXTURE, RasterStats, Shade, TileTarget, TriRec};
use gfx_tex::{Texture, Wrap};

/// Fixed specular exponent for [`Variant::Lit1SpecTex`].
pub const SPECULAR_POWER: f32 = 32.0;

/// Fixed view direction used by the Blinn-Phong variant.
pub const FIXED_VIEW_DIR: Vec3 = Vec3::new(0.0, 0.0, 1.0);

/// Compile-time material variant. The numeric values are part of the
/// [`MaterialKey`] encoding and must stay stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Variant {
    Unlit,
    UnlitTex,
    Lit1,
    Lit1Tex,
    Lit1SpecTex,
    LitVtxColor,
    Ui,
    /// An executed DXBC pixel-shader program: material-key bits 8..15
    /// select the slot in [`ShadeResources::ps_programs`].
    DxbcPs,
}

impl Variant {
    /// Decode the low byte of a [`MaterialKey`]. Unknown values fall back to
    /// [`Variant::Unlit`].
    #[must_use]
    pub const fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::UnlitTex,
            2 => Self::Lit1,
            3 => Self::Lit1Tex,
            4 => Self::Lit1SpecTex,
            5 => Self::LitVtxColor,
            6 => Self::Ui,
            7 => Self::DxbcPs,
            _ => Self::Unlit,
        }
    }

    #[must_use]
    pub const fn as_u32(self) -> u32 {
        match self {
            Self::Unlit => 0,
            Self::UnlitTex => 1,
            Self::Lit1 => 2,
            Self::Lit1Tex => 3,
            Self::Lit1SpecTex => 4,
            Self::LitVtxColor => 5,
            Self::Ui => 6,
            Self::DxbcPs => 7,
        }
    }
}

/// Packed material selector stored in [`TriRec::mat`]: variant in the low byte,
/// flags above it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MaterialKey(pub u32);

impl MaterialKey {
    /// `variant | flags << 8`.
    #[must_use]
    pub const fn new(v: Variant, flags: u32) -> Self {
        Self(v.as_u32() | (flags << 8))
    }

    #[must_use]
    pub const fn variant(self) -> Variant {
        Variant::from_u32(self.0 & 0xFF)
    }
}

/// One directional light plus a constant ambient term.
#[derive(Clone, Copy, Debug)]
pub struct DirectionalLight {
    /// Direction the light travels (normalised on use).
    pub direction: Vec3,
    pub color: Rgba8,
    pub ambient: Rgba8,
}

impl Default for DirectionalLight {
    fn default() -> Self {
        Self {
            direction: Vec3::new(-0.5, -1.0, -0.3).normalize(),
            color: Rgba8::WHITE,
            ambient: Rgba8::rgb(0x20, 0x20, 0x20),
        }
    }
}

/// Lighting state handed to the shading layer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lighting {
    pub light: DirectionalLight,
}

/// Everything a shader needs that is not in the triangle record.
#[derive(Clone, Copy)]
pub struct ShadeResources<'a> {
    pub textures: &'a HandleArena<Texture>,
    pub lighting: Lighting,
    /// Pixel-shader constant buffer 0 first vec4, applied as a tint by
    /// `dispatch` when it differs from identity.
    pub cb_tint: [f32; 4],
    /// Per-frame DXBC pixel-shader program table for [`Variant::DxbcPs`]
    /// triangles: material-key bits 8..15 select the slot. `None` (or an
    /// out-of-range slot) means the registration path failed — the
    /// triangle is skipped rather than painted with an approximation.
    pub ps_programs: &'a [Option<Arc<dyn DxbcPs>>],
}

// ---------------------------------------------------------------------------
// Shaders
// ---------------------------------------------------------------------------

fn modulate(a: Rgba8, b: Rgba8) -> Rgba8 {
    let m = |x: u8, y: u8| -> u8 { ((u32::from(x) * u32::from(y) + 127) / 255) as u8 };
    Rgba8::new(m(a.r, b.r), m(a.g, b.g), m(a.b, b.b), m(a.a, b.a))
}

fn normal_of(tri: &TriRec) -> Vec3 {
    Vec3::new(tri.normal[0], tri.normal[1], tri.normal[2]).normalize()
}

/// Look up `tri.tex` in the arena and bilinear-sample it. `NO_TEXTURE` (or a
/// stale handle) yields `None`, which every textured variant treats as unlit.
fn sample_texture(textures: &HandleArena<Texture>, tri: &TriRec, frag: &Fragment) -> Option<Rgba8> {
    if tri.tex == NO_TEXTURE {
        return None;
    }
    let handle = Handle::<Texture>::from_raw(tri.tex);
    textures
        .get(handle)
        .map(|tex| tex.sample_bilinear(frag.u, frag.v, Wrap::Repeat))
}

fn apply_light(base: Rgba8, normal: Vec3, light: &DirectionalLight) -> Rgba8 {
    let to_light = (-light.direction).normalize();
    let ndl = normal.dot(to_light).max(0.0);
    let b = base.to_f32();
    let amb = light.ambient.to_f32();
    let diff = light.color.to_f32();
    Rgba8::from_f32(
        b[0] * (amb[0] + diff[0] * ndl),
        b[1] * (amb[1] + diff[1] * ndl),
        b[2] * (amb[2] + diff[2] * ndl),
        b[3],
    )
}

fn apply_light_spec(base: Rgba8, normal: Vec3, light: &DirectionalLight) -> Rgba8 {
    let to_light = (-light.direction).normalize();
    let ndl = normal.dot(to_light).max(0.0);
    let half = (to_light + FIXED_VIEW_DIR).normalize();
    let spec = normal.dot(half).max(0.0).powf(SPECULAR_POWER);
    let b = base.to_f32();
    let amb = light.ambient.to_f32();
    let diff = light.color.to_f32();
    Rgba8::from_f32(
        b[0] * (amb[0] + diff[0] * ndl) + spec * diff[0],
        b[1] * (amb[1] + diff[1] * ndl) + spec * diff[1],
        b[2] * (amb[2] + diff[2] * ndl) + spec * diff[2],
        b[3],
    )
}

fn bary_color(tri: &TriRec, frag: &Fragment) -> Rgba8 {
    let w = [
        frag.bary[0].max(0.0),
        frag.bary[1].max(0.0),
        frag.bary[2].max(0.0),
    ];
    let sum = w[0] + w[1] + w[2];
    let w = if sum > 1e-6 {
        [w[0] / sum, w[1] / sum, w[2] / sum]
    } else {
        [1.0, 0.0, 0.0]
    };
    let c = [
        Rgba8::from_u32(tri.v[0].color),
        Rgba8::from_u32(tri.v[1].color),
        Rgba8::from_u32(tri.v[2].color),
    ];
    let chan = |f: fn(Rgba8) -> u8| -> u8 {
        (f32::from(f(c[0])) * w[0] + f32::from(f(c[1])) * w[1] + f32::from(f(c[2])) * w[2])
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba8::new(chan(|c| c.r), chan(|c| c.g), chan(|c| c.b), chan(|c| c.a))
}

struct UnlitShader;

impl Shade for UnlitShader {
    fn shade(&self, tri: &TriRec, _frag: &Fragment) -> Rgba8 {
        Rgba8::from_u32(tri.color)
    }
}

struct UiShader;

impl Shade for UiShader {
    fn shade(&self, tri: &TriRec, _frag: &Fragment) -> Rgba8 {
        Rgba8::from_u32(tri.color)
    }
}

struct UnlitTexShader<'a> {
    textures: &'a HandleArena<Texture>,
}

impl Shade for UnlitTexShader<'_> {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        let base = Rgba8::from_u32(tri.color);
        match sample_texture(self.textures, tri, frag) {
            Some(tex) => modulate(tex, base),
            None => base,
        }
    }
}

struct Lit1Shader<'a> {
    light: &'a DirectionalLight,
}

impl Shade for Lit1Shader<'_> {
    fn shade(&self, tri: &TriRec, _frag: &Fragment) -> Rgba8 {
        apply_light(Rgba8::from_u32(tri.color), normal_of(tri), self.light)
    }
}

struct Lit1TexShader<'a> {
    textures: &'a HandleArena<Texture>,
    light: &'a DirectionalLight,
}

impl Shade for Lit1TexShader<'_> {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        let base = Rgba8::from_u32(tri.color);
        let base = match sample_texture(self.textures, tri, frag) {
            Some(tex) => modulate(tex, base),
            None => base,
        };
        apply_light(base, normal_of(tri), self.light)
    }
}

struct Lit1SpecTexShader<'a> {
    textures: &'a HandleArena<Texture>,
    light: &'a DirectionalLight,
}

impl Shade for Lit1SpecTexShader<'_> {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        let base = Rgba8::from_u32(tri.color);
        let base = match sample_texture(self.textures, tri, frag) {
            Some(tex) => modulate(tex, base),
            None => base,
        };
        apply_light_spec(base, normal_of(tri), self.light)
    }
}

struct LitVtxColorShader;

impl Shade for LitVtxColorShader {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        bary_color(tri, frag)
    }
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

struct TintShader<S: Shade> {
    inner: S,
    tint: Rgba8,
}

impl<S: Shade> Shade for TintShader<S> {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        modulate(self.inner.shade(tri, frag), self.tint)
    }
}

// ---------------------------------------------------------------------------
// DXBC pixel-shader programs
// ---------------------------------------------------------------------------

/// A compiled DXBC pixel-shader program, evaluated per fragment.
///
/// Implemented by the layer that owns the translated shader stream (the
/// `nexarch-graphics` `ps_exec` module wraps it with its constant-buffer
/// and texture-binding state); `gfx-shade` only needs the evaluation
/// contract.
pub trait DxbcPs: Send + Sync {
    /// Evaluate one fragment.
    ///
    /// * `u`/`v` — perspective-correct texture coordinates;
    /// * `color` — the interpolated vertex colour (f32, 0..1), the same
    ///   value the material variants shade with;
    /// * `tex` — the draw's bound texture handle (`TriRec.tex`,
    ///   [`NO_TEXTURE`]-style sentinel when untextured) that `sample`
    ///   instructions fetch through;
    /// * `textures` — the engine texture arena for `sample` fetches.
    ///
    /// Returns the shader's output register, or `None` when the fragment
    /// is discarded (the rasterizer then skips the pixel entirely).
    fn eval(
        &self,
        u: f32,
        v: f32,
        color: [f32; 4],
        tex: u64,
        textures: &HandleArena<Texture>,
    ) -> Option<[f32; 4]>;
}

/// [`Shade`] adapter running a [`DxbcPs`] program per fragment.
struct DxbcPsShade<'a> {
    program: &'a dyn DxbcPs,
    textures: &'a HandleArena<Texture>,
}

impl Shade for DxbcPsShade<'_> {
    fn shade(&self, tri: &TriRec, frag: &Fragment) -> Rgba8 {
        // Only reached by callers that ignore discard; the rasterizer
        // loop uses `shade_fragment`. Discard evaluates to opaque black
        // so the value stays defined.
        self.shade_fragment(tri, frag)
            .unwrap_or_else(|| Rgba8::from_f32(0.0, 0.0, 0.0, 1.0))
    }

    fn shade_fragment(&self, tri: &TriRec, frag: &Fragment) -> Option<Rgba8> {
        let color = bary_color(tri, frag).to_f32();
        self.program
            .eval(frag.u, frag.v, color, tri.tex, self.textures)
            .map(|rgba| Rgba8::from_f32(rgba[0], rgba[1], rgba[2], rgba[3]))
    }
}

fn dispatch(
    tri: &TriRec,
    res: &ShadeResources<'_>,
    target: &mut TileTarget,
    stats: &mut RasterStats,
) {
    fn tint_of(res: &ShadeResources<'_>) -> Option<Rgba8> {
        if res.cb_tint == [1.0, 1.0, 1.0, 1.0] {
            None
        } else {
            Some(Rgba8::from_f32(
                res.cb_tint[0],
                res.cb_tint[1],
                res.cb_tint[2],
                res.cb_tint[3],
            ))
        }
    }
    fn run<S: Shade>(
        shader: S,
        tri: &TriRec,
        target: &mut TileTarget,
        stats: &mut RasterStats,
        tint: Option<Rgba8>,
    ) {
        match tint {
            Some(tint) => {
                let _ = gfx_raster::rasterize_tri(
                    tri,
                    &TintShader { inner: shader, tint },
                    target,
                    stats,
                );
            }
            None => {
                let _ = gfx_raster::rasterize_tri(tri, &shader, target, stats);
            }
        }
    }
    let tint = tint_of(res);
    // The only dynamic branch in the whole shading path: one match per
    // triangle, after which the rasterizer is monomorphised.
    match Variant::from_u32(tri.mat & 0xFF) {
        Variant::Unlit => run(UnlitShader, tri, target, stats, tint),
        Variant::UnlitTex => {
            let shader = UnlitTexShader {
                textures: res.textures,
            };
            run(shader, tri, target, stats, tint);
        }
        Variant::Lit1 => {
            let shader = Lit1Shader {
                light: &res.lighting.light,
            };
            run(shader, tri, target, stats, tint);
        }
        Variant::Lit1Tex => {
            let shader = Lit1TexShader {
                textures: res.textures,
                light: &res.lighting.light,
            };
            run(shader, tri, target, stats, tint);
        }
        Variant::Lit1SpecTex => {
            let shader = Lit1SpecTexShader {
                textures: res.textures,
                light: &res.lighting.light,
            };
            run(shader, tri, target, stats, tint);
        }
        Variant::LitVtxColor => run(LitVtxColorShader, tri, target, stats, tint),
        Variant::Ui => run(UiShader, tri, target, stats, tint),
        Variant::DxbcPs => {
            // Bits 8..15 of the material key carry the program-table slot
            // (the instruction-count byte is unused on this path). The
            // executed program's output register is the fragment colour,
            // so no tint modulation applies; blending still resolves in
            // the rasterizer loop.
            let slot =
                usize::try_from((tri.mat >> 8) & 0xFF).unwrap_or(usize::MAX);
            if let Some(Some(program)) = res.ps_programs.get(slot) {
                let shader = DxbcPsShade {
                    program: &**program,
                    textures: res.textures,
                };
                run(shader, tri, target, stats, None);
            }
            // A missing slot means the registration path failed: skip the
            // triangle rather than paint an approximation.
        }
    }
}

/// Rasterize a bin of triangle references. Variant selection happens once per
/// triangle; pixels never see a dynamic dispatch.
pub fn rasterize_bin(
    refs: &[u32],
    tris: &[TriRec],
    res: &ShadeResources<'_>,
    target: &mut TileTarget,
    stats: &mut RasterStats,
) {
    for &r in refs {
        let Some(tri) = tris.get(r as usize) else {
            continue;
        };
        dispatch(tri, res, target, stats);
    }
}

/// Rasterize a single triangle through the variant-selected shader.
pub fn rasterize_tri(
    tri: &TriRec,
    res: &ShadeResources<'_>,
    target: &mut TileTarget,
    stats: &mut RasterStats,
) {
    dispatch(tri, res, target, stats);
}

// ---------------------------------------------------------------------------
// RGB565 ordered dithering
// ---------------------------------------------------------------------------

/// 4x4 Bayer threshold matrix (values 0..15).
const BAYER4: [[i32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

fn quantize5(v: i32) -> u16 {
    ((v.clamp(0, 255) * 31 + 127) / 255) as u16
}

fn quantize6(v: i32) -> u16 {
    ((v.clamp(0, 255) * 63 + 127) / 255) as u16
}

/// Convert an RGBA8 color to RGB565 with 4x4 ordered dithering.
///
/// The Bayer threshold is scaled to roughly half a quantization step in each
/// channel (8 units for the 5-bit channels, 4 for 6-bit green), which breaks up
/// banding in gradients without a per-pixel random source.
#[must_use]
pub fn dither_565(color: Rgba8, x: i32, y: i32) -> u16 {
    let m = BAYER4[y.rem_euclid(4) as usize][x.rem_euclid(4) as usize];
    let d = m - 8; // -8..=7
    let dr = d * 8 / 16; // ~half a 5-bit step
    let dg = d * 4 / 16; // ~half a 6-bit step
    let r = quantize5(i32::from(color.r) + dr);
    let g = quantize6(i32::from(color.g) + dg);
    let b = quantize5(i32::from(color.b) + dr);
    (r << 11) | (g << 5) | b
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use gfx_raster::{TileTarget, Vtx};

    #[test]
    fn variant_round_trip() {
        for v in [
            Variant::Unlit,
            Variant::UnlitTex,
            Variant::Lit1,
            Variant::Lit1Tex,
            Variant::Lit1SpecTex,
            Variant::LitVtxColor,
            Variant::Ui,
        ] {
            assert_eq!(Variant::from_u32(v.as_u32()), v);
        }
        assert_eq!(Variant::from_u32(0xFF), Variant::Unlit);
    }

    #[test]
    fn material_key_packs_variant_and_flags() {
        let key = MaterialKey::new(Variant::Lit1Tex, 0x12);
        assert_eq!(key.0, Variant::Lit1Tex.as_u32() | (0x12 << 8));
        assert_eq!(key.variant(), Variant::Lit1Tex);
        assert_eq!(key.0 & 0xFF, Variant::Lit1Tex.as_u32());
    }

    #[test]
    fn directional_light_default_is_normalized() {
        let l = DirectionalLight::default();
        let len = l.direction.length();
        assert!((len - 1.0).abs() < 1e-4, "len={len}");
        assert_eq!(l.color, Rgba8::WHITE);
        assert_eq!(l.ambient, Rgba8::rgb(0x20, 0x20, 0x20));
    }

    #[test]
    fn dither_extremes_are_exact() {
        assert_eq!(dither_565(Rgba8::BLACK, 0, 0), 0x0000);
        assert_eq!(dither_565(Rgba8::WHITE, 0, 0), 0xFFFF);
        assert_eq!(dither_565(Rgba8::RED, 0, 0), 0xF800);
        assert_eq!(dither_565(Rgba8::GREEN, 0, 0), 0x07E0);
        assert_eq!(dither_565(Rgba8::BLUE, 0, 0), 0x001F);
    }

    #[test]
    fn dither_varies_with_bayer_position() {
        let gray = Rgba8::rgb(128, 128, 128);
        let mut seen = std::collections::BTreeSet::new();
        for y in 0..4 {
            for x in 0..4 {
                seen.insert(dither_565(gray, x, y));
            }
        }
        assert!(seen.len() > 1, "ordered dither produced a single value");
    }

    // --- rasterizer integration (requires the gfx-raster implementation) ---

    fn tri(v: [Vtx; 3], mat: u32, tex: u64, color: Rgba8) -> TriRec {
        TriRec {
            v,
            tex,
            mat,
            color: color.to_u32(),
            normal: [0.0, 0.0, 1.0],
            depth_key: 0,
            pad: [0, 0, 0],
        }
    }

    fn full_tile_tri(mat: u32, tex: u64, color: Rgba8) -> TriRec {
        let red = color.to_u32();
        // Screen-space 16.8 vertices covering the lower-left half of a tile.
        let v0 = Vtx {
            x: 0,
            y: 0,
            z: 1.0,
            u: 0.0,
            v: 0.0,
            color: red,
        };
        let v1 = Vtx {
            x: 32 << 8,
            y: 0,
            z: 1.0,
            u: 1.0,
            v: 0.0,
            color: red,
        };
        let v2 = Vtx {
            x: 0,
            y: 32 << 8,
            z: 1.0,
            u: 0.0,
            v: 1.0,
            color: red,
        };
        tri([v0, v1, v2], mat, tex, color)
    }

    fn make_target(buf: &mut [u32], w: u32, h: u32) -> TileTarget {
        // SAFETY: `buf` outlives the target and holds `w * h` pixels with a
        // stride of `w`; the test owns both and never aliases them.
        unsafe { TileTarget::new(buf.as_mut_ptr(), w as usize, 0, 0, w, h) }
    }

    #[test]
    fn cb_tint_modulates_rasterized_color() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [0.5, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };
        let t = full_tile_tri(
            MaterialKey::new(Variant::Unlit, 0).0,
            NO_TEXTURE,
            Rgba8::WHITE,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);
        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert!((126..=129).contains(&px.r), "r={}", px.r);
        assert_eq!(px.g, 255);
    }

    struct MockPs {
        /// `None` makes every fragment discard.
        scale: Option<[f32; 4]>,
    }

    impl DxbcPs for MockPs {
        fn eval(
            &self,
            _u: f32,
            _v: f32,
            color: [f32; 4],
            _tex: u64,
            _textures: &HandleArena<Texture>,
        ) -> Option<[f32; 4]> {
            self.scale
                .map(|s| [color[0] * s[0], color[1] * s[1], color[2] * s[2], color[3]])
        }
    }

    fn ps_resources<'a>(
        arena: &'a HandleArena<Texture>,
        programs: &'a [Option<Arc<dyn DxbcPs>>],
    ) -> ShadeResources<'a> {
        ShadeResources {
            textures: arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: programs,
        }
    }

    #[test]
    fn dxbc_ps_program_output_replaces_material_shading() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let programs: Vec<Option<Arc<dyn DxbcPs>>> = vec![Some(Arc::new(MockPs {
            scale: Some([0.5, 0.25, 0.0, 1.0]),
        }))];
        let res = ps_resources(&arena, &programs);
        // Slot 0 in material-key bits 8..15; the triangle colour is white,
        // so the program output (0.5, 0.25, 0, 1) replaces it entirely.
        let t = full_tile_tri(
            MaterialKey::new(Variant::DxbcPs, 0).0,
            NO_TEXTURE,
            Rgba8::WHITE,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);
        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert!((126..=129).contains(&px.r), "r={}", px.r);
        assert!((62..=65).contains(&px.g), "g={}", px.g);
        assert_eq!(px.b, 0);
        assert_eq!(px.a, 255);
    }

    #[test]
    fn dxbc_ps_discard_skips_pixel_and_depth() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let programs: Vec<Option<Arc<dyn DxbcPs>>> =
            vec![Some(Arc::new(MockPs { scale: None }))];
        let res = ps_resources(&arena, &programs);
        let t = full_tile_tri(
            MaterialKey::new(Variant::DxbcPs, 0).0,
            NO_TEXTURE,
            Rgba8::RED,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);
        assert_eq!(
            buf[(2 * w + 2) as usize], 0,
            "discarded pixel was written"
        );
        assert_eq!(target.depth_at(2, 2), 0.0, "discarded depth was written");
    }

    #[test]
    fn dxbc_ps_missing_slot_skips_the_triangle() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let programs: Vec<Option<Arc<dyn DxbcPs>>> = Vec::new();
        let res = ps_resources(&arena, &programs);
        let t = full_tile_tri(
            MaterialKey::new(Variant::DxbcPs, 0).0,
            NO_TEXTURE,
            Rgba8::RED,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);
        assert_eq!(buf[(2 * w + 2) as usize], 0, "missing slot must skip");
    }

    #[test]
    fn unlit_dispatch_writes_color_and_depth() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        let t = full_tile_tri(
            MaterialKey::new(Variant::Unlit, 0).0,
            NO_TEXTURE,
            Rgba8::RED,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);

        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert_eq!(px, Rgba8::RED, "unlit pixel");
        assert!(target.depth_at(2, 2) > 0.0, "depth was not written");
    }

    #[test]
    fn texture_variant_modulates_base_color() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let mut arena = HandleArena::new();
        let tex = Texture::solid(4, 4, Rgba8::rgb(128, 128, 128));
        let handle = arena.insert(tex);
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        let t = full_tile_tri(
            MaterialKey::new(Variant::UnlitTex, 0).0,
            handle.to_raw(),
            Rgba8::WHITE,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);

        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert!((126..=129).contains(&px.r), "r={}", px.r);
        assert!((126..=129).contains(&px.g), "g={}", px.g);
        assert!((126..=129).contains(&px.b), "b={}", px.b);
        assert_eq!(px.a, 255);
    }

    #[test]
    fn texture_variant_with_no_texture_falls_back_to_unlit() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        let t = full_tile_tri(
            MaterialKey::new(Variant::UnlitTex, 0).0,
            NO_TEXTURE,
            Rgba8::BLUE,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);

        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert_eq!(px, Rgba8::BLUE);
    }

    #[test]
    fn vertex_color_variant_interpolates() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        let red = Rgba8::RED.to_u32();
        let green = Rgba8::GREEN.to_u32();
        let blue = Rgba8::BLUE.to_u32();
        let v0 = Vtx {
            x: 0,
            y: 0,
            z: 1.0,
            u: 0.0,
            v: 0.0,
            color: red,
        };
        let v1 = Vtx {
            x: 32 << 8,
            y: 0,
            z: 1.0,
            u: 1.0,
            v: 0.0,
            color: green,
        };
        let v2 = Vtx {
            x: 0,
            y: 32 << 8,
            z: 1.0,
            u: 0.0,
            v: 1.0,
            color: blue,
        };
        let t = tri(
            [v0, v1, v2],
            MaterialKey::new(Variant::LitVtxColor, 0).0,
            NO_TEXTURE,
            Rgba8::WHITE,
        );
        rasterize_tri(&t, &res, &mut target, &mut stats);

        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        // Near the red corner the interpolated color should stay reddish.
        assert!(px.r > px.g && px.r > px.b, "px={px:?}");
    }

    #[test]
    fn rasterize_bin_dispatches_each_triangle() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        let tris = [
            full_tile_tri(
                MaterialKey::new(Variant::Unlit, 0).0,
                NO_TEXTURE,
                Rgba8::RED,
            ),
            full_tile_tri(MaterialKey::new(Variant::Ui, 0).0, NO_TEXTURE, Rgba8::GREEN),
        ];
        rasterize_bin(&[0, 1], &tris, &res, &mut target, &mut stats);

        // The later (equal-depth, later-in-bin) triangle wins with >= depth.
        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert_eq!(px, Rgba8::GREEN);
    }

    #[test]
    fn lit_variant_darkens_back_facing_normal() {
        let (w, h) = (32u32, 32u32);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut target = make_target(&mut buf, w, h);
        let mut stats = RasterStats::default();
        let arena = HandleArena::new();
        let res = ShadeResources {
            textures: &arena,
            lighting: Lighting::default(),
            cb_tint: [1.0, 1.0, 1.0, 1.0],
            ps_programs: &[],
        };

        // Normal faces away from the light: only ambient remains.
        let mut t = full_tile_tri(
            MaterialKey::new(Variant::Lit1, 0).0,
            NO_TEXTURE,
            Rgba8::WHITE,
        );
        t.normal = [0.0, 0.0, -1.0];
        rasterize_tri(&t, &res, &mut target, &mut stats);

        let px = Rgba8::from_u32(buf[(2 * w + 2) as usize]);
        assert!(px.r < 80, "expected ambient-only, got {px:?}");
    }
}
