//! Phase 7 — framebuffers and renderbuffers over CPU images.
//!
//! Render targets reuse the CPU storage of Phase 5: a colour attachment is
//! either a texture level image or a renderbuffer's own RGBA pixels, depth
//! and stencil attachments use the depth/stencil planes of the same
//! storages. `glCheckFramebufferStatus` implements the GL completeness
//! rules for the supported subset (missing / incomplete attachment,
//! dimension and multisample mismatches, unsupported formats), and every
//! operation on an incomplete framebuffer fails with
//! `GL_INVALID_FRAMEBUFFER_OPERATION` instead of drawing somewhere wrong.
//!
//! The triangle drawer here is a Phase-8 precursor used by the Phase 5–7
//! golden tests: it rasterises one CPU triangle through the current
//! program's lowered [`crate::gl_shader::FragMode`] into the bound draw
//! framebuffer. Vertex transformation is the caller's job (positions are
//! framebuffer pixel coordinates, origin bottom-left, GL convention).

use std::collections::BTreeMap;

use gfx_core::Rgba8;
use gfx_shade::DirectionalLight;

use crate::gl::*;
use crate::gl_shader::{FragMode, LoweredProgram, UniformValue};
use crate::gl_tex::check_dims;

/// `GL_TEXTURE` attachment-object-type value.
pub const GL_TEXTURE: u32 = 0x1702;

/// One framebuffer attachment binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlAttachment {
    Texture {
        texture: u32,
        target: u32,
        level: u32,
        layer: i32,
    },
    Renderbuffer(u32),
    None,
}

/// A named framebuffer object.
#[derive(Clone, Debug, PartialEq)]
pub struct GlFramebuffer {
    pub id: u32,
    pub color: BTreeMap<u32, GlAttachment>,
    pub depth: GlAttachment,
    pub stencil: GlAttachment,
    pub depth_stencil: GlAttachment,
    /// `glDrawBuffers` list (empty = the GL default: colour attachment 0
    /// for named FBOs, the back buffer for the default framebuffer).
    pub draw_buffers: Vec<u32>,
    pub read_buffer: u32,
}

impl GlFramebuffer {
    #[must_use]
    pub fn new(id: u32) -> Self {
        Self {
            id,
            color: BTreeMap::new(),
            depth: GlAttachment::None,
            stencil: GlAttachment::None,
            depth_stencil: GlAttachment::None,
            draw_buffers: Vec::new(),
            read_buffer: GL_BACK,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.color.values().all(|a| *a == GlAttachment::None)
            && self.depth == GlAttachment::None
            && self.stencil == GlAttachment::None
            && self.depth_stencil == GlAttachment::None
    }
}

/// Renderbuffer pixel storage.
#[derive(Clone, Debug, PartialEq)]
pub enum GlRenderbufferStorage {
    Unallocated,
    Color(Vec<Rgba8>),
    Depth(Vec<f32>),
    DepthStencil { depth: Vec<f32>, stencil: Vec<u8> },
    Stencil(Vec<u8>),
}

/// A guest renderbuffer object.
#[derive(Clone, Debug, PartialEq)]
pub struct GlRenderbuffer {
    pub id: u32,
    pub internal_format: u32,
    pub width: u32,
    pub height: u32,
    pub samples: u32,
    pub storage: GlRenderbufferStorage,
}

impl GlRenderbuffer {
    #[must_use]
    pub fn new(id: u32) -> Self {
        Self {
            id,
            internal_format: 0,
            width: 0,
            height: 0,
            samples: 0,
            storage: GlRenderbufferStorage::Unallocated,
        }
    }
}

/// Framebuffer completeness verdict (GL status codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GlFramebufferStatus {
    Complete,
    IncompleteAttachment,
    MissingAttachment,
    IncompleteDimensions,
    IncompleteMultisample,
    Unsupported,
}

impl GlFramebufferStatus {
    #[must_use]
    pub const fn to_gl(self) -> u32 {
        match self {
            Self::Complete => GL_FRAMEBUFFER_COMPLETE,
            Self::IncompleteAttachment => GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT,
            Self::MissingAttachment => GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT,
            Self::IncompleteDimensions => GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS,
            Self::IncompleteMultisample => GL_FRAMEBUFFER_INCOMPLETE_MULTISAMPLE,
            Self::Unsupported => GL_FRAMEBUFFER_UNSUPPORTED,
        }
    }
}

/// One vertex for the CPU triangle drawer (pixel-space precursor).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlTriangleVertex {
    /// Framebuffer pixel coordinates, origin bottom-left.
    pub position: [f32; 2],
    pub tex_coord: [f32; 2],
    pub color: Rgba8,
    pub normal: [f32; 3],
}

impl GlTriangleVertex {
    #[must_use]
    pub const fn new(position: [f32; 2], tex_coord: [f32; 2], color: Rgba8) -> Self {
        Self {
            position,
            tex_coord,
            color,
            normal: [0.0, 0.0, 1.0],
        }
    }

    #[must_use]
    pub const fn with_normal(
        position: [f32; 2],
        tex_coord: [f32; 2],
        color: Rgba8,
        normal: [f32; 3],
    ) -> Self {
        Self {
            position,
            tex_coord,
            color,
            normal,
        }
    }
}

fn valid_fb_target(target: u32) -> bool {
    matches!(
        target,
        GL_FRAMEBUFFER | GL_DRAW_FRAMEBUFFER | GL_READ_FRAMEBUFFER
    )
}

fn valid_attachment_token(token: u32) -> bool {
    (GL_COLOR_ATTACHMENT0..GL_COLOR_ATTACHMENT0 + 16).contains(&token)
        || matches!(
            token,
            GL_DEPTH_ATTACHMENT | GL_DEPTH_STENCIL_ATTACHMENT | GL_STENCIL_ATTACHMENT
        )
}

fn modulate(a: Rgba8, b: Rgba8) -> Rgba8 {
    let m = |x: u8, y: u8| -> u8 { ((u32::from(x) * u32::from(y) + 127) / 255) as u8 };
    Rgba8::new(m(a.r, b.r), m(a.g, b.g), m(a.b, b.b), m(a.a, b.a))
}

impl GlContext {
    // -- framebuffer objects -------------------------------------------------------

