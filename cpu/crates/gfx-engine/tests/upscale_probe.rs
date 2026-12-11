use gfx_core::Surface;
use gfx_core::{Budget, Config, Rgba8, SurfaceFormat, ThreadPolicy, Tier};
use gfx_engine::Device;
struct S {
    w: u32,
    h: u32,
    buf: Vec<u32>,
}
impl S {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            buf: vec![0; (w * h) as usize],
        }
    }
}
impl Surface for S {
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn format(&self) -> SurfaceFormat {
        SurfaceFormat::Rgba8888
    }
    fn set_geometry(&mut self, w: u32, h: u32, _f: SurfaceFormat) -> gfx_core::Result<()> {
        self.w = w;
        self.h = h;
        self.buf.resize((w * h) as usize, 0);
        Ok(())
    }
    fn lock(&mut self) -> gfx_core::Result<gfx_core::SurfaceBuffer> {
        Ok(gfx_core::SurfaceBuffer::new(
            self.buf.as_mut_ptr().cast(),
            self.buf.len() * 4,
            self.w,
            self.h,
            self.w as usize * 4,
            SurfaceFormat::Rgba8888,
        ))
    }
    fn unlock_and_post(&mut self, _r: gfx_core::Rect) -> gfx_core::Result<()> {
        Ok(())
    }
}
#[test]
fn probe() {
    let mut c = Config::headless(480, 270);
    c.tier = Tier::Q2;
    c.threads = ThreadPolicy::Single;
    let mut d = Device::new(S::new(480, 270), c).unwrap();
    println!("internal {:?}", d.internal_size());
    let mut f = d.begin_frame().unwrap();
    f.clear(Rgba8::RED);
    let st = f.present().unwrap();
    println!("presented {} damage {}", st.presented, st.damage_px);
    let px = d.surface().buf.clone();
    println!(
        "p0 {:08x} p479 {:08x} plast {:08x}",
        px[0],
        px[100 * 480 + 479],
        px[479 + 269 * 480]
    );
    assert_eq!(px[0], Rgba8::RED.to_u32());
    assert_eq!(px[100 * 480 + 479], Rgba8::RED.to_u32());
    assert_eq!(px[479 + 269 * 480], Rgba8::RED.to_u32());
}