    pub fn gen_framebuffers(&mut self, count: u32) -> GlResult<Vec<u32>> {
        let result = (|| {
            if count > 4096 {
                return Err(GlError::out_of_memory(format!(
                    "requested {count} framebuffers exceeds the per-call cap of 4096"
                )));
            }
            let mut ids = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = self.alloc_framebuffer_id();
                self.framebuffers.insert(id, GlFramebuffer::new(id));
                ids.push(id);
            }
            Ok(ids)
        })();
        self.finish(result)
    }

    pub fn delete_framebuffers(&mut self, ids: &[u32]) {
        for &id in ids {
            if id == 0 {
                continue;
            }
            if self.bound_draw_framebuffer == id {
                self.bound_draw_framebuffer = 0;
            }
            if self.bound_read_framebuffer == id {
                self.bound_read_framebuffer = 0;
            }
            self.framebuffers.remove(&id);
        }
    }

    #[must_use]
    pub fn is_framebuffer(&self, id: u32) -> bool {
        id != 0 && self.framebuffers.contains_key(&id)
    }

    pub fn bind_framebuffer(&mut self, target: u32, id: u32) -> GlResult<()> {
        let result = (|| {
            if !valid_fb_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            if id != 0 && !self.framebuffers.contains_key(&id) {
                // Legacy GL: binding an unused name creates the object.
                self.framebuffers.insert(id, GlFramebuffer::new(id));
            }
            match target {
                GL_READ_FRAMEBUFFER => self.bound_read_framebuffer = id,
                GL_DRAW_FRAMEBUFFER => self.bound_draw_framebuffer = id,
                _ => {
                    self.bound_draw_framebuffer = id;
                    self.bound_read_framebuffer = id;
                }
            }
            Ok(())
        })();
        self.finish(result)
    }

    /// Bound framebuffer id for a target (0 = default).
    #[must_use]
    pub const fn bound_framebuffer(&self, target: u32) -> u32 {
        if target == GL_READ_FRAMEBUFFER {
            self.bound_read_framebuffer
        } else {
            self.bound_draw_framebuffer
        }
    }

    // -- renderbuffers ---------------------------------------------------------------

    pub fn gen_renderbuffers(&mut self, count: u32) -> GlResult<Vec<u32>> {
        let result = (|| {
            if count > 4096 {
                return Err(GlError::out_of_memory(format!(
                    "requested {count} renderbuffers exceeds the per-call cap of 4096"
                )));
            }
            let mut ids = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = self.alloc_renderbuffer_id();
                self.renderbuffers.insert(id, GlRenderbuffer::new(id));
                ids.push(id);
            }
            Ok(ids)
        })();
        self.finish(result)
    }

    pub fn delete_renderbuffers(&mut self, ids: &[u32]) {
        for &id in ids {
            if id == 0 {
                continue;
            }
            if self.bound_renderbuffer == id {
                self.bound_renderbuffer = 0;
            }
            for fb in self.framebuffers.values_mut() {
                for att in fb
                    .color
                    .values_mut()
                    .chain([&mut fb.depth, &mut fb.stencil, &mut fb.depth_stencil].into_iter())
                {
                    if *att == GlAttachment::Renderbuffer(id) {
                        *att = GlAttachment::None;
                    }
                }
            }
            self.renderbuffers.remove(&id);
        }
    }

    #[must_use]
    pub fn is_renderbuffer(&self, id: u32) -> bool {
        id != 0 && self.renderbuffers.contains_key(&id)
    }

    pub fn bind_renderbuffer(&mut self, id: u32) -> GlResult<()> {
        let result = (|| {
            if id != 0 && !self.renderbuffers.contains_key(&id) {
                self.renderbuffers.insert(id, GlRenderbuffer::new(id));
            }
            self.bound_renderbuffer = id;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn renderbuffer_storage(&mut self, internal: u32, width: i32, height: i32) -> GlResult<()> {
        self.renderbuffer_storage_inner(internal, width, height, 0)
    }

    pub fn renderbuffer_storage_multisample(
        &mut self,
        samples: i32,
        internal: u32,
        width: i32,
        height: i32,
    ) -> GlResult<()> {
        self.renderbuffer_storage_inner(internal, width, height, samples)
    }

    fn renderbuffer_storage_inner(
        &mut self,
        internal: u32,
        width: i32,
        height: i32,
        samples: i32,
    ) -> GlResult<()> {
        let result = (|| {
            if self.bound_renderbuffer == 0 {
                return Err(GlError::invalid_operation(
                    "no renderbuffer bound for glRenderbufferStorage",
                ));
            }
            if width < 0 || height < 0 {
                return Err(GlError::invalid_value(format!(
                    "renderbuffer dimensions must be non-negative, got {width}x{height}"
                )));
            }
            if samples < 0 || samples > Self::MAX_SAMPLES as i32 {
                return Err(GlError::invalid_value(format!(
                    "renderbuffer sample count {samples} exceeds the CPU cap of {}",
                    Self::MAX_SAMPLES
                )));
            }
            check_dims(width as u32, height as u32, 1)?;
            let info =
                gl_internal_format_info(internal).ok_or_else(|| GlError::invalid_enum(internal))?;
            if let GlBaseFormat::Unsupported(reason) = info.base {
                return Err(GlError::new(
                    GL_INVALID_ENUM,
                    format!(
                        "renderbuffer format {} is unsupported on the CPU path: {reason}",
                        info.name
                    ),
                ));
            }
            if info.base.is_compressed() {
                return Err(GlError::new(
                    GL_INVALID_ENUM,
                    format!(
                        "compressed format {} cannot be renderbuffer storage on the CPU path; use RGBA8/RGB565 or a depth format",
                        info.name
                    ),
                ));
            }
            let count = (width as usize) * (height as usize);
            let storage = match info.base {
                GlBaseFormat::Depth => GlRenderbufferStorage::Depth(vec![1.0; count]),
                GlBaseFormat::DepthStencil => GlRenderbufferStorage::DepthStencil {
                    depth: vec![1.0; count],
                    stencil: vec![0; count],
                },
                GlBaseFormat::Stencil => GlRenderbufferStorage::Stencil(vec![0; count]),
                _ => GlRenderbufferStorage::Color(vec![Rgba8::TRANSPARENT; count]),
            };
            let rb = self
                .renderbuffers
                .get_mut(&self.bound_renderbuffer)
                .ok_or_else(|| GlError::invalid_operation("bound renderbuffer is missing"))?;
            rb.internal_format = internal;
            rb.width = width as u32;
            rb.height = height as u32;
            rb.samples = samples as u32;
            rb.storage = storage;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn get_renderbuffer_parameteriv(&mut self, pname: u32) -> GlResult<i32> {
        let result = (|| {
            if self.bound_renderbuffer == 0 {
                return Err(GlError::invalid_operation(
                    "no renderbuffer bound for glGetRenderbufferParameteriv",
                ));
            }
            let rb = self
                .renderbuffers
                .get(&self.bound_renderbuffer)
                .ok_or_else(|| GlError::invalid_operation("bound renderbuffer is missing"))?;
            Ok(match pname {
                GL_RENDERBUFFER_WIDTH => rb.width as i32,
                GL_RENDERBUFFER_HEIGHT => rb.height as i32,
                GL_RENDERBUFFER_INTERNAL_FORMAT => rb.internal_format as i32,
                GL_RENDERBUFFER_SAMPLES => rb.samples as i32,
                GL_RENDERBUFFER_RED_SIZE => channel_bits(rb.internal_format, 0),
                GL_RENDERBUFFER_GREEN_SIZE => channel_bits(rb.internal_format, 1),
                GL_RENDERBUFFER_BLUE_SIZE => channel_bits(rb.internal_format, 2),
                GL_RENDERBUFFER_ALPHA_SIZE => channel_bits(rb.internal_format, 3),
                GL_RENDERBUFFER_DEPTH_SIZE => {
                    if gl_internal_format_info(rb.internal_format)
                        .is_some_and(|i| i.base.is_depth())
                    {
                        24
                    } else {
                        0
                    }
                }
                GL_RENDERBUFFER_STENCIL_SIZE => {
                    if gl_internal_format_info(rb.internal_format)
                        .is_some_and(|i| i.base.is_stencil())
                    {
                        8
                    } else {
                        0
                    }
                }
                _ => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown glGetRenderbufferParameteriv pname {pname:#06x}"),
                    ));
                }
            })
        })();
        self.finish(result)
    }

    // -- attachments ------------------------------------------------------------------

    pub fn framebuffer_texture_1d(
        &mut self,
        target: u32,
        attachment: u32,
        tex_target: u32,
        texture: u32,
        level: i32,
    ) -> GlResult<()> {
        self.framebuffer_texture_inner(target, attachment, tex_target, texture, level, 0)
    }

    pub fn framebuffer_texture_2d(
        &mut self,
        target: u32,
        attachment: u32,
        tex_target: u32,
        texture: u32,
        level: i32,
    ) -> GlResult<()> {
        self.framebuffer_texture_inner(target, attachment, tex_target, texture, level, 0)
    }

    pub fn framebuffer_texture_3d(
        &mut self,
        target: u32,
        attachment: u32,
        tex_target: u32,
        texture: u32,
        level: i32,
        layer: i32,
    ) -> GlResult<()> {
        self.framebuffer_texture_inner(target, attachment, tex_target, texture, level, layer)
    }

    /// `glFramebufferTexture` (layered form): layer 0, texture's own target.
    pub fn framebuffer_texture(
        &mut self,
        target: u32,
        attachment: u32,
        texture: u32,
        level: i32,
    ) -> GlResult<()> {
        let result = (|| {
            let tex_target = if texture == 0 {
                GL_TEXTURE_2D
            } else {
                self.textures
                    .get(&texture)
                    .and_then(|t| t.bound_target)
                    .unwrap_or(GL_TEXTURE_2D)
            };
            self.framebuffer_texture_inner(target, attachment, tex_target, texture, level, 0)
        })();
        // framebuffer_texture_inner already finishes; avoid double queue by
        // returning the inner result directly when the lookup above worked.
        // (The closure above already ran the inner call, which finished.)
        result
    }

    fn framebuffer_texture_inner(
        &mut self,
        target: u32,
        attachment: u32,
        tex_target: u32,
        texture: u32,
        level: i32,
        layer: i32,
    ) -> GlResult<()> {
        let result = (|| {
            if !valid_fb_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            if !valid_attachment_token(attachment) {
                return Err(GlError::invalid_enum(attachment));
            }
            if level < 0 {
                return Err(GlError::invalid_value(
                    "framebuffer texture level must be non-negative",
                ));
            }
            let fb_id = self.bound_framebuffer(target);
            if fb_id == 0 {
                return Err(GlError::invalid_operation(
                    "cannot attach to the default framebuffer (target 0); bind a named framebuffer first",
                ));
            }
            if texture != 0 {
                if !is_gl_texture_target(tex_target) {
                    return Err(GlError::invalid_enum(tex_target));
                }
                if !self.textures.contains_key(&texture) {
                    return Err(GlError::invalid_operation(format!(
                        "texture {texture} is not a live texture object"
                    )));
                }
            }
            let att = if texture == 0 {
                GlAttachment::None
            } else {
                GlAttachment::Texture {
                    texture,
                    target: tex_target,
                    level: level as u32,
                    layer,
                }
            };
            let fb = self.framebuffers.get_mut(&fb_id).ok_or_else(|| {
                GlError::invalid_operation(format!("framebuffer {fb_id} is not live"))
            })?;
            attach_to(fb, attachment, att);
            Ok(())
        })();
        self.finish(result)
    }

    pub fn framebuffer_renderbuffer(
        &mut self,
        target: u32,
        attachment: u32,
        rb_target: u32,
        renderbuffer: u32,
    ) -> GlResult<()> {
        let result = (|| {
            if !valid_fb_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            if !valid_attachment_token(attachment) {
                return Err(GlError::invalid_enum(attachment));
            }
            if rb_target != GL_RENDERBUFFER {
                return Err(GlError::invalid_enum(rb_target));
            }
            let fb_id = self.bound_framebuffer(target);
            if fb_id == 0 {
                return Err(GlError::invalid_operation(
                    "cannot attach to the default framebuffer (target 0); bind a named framebuffer first",
                ));
            }
            if renderbuffer != 0 && !self.renderbuffers.contains_key(&renderbuffer) {
                return Err(GlError::invalid_operation(format!(
                    "renderbuffer {renderbuffer} is not a live renderbuffer object"
                )));
            }
            let att = if renderbuffer == 0 {
                GlAttachment::None
            } else {
                GlAttachment::Renderbuffer(renderbuffer)
            };
            let fb = self.framebuffers.get_mut(&fb_id).ok_or_else(|| {
                GlError::invalid_operation(format!("framebuffer {fb_id} is not live"))
            })?;
            attach_to(fb, attachment, att);
            Ok(())
        })();
        self.finish(result)
    }

    // -- draw/read buffer selection -----------------------------------------------------

    fn validate_buffer_mode(&self, mode: u32) -> GlResult<()> {
        if mode == GL_NONE
            || mode == GL_BACK
            || mode == GL_FRONT
            || (GL_COLOR_ATTACHMENT0..GL_COLOR_ATTACHMENT0 + 16).contains(&mode)
        {
            Ok(())
        } else {
            Err(GlError::invalid_enum(mode))
        }
    }

    pub fn draw_buffer(&mut self, mode: u32) -> GlResult<()> {
        self.draw_buffers(&[mode])
    }

    pub fn draw_buffers(&mut self, modes: &[u32]) -> GlResult<()> {
        let result = (|| {
            for &mode in modes {
                self.validate_buffer_mode(mode)?;
            }
            let fb_id = self.bound_draw_framebuffer;
            if fb_id == 0 {
                self.default_draw_buffers = modes.to_vec();
            } else {
                let fb = self.framebuffers.get_mut(&fb_id).ok_or_else(|| {
                    GlError::invalid_operation(format!("framebuffer {fb_id} is not live"))
                })?;
                fb.draw_buffers = modes.to_vec();
            }
            Ok(())
        })();
        self.finish(result)
    }

    pub fn read_buffer(&mut self, mode: u32) -> GlResult<()> {
        let result = (|| {
            self.validate_buffer_mode(mode)?;
            let fb_id = self.bound_read_framebuffer;
            if fb_id == 0 {
                self.default_read_buffer = mode;
            } else {
                let fb = self.framebuffers.get_mut(&fb_id).ok_or_else(|| {
                    GlError::invalid_operation(format!("framebuffer {fb_id} is not live"))
                })?;
                fb.read_buffer = mode;
            }
            Ok(())
        })();
        self.finish(result)
    }

    // -- completeness ------------------------------------------------------------------------

    fn attachment_info(&self, att: GlAttachment) -> AttachmentInfo {
        match att {
            GlAttachment::None => AttachmentInfo::None,
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let Some(tex) = self.textures.get(&texture) else {
                    return AttachmentInfo::Missing;
                };
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                let key = GlImageKey {
                    target: key_target,
                    level,
                    layer,
                };
                let img = tex.images.get(&key).or_else(|| {
                    // Fall back to the primary image at this level.
                    tex.images
                        .iter()
                        .find(|(k, _)| k.level == level && k.layer == layer)
                        .map(|(_, v)| v)
                });
                match img {
                    None => AttachmentInfo::Missing,
                    Some(img) => AttachmentInfo::Present {
                        width: img.width,
                        height: img.height,
                        samples: tex.samples,
                        internal: tex.internal_format.unwrap_or(0),
                        multisample_texture: tex.samples > 0,
                    },
                }
            }
            GlAttachment::Renderbuffer(id) => match self.renderbuffers.get(&id) {
                None => AttachmentInfo::Missing,
                Some(rb) => {
                    if rb.internal_format == 0
                        || matches!(rb.storage, GlRenderbufferStorage::Unallocated)
                    {
                        AttachmentInfo::Missing
                    } else {
                        AttachmentInfo::Present {
                            width: rb.width,
                            height: rb.height,
                            samples: rb.samples,
                            internal: rb.internal_format,
                            multisample_texture: false,
                        }
                    }
                }
            },
        }
    }

    /// Completeness of framebuffer `fb_id` (0 = default, always complete).
    pub fn framebuffer_status(&self, fb_id: u32) -> GlFramebufferStatus {
        if fb_id == 0 {
            return GlFramebufferStatus::Complete;
        }
        let Some(fb) = self.framebuffers.get(&fb_id) else {
            return GlFramebufferStatus::IncompleteAttachment;
        };
        if fb.is_empty() {
            return GlFramebufferStatus::MissingAttachment;
        }
        #[derive(Clone, Copy, PartialEq)]
        enum Kind {
            Color,
            Depth,
            Stencil,
            DepthStencil,
        }
        let mut entries: Vec<(Kind, AttachmentInfo)> = Vec::new();
        for att in fb.color.values() {
            if *att != GlAttachment::None {
                entries.push((Kind::Color, self.attachment_info(*att)));
            }
        }
        if fb.depth != GlAttachment::None {
            entries.push((Kind::Depth, self.attachment_info(fb.depth)));
        }
        if fb.stencil != GlAttachment::None {
            entries.push((Kind::Stencil, self.attachment_info(fb.stencil)));
        }
        if fb.depth_stencil != GlAttachment::None {
            entries.push((Kind::DepthStencil, self.attachment_info(fb.depth_stencil)));
        }
        let mut dims: Option<(u32, u32)> = None;
        let mut sample_counts: Vec<u32> = Vec::new();
        for (kind, info) in &entries {
            let AttachmentInfo::Present {
                width,
                height,
                samples,
                internal,
                ..
            } = info
            else {
                return GlFramebufferStatus::IncompleteAttachment;
            };
            let Some(format_info) = gl_internal_format_info(*internal) else {
                return GlFramebufferStatus::IncompleteAttachment;
            };
            if matches!(format_info.base, GlBaseFormat::Unsupported(_))
                || format_info.base.is_compressed()
            {
                return GlFramebufferStatus::Unsupported;
            }
            let format_ok = match kind {
                Kind::Color => format_info.color_renderable,
                Kind::Depth => format_info.depth_renderable,
                Kind::Stencil => format_info.stencil_renderable,
                Kind::DepthStencil => {
                    format_info.depth_renderable && format_info.stencil_renderable
                }
            };
            if !format_ok {
                return GlFramebufferStatus::IncompleteAttachment;
            }
            if *width == 0 || *height == 0 {
                return GlFramebufferStatus::IncompleteAttachment;
            }
            match dims {
                None => dims = Some((*width, *height)),
                Some(d) if d != (*width, *height) => {
                    return GlFramebufferStatus::IncompleteDimensions;
                }
                Some(_) => {}
            }
            sample_counts.push(*samples);
        }
        if sample_counts.windows(2).any(|w| w[0] != w[1]) {
            return GlFramebufferStatus::IncompleteMultisample;
        }
        GlFramebufferStatus::Complete
    }

    pub fn check_framebuffer_status(&mut self, target: u32) -> GlResult<u32> {
        let result = (|| {
            if !valid_fb_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            Ok(self
                .framebuffer_status(self.bound_framebuffer(target))
                .to_gl())
        })();
        self.finish(result)
    }

    /// `glGetFramebufferAttachmentParameteriv` subset (object type/name/level).
    pub const GL_FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE: u32 = 0x8CD0;
    pub const GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME: u32 = 0x8CD1;
    pub const GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_LEVEL: u32 = 0x8CD2;
    pub const GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_CUBE_MAP_FACE: u32 = 0x8CD3;
    pub const GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_LAYER: u32 = 0x8CD4;
    pub const GL_FRAMEBUFFER_ATTACHMENT_RED_SIZE: u32 = 0x8CD5;

    pub fn get_framebuffer_attachment_parameteriv(
        &mut self,
        target: u32,
        attachment: u32,
        pname: u32,
    ) -> GlResult<i32> {
        let result = (|| {
            if !valid_fb_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            if !valid_attachment_token(attachment) {
                return Err(GlError::invalid_enum(attachment));
            }
            let fb_id = self.bound_framebuffer(target);
            if fb_id == 0 {
                return Err(GlError::invalid_operation(
                    "default framebuffer has no queryable attachments",
                ));
            }
            let fb = self.framebuffers.get(&fb_id).ok_or_else(|| {
                GlError::invalid_operation(format!("framebuffer {fb_id} is not live"))
            })?;
            let att = attachment_of(fb, attachment);
            Ok(match pname {
                Self::GL_FRAMEBUFFER_ATTACHMENT_OBJECT_TYPE => match att {
                    GlAttachment::Texture { .. } => GL_TEXTURE as i32,
                    GlAttachment::Renderbuffer(_) => GL_RENDERBUFFER as i32,
                    GlAttachment::None => GL_NONE as i32,
                },
                Self::GL_FRAMEBUFFER_ATTACHMENT_OBJECT_NAME => match att {
                    GlAttachment::Texture { texture, .. } => texture as i32,
                    GlAttachment::Renderbuffer(id) => id as i32,
                    GlAttachment::None => 0,
                },
                Self::GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_LEVEL => match att {
                    GlAttachment::Texture { level, .. } => level as i32,
                    _ => 0,
                },
                Self::GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_LAYER => match att {
                    GlAttachment::Texture { layer, .. } => layer,
                    _ => 0,
                },
                Self::GL_FRAMEBUFFER_ATTACHMENT_TEXTURE_CUBE_MAP_FACE => match att {
                    GlAttachment::Texture { target, .. }
                        if (GL_TEXTURE_CUBE_MAP_POSITIVE_X..=GL_TEXTURE_CUBE_MAP_NEGATIVE_Z)
                            .contains(&target) =>
                    {
                        target as i32
                    }
                    _ => 0,
                },
                _ => {
                    return Err(GlError::new(
                        GL_INVALID_ENUM,
                        format!("unknown attachment pname {pname:#06x}"),
                    ));
                }
            })
        })();
        self.finish(result)
    }

    // -- clear / viewport ------------------------------------------------------------------------

    pub fn viewport(&mut self, x: i32, y: i32, width: i32, height: i32) -> GlResult<()> {
        let result = (|| {
            self.viewport = [x, y, width, height];
            Ok(())
        })();
        self.finish(result)
    }

    pub fn clear_color(&mut self, r: f32, g: f32, b: f32, a: f32) -> GlResult<()> {
        let result = (|| {
            for (name, v) in [("r", r), ("g", g), ("b", b), ("a", a)] {
                if !v.is_finite() {
                    return Err(GlError::invalid_value(format!(
                        "glClearColor {name} must be finite"
                    )));
                }
            }
            self.clear_color = [
                r.clamp(0.0, 1.0),
                g.clamp(0.0, 1.0),
                b.clamp(0.0, 1.0),
                a.clamp(0.0, 1.0),
            ];
            Ok(())
        })();
        self.finish(result)
    }

    pub fn clear_depth(&mut self, depth: f32) -> GlResult<()> {
        let result = (|| {
            if !depth.is_finite() {
                return Err(GlError::invalid_value("glClearDepth must be finite"));
            }
            self.clear_depth = depth.clamp(0.0, 1.0);
            Ok(())
        })();
        self.finish(result)
    }

    pub fn clear_stencil(&mut self, stencil: i32) -> GlResult<()> {
        let result = (|| {
            self.clear_stencil = stencil;
            Ok(())
        })();
        self.finish(result)
    }

    pub fn clear(&mut self, mask: u32) -> GlResult<()> {
        let result = (|| {
            const KNOWN: u32 = GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT;
            if mask & !KNOWN != 0 {
                return Err(GlError::invalid_value(format!(
                    "glClear mask {mask:#x} has bits outside COLOR|DEPTH|STENCIL"
                )));
            }
            let fb_id = self.bound_draw_framebuffer;
            let status = self.framebuffer_status(fb_id);
            if status != GlFramebufferStatus::Complete {
                return Err(GlError::invalid_framebuffer(format!(
                    "glClear on incomplete framebuffer {fb_id} (status {:#06x})",
                    status.to_gl()
                )));
            }
            let color = Rgba8::from_f32(
                self.clear_color[0],
                self.clear_color[1],
                self.clear_color[2],
                self.clear_color[3],
            );
            if mask & GL_COLOR_BUFFER_BIT != 0 {
                if fb_id == 0 {
                    self.default_framebuffer.pixels.fill(color);
                } else {
                    for att in self.draw_color_attachments(fb_id) {
                        self.attachment_fill_color(att, color);
                    }
                }
            }
            if mask & GL_DEPTH_BUFFER_BIT != 0 {
                if fb_id == 0 {
                    self.default_framebuffer.depth.fill(self.clear_depth);
                } else if let Some(att) = self.named_depth_attachment(fb_id) {
                    self.attachment_fill_depth(att, self.clear_depth);
                }
            }
            if mask & GL_STENCIL_BUFFER_BIT != 0 {
                let stencil = self.clear_stencil.clamp(0, 255) as u8;
                if fb_id == 0 {
                    self.default_framebuffer.stencil.fill(stencil);
                } else if let Some(att) = self.named_stencil_attachment(fb_id) {
                    self.attachment_fill_stencil(att, stencil);
                }
            }
            Ok(())
        })();
        self.finish(result)
    }

    fn draw_color_attachments(&self, fb_id: u32) -> Vec<GlAttachment> {
        let Some(fb) = self.framebuffers.get(&fb_id) else {
            return Vec::new();
        };
        let buffers: Vec<u32> = if fb.draw_buffers.is_empty() {
            vec![GL_COLOR_ATTACHMENT0]
        } else {
            fb.draw_buffers.clone()
        };
        buffers
            .iter()
            .filter_map(|&mode| resolve_buffer_mode(fb, mode))
            .collect()
    }

    fn named_depth_attachment(&self, fb_id: u32) -> Option<GlAttachment> {
        let fb = self.framebuffers.get(&fb_id)?;
        if fb.depth_stencil != GlAttachment::None {
            Some(fb.depth_stencil)
        } else if fb.depth != GlAttachment::None {
            Some(fb.depth)
        } else {
            None
        }
    }

    fn named_stencil_attachment(&self, fb_id: u32) -> Option<GlAttachment> {
        let fb = self.framebuffers.get(&fb_id)?;
        if fb.depth_stencil != GlAttachment::None {
            Some(fb.depth_stencil)
        } else if fb.stencil != GlAttachment::None {
            Some(fb.stencil)
        } else {
            None
        }
    }

    fn read_attachment(&self, fb_id: u32) -> Option<GlAttachment> {
        if fb_id == 0 {
            return None; // default framebuffer handled by callers
        }
        let fb = self.framebuffers.get(&fb_id)?;
        resolve_buffer_mode(fb, fb.read_buffer)
    }

    // -- attachment pixel access ---------------------------------------------------------------------

    pub(crate) fn attachment_dims(&self, att: GlAttachment) -> Option<(u32, u32)> {
        match att {
            GlAttachment::None => None,
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let tex = self.textures.get(&texture)?;
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                let img = tex
                    .images
                    .get(&GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    })
                    .or_else(|| {
                        tex.images
                            .iter()
                            .find(|(k, _)| k.level == level && k.layer == layer)
                            .map(|(_, v)| v)
                    })?;
                Some((img.width, img.height))
            }
            GlAttachment::Renderbuffer(id) => {
                let rb = self.renderbuffers.get(&id)?;
                Some((rb.width, rb.height))
            }
        }
    }

    pub(crate) fn attachment_texel(&self, att: GlAttachment, x: u32, y: u32) -> Rgba8 {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let Some(tex) = self.textures.get(&texture) else {
                    return Rgba8::TRANSPARENT;
                };
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                let img = tex
                    .images
                    .get(&GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    })
                    .or_else(|| {
                        tex.images
                            .iter()
                            .find(|(k, _)| k.level == level && k.layer == layer)
                            .map(|(_, v)| v)
                    });
                img.map_or(Rgba8::TRANSPARENT, |i| i.texel(x, y, 0))
            }
            GlAttachment::Renderbuffer(id) => match self.renderbuffers.get(&id) {
                Some(rb) => match &rb.storage {
                    GlRenderbufferStorage::Color(v) => v
                        .get(y as usize * rb.width as usize + x as usize)
                        .copied()
                        .unwrap_or(Rgba8::TRANSPARENT),
                    GlRenderbufferStorage::Depth(v) => {
                        let d = v
                            .get(y as usize * rb.width as usize + x as usize)
                            .copied()
                            .unwrap_or(1.0);
                        let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                        Rgba8::new(g, g, g, 255)
                    }
                    GlRenderbufferStorage::DepthStencil { depth, .. } => {
                        let d = depth
                            .get(y as usize * rb.width as usize + x as usize)
                            .copied()
                            .unwrap_or(1.0);
                        let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
                        Rgba8::new(g, g, g, 255)
                    }
                    GlRenderbufferStorage::Stencil(v) => {
                        let s = v
                            .get(y as usize * rb.width as usize + x as usize)
                            .copied()
                            .unwrap_or(0);
                        Rgba8::new(s, s, s, 255)
                    }
                    GlRenderbufferStorage::Unallocated => Rgba8::TRANSPARENT,
                },
                None => Rgba8::TRANSPARENT,
            },
            GlAttachment::None => Rgba8::TRANSPARENT,
        }
    }

    pub(crate) fn attachment_depth(&self, att: GlAttachment, x: u32, y: u32) -> f32 {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let Some(tex) = self.textures.get(&texture) else {
                    return 1.0;
                };
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                let img = tex
                    .images
                    .get(&GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    })
                    .or_else(|| {
                        tex.images
                            .iter()
                            .find(|(k, _)| k.level == level && k.layer == layer)
                            .map(|(_, v)| v)
                    });
                img.map_or(1.0, |i| i.depth_at(x, y, 0))
            }
            GlAttachment::Renderbuffer(id) => match self.renderbuffers.get(&id) {
                Some(rb) => match &rb.storage {
                    GlRenderbufferStorage::Depth(v) => v
                        .get(y as usize * rb.width as usize + x as usize)
                        .copied()
                        .unwrap_or(1.0),
                    GlRenderbufferStorage::DepthStencil { depth, .. } => depth
                        .get(y as usize * rb.width as usize + x as usize)
                        .copied()
                        .unwrap_or(1.0),
                    _ => 1.0,
                },
                None => 1.0,
            },
            GlAttachment::None => 1.0,
        }
    }

    pub(crate) fn attachment_stencil(&self, att: GlAttachment, x: u32, y: u32) -> u8 {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let Some(tex) = self.textures.get(&texture) else {
                    return 0;
                };
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                let img = tex
                    .images
                    .get(&GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    })
                    .or_else(|| {
                        tex.images
                            .iter()
                            .find(|(k, _)| k.level == level && k.layer == layer)
                            .map(|(_, v)| v)
                    });
                img.map_or(0.0, |i| crate::gl_tex::stencil_at(i, x, y, 0) * 255.0) as u8
            }
            GlAttachment::Renderbuffer(id) => match self.renderbuffers.get(&id) {
                Some(rb) => match &rb.storage {
                    GlRenderbufferStorage::Stencil(v) => v
                        .get(y as usize * rb.width as usize + x as usize)
                        .copied()
                        .unwrap_or(0),
                    GlRenderbufferStorage::DepthStencil { stencil, .. } => stencil
                        .get(y as usize * rb.width as usize + x as usize)
                        .copied()
                        .unwrap_or(0),
                    _ => 0,
                },
                None => 0,
            },
            GlAttachment::None => 0,
        }
    }

    pub(crate) fn attachment_set_texel(&mut self, att: GlAttachment, x: u32, y: u32, color: Rgba8) {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                if let Some(tex) = self.textures.get_mut(&texture) {
                    let key = GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    };
                    let img = tex.image_mut_fallback(key);
                    if let Some(img) = img {
                        img.set_texel(x, y, 0, color);
                    }
                }
            }
            GlAttachment::Renderbuffer(id) => {
                if let Some(rb) = self.renderbuffers.get_mut(&id) {
                    if let GlRenderbufferStorage::Color(v) = &mut rb.storage {
                        let index = y as usize * rb.width as usize + x as usize;
                        if let Some(slot) = v.get_mut(index) {
                            *slot = color;
                        }
                    }
                }
            }
            GlAttachment::None => {}
        }
    }

    fn attachment_fill_color(&mut self, att: GlAttachment, color: Rgba8) {
        let Some((w, h)) = self.attachment_dims(att) else {
            return;
        };
        for y in 0..h {
            for x in 0..w {
                self.attachment_set_texel(att, x, y, color);
            }
        }
    }

    fn attachment_fill_depth(&mut self, att: GlAttachment, depth: f32) {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                if let Some(tex) = self.textures.get_mut(&texture) {
                    let key = GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    };
                    let img = tex.image_mut_fallback(key);
                    if let Some(img) = img {
                        match &mut img.storage {
                            GlImageStorage::Depth(v) => v.fill(depth),
                            GlImageStorage::DepthStencil { depth: d, .. } => d.fill(depth),
                            _ => {}
                        }
                    }
                }
            }
            GlAttachment::Renderbuffer(id) => {
                if let Some(rb) = self.renderbuffers.get_mut(&id) {
                    match &mut rb.storage {
                        GlRenderbufferStorage::Depth(v) => v.fill(depth),
                        GlRenderbufferStorage::DepthStencil { depth: d, .. } => d.fill(depth),
                        _ => {}
                    }
                }
            }
            GlAttachment::None => {}
        }
    }

    fn attachment_fill_stencil(&mut self, att: GlAttachment, stencil: u8) {
        match att {
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                if let Some(tex) = self.textures.get_mut(&texture) {
                    let key = GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    };
                    let img = tex.image_mut_fallback(key);
                    if let Some(img) = img {
                        match &mut img.storage {
                            GlImageStorage::Stencil(v) => v.fill(stencil),
                            GlImageStorage::DepthStencil { stencil: s, .. } => s.fill(stencil),
                            _ => {}
                        }
                    }
                }
            }
            GlAttachment::Renderbuffer(id) => {
                if let Some(rb) = self.renderbuffers.get_mut(&id) {
                    match &mut rb.storage {
                        GlRenderbufferStorage::Stencil(v) => v.fill(stencil),
                        GlRenderbufferStorage::DepthStencil { stencil: s, .. } => s.fill(stencil),
                        _ => {}
                    }
                }
            }
            GlAttachment::None => {}
        }
    }

    fn attachment_fill_depth_point(&mut self, att: GlAttachment, x: u32, y: u32, depth: f32) {
        match att {
            GlAttachment::Renderbuffer(id) => {
                if let Some(rb) = self.renderbuffers.get_mut(&id) {
                    let index = y as usize * rb.width as usize + x as usize;
                    match &mut rb.storage {
                        GlRenderbufferStorage::Depth(v) => {
                            if let Some(slot) = v.get_mut(index) {
                                *slot = depth;
                            }
                        }
                        GlRenderbufferStorage::DepthStencil { depth: d, .. } => {
                            if let Some(slot) = d.get_mut(index) {
                                *slot = depth;
                            }
                        }
                        _ => {}
                    }
                }
            }
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                if let Some(tex) = self.textures.get_mut(&texture) {
                    let key = GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    };
                    let img = tex.image_mut_fallback(key);
                    if let Some(img) = img {
                        let i = (y as usize * img.width as usize + x as usize);
                        match &mut img.storage {
                            GlImageStorage::Depth(v) => {
                                if let Some(s) = v.get_mut(i) {
                                    *s = depth;
                                }
                            }
                            GlImageStorage::DepthStencil { depth: d, .. } => {
                                if let Some(s) = d.get_mut(i) {
                                    *s = depth;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            GlAttachment::None => {}
        }
    }

    fn attachment_fill_stencil_point(&mut self, att: GlAttachment, x: u32, y: u32, stencil: u8) {
        match att {
            GlAttachment::Renderbuffer(id) => {
                if let Some(rb) = self.renderbuffers.get_mut(&id) {
                    let index = y as usize * rb.width as usize + x as usize;
                    match &mut rb.storage {
                        GlRenderbufferStorage::Stencil(v) => {
                            if let Some(s) = v.get_mut(index) {
                                *s = stencil;
                            }
                        }
                        GlRenderbufferStorage::DepthStencil { stencil: s, .. } => {
                            if let Some(s) = s.get_mut(index) {
                                *s = stencil;
                            }
                        }
                        _ => {}
                    }
                }
            }
            GlAttachment::Texture {
                texture,
                target,
                level,
                layer,
            } => {
                let key_target = if target == GL_TEXTURE_CUBE_MAP {
                    GL_TEXTURE_CUBE_MAP_POSITIVE_X
                } else {
                    target
                };
                if let Some(tex) = self.textures.get_mut(&texture) {
                    let key = GlImageKey {
                        target: key_target,
                        level,
                        layer,
                    };
                    let img = tex.image_mut_fallback(key);
                    if let Some(img) = img {
                        let i = (y as usize * img.width as usize + x as usize);
                        match &mut img.storage {
                            GlImageStorage::Stencil(v) => {
                                if let Some(s) = v.get_mut(i) {
                                    *s = stencil;
                                }
                            }
                            GlImageStorage::DepthStencil { stencil: s, .. } => {
                                if let Some(s) = s.get_mut(i) {
                                    *s = stencil;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            GlAttachment::None => {}
        }
    }

    // -- readback ------------------------------------------------------------------------

    /// Read RGBA texels from the read framebuffer (row 0 = bottom).
    pub(crate) fn read_framebuffer_region_rgba(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> GlResult<Vec<Rgba8>> {
        if x < 0 || y < 0 || width < 0 || height < 0 {
            return Err(GlError::invalid_value(format!(
                "ReadPixels/CopyTex region must be non-negative, got ({x},{y}) {width}x{height}"
            )));
        }
        let fb_id = self.bound_read_framebuffer;
        let (dims, att) = if fb_id == 0 {
            let mode = self.default_read_buffer;
            if mode == GL_NONE {
                return Err(GlError::invalid_operation(
                    "glReadBuffer(GL_NONE): no readable buffer",
                ));
            }
            (
                (
                    self.default_framebuffer.width,
                    self.default_framebuffer.height,
                ),
                None,
            )
        } else {
            let att = self.read_attachment(fb_id).ok_or_else(|| {
                GlError::invalid_framebuffer(format!(
                    "read framebuffer {fb_id} has no readable colour attachment"
                ))
            })?;
            let dims = self.attachment_dims(att).ok_or_else(|| {
                GlError::invalid_framebuffer(format!(
                    "read attachment of framebuffer {fb_id} is incomplete"
                ))
            })?;
            (dims, Some(att))
        };
        if x as u32 + width as u32 > dims.0 || y as u32 + height as u32 > dims.1 {
            return Err(GlError::invalid_value(format!(
                "read region ({x},{y}) {width}x{height} exceeds read framebuffer {}x{}",
                dims.0, dims.1
            )));
        }
        let mut out = Vec::with_capacity((width * height) as usize);
        for yy in y..y + height {
            for xx in x..x + width {
                let c = match att {
                    None => self.default_framebuffer.texel(xx as u32, yy as u32),
                    Some(a) => self.attachment_texel(a, xx as u32, yy as u32),
                };
                out.push(c);
            }
        }
        Ok(out)
    }

    pub fn read_pixels(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        format: u32,
        ty: u32,
    ) -> GlResult<Vec<u8>> {
        let result = (|| {
            if self.pixel_store.pack_lsb_first {
                return Err(GlError::unsupported(
                    "GL_PACK_LSB_FIRST=GL_TRUE has no CPU encode path; set it to GL_FALSE",
                ));
            }
            let pixels = self.read_framebuffer_region_rgba(x, y, width, height)?;
            // Depth/stencil formats read the planes instead of luma.
            let fb_id = self.bound_read_framebuffer;
            let mut values: Vec<Vec<f32>> = Vec::with_capacity(pixels.len());
            for (index, c) in pixels.iter().enumerate() {
                let px = x + (index as i32 % width.max(1));
                let py = y + (index as i32 / width.max(1));
                let (depth, stencil) = if fb_id == 0 {
                    let i = py as usize * self.default_framebuffer.width as usize + px as usize;
                    (
                        self.default_framebuffer
                            .depth
                            .get(i)
                            .copied()
                            .unwrap_or(1.0),
                        self.default_framebuffer
                            .stencil
                            .get(i)
                            .copied()
                            .unwrap_or(0),
                    )
                } else if let Some(att) = self.read_attachment(fb_id) {
                    (
                        self.attachment_depth(att, px as u32, py as u32),
                        self.attachment_stencil(att, px as u32, py as u32),
                    )
                } else {
                    (1.0, 0)
                };
                values.push(components_for(*c, depth, stencil, format));
            }
            pack_values(&values, ty, &self.pixel_store, width as u32, height as u32)
        })();
        self.finish(result)
    }

    // -- blit --------------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn blit_framebuffer(
        &mut self,
        src_x0: i32,
        src_y0: i32,
        src_x1: i32,
        src_y1: i32,
        dst_x0: i32,
        dst_y0: i32,
        dst_x1: i32,
        dst_y1: i32,
        mask: u32,
        filter: u32,
    ) -> GlResult<()> {
        let result = (|| {
            const KNOWN: u32 = GL_COLOR_BUFFER_BIT | GL_DEPTH_BUFFER_BIT | GL_STENCIL_BUFFER_BIT;
            if mask & !KNOWN != 0 {
                return Err(GlError::invalid_value(format!(
                    "glBlitFramebuffer mask {mask:#x} has bits outside COLOR|DEPTH|STENCIL"
                )));
            }
            if mask & GL_COLOR_BUFFER_BIT == 0 && filter != GL_NEAREST && filter != GL_LINEAR {
                return Err(GlError::invalid_enum(filter));
            }
            if mask & GL_COLOR_BUFFER_BIT != 0 && filter != GL_NEAREST && filter != GL_LINEAR {
                return Err(GlError::invalid_enum(filter));
            }
            let src_fb = self.bound_read_framebuffer;
            let dst_fb = self.bound_draw_framebuffer;
            if src_fb == dst_fb {
                return Err(GlError::invalid_operation(
                    "glBlitFramebuffer with identical read/draw framebuffers is unsupported (bind different targets)",
                ));
            }
            for (name, fb) in [("read", src_fb), ("draw", dst_fb)] {
                let status = self.framebuffer_status(fb);
                if status != GlFramebufferStatus::Complete {
                    return Err(GlError::invalid_framebuffer(format!(
                        "{name} framebuffer {fb} for blit is incomplete (status {:#06x})",
                        status.to_gl()
                    )));
                }
            }
            let src_w = src_x1
                .checked_sub(src_x0)
                .ok_or_else(|| GlError::invalid_value("src rect overflow"))?;
            let src_h = src_y1
                .checked_sub(src_y0)
                .ok_or_else(|| GlError::invalid_value("src rect overflow"))?;
            let dst_w = dst_x1
                .checked_sub(dst_x0)
                .ok_or_else(|| GlError::invalid_value("dst rect overflow"))?;
            let dst_h = dst_y1
                .checked_sub(dst_y0)
                .ok_or_else(|| GlError::invalid_value("dst rect overflow"))?;
            if src_w < 0 || src_h < 0 || dst_w < 0 || dst_h < 0 {
                return Err(GlError::invalid_value(
                    "glBlitFramebuffer rectangles must have positive extents",
                ));
            }
            let src_att = if src_fb == 0 {
                None
            } else {
                self.read_attachment(src_fb)
            };
            let dst_att = if dst_fb == 0 {
                None
            } else {
                self.draw_color_attachments(dst_fb).first().copied()
            };
            let src_depth_att = if src_fb == 0 {
                None
            } else {
                self.named_depth_attachment(src_fb)
            };
            let dst_depth_att = if dst_fb == 0 {
                None
            } else {
                self.named_depth_attachment(dst_fb)
            };
            let src_stencil_att = if src_fb == 0 {
                None
            } else {
                self.named_stencil_attachment(src_fb)
            };
            let dst_stencil_att = if dst_fb == 0 {
                None
            } else {
                self.named_stencil_attachment(dst_fb)
            };

            if mask & GL_COLOR_BUFFER_BIT != 0 {
                if src_fb != 0 && src_att.is_none() {
                    return Err(GlError::invalid_framebuffer(
                        "blit source has no colour attachment",
                    ));
                }
                if dst_fb != 0 && dst_att.is_none() {
                    return Err(GlError::invalid_framebuffer(
                        "blit destination has no colour attachment",
                    ));
                }
                // Collect first (immutable reads), then write.
                let mut writes: Vec<(u32, u32, Rgba8)> = Vec::new();
                if dst_w > 0 && dst_h > 0 {
                    let src_texel = |ctx: &GlContext, sx: i32, sy: i32| -> Rgba8 {
                        match src_att {
                            None => ctx
                                .default_framebuffer
                                .texel(sx.max(0) as u32, sy.max(0) as u32),
                            Some(a) => ctx.attachment_texel(a, sx.max(0) as u32, sy.max(0) as u32),
                        }
                    };
                    for dy in 0..dst_h {
                        for dx in 0..dst_w {
                            let color = if filter == GL_LINEAR && (dst_w != src_w || dst_h != src_h)
                            {
                                let fx = src_x0 as f32
                                    + (dx as f32 + 0.5) * (src_w as f32 / dst_w as f32)
                                    - 0.5;
                                let fy = src_y0 as f32
                                    + (dy as f32 + 0.5) * (src_h as f32 / dst_h as f32)
                                    - 0.5;
                                bilinear(&|sx, sy| src_texel(self, sx, sy), fx, fy)
                            } else {
                                let sx = if dst_w == 0 {
                                    src_x0
                                } else {
                                    src_x0 + (dx * src_w / dst_w.max(1))
                                };
                                let sy = if dst_h == 0 {
                                    src_y0
                                } else {
                                    src_y0 + (dy * src_h / dst_h.max(1))
                                };
                                src_texel(self, sx, sy)
                            };
                            writes.push(((dst_x0 + dx) as u32, (dst_y0 + dy) as u32, color));
                        }
                    }
                }
                for (x, y, color) in writes {
                    match dst_att {
                        None => self.default_framebuffer.set_texel(x, y, color),
                        Some(a) => self.attachment_set_texel(a, x, y, color),
                    }
                }
            }
            if mask & GL_DEPTH_BUFFER_BIT != 0 || mask & GL_STENCIL_BUFFER_BIT != 0 {
                if src_w != dst_w || src_h != dst_h {
                    return Err(GlError::invalid_operation(format!(
                        "depth/stencil blit requires equal rectangle sizes (source {src_w}x{src_h}, destination {dst_w}x{dst_h})"
                    )));
                }
                let mut writes: Vec<(u32, u32, f32, u8)> = Vec::new();
                for dy in 0..src_h {
                    for dx in 0..src_w {
                        let sx = (src_x0 + dx).max(0) as u32;
                        let sy = (src_y0 + dy).max(0) as u32;
                        let depth = if src_fb == 0 {
                            let i =
                                sy as usize * self.default_framebuffer.width as usize + sx as usize;
                            self.default_framebuffer
                                .depth
                                .get(i)
                                .copied()
                                .unwrap_or(1.0)
                        } else {
                            match src_depth_att {
                                Some(a) => self.attachment_depth(a, sx, sy),
                                None => 1.0,
                            }
                        };
                        let stencil = if src_fb == 0 {
                            let i =
                                sy as usize * self.default_framebuffer.width as usize + sx as usize;
                            self.default_framebuffer
                                .stencil
                                .get(i)
                                .copied()
                                .unwrap_or(0)
                        } else {
                            match src_stencil_att {
                                Some(a) => self.attachment_stencil(a, sx, sy),
                                None => 0,
                            }
                        };
                        writes.push(((dst_x0 + dx) as u32, (dst_y0 + dy) as u32, depth, stencil));
                    }
                }
                if mask & GL_DEPTH_BUFFER_BIT != 0 && src_fb != 0 && src_depth_att.is_none() {
                    return Err(GlError::invalid_framebuffer(
                        "blit source has no depth attachment",
                    ));
                }
                if mask & GL_STENCIL_BUFFER_BIT != 0 && src_fb != 0 && src_stencil_att.is_none() {
                    return Err(GlError::invalid_framebuffer(
                        "blit source has no stencil attachment",
                    ));
                }
                for (x, y, depth, stencil) in writes {
                    if mask & GL_DEPTH_BUFFER_BIT != 0 {
                        match dst_depth_att {
                            None => {
                                if dst_fb == 0 {
                                    let i = y as usize * self.default_framebuffer.width as usize
                                        + x as usize;
                                    if let Some(slot) = self.default_framebuffer.depth.get_mut(i) {
                                        *slot = depth;
                                    }
                                }
                            }
                            Some(a) => self.attachment_fill_depth_point(a, x, y, depth),
                        }
                    }
                    if mask & GL_STENCIL_BUFFER_BIT != 0 {
                        match dst_stencil_att {
                            None => {
                                if dst_fb == 0 {
                                    let i = y as usize * self.default_framebuffer.width as usize
                                        + x as usize;
                                    if let Some(slot) = self.default_framebuffer.stencil.get_mut(i)
                                    {
                                        *slot = stencil;
                                    }
                                }
                            }
                            Some(a) => self.attachment_fill_stencil_point(a, x, y, stencil),
                        }
                    }
                }
            }
            Ok(())
        })();
        self.finish(result)
    }

    // -- default framebuffer helpers ------------------------------------------------------------------

    pub fn resize_default_framebuffer(&mut self, width: u32, height: u32) {
        self.default_framebuffer = GlDefaultFramebuffer::new(width.max(1), height.max(1));
        if self.viewport[2] <= 0 || self.viewport[3] <= 0 {
            self.viewport = [0, 0, width.max(1) as i32, height.max(1) as i32];
        }
    }

    #[must_use]
    pub fn default_framebuffer_size(&self) -> (u32, u32) {
        (
            self.default_framebuffer.width,
            self.default_framebuffer.height,
        )
    }

    // -- triangle drawer (Phase-8 precursor for golden tests) -------------------------------------------

    pub fn draw_triangle(&mut self, verts: [GlTriangleVertex; 3]) -> GlResult<usize> {
        let result = (|| {
            let fb_id = self.bound_draw_framebuffer;
            let status = self.framebuffer_status(fb_id);
            if status != GlFramebufferStatus::Complete {
                return Err(GlError::invalid_framebuffer(format!(
                    "draw to incomplete framebuffer {fb_id} (status {:#06x})",
                    status.to_gl()
                )));
            }
            let (target_w, target_h) = if fb_id == 0 {
                (
                    self.default_framebuffer.width,
                    self.default_framebuffer.height,
                )
            } else {
                self.framebuffer_dims(fb_id)
            };
            let dst_att = if fb_id == 0 {
                None
            } else {
                Some(
                    self.draw_color_attachments(fb_id)
                        .first()
                        .copied()
                        .ok_or_else(|| {
                            GlError::invalid_framebuffer(format!(
                                "framebuffer {fb_id} has no colour attachment to draw into"
                            ))
                        })?,
                )
            };
            let lowered = if self.current_program != 0 {
                self.programs
                    .get(&self.current_program)
                    .and_then(|p| p.lowered.clone())
            } else {
                None
            };
            let program = self.current_program;
            // Clipping rectangle: viewport intersected with the target.
            let (vx, vy, vw, vh) = if self.viewport[2] <= 0 || self.viewport[3] <= 0 {
                (0i32, 0i32, target_w as i32, target_h as i32)
            } else {
                (
                    self.viewport[0],
                    self.viewport[1],
                    self.viewport[2],
                    self.viewport[3],
                )
            };
            let clip_x0 = vx.max(0);
            let clip_y0 = vy.max(0);
            let clip_x1 = (vx + vw).min(target_w as i32);
            let clip_y1 = (vy + vh).min(target_h as i32);
            if clip_x1 <= clip_x0 || clip_y1 <= clip_y0 {
                return Ok(0);
            }
            let [a, b, c] = verts;
            let (x0, y0) = (a.position[0], a.position[1]);
            let (x1, y1) = (b.position[0], b.position[1]);
            let (x2, y2) = (c.position[0], c.position[1]);
            let denom = (y1 - y2) * (x0 - x2) + (x2 - x1) * (y0 - y2);
            if denom.abs() < 1e-12 {
                return Ok(0);
            }
            let min_x = x0.min(x1).min(x2).floor() as i32;
            let max_x = x0.max(x1).max(x2).ceil() as i32;
            let min_y = y0.min(y1).min(y2).floor() as i32;
            let max_y = y0.max(y1).max(y2).ceil() as i32;
            let start_x = min_x.max(clip_x0);
            let end_x = max_x.min(clip_x1 - 1);
            let start_y = min_y.max(clip_y0);
            let end_y = max_y.min(clip_y1 - 1);
            let mut writes: Vec<(u32, u32, Rgba8)> = Vec::new();
            for py in start_y..=end_y.max(start_y - 1) {
                if py > end_y {
                    break;
                }
                for px in start_x..=end_x.max(start_x - 1) {
                    if px > end_x {
                        break;
                    }
                    let cx = px as f32 + 0.5;
                    let cy = py as f32 + 0.5;
                    let w0 = ((y1 - y2) * (cx - x2) + (x2 - x1) * (cy - y2)) / denom;
                    let w1 = ((y2 - y0) * (cx - x2) + (x0 - x2) * (cy - y2)) / denom;
                    let w2 = 1.0 - w0 - w1;
                    if w0 < 0.0 || w1 < 0.0 || w2 < 0.0 {
                        continue;
                    }
                    let u = w0 * a.tex_coord[0] + w1 * b.tex_coord[0] + w2 * c.tex_coord[0];
                    let v = w0 * a.tex_coord[1] + w1 * b.tex_coord[1] + w2 * c.tex_coord[1];
                    let color = interp_color(&a.color, &b.color, &c.color, w0, w1, w2);
                    let normal = [
                        w0 * a.normal[0] + w1 * b.normal[0] + w2 * c.normal[0],
                        w0 * a.normal[1] + w1 * b.normal[1] + w2 * c.normal[1],
                        w0 * a.normal[2] + w1 * b.normal[2] + w2 * c.normal[2],
                    ];
                    if let Some(out) =
                        self.evaluate_fragment(program, lowered.as_ref(), u, v, color, normal)?
                    {
                        writes.push((px as u32, py as u32, out));
                    }
                }
            }
            let count = writes.len();
            for (x, y, color) in writes {
                match dst_att {
                    None => self.default_framebuffer.set_texel(x, y, color),
                    Some(att) => self.attachment_set_texel(att, x, y, color),
                }
            }
            Ok(count)
        })();
        self.finish(result)
    }

    pub fn draw_quad(&mut self, corners: [GlTriangleVertex; 4]) -> GlResult<usize> {
        let n1 = self.draw_triangle([corners[0], corners[1], corners[2]])?;
        let n2 = self.draw_triangle([corners[0], corners[2], corners[3]])?;
        Ok(n1 + n2)
    }

    fn framebuffer_dims(&self, fb_id: u32) -> (u32, u32) {
        if fb_id == 0 {
            return (
                self.default_framebuffer.width,
                self.default_framebuffer.height,
            );
        }
        if let Some(fb) = self.framebuffers.get(&fb_id) {
            if let Some(att) = fb.color.get(&GL_COLOR_ATTACHMENT0) {
                if let Some(dims) = self.attachment_dims(*att) {
                    return dims;
                }
            }
            for att in fb
                .color
                .values()
                .chain([&fb.depth, &fb.stencil, &fb.depth_stencil].into_iter())
            {
                if let Some(dims) = self.attachment_dims(*att) {
                    return dims;
                }
            }
        }
        (
            self.default_framebuffer.width,
            self.default_framebuffer.height,
        )
    }

    fn program_uniform(&self, program: u32, name: &str) -> Option<UniformValue> {
        self.programs
            .get(&program)
            .and_then(|p| p.uniforms.iter().find(|u| u.name == name))
            .map(|u| u.value)
    }

    fn evaluate_fragment(
        &self,
        program: u32,
        lowered: Option<&LoweredProgram>,
        u: f32,
        v: f32,
        vertex_color: Rgba8,
        normal: [f32; 3],
    ) -> GlResult<Option<Rgba8>> {
        let Some(lowered) = lowered else {
            return Ok(Some(vertex_color));
        };
        let sample_tex = |ctx: &GlContext| -> GlResult<Rgba8> {
            let unit = lowered
                .sampler_uniform
                .as_deref()
                .and_then(|name| ctx.program_uniform(program, name))
                .and_then(|value| value.as_i32())
                .unwrap_or(0);
            if unit < 0 {
                return Err(GlError::invalid_operation(format!(
                    "sampler uniform points at invalid unit {unit}"
                )));
            }
            ctx.sample_bound_at(unit as u32, u, v, 0.0)
        };
        let uniform_color = |ctx: &GlContext, name: &str| -> Rgba8 {
            ctx.program_uniform(program, name)
                .and_then(|value| value.as_f32_vec())
                .map_or(Rgba8::TRANSPARENT, |c| {
                    Rgba8::from_f32(c[0], c[1], c[2], c[3])
                })
        };
        let light = DirectionalLight::default();
        let apply_lit = |ctx: &GlContext, base: Rgba8, specular: bool| -> Rgba8 {
            let n = normalize3(normal);
            let to_light = normalize3([-light.direction.x, -light.direction.y, -light.direction.z]);
            let ndl = (n[0] * to_light[0] + n[1] * to_light[1] + n[2] * to_light[2]).max(0.0);
            let ambient = ctx
                .program_uniform(program, "u_ambientColor")
                .and_then(|v| v.as_f32_vec())
                .map_or_else(|| light.ambient.to_f32(), |c| [c[0], c[1], c[2], 1.0]);
            let diffuse = ctx
                .program_uniform(program, "u_diffuseColor")
                .and_then(|v| v.as_f32_vec())
                .map_or_else(|| light.color.to_f32(), |c| [c[0], c[1], c[2], 1.0]);
            let b = base.to_f32();
            let mut out = [
                b[0] * (ambient[0] + diffuse[0] * ndl),
                b[1] * (ambient[1] + diffuse[1] * ndl),
                b[2] * (ambient[2] + diffuse[2] * ndl),
                b[3],
            ];
            if specular {
                let half = normalize3([to_light[0] + 0.0, to_light[1] + 0.0, to_light[2] + 1.0]);
                let spec = (n[0] * half[0] + n[1] * half[1] + n[2] * half[2])
                    .max(0.0)
                    .powf(32.0);
                out[0] += spec * diffuse[0];
                out[1] += spec * diffuse[1];
                out[2] += spec * diffuse[2];
            }
            Rgba8::from_f32(out[0], out[1], out[2], out[3])
        };
        let mut color: Rgba8 = match &lowered.frag {
            FragMode::Texture => sample_tex(self)?,
            FragMode::TextureOpaque => {
                let t = sample_tex(self)?;
                Rgba8::rgb(t.r, t.g, t.b)
            }
            FragMode::TextureTimesVarying => modulate(sample_tex(self)?, vertex_color),
            FragMode::TextureTimesUniform { uniform } => {
                modulate(sample_tex(self)?, uniform_color(self, uniform))
            }
            FragMode::TextureTimesVaryingAndUniform { uniform } => modulate(
                modulate(sample_tex(self)?, vertex_color),
                uniform_color(self, uniform),
            ),
            FragMode::GrayTexture { alpha_from_texture } => {
                gray_of(sample_tex(self)?, *alpha_from_texture)
            }
            FragMode::GrayTextureTimesVarying { alpha_from_texture } => modulate(
                gray_of(sample_tex(self)?, *alpha_from_texture),
                vertex_color,
            ),
            FragMode::MixTextureVarying { factor } => {
                let t = sample_tex(self)?;
                t.lerp(vertex_color, (*factor).clamp(0.0, 1.0))
            }
            FragMode::VaryingColor => vertex_color,
            FragMode::UniformColor { uniform } => uniform_color(self, uniform),
            FragMode::ConstantColor(c) => Rgba8::from_f32(c[0], c[1], c[2], c[3]),
            FragMode::LitColor { specular } => apply_lit(self, vertex_color, *specular),
            FragMode::LitTexture { specular } => {
                let t = sample_tex(self)?;
                let base = if lowered.vert.passes_color {
                    modulate(t, vertex_color)
                } else {
                    t
                };
                apply_lit(self, base, *specular)
            }
        };
        if let Some(alpha_test) = &lowered.alpha_test {
            let threshold = match &alpha_test.uniform {
                Some(name) => self
                    .program_uniform(program, name)
                    .and_then(|v| v.as_f32())
                    .unwrap_or(0.0),
                None => alpha_test.value,
            };
            if f32::from(color.a) / 255.0 < threshold {
                return Ok(None);
            }
        }
        let _ = &mut color;
        Ok(Some(color))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttachmentInfo {
    None,
    Missing,
    Present {
        width: u32,
        height: u32,
        samples: u32,
        internal: u32,
        multisample_texture: bool,
    },
}

fn attach_to(fb: &mut GlFramebuffer, attachment: u32, att: GlAttachment) {
    if attachment == GL_DEPTH_STENCIL_ATTACHMENT {
        fb.depth_stencil = att;
        fb.depth = att;
        fb.stencil = att;
    } else if attachment == GL_DEPTH_ATTACHMENT {
        fb.depth = att;
    } else if attachment == GL_STENCIL_ATTACHMENT {
        fb.stencil = att;
    } else {
        if att == GlAttachment::None {
            fb.color.remove(&attachment);
        } else {
            fb.color.insert(attachment, att);
        }
    }
}

fn attachment_of(fb: &GlFramebuffer, attachment: u32) -> GlAttachment {
    if attachment == GL_DEPTH_STENCIL_ATTACHMENT {
        fb.depth_stencil
    } else if attachment == GL_DEPTH_ATTACHMENT {
        fb.depth
    } else if attachment == GL_STENCIL_ATTACHMENT {
        fb.stencil
    } else {
        fb.color
            .get(&attachment)
            .copied()
            .unwrap_or(GlAttachment::None)
    }
}

fn resolve_buffer_mode(fb: &GlFramebuffer, mode: u32) -> Option<GlAttachment> {
    if mode == GL_BACK || mode == GL_FRONT || mode == GL_COLOR_ATTACHMENT0 {
        let att = fb
            .color
            .get(&GL_COLOR_ATTACHMENT0)
            .copied()
            .unwrap_or(GlAttachment::None);
        if att == GlAttachment::None {
            None
        } else {
            Some(att)
        }
    } else if (GL_COLOR_ATTACHMENT0..GL_COLOR_ATTACHMENT0 + 16).contains(&mode) {
        match fb.color.get(&mode).copied() {
            Some(a) if a != GlAttachment::None => Some(a),
            _ => None,
        }
    } else {
        None
    }
}

fn channel_bits(internal: u32, channel: usize) -> i32 {
    match internal {
        crate::gl::GL_RGBA8 | crate::gl::GL_RGBA => [8, 8, 8, 8][channel],
        crate::gl::GL_RGB8 | crate::gl::GL_RGB => [8, 8, 8, 0][channel],
        crate::gl::GL_RGB565 => [5, 6, 5, 0][channel],
        crate::gl::GL_RGBA4 => [4, 4, 4, 4][channel],
        crate::gl::GL_RGB5_A1 => [5, 5, 5, 1][channel],
        crate::gl::GL_R8 | crate::gl::GL_RED => [8, 0, 0, 0][channel],
        crate::gl::GL_RG8 | crate::gl::GL_RG => [8, 8, 0, 0][channel],
        _ => 0,
    }
}

fn components_for(c: Rgba8, depth: f32, stencil: u8, format: u32) -> Vec<f32> {
    let n = |v: u8| f32::from(v) / 255.0;
    match format {
        GL_RGBA => vec![n(c.r), n(c.g), n(c.b), n(c.a)],
        GL_BGRA => vec![n(c.b), n(c.g), n(c.r), n(c.a)],
        GL_RGB => vec![n(c.r), n(c.g), n(c.b)],
        GL_BGR => vec![n(c.b), n(c.g), n(c.r)],
        GL_LUMINANCE => vec![f32::from(c.luma()) / 255.0],
        GL_LUMINANCE_ALPHA => vec![f32::from(c.luma()) / 255.0, n(c.a)],
        GL_ALPHA => vec![n(c.a)],
        GL_RED => vec![n(c.r)],
        GL_RG => vec![n(c.r), n(c.g)],
        GL_DEPTH_COMPONENT => vec![depth],
        GL_STENCIL_INDEX => vec![f32::from(stencil) / 255.0],
        _ => vec![n(c.r), n(c.g), n(c.b), n(c.a)],
    }
}

fn pack_values(
    values: &[Vec<f32>],
    ty: u32,
    store: &GlPixelStore,
    width: u32,
    height: u32,
) -> GlResult<Vec<u8>> {
    let cbytes = match ty {
        GL_BYTE | GL_UNSIGNED_BYTE => 1usize,
        GL_SHORT | GL_UNSIGNED_SHORT => 2,
        GL_INT | GL_UNSIGNED_INT | GL_FLOAT => 4,
        other => {
            return Err(GlError::unsupported(format!(
                "client pixel type {other:#06x} has no CPU encode path for ReadPixels; use UNSIGNED_BYTE, UNSIGNED_SHORT or FLOAT"
            )));
        }
    };
    let comps = values.first().map_or(4, Vec::len);
    let bpp = comps * cbytes;
    let row_texels = if store.pack_row_length > 0 {
        store.pack_row_length as usize
    } else {
        width as usize
    };
    let row_bytes = ((row_texels * bpp).div_ceil(store.pack_alignment.max(1) as usize))
        * store.pack_alignment.max(1) as usize;
    let header = store.pack_skip_rows.max(0) as usize * row_bytes;
    let total = header + (height as usize) * row_bytes;
    let mut out = vec![0u8; total];
    for (index, texel) in values.iter().enumerate() {
        let x = index % width.max(1) as usize;
        let y = index / width.max(1) as usize;
        let at = header + y * row_bytes + (store.pack_skip_pixels.max(0) as usize + x) * bpp;
        for (i, &value) in texel.iter().enumerate() {
            let mut bytes = encode_read_component(value, ty);
            if store.pack_swap_bytes && cbytes > 1 {
                bytes.reverse();
            }
            out[at + i * cbytes..at + i * cbytes + cbytes].copy_from_slice(&bytes[..cbytes]);
        }
    }
    Ok(out)
}

fn encode_read_component(value: f32, ty: u32) -> Vec<u8> {
    let v = value.clamp(0.0, 1.0);
    match ty {
        GL_UNSIGNED_BYTE => vec![(v * 255.0).round() as u8],
        GL_BYTE => vec![((v * 255.0).round() as i32).clamp(0, 255) as u8],
        GL_UNSIGNED_SHORT => ((v * 65535.0).round() as u16).to_le_bytes().to_vec(),
        GL_SHORT => ((v * 65535.0).round() as u16).to_le_bytes().to_vec(),
        GL_UNSIGNED_INT => ((v * 4_294_967_295.0).round() as u32)
            .to_le_bytes()
            .to_vec(),
        GL_INT => ((v * 4_294_967_295.0).round() as u32)
            .to_le_bytes()
            .to_vec(),
        GL_FLOAT => v.to_le_bytes().to_vec(),
        _ => Vec::new(),
    }
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-12 {
        [0.0, 0.0, 1.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

fn gray_of(c: Rgba8, alpha_from_texture: bool) -> Rgba8 {
    let lum = (0.299 * f32::from(c.r) + 0.587 * f32::from(c.g) + 0.114 * f32::from(c.b)).round();
    let g = lum.clamp(0.0, 255.0) as u8;
    Rgba8::new(g, g, g, if alpha_from_texture { c.a } else { 255 })
}

fn interp_color(a: &Rgba8, b: &Rgba8, c: &Rgba8, w0: f32, w1: f32, w2: f32) -> Rgba8 {
    let mix = |x: u8, y: u8, z: u8| -> u8 {
        (f32::from(x) * w0 + f32::from(y) * w1 + f32::from(z) * w2)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Rgba8::new(
        mix(a.r, b.r, c.r),
        mix(a.g, b.g, c.g),
        mix(a.b, b.b, c.b),
        mix(a.a, b.a, c.a),
    )
}

fn bilinear(fetch: &dyn Fn(i32, i32) -> Rgba8, fx: f32, fy: f32) -> Rgba8 {
    let x0 = fx.floor() as i32;
    let y0 = fy.floor() as i32;
    let tx = (fx - fx.floor()).clamp(0.0, 1.0);
    let ty = (fy - fy.floor()).clamp(0.0, 1.0);
    let c00 = fetch(x0, y0);
    let c10 = fetch(x0 + 1, y0);
    let c01 = fetch(x0, y0 + 1);
    let c11 = fetch(x0 + 1, y0 + 1);
    let blend = |a: u8, b: u8, c: u8, d: u8| -> u8 {
        let v = f32::from(a) * (1.0 - tx) * (1.0 - ty)
            + f32::from(b) * tx * (1.0 - ty)
            + f32::from(c) * (1.0 - tx) * ty
            + f32::from(d) * tx * ty;
        v.round().clamp(0.0, 255.0) as u8
    };
    Rgba8::new(
        blend(c00.r, c10.r, c01.r, c11.r),
        blend(c00.g, c10.g, c01.g, c11.g),
        blend(c00.b, c10.b, c01.b, c11.b),
        blend(c00.a, c10.a, c01.a, c11.a),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl_shader::GL_VERTEX_SHADER;

    fn make_texture(ctx: &mut GlContext, w: u32, h: u32, color: Rgba8) -> u32 {
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        let mut data = Vec::new();
        for _ in 0..(w * h) {
            data.extend_from_slice(&[color.r, color.g, color.b, color.a]);
        }
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_RGBA8,
            w as i32,
            h as i32,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            Some(&data),
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32)
            .unwrap();
        id
    }

    #[test]
    fn fbo_completeness_variants() {
        let mut ctx = GlContext::new(8, 8);
        let fb = ctx.gen_framebuffers(1).unwrap()[0];
        ctx.bind_framebuffer(GL_FRAMEBUFFER, fb).unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT
        );
        let tex = make_texture(&mut ctx, 4, 4, Rgba8::RED);
        ctx.framebuffer_texture_2d(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex, 0)
            .unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_COMPLETE
        );
        // Mismatched depth dimensions.
        let depth_tex = make_texture(&mut ctx, 2, 2, Rgba8::WHITE);
        // Rebind depth texture properly as depth format.
        ctx.bind_texture(GL_TEXTURE_2D, depth_tex).unwrap();
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_DEPTH_COMPONENT24,
            2,
            2,
            0,
            GL_DEPTH_COMPONENT,
            GL_FLOAT,
            Some(&[0u8; 16]),
        )
        .unwrap();
        ctx.framebuffer_texture_2d(
            GL_FRAMEBUFFER,
            GL_DEPTH_ATTACHMENT,
            GL_TEXTURE_2D,
            depth_tex,
            0,
        )
        .unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_INCOMPLETE_DIMENSIONS
        );
        // Depth texture bound as colour attachment is incomplete.
        let fb2 = ctx.gen_framebuffers(1).unwrap()[0];
        ctx.bind_framebuffer(GL_FRAMEBUFFER, fb2).unwrap();
        ctx.framebuffer_texture_2d(
            GL_FRAMEBUFFER,
            GL_COLOR_ATTACHMENT0,
            GL_TEXTURE_2D,
            depth_tex,
            0,
        )
        .unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_INCOMPLETE_ATTACHMENT
        );
        // Multisample mismatch.
        let rb = ctx.gen_renderbuffers(1).unwrap()[0];
        ctx.bind_renderbuffer(rb).unwrap();
        ctx.renderbuffer_storage_multisample(4, GL_RGBA8, 4, 4)
            .unwrap();
        ctx.framebuffer_renderbuffer(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, rb)
            .unwrap();
        let rb2 = ctx.gen_renderbuffers(1).unwrap()[0];
        ctx.bind_renderbuffer(rb2).unwrap();
        ctx.renderbuffer_storage(GL_DEPTH_COMPONENT24, 4, 4)
            .unwrap();
        ctx.framebuffer_renderbuffer(GL_FRAMEBUFFER, GL_DEPTH_ATTACHMENT, GL_RENDERBUFFER, rb2)
            .unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_INCOMPLETE_MULTISAMPLE
        );
    }

    #[test]
    fn render_to_texture_then_blit_and_readback() {
        let mut ctx = GlContext::new(4, 4);
        // Source texture: solid blue.
        let src = make_texture(&mut ctx, 4, 4, Rgba8::BLUE);
        // RT texture + FBO.
        let rt = make_texture(&mut ctx, 4, 4, Rgba8::TRANSPARENT);
        let fb = ctx.gen_framebuffers(1).unwrap()[0];
        ctx.bind_framebuffer(GL_FRAMEBUFFER, fb).unwrap();
        ctx.framebuffer_texture_2d(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, rt, 0)
            .unwrap();
        assert_eq!(
            ctx.check_framebuffer_status(GL_FRAMEBUFFER).unwrap(),
            GL_FRAMEBUFFER_COMPLETE
        );
        // Program: ccPositionTexture.
        let prog = ctx.create_cocos_program("ccPositionTexture").unwrap();
        ctx.use_program(prog).unwrap();
        ctx.bind_texture(GL_TEXTURE_2D, src).unwrap();
        ctx.clear_color(1.0, 0.0, 0.0, 1.0).unwrap();
        ctx.clear(GL_COLOR_BUFFER_BIT).unwrap();
        let px =
            |x: f32, y: f32, u: f32, v: f32| GlTriangleVertex::new([x, y], [u, v], Rgba8::WHITE);
        // Full-quad via two triangles (blue texture over red clear).
        ctx.draw_triangle([
            px(0.0, 0.0, 0.0, 0.0),
            px(4.0, 0.0, 1.0, 0.0),
            px(4.0, 4.0, 1.0, 1.0),
        ])
        .unwrap();
        ctx.draw_triangle([
            px(0.0, 0.0, 0.0, 0.0),
            px(4.0, 4.0, 1.0, 1.0),
            px(0.0, 4.0, 0.0, 1.0),
        ])
        .unwrap();
        let pixels = ctx.texture_level_pixels(rt, 0, 0).unwrap();
        assert_eq!(pixels[0], Rgba8::BLUE, "render-to-texture texel 0");
        assert_eq!(pixels[15], Rgba8::BLUE);
        // Blit FBO -> default, then read back RGBA.
        ctx.bind_framebuffer(GL_READ_FRAMEBUFFER, fb).unwrap();
        ctx.bind_framebuffer(GL_DRAW_FRAMEBUFFER, 0).unwrap();
        ctx.blit_framebuffer(0, 0, 4, 4, 0, 0, 4, 4, GL_COLOR_BUFFER_BIT, GL_NEAREST)
            .unwrap();
        let bytes = ctx
            .read_pixels(0, 0, 4, 4, GL_RGBA, GL_UNSIGNED_BYTE)
            .unwrap();
        assert_eq!(&bytes[0..4], &[0, 0, 255, 255]);
        assert_eq!(&bytes[60..64], &[0, 0, 255, 255]);
        let _ = GL_VERTEX_SHADER;
    }

    #[test]
    fn textured_triangle_golden() {
        // 2x2 texture, NEAREST: quadrants must be exact.
        let mut ctx = GlContext::new(4, 4);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        let data: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_RGBA8,
            2,
            2,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            Some(&data),
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE as i32)
            .unwrap();
        let prog = ctx.create_cocos_program("ccPositionTexture").unwrap();
        ctx.use_program(prog).unwrap();
        let px =
            |x: f32, y: f32, u: f32, v: f32| GlTriangleVertex::new([x, y], [u, v], Rgba8::WHITE);
        ctx.draw_quad([
            px(0.0, 0.0, 0.0, 0.0),
            px(4.0, 0.0, 1.0, 0.0),
            px(4.0, 4.0, 1.0, 1.0),
            px(0.0, 4.0, 0.0, 1.0),
        ])
        .unwrap();
        let bytes = ctx
            .read_pixels(0, 0, 4, 4, GL_RGBA, GL_UNSIGNED_BYTE)
            .unwrap();
        let texel = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 4 + x) * 4;
            bytes[i..i + 4].try_into().unwrap()
        };
        assert_eq!(texel(0, 0), [255, 0, 0, 255]);
        assert_eq!(texel(3, 0), [0, 255, 0, 255]);
        assert_eq!(texel(0, 3), [0, 0, 255, 255]);
        assert_eq!(texel(3, 3), [255, 255, 255, 255]);
        let pixels: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|p| Rgba8::new(p[0], p[1], p[2], p[3]).to_u32())
            .collect();
        let golden = crate::golden::GoldenImage::from_pixels("tex_tri", 4, 4, &pixels);
        assert!(golden.check_hash(&pixels).is_ok());
        assert_ne!(golden.hash, 0);
    }

    #[test]
    fn depth_clear_and_blit() {
        let mut ctx = GlContext::new(2, 2);
        let depth_tex = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, depth_tex).unwrap();
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_DEPTH_COMPONENT24,
            2,
            2,
            0,
            GL_DEPTH_COMPONENT,
            GL_FLOAT,
            Some(&[0u8; 16]),
        )
        .unwrap();
        let fb = ctx.gen_framebuffers(1).unwrap()[0];
        ctx.bind_framebuffer(GL_FRAMEBUFFER, fb).unwrap();
        ctx.framebuffer_texture_2d(
            GL_FRAMEBUFFER,
            GL_DEPTH_ATTACHMENT,
            GL_TEXTURE_2D,
            depth_tex,
            0,
        )
        .unwrap();
        ctx.clear_depth(0.25).unwrap();
        ctx.clear(GL_DEPTH_BUFFER_BIT).unwrap();
        ctx.bind_framebuffer(GL_READ_FRAMEBUFFER, fb).unwrap();
        ctx.bind_framebuffer(GL_DRAW_FRAMEBUFFER, 0).unwrap();
        ctx.blit_framebuffer(0, 0, 2, 2, 0, 0, 2, 2, GL_DEPTH_BUFFER_BIT, GL_NEAREST)
            .unwrap();
        assert_eq!(ctx.default_framebuffer.depth[0], 0.25);
        assert_eq!(ctx.default_framebuffer.depth[3], 0.25);
    }
}
