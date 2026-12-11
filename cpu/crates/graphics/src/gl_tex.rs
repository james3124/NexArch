//! Phase 5 — textures and samplers on the CPU renderer.
//!
//! Storage is a [`GlImage`] per (target, level, layer) inside a
//! [`GlTexture`]; sampling is done here (nearest/bilinear/trilinear with
//! clamp/border/repeat/mirror addressing, sampler-object override, LOD
//! bias/clamp and swizzle), mip generation and BC1/RGB565 decoding reuse
//! `gfx-tex`. Compressed uploads decode BC1/BC2/BC3 to RGBA texels at
//! upload time; ETC/ASTC/sRGB internal formats are rejected with a precise
//! [`GlError`] — never silently stored as black.

use gfx_core::Rgba8;
use gfx_tex::{MipLevel, Texture};

use crate::gl::*;

fn raw_to_rgba8(raw: GlRawTexel) -> Rgba8 {
    match raw {
        GlRawTexel::Color(c) => c,
        GlRawTexel::Depth(d) => {
            let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
            Rgba8::new(g, g, g, 255)
        }
        GlRawTexel::Stencil(s) => Rgba8::new(s, s, s, 255),
        GlRawTexel::DepthStencil(d, _) => {
            let g = (d.clamp(0.0, 1.0) * 255.0).round() as u8;
            Rgba8::new(g, g, g, 255)
        }
    }
}

fn write_raw_to_image(img: &mut GlImage, x: u32, y: u32, z: u32, raw: GlRawTexel) {
    let Some(i) = img.index(x, y, z) else {
        return;
    };
    match &mut img.storage {
        GlImageStorage::Color(v) => {
            if let Some(slot) = v.get_mut(i) {
                *slot = raw_to_rgba8(raw);
            }
        }
        GlImageStorage::Rgb565(v) => {
            let c = raw_to_rgba8(raw);
            let word = ((u32::from(c.r) >> 3) << 11)
                | ((u32::from(c.g) >> 2) << 5)
                | (u32::from(c.b) >> 3);
            if let Some(slot) = v.get_mut(i * 2..i * 2 + 2) {
                slot.copy_from_slice(&(word as u16).to_le_bytes());
            }
        }
        GlImageStorage::Depth(v) => {
            let d = match raw {
                GlRawTexel::Depth(d) | GlRawTexel::DepthStencil(d, _) => d,
                other => f32::from(raw_to_rgba8(other).luma()) / 255.0,
            };
            if let Some(slot) = v.get_mut(i) {
                *slot = d;
            }
        }
        GlImageStorage::DepthStencil { depth, stencil } => {
            let (d, s) = match raw {
                GlRawTexel::DepthStencil(d, s) => (d, s),
                GlRawTexel::Depth(d) => (d, 0),
                GlRawTexel::Stencil(s) => (1.0, s),
                GlRawTexel::Color(c) => (f32::from(c.luma()) / 255.0, c.luma()),
            };
            if let Some(slot) = depth.get_mut(i) {
                *slot = d;
            }
            if let Some(slot) = stencil.get_mut(i) {
                *slot = s;
            }
        }
        GlImageStorage::Stencil(v) => {
            let s = match raw {
                GlRawTexel::Stencil(s) | GlRawTexel::DepthStencil(_, s) => s,
                other => raw_to_rgba8(other).luma(),
            };
            if let Some(slot) = v.get_mut(i) {
                *slot = s;
            }
        }
    }
}

/// Contiguous mip levels available from `base_level` (0 if base missing).
pub(crate) fn chain_levels_pub(tex: &GlTexture) -> u32 {
    chain_levels(tex, tex.params.base_level.max(0) as u32)
}

/// Contiguous mip levels available from `base_level` (0 if base missing).
fn chain_levels(tex: &GlTexture, base: u32) -> u32 {
    let mut level = base;
    while find_level_image(tex, level).is_some() {
        level = level.saturating_add(1);
        if level > 64 {
            break;
        }
    }
    level - base
}

/// Find the primary image for a level (2D/1D/3D/array layer 0, cube +X face
/// for cube maps, otherwise the lowest sorted key at that level).
fn find_level_image(tex: &GlTexture, level: u32) -> Option<(GlImageKey, &GlImage)> {
    for target in [
        GL_TEXTURE_2D,
        GL_TEXTURE_3D,
        GL_TEXTURE_1D,
        GL_TEXTURE_2D_ARRAY,
        GL_TEXTURE_1D_ARRAY,
        GL_TEXTURE_RECTANGLE,
        GL_TEXTURE_2D_MULTISAMPLE,
        GL_TEXTURE_1D_MULTISAMPLE,
    ] {
        let key = GlImageKey {
            target,
            level,
            layer: 0,
        };
        if let Some(img) = tex.images.get(&key) {
            return Some((key, img));
        }
    }
    // Cube maps: face +X first.
    let key = GlImageKey {
        target: GL_TEXTURE_CUBE_MAP_POSITIVE_X,
        level,
        layer: 0,
    };
    if let Some(img) = tex.images.get(&key) {
        return Some((key, img));
    }
    tex.images
        .iter()
        .find(|(k, _)| k.level == level)
        .map(|(k, v)| (*k, v))
}

fn mip_chain_count(width: u32, height: u32, depth: u32) -> u32 {
    let mut count = 1u32;
    let (mut w, mut h, mut d) = (width, height, depth.max(1));
    while w > 1 || h > 1 || d > 1 {
        w = (w / 2).max(1);
        h = (h / 2).max(1);
        d = (d / 2).max(1);
        count += 1;
    }
    count
}

fn mip_dim(dim: u32, lod: u32) -> u32 {
    let mut d = dim;
    for _ in 0..lod {
        d = (d / 2).max(1);
    }
    d.max(1)
}

pub(crate) fn check_dims(w: u32, h: u32, d: u32) -> GlResult<()> {
    for (name, v) in [("width", w), ("height", h), ("depth", d)] {
        if v > GlContext::MAX_TEXTURE_SIZE {
            return Err(GlError::invalid_value(format!(
                "texture {name} {v} exceeds the {} cap",
                GlContext::MAX_TEXTURE_SIZE
            )));
        }
    }
    let total = (w as u64) * (h as u64) * (d.max(1) as u64);
    if total > (1u64 << 31) {
        return Err(GlError::out_of_memory(format!(
            "texture {w}x{h}x{d} is too large for CPU storage"
        )));
    }
    Ok(())
}

fn require_info(internal: u32) -> GlResult<GlInternalFormatInfo> {
    let info = gl_internal_format_info(internal).ok_or_else(|| GlError::invalid_enum(internal))?;
    if let GlBaseFormat::Unsupported(reason) = info.base {
        return Err(GlError::new(
            GL_INVALID_ENUM,
            format!(
                "internal format {} ({internal:#06x}) is unsupported on the CPU path: {reason}",
                info.name
            ),
        ));
    }
    Ok(info)
}

fn decode_compressed(
    data: &[u8],
    info: &GlInternalFormatInfo,
    width: u32,
    height: u32,
    depth: u32,
) -> GlResult<Vec<GlRawTexel>> {
    let need = bc_level_bytes(info.base, width, height, depth)
        .ok_or_else(|| GlError::out_of_memory("compressed texture size overflows"))?;
    if data.len() < need {
        return Err(GlError::invalid_value(format!(
            "compressed {} upload is {} bytes but {width}x{height}x{depth} requires {need}",
            info.name,
            data.len()
        )));
    }
    let blocks_per_slice = need / depth.max(1) as usize;
    let mut raw = Vec::with_capacity((width * height * depth) as usize);
    for slice in 0..depth.max(1) {
        let slice_data =
            &data[slice as usize * blocks_per_slice..(slice as usize + 1) * blocks_per_slice];
        let texels = match info.base {
            GlBaseFormat::CompressedBc1 => decode_bc1_level(slice_data, width, height),
            GlBaseFormat::CompressedBc2 => decode_bc2_level(slice_data, width, height),
            GlBaseFormat::CompressedBc3 => decode_bc3_level(slice_data, width, height),
            _ => unreachable!("decode_compressed called for a non-BC format"),
        };
        raw.extend(texels.into_iter().map(GlRawTexel::Color));
    }
    Ok(raw)
}

fn align_up_usize(value: usize, alignment: usize) -> usize {
    if alignment <= 1 {
        value
    } else {
        value.div_ceil(alignment) * alignment
    }
}

impl GlContext {
    // -- lifetimes ------------------------------------------------------------

    pub fn gen_textures(&mut self, count: u32) -> GlResult<Vec<u32>> {
        let result = (|| {
            if count > 4096 {
                return Err(GlError::out_of_memory(format!(
                    "requested {count} textures exceeds the per-call cap of 4096"
                )));
            }
            let mut ids = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = self.alloc_texture_id();
                self.textures.insert(id, GlTexture::new(id));
                ids.push(id);
            }
            Ok(ids)
        })();
        self.finish(result)
    }

    pub fn delete_textures(&mut self, ids: &[u32]) -> GlResult<()> {
        let result =
            (|| {
                for &id in ids {
                    if id == 0 {
                        continue;
                    }
                    // Unbind everywhere, detach from framebuffers (the slot
                    // becomes empty, so completeness reports it precisely).
                    for unit_map in self.bound_textures.values_mut() {
                        for slot in unit_map.values_mut() {
                            if *slot == id {
                                *slot = 0;
                            }
                        }
                    }
                    for fb in self.framebuffers.values_mut() {
                        for att in fb.color.values_mut().chain(
                            [&mut fb.depth, &mut fb.stencil, &mut fb.depth_stencil].into_iter(),
                        ) {
                            if let crate::gl_fbo::GlAttachment::Texture { texture, .. } = att {
                                if *texture == id {
                                    *att = crate::gl_fbo::GlAttachment::None;
                                }
                            }
                        }
                    }
                    self.textures.remove(&id);
                }
                Ok(())
            })();
        self.finish(result)
    }

    #[must_use]
    pub fn is_texture(&self, id: u32) -> bool {
        id != 0 && self.textures.contains_key(&id)
    }

    pub fn bind_texture(&mut self, target: u32, id: u32) -> GlResult<()> {
        let result = (|| {
            if !is_gl_texture_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            let key = normalize_texture_target(target);
            if id == 0 {
                if let Some(units) = self.bound_textures.get_mut(&self.active_unit) {
                    units.insert(key, 0);
                } else {
                    self.bound_textures
                        .insert(self.active_unit, [(key, 0)].into_iter().collect());
                }
                return Ok(());
            }
            // Legacy GL: binding an unused name creates the texture object.
            let tex = self
                .textures
                .entry(id)
                .or_insert_with(|| GlTexture::new(id));
            if let Some(existing) = tex.bound_target {
                if normalize_texture_target(existing) != key {
                    return Err(GlError::invalid_operation(format!(
                        "texture {id} is already bound as target {:#06x} and cannot be bound as {:#06x}",
                        existing, target
                    )));
                }
            } else {
                tex.bound_target = Some(target);
            }
            self.bound_textures
                .entry(self.active_unit)
                .or_default()
                .insert(key, id);
            Ok(())
        })();
        self.finish(result)
    }

    /// Texture currently bound on the active unit for `target` (0 = none).
    #[must_use]
    pub fn bound_texture(&self, target: u32) -> u32 {
        self.bound_textures
            .get(&self.active_unit)
            .and_then(|m| m.get(&normalize_texture_target(target)))
            .copied()
            .unwrap_or(0)
    }

    pub fn active_texture_unit(&mut self, unit: u32) -> GlResult<()> {
        let result = (|| {
            if unit >= Self::MAX_TEXTURE_UNITS {
                return Err(GlError::invalid_value(format!(
                    "texture unit {unit} exceeds the {}-unit limit",
                    Self::MAX_TEXTURE_UNITS
                )));
            }
            self.active_unit = unit;
            Ok(())
        })();
        self.finish(result)
    }

    /// `glActiveTexture(GL_TEXTURE0 + unit)` form.
    pub fn active_texture(&mut self, unit_enum: u32) -> GlResult<()> {
        if !(GL_TEXTURE0..GL_TEXTURE0 + Self::MAX_TEXTURE_UNITS).contains(&unit_enum) {
            let result = Err(GlError::invalid_enum(unit_enum));
            return self.finish(result);
        }
        self.active_texture_unit(unit_enum - GL_TEXTURE0)
    }

    #[must_use]
    pub const fn active_unit(&self) -> u32 {
        self.active_unit
    }

    // -- image uploads ---------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_1d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        self.tex_image_inner(
            target, level, internal, width, 1, 1, border, format, ty, data,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_2d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        self.tex_image_inner(
            target, level, internal, width, height, 1, border, format, ty, data,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_3d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        self.tex_image_inner(
            target, level, internal, width, height, depth, border, format, ty, data,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_cube_face(
        &mut self,
        face_target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        if !(GL_TEXTURE_CUBE_MAP_POSITIVE_X..=GL_TEXTURE_CUBE_MAP_NEGATIVE_Z).contains(&face_target)
        {
            let result = Err(GlError::invalid_enum(face_target));
            return self.finish(result);
        }
        let layer = (face_target - GL_TEXTURE_CUBE_MAP_POSITIVE_X) as i32;
        // Route through the common path with the face as the layer.
        let result = (|| {
            self.tex_image_at(
                face_target,
                layer,
                level,
                internal,
                width,
                height,
                1,
                border,
                format,
                ty,
                data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn tex_image_inner(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        let result = (|| {
            self.tex_image_at(
                target, 0, level, internal, width, height, depth, border, format, ty, data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn tex_image_at(
        &mut self,
        target: u32,
        layer: i32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        format: u32,
        ty: u32,
        data: Option<&[u8]>,
    ) -> GlResult<()> {
        if !is_gl_texture_target(target) {
            return Err(GlError::invalid_enum(target));
        }
        if border != 0 {
            return Err(GlError::unsupported(format!(
                "texture border {border} is unsupported (border texels have no CPU storage); use border=0"
            )));
        }
        if level < 0 || width < 0 || height < 0 || depth < 0 {
            return Err(GlError::invalid_value(format!(
                "negative TexImage argument (level={level}, width={width}, height={height}, depth={depth})"
            )));
        }
        let (w, h, d) = (width as u32, height as u32, depth as u32);
        check_dims(w, h, d)?;
        let info = require_info(internal)?;
        let bound = self.bound_texture(target);
        if bound == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound to target {:#06x} on unit {} for TexImage",
                target, self.active_unit
            )));
        }
        let store = self.pixel_store;
        let tex = self
            .textures
            .get_mut(&bound)
            .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))?;
        if tex.immutable {
            return Err(GlError::invalid_operation(
                "TexImage on a texture allocated by TexStorage/TexImageMultisample is invalid (immutable storage); use TexSubImage",
            ));
        }
        let image = if info.base.is_compressed() {
            let bytes = data.ok_or_else(|| {
                GlError::invalid_value(format!(
                    "compressed {} upload requires client data (got null)",
                    info.name
                ))
            })?;
            let raws = decode_compressed(bytes, &info, w, h, d)?;
            let raws: Vec<GlRawTexel> = raws
                .into_iter()
                .map(|r| convert_raw_texel(r, info.base))
                .collect();
            GlImage::new(w, h, d, storage_from_raw(&raws, &info))
        } else {
            match data {
                None => GlImage::zeroed(w, h, d, info.storage.unwrap_or(GlStorageKind::Rgba8)),
                Some(bytes) => {
                    let raws = decode_client_image(bytes, w, h, d.max(1), format, ty, &store)?;
                    let raws: Vec<GlRawTexel> = raws
                        .into_iter()
                        .map(|r| convert_raw_texel(r, info.base))
                        .collect();
                    GlImage::new(w, h, d, storage_from_raw(&raws, &info))
                }
            }
        };
        if level == 0 && layer == 0 {
            tex.width = w;
            tex.height = h;
            tex.depth = d.max(1);
        }
        tex.internal_format = Some(internal);
        tex.images.insert(
            GlImageKey {
                target,
                level: level as u32,
                layer,
            },
            image,
        );
        Ok(())
    }

    // -- sub-image uploads ------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn tex_sub_image_1d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        width: i32,
        format: u32,
        ty: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.tex_sub_image_at(
                target, 0, level, xoff, 0, 0, width, 1, 1, None, format, ty, data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_sub_image_2d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        width: i32,
        height: i32,
        format: u32,
        ty: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.tex_sub_image_at(
                target, 0, level, xoff, yoff, 0, width, height, 1, None, format, ty, data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_sub_image_3d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        width: i32,
        height: i32,
        depth: i32,
        format: u32,
        ty: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.tex_sub_image_at(
                target, 0, level, xoff, yoff, zoff, width, height, depth, None, format, ty, data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn tex_sub_image_at(
        &mut self,
        target: u32,
        layer: i32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        width: i32,
        height: i32,
        depth: i32,
        compressed: Option<GlInternalFormatInfo>,
        format: u32,
        ty: u32,
        data: &[u8],
    ) -> GlResult<()> {
        if !is_gl_texture_target(target) {
            return Err(GlError::invalid_enum(target));
        }
        if level < 0 || xoff < 0 || yoff < 0 || zoff < 0 || width < 0 || height < 0 || depth < 0 {
            return Err(GlError::invalid_value("negative TexSubImage argument"));
        }
        let (w, h, d) = (width as u32, height as u32, depth as u32);
        let bound = self.bound_texture(target);
        if bound == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound to target {:#06x} on unit {} for TexSubImage",
                target, self.active_unit
            )));
        }
        let store = self.pixel_store;
        let tex = self
            .textures
            .get_mut(&bound)
            .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))?;
        let internal = tex.internal_format.ok_or_else(|| {
            GlError::invalid_operation("TexSubImage into a texture with no defined level")
        })?;
        let info = require_info(internal).or_else(|e| {
            if compressed.is_some() {
                Err(e)
            } else {
                Ok(gl_internal_format_info(internal).unwrap())
            }
        })?;
        let comp_info = compressed.or(if info.base.is_compressed() {
            Some(info)
        } else {
            None
        });
        let key = GlImageKey {
            target,
            level: level as u32,
            layer,
        };
        let img = tex.images.get_mut(&key).ok_or_else(|| {
            GlError::invalid_operation(format!(
                "TexSubImage level {level} of target {:#06x} is not defined",
                target
            ))
        })?;
        if xoff as u32 + w > img.width
            || yoff as u32 + h > img.height
            || zoff as u32 + d > img.depth.max(1)
        {
            return Err(GlError::invalid_value(format!(
                "TexSubImage region ({xoff},{yoff},{zoff}) {w}x{h}x{d} exceeds level {} dimensions {}x{}x{}",
                level,
                img.width,
                img.height,
                img.depth.max(1)
            )));
        }
        let raws: Vec<GlRawTexel> = if let Some(ci) = comp_info {
            if ci.base.is_compressed() && (xoff % 4 != 0 || yoff % 4 != 0) {
                return Err(GlError::invalid_value(format!(
                    "compressed TexSubImage offsets must be multiples of 4 texels (BC blocks), got ({xoff},{yoff})"
                )));
            }
            decode_compressed(data, &ci, w, h, d)?
        } else {
            decode_client_image(data, w, h, d.max(1), format, ty, &store)?
        };
        let base = comp_info.map_or(info.base, |ci| ci.base);
        for (index, raw) in raws.into_iter().enumerate() {
            let converted = convert_raw_texel(raw, base);
            let zz = zoff as u32 + d.max(1);
            let _ = zz;
            let z = zoff as u32 + (index as u32 / (w * h).max(1));
            let rem = index as u32 % (w * h).max(1);
            let y = yoff as u32 + rem / w.max(1);
            let x = xoff as u32 + rem % w.max(1);
            write_raw_to_image(img, x, y, z, converted);
        }
        Ok(())
    }

    // -- compressed uploads ------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_image_1d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        border: i32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.compressed_tex_image_at(target, 0, level, internal, width, 1, 1, border, data)
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_image_2d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        border: i32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.compressed_tex_image_at(target, 0, level, internal, width, height, 1, border, data)
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_image_3d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            self.compressed_tex_image_at(
                target, 0, level, internal, width, height, depth, border, data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn compressed_tex_image_at(
        &mut self,
        target: u32,
        layer: i32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        border: i32,
        data: &[u8],
    ) -> GlResult<()> {
        let info = require_info(internal)?;
        if !info.base.is_compressed() {
            return Err(GlError::invalid_operation(format!(
                "glCompressedTexImage with non-compressed internal format {} ({internal:#06x}); use glTexImage",
                info.name
            )));
        }
        self.tex_image_at(
            target,
            layer,
            level,
            internal,
            width,
            height,
            depth,
            border,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            Some(data),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_sub_image_1d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        width: i32,
        format: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            let info = require_info(format)?;
            if !info.base.is_compressed() {
                return Err(GlError::invalid_operation(format!(
                    "glCompressedTexSubImage format {} ({format:#06x}) is not a compressed internal format",
                    info.name
                )));
            }
            self.tex_sub_image_at(
                target,
                0,
                level,
                xoff,
                0,
                0,
                width,
                1,
                1,
                Some(info),
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_sub_image_2d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        width: i32,
        height: i32,
        format: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            let info = require_info(format)?;
            if !info.base.is_compressed() {
                return Err(GlError::invalid_operation(format!(
                    "glCompressedTexSubImage format {} ({format:#06x}) is not a compressed internal format",
                    info.name
                )));
            }
            self.tex_sub_image_at(
                target,
                0,
                level,
                xoff,
                yoff,
                0,
                width,
                height,
                1,
                Some(info),
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                data,
            )
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compressed_tex_sub_image_3d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        width: i32,
        height: i32,
        depth: i32,
        format: u32,
        data: &[u8],
    ) -> GlResult<()> {
        let result = (|| {
            let info = require_info(format)?;
            if !info.base.is_compressed() {
                return Err(GlError::invalid_operation(format!(
                    "glCompressedTexSubImage format {} ({format:#06x}) is not a compressed internal format",
                    info.name
                )));
            }
            self.tex_sub_image_at(
                target,
                0,
                level,
                xoff,
                yoff,
                zoff,
                width,
                height,
                depth,
                Some(info),
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                data,
            )
        })();
        self.finish(result)
    }

    // -- storage / multisample -----------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn tex_storage_1d(
        &mut self,
        target: u32,
        levels: i32,
        internal: u32,
        width: i32,
    ) -> GlResult<()> {
        self.tex_storage_inner(target, levels, internal, width, 1, 1, 0, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_storage_2d(
        &mut self,
        target: u32,
        levels: i32,
        internal: u32,
        width: i32,
        height: i32,
    ) -> GlResult<()> {
        self.tex_storage_inner(target, levels, internal, width, height, 1, 0, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_storage_3d(
        &mut self,
        target: u32,
        levels: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
    ) -> GlResult<()> {
        self.tex_storage_inner(target, levels, internal, width, height, depth, 0, 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_2d_multisample(
        &mut self,
        target: u32,
        samples: i32,
        internal: u32,
        width: i32,
        height: i32,
        fixed_sample_locations: bool,
    ) -> GlResult<()> {
        let _ = fixed_sample_locations; // CPU storage is resolved; locations do not exist.
        self.tex_storage_inner(target, 1, internal, width, height, 1, samples, 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_image_1d_multisample(
        &mut self,
        target: u32,
        samples: i32,
        internal: u32,
        width: i32,
        fixed_sample_locations: bool,
    ) -> GlResult<()> {
        let _ = fixed_sample_locations;
        self.tex_storage_inner(target, 1, internal, width, 1, 1, samples, 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn tex_storage_2d_multisample(
        &mut self,
        target: u32,
        samples: i32,
        levels: i32,
        internal: u32,
        width: i32,
        height: i32,
    ) -> GlResult<()> {
        self.tex_storage_inner(target, levels, internal, width, height, 1, samples, 1)
    }

    #[allow(clippy::too_many_arguments)]
    fn tex_storage_inner(
        &mut self,
        target: u32,
        levels: i32,
        internal: u32,
        width: i32,
        height: i32,
        depth: i32,
        samples: i32,
        multisample: i32,
    ) -> GlResult<()> {
        let normalized = normalize_texture_target(target);
        let result = (|| {
            if !is_gl_texture_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            if levels < 1 || width < 0 || height < 0 || depth < 0 {
                return Err(GlError::invalid_value(format!(
                    "TexStorage/TexImageMultisample invalid argument (levels={levels}, {width}x{height}x{depth})"
                )));
            }
            if samples < 0 || samples > Self::MAX_SAMPLES as i32 {
                return Err(GlError::invalid_value(format!(
                    "sample count {samples} exceeds the CPU multisample cap of {}",
                    Self::MAX_SAMPLES
                )));
            }
            if multisample == 1 && samples == 0 {
                return Err(GlError::invalid_value(
                    "TexImageMultisample requires a sample count of at least 1",
                ));
            }
            let (w, h, d) = (width as u32, height as u32, depth as u32);
            check_dims(w, h, d)?;
            let max_levels = mip_chain_count(w, h, d);
            if levels as u32 > max_levels {
                return Err(GlError::invalid_value(format!(
                    "TexStorage requests {levels} levels but {w}x{h}x{d} only supports {max_levels}"
                )));
            }
            let info = require_info(internal)?;
            let bound = self.bound_texture(target);
            if bound == 0 {
                return Err(GlError::invalid_operation(format!(
                    "no texture bound to target {:#06x} on unit {} for TexStorage",
                    target, self.active_unit
                )));
            }
            let kind = info.storage.unwrap_or(GlStorageKind::Rgba8);
            let tex = self
                .textures
                .get_mut(&bound)
                .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))?;
            if !tex.images.is_empty() || tex.internal_format.is_some() {
                return Err(GlError::invalid_operation(
                    "TexStorage on an already-initialised texture is invalid; delete the texture or use TexSubImage",
                ));
            }
            for level in 0..levels as u32 {
                let (lw, lh, ld) = (
                    mip_dim(w, level),
                    mip_dim(h, level),
                    mip_dim(d.max(1), level),
                );
                tex.images.insert(
                    GlImageKey {
                        target,
                        level,
                        layer: 0,
                    },
                    GlImage::zeroed(lw, lh, ld, kind),
                );
            }
            tex.internal_format = Some(internal);
            tex.immutable = true;
            tex.storage_levels = levels as u32;
            tex.samples = samples as u32;
            tex.width = w;
            tex.height = h;
            tex.depth = d.max(1);
            let _ = normalized;
            Ok(())
        })();
        self.finish(result)
    }

    // -- copies from the read framebuffer -------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_image_1d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        border: i32,
        x: i32,
        y: i32,
    ) -> GlResult<()> {
        let result =
            (|| self.copy_tex_image_at(target, 0, level, internal, width, 1, border, x, y))();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_image_2d(
        &mut self,
        target: u32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        border: i32,
        x: i32,
        y: i32,
    ) -> GlResult<()> {
        let result =
            (|| self.copy_tex_image_at(target, 0, level, internal, width, height, border, x, y))();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_tex_image_at(
        &mut self,
        target: u32,
        layer: i32,
        level: i32,
        internal: u32,
        width: i32,
        height: i32,
        border: i32,
        x: i32,
        y: i32,
    ) -> GlResult<()> {
        if border != 0 {
            return Err(GlError::unsupported(
                "CopyTexImage border != 0 is unsupported; use border=0",
            ));
        }
        if level < 0 || width < 0 || height < 0 {
            return Err(GlError::invalid_value("negative CopyTexImage argument"));
        }
        let info = require_info(internal)?;
        if info.base.is_compressed() {
            return Err(GlError::unsupported(format!(
                "CopyTexImage into compressed format {} has no CPU encode path; copy into RGBA8 then upload compressed data with glCompressedTexImage",
                info.name
            )));
        }
        let pixels = self.read_framebuffer_region_rgba(x, y, width, height)?;
        let raws: Vec<GlRawTexel> = pixels
            .into_iter()
            .map(|c| convert_raw_texel(GlRawTexel::Color(c), info.base))
            .collect();
        let bound = self.bound_texture(target);
        if bound == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound to target {:#06x} on unit {} for CopyTexImage",
                target, self.active_unit
            )));
        }
        let (w, h) = (width as u32, height as u32);
        let tex = self
            .textures
            .get_mut(&bound)
            .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))?;
        if tex.immutable {
            return Err(GlError::invalid_operation(
                "CopyTexImage into immutable storage is invalid; use CopyTexSubImage",
            ));
        }
        let image = GlImage::new(w, h, 1, storage_from_raw(&raws, &info));
        if level == 0 && layer == 0 {
            tex.width = w;
            tex.height = h;
            tex.depth = 1;
        }
        tex.internal_format = Some(internal);
        tex.images.insert(
            GlImageKey {
                target,
                level: level as u32,
                layer,
            },
            image,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_sub_image_1d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        x: i32,
        y: i32,
        width: i32,
    ) -> GlResult<()> {
        let result =
            (|| self.copy_tex_sub_image_at(target, 0, level, xoff, 0, 0, x, y, width, 1, 1))();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_sub_image_2d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> GlResult<()> {
        let result = (|| {
            self.copy_tex_sub_image_at(target, 0, level, xoff, yoff, 0, x, y, width, height, 1)
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn copy_tex_sub_image_3d(
        &mut self,
        target: u32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> GlResult<()> {
        let result = (|| {
            self.copy_tex_sub_image_at(target, 0, level, xoff, yoff, zoff, x, y, width, height, 1)
        })();
        self.finish(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_tex_sub_image_at(
        &mut self,
        target: u32,
        layer: i32,
        level: i32,
        xoff: i32,
        yoff: i32,
        zoff: i32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        depth: i32,
    ) -> GlResult<()> {
        if level < 0 || xoff < 0 || yoff < 0 || zoff < 0 || width < 0 || height < 0 || depth < 0 {
            return Err(GlError::invalid_value("negative CopyTexSubImage argument"));
        }
        let pixels = self.read_framebuffer_region_rgba(x, y, width, height)?;
        let bound = self.bound_texture(target);
        if bound == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound to target {:#06x} on unit {} for CopyTexSubImage",
                target, self.active_unit
            )));
        }
        let tex = self
            .textures
            .get_mut(&bound)
            .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))?;
        let internal = tex.internal_format.ok_or_else(|| {
            GlError::invalid_operation("CopyTexSubImage into a texture with no defined level")
        })?;
        let info =
            gl_internal_format_info(internal).ok_or_else(|| GlError::invalid_enum(internal))?;
        let key = GlImageKey {
            target,
            level: level as u32,
            layer,
        };
        let img = tex.images.get_mut(&key).ok_or_else(|| {
            GlError::invalid_operation(format!(
                "CopyTexSubImage level {level} of target {:#06x} is not defined",
                target
            ))
        })?;
        if xoff as u32 + width as u32 > img.width
            || yoff as u32 + height as u32 > img.height
            || zoff as u32 + depth as u32 > img.depth.max(1)
        {
            return Err(GlError::invalid_value(format!(
                "CopyTexSubImage region exceeds level {level} dimensions {}x{}x{}",
                img.width,
                img.height,
                img.depth.max(1)
            )));
        }
        for (index, color) in pixels.into_iter().enumerate() {
            let converted = convert_raw_texel(GlRawTexel::Color(color), info.base);
            let zz = zoff as u32 + (index as u32 / (width.max(1) * height.max(1)) as u32);
            let rem = index as u32 % (width.max(1) * height.max(1)) as u32;
            let yy = yoff as u32 + rem / width.max(1) as u32;
            let xx = xoff as u32 + rem % width.max(1) as u32;
            write_raw_to_image(img, xx, yy, zz, converted);
        }
        Ok(())
    }

    // -- mipmaps -----------------------------------------------------------------------

    pub fn generate_mipmap(&mut self, target: u32) -> GlResult<()> {
        let result = (|| {
            if !is_gl_texture_target(target) {
                return Err(GlError::invalid_enum(target));
            }
            let bound = self.bound_texture(target);
            if bound == 0 {
                return Err(GlError::invalid_operation(format!(
                    "no texture bound to target {:#06x} on unit {} for GenerateMipmap",
                    target, self.active_unit
                )));
            }
            let (base_slices, internal, max_level, storage_levels, immutable) = {
                let tex = self
                    .textures
                    .get(&bound)
                    .ok_or_else(|| GlError::invalid_operation("bound texture is missing"))?;
                let base = find_level_image(tex, tex.params.base_level.max(0) as u32).ok_or_else(
                    || GlError::invalid_operation("GenerateMipmap requires a defined base level"),
                )?;
                if matches!(
                    base.1.storage,
                    GlImageStorage::Depth(_)
                        | GlImageStorage::DepthStencil { .. }
                        | GlImageStorage::Stencil(_)
                ) {
                    return Err(GlError::invalid_operation(
                        "GenerateMipmap on depth/stencil textures has no CPU path",
                    ));
                }
                let slices: Vec<Vec<u8>> = base
                    .1
                    .decode_rgba()
                    .chunks_exact((base.1.width * base.1.height).max(1) as usize)
                    .map(|slice| {
                        let mut bytes = Vec::with_capacity(slice.len() * 4);
                        for c in slice {
                            bytes.extend_from_slice(&[c.r, c.g, c.b, c.a]);
                        }
                        bytes
                    })
                    .collect();
                (
                    (base.1.width, base.1.height, base.1.depth.max(1), slices),
                    tex.internal_format.unwrap_or(GL_RGBA8),
                    tex.params.max_level,
                    tex.storage_levels,
                    tex.immutable,
                )
            };
            let (bw, bh, bd, slices) = base_slices;
            let full = mip_chain_count(bw, bh, bd);
            let mut levels = full;
            if max_level >= 0 {
                levels = levels.min(max_level as u32 + 1);
            }
            if immutable && storage_levels > 0 {
                levels = levels.min(storage_levels);
            }
            let info = require_info(internal)?;
            let tex = self
                .textures
                .get_mut(&bound)
                .ok_or_else(|| GlError::invalid_operation("bound texture is missing"))?;
            let key_target = find_level_image(tex, 0).map_or(target, |(k, _)| k.target);
            let mut generated: Vec<(u32, Vec<Vec<Rgba8>>)> = Vec::new();
            for (slice_index, slice_bytes) in slices.iter().enumerate() {
                let _ = slice_index;
                let mut texgen = Texture::try_from_rgba8_no_mips(bw, bh, slice_bytes.clone())
                    .map_err(|e| GlError::invalid_operation(e.to_string()))?;
                texgen.generate_mips();
                for (lod, level) in texgen.levels.iter().enumerate().take(levels as usize) {
                    let texels: Vec<Rgba8> = level
                        .data
                        .chunks_exact(4)
                        .map(|p| Rgba8::new(p[0], p[1], p[2], p[3]))
                        .collect();
                    while generated.len() <= lod {
                        generated.push((lod as u32, Vec::new()));
                    }
                    generated[lod].1.push(texels);
                }
            }
            for (lod, per_slice) in generated {
                if lod == 0 {
                    continue;
                }
                let raws: Vec<GlRawTexel> = per_slice
                    .into_iter()
                    .flatten()
                    .map(|c| convert_raw_texel(GlRawTexel::Color(c), info.base))
                    .collect();
                let (lw, lh, ld) = (mip_dim(bw, lod), mip_dim(bh, lod), mip_dim(bd, lod));
                tex.images.insert(
                    GlImageKey {
                        target: key_target,
                        level: lod,
                        layer: 0,
                    },
                    GlImage::new(lw, lh, ld, storage_from_raw(&raws, &info)),
                );
            }
            Ok(())
        })();
        self.finish(result)
    }

    // -- parameters ----------------------------------------------------------------------

    pub fn tex_parameteri(&mut self, target: u32, pname: u32, value: i32) -> GlResult<()> {
        let result = (|| self.tex_param_inner(target, pname, Some(value), None))();
        self.finish(result)
    }

    pub fn tex_parameterf(&mut self, target: u32, pname: u32, value: f32) -> GlResult<()> {
        let result = (|| self.tex_param_inner(target, pname, None, Some(value)))();
        self.finish(result)
    }

    pub fn tex_parameteriv(&mut self, target: u32, pname: u32, values: &[i32]) -> GlResult<()> {
        let result = (|| {
            if pname == GL_TEXTURE_BORDER_COLOR {
                if values.len() < 4 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_BORDER_COLOR via TexParameteriv requires 4 values",
                    ));
                }
                let bound = self.bound_texture(target);
                let tex = self.bound_texture_mut(target, bound)?;
                tex.params.border_color = [
                    values[0].clamp(0, 1) as f32,
                    values[1].clamp(0, 1) as f32,
                    values[2].clamp(0, 1) as f32,
                    values[3].clamp(0, 1) as f32,
                ];
                return Ok(());
            }
            if pname == GL_TEXTURE_SWIZZLE_RGBA {
                if values.len() < 4 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_SWIZZLE_RGBA via TexParameteriv requires 4 values",
                    ));
                }
                let bound = self.bound_texture(target);
                let tex = self.bound_texture_mut(target, bound)?;
                for (i, &v) in tex.params.swizzle.iter_mut().zip(values.iter().take(4)) {
                    *i = v as u32;
                }
                return Ok(());
            }
            let value = values.first().copied().unwrap_or(0);
            self.tex_param_inner(target, pname, Some(value), None)
        })();
        self.finish(result)
    }

    pub fn tex_parameterfv(&mut self, target: u32, pname: u32, values: &[f32]) -> GlResult<()> {
        let result = (|| {
            if pname == GL_TEXTURE_BORDER_COLOR {
                if values.len() < 4 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_BORDER_COLOR via TexParameterfv requires 4 values",
                    ));
                }
                let bound = self.bound_texture(target);
                let tex = self.bound_texture_mut(target, bound)?;
                tex.params.border_color = [
                    values[0].clamp(0.0, 1.0),
                    values[1].clamp(0.0, 1.0),
                    values[2].clamp(0.0, 1.0),
                    values[3].clamp(0.0, 1.0),
                ];
                return Ok(());
            }
            let value = values.first().copied().unwrap_or(0.0);
            self.tex_param_inner(target, pname, None, Some(value))
        })();
        self.finish(result)
    }

    fn bound_texture_mut<'a>(&'a mut self, target: u32, bound: u32) -> GlResult<&'a mut GlTexture> {
        if bound == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound to target {:#06x} on unit {}",
                target, self.active_unit
            )));
        }
        self.textures
            .get_mut(&bound)
            .ok_or_else(|| GlError::invalid_operation("bound texture object is missing"))
    }

    fn tex_param_inner(
        &mut self,
        target: u32,
        pname: u32,
        ivalue: Option<i32>,
        fvalue: Option<f32>,
    ) -> GlResult<()> {
        if !is_gl_texture_target(target) {
            return Err(GlError::invalid_enum(target));
        }
        let bound = self.bound_texture(target);
        let tex = self.bound_texture_mut(target, bound)?;
        let params = &mut tex.params;
        match (ivalue, fvalue) {
            (Some(v), _) => {
                if params.set_parameter_i(pname, v)? {
                    Ok(())
                } else if let Some(f) = fvalue {
                    let _ = params.set_parameter_f(pname, f)?;
                    Ok(())
                } else {
                    // Integer form of a float pname (MIN_LOD etc.) converts.
                    params
                        .set_parameter_f(pname, v as f32)
                        .map(|_| ())
                        .or_else(|_| Err(GlError::invalid_enum(pname)))?;
                    Ok(())
                }
            }
            (_, Some(f)) => {
                if params.set_parameter_f(pname, f)? {
                    Ok(())
                } else {
                    Err(GlError::invalid_enum(pname))
                }
            }
            (None, None) => Err(GlError::invalid_enum(pname)),
        }
    }

    pub fn get_tex_parameteri(&mut self, target: u32, pname: u32) -> GlResult<i32> {
        let result = (|| {
            let bound = self.bound_texture(target);
            let tex = self.bound_texture_mut(target, bound)?;
            if pname == GL_TEXTURE_BORDER_COLOR {
                return Ok((tex.params.border_color[0].clamp(0.0, 1.0) * 255.0).round() as i32);
            }
            tex.params
                .get_parameter_i(pname)
                .ok_or_else(|| GlError::invalid_enum(pname))
        })();
        self.finish(result)
    }

    pub fn get_tex_parameterf(&mut self, target: u32, pname: u32) -> GlResult<f32> {
        let result = (|| {
            let bound = self.bound_texture(target);
            let tex = self.bound_texture_mut(target, bound)?;
            if pname == GL_TEXTURE_BORDER_COLOR {
                return Ok(tex.params.border_color[0]);
            }
            tex.params
                .get_parameter_f(pname)
                .ok_or_else(|| GlError::invalid_enum(pname))
        })();
        self.finish(result)
    }

    pub fn get_tex_parameteriv(&mut self, target: u32, pname: u32) -> GlResult<Vec<i32>> {
        let result = (|| {
            let bound = self.bound_texture(target);
            let tex = self.bound_texture_mut(target, bound)?;
            if pname == GL_TEXTURE_BORDER_COLOR {
                return Ok(tex
                    .params
                    .border_color
                    .iter()
                    .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as i32)
                    .collect());
            }
            if pname == GL_TEXTURE_SWIZZLE_RGBA {
                return Ok(tex.params.swizzle.iter().map(|v| *v as i32).collect());
            }
            Ok(vec![
                tex.params
                    .get_parameter_i(pname)
                    .ok_or_else(|| GlError::invalid_enum(pname))?,
            ])
        })();
        self.finish(result)
    }

    pub fn get_tex_parameterfv(&mut self, target: u32, pname: u32) -> GlResult<Vec<f32>> {
        let result = (|| {
            let bound = self.bound_texture(target);
            let tex = self.bound_texture_mut(target, bound)?;
            if pname == GL_TEXTURE_BORDER_COLOR {
                return Ok(tex.params.border_color.to_vec());
            }
            if pname == GL_TEXTURE_SWIZZLE_RGBA {
                return Ok(tex.params.swizzle.iter().map(|v| *v as f32).collect());
            }
            Ok(vec![
                tex.params
                    .get_parameter_f(pname)
                    .ok_or_else(|| GlError::invalid_enum(pname))?,
            ])
        })();
        self.finish(result)
    }

    // -- samplers ---------------------------------------------------------------------------

    pub fn gen_samplers(&mut self, count: u32) -> GlResult<Vec<u32>> {
        let result = (|| {
            if count > 4096 {
                return Err(GlError::out_of_memory(format!(
                    "requested {count} samplers exceeds the per-call cap of 4096"
                )));
            }
            let mut ids = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let id = self.alloc_sampler_id();
                self.samplers.insert(
                    id,
                    crate::gl::GlSamplerObject {
                        id,
                        params: GlSamplerParams::sampler_default(),
                    },
                );
                ids.push(id);
            }
            Ok(ids)
        })();
        self.finish(result)
    }

    pub fn delete_samplers(&mut self, ids: &[u32]) {
        for &id in ids {
            if id == 0 {
                continue;
            }
            for slot in self.bound_samplers.values_mut() {
                if *slot == id {
                    *slot = 0;
                }
            }
            self.samplers.remove(&id);
        }
    }

    #[must_use]
    pub fn is_sampler(&self, id: u32) -> bool {
        id != 0 && self.samplers.contains_key(&id)
    }

    pub fn bind_sampler(&mut self, unit: u32, id: u32) -> GlResult<()> {
        let result = (|| {
            if unit >= Self::MAX_TEXTURE_UNITS {
                return Err(GlError::invalid_value(format!(
                    "sampler unit {unit} exceeds the {}-unit limit",
                    Self::MAX_TEXTURE_UNITS
                )));
            }
            if id != 0 && !self.samplers.contains_key(&id) {
                return Err(GlError::invalid_operation(format!(
                    "sampler {id} is not a generated sampler object"
                )));
            }
            self.bound_samplers.insert(unit, id);
            Ok(())
        })();
        self.finish(result)
    }

    #[must_use]
    pub fn bound_sampler(&self, unit: u32) -> u32 {
        self.bound_samplers.get(&unit).copied().unwrap_or(0)
    }

    pub fn sampler_parameteri(&mut self, sampler: u32, pname: u32, value: i32) -> GlResult<()> {
        let result = (|| {
            let obj = self.sampler_mut(sampler)?;
            if obj.params.set_parameter_i(pname, value)? {
                Ok(())
            } else if obj.params.set_parameter_f(pname, value as f32)? {
                Ok(())
            } else {
                Err(GlError::invalid_enum(pname))
            }
        })();
        self.finish(result)
    }

    pub fn sampler_parameterf(&mut self, sampler: u32, pname: u32, value: f32) -> GlResult<()> {
        let result = (|| {
            let obj = self.sampler_mut(sampler)?;
            if obj.params.set_parameter_f(pname, value)? {
                Ok(())
            } else {
                Err(GlError::invalid_enum(pname))
            }
        })();
        self.finish(result)
    }

    pub fn sampler_parameteriv(
        &mut self,
        sampler: u32,
        pname: u32,
        values: &[i32],
    ) -> GlResult<()> {
        let result = (|| {
            if pname == GL_TEXTURE_BORDER_COLOR {
                if values.len() < 4 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_BORDER_COLOR via SamplerParameteriv requires 4 values",
                    ));
                }
                let obj = self.sampler_mut(sampler)?;
                obj.params.border_color = [
                    values[0].clamp(0, 1) as f32,
                    values[1].clamp(0, 1) as f32,
                    values[2].clamp(0, 1) as f32,
                    values[3].clamp(0, 1) as f32,
                ];
                return Ok(());
            }
            let value = values.first().copied().unwrap_or(0);
            let obj = self.sampler_mut(sampler)?;
            if obj.params.set_parameter_i(pname, value)? {
                Ok(())
            } else if obj.params.set_parameter_f(pname, value as f32)? {
                Ok(())
            } else {
                Err(GlError::invalid_enum(pname))
            }
        })();
        self.finish(result)
    }

    pub fn sampler_parameterfv(
        &mut self,
        sampler: u32,
        pname: u32,
        values: &[f32],
    ) -> GlResult<()> {
        let result = (|| {
            if pname == GL_TEXTURE_BORDER_COLOR {
                if values.len() < 4 {
                    return Err(GlError::invalid_value(
                        "GL_TEXTURE_BORDER_COLOR via SamplerParameterfv requires 4 values",
                    ));
                }
                let obj = self.sampler_mut(sampler)?;
                obj.params.border_color = values[..4]
                    .iter()
                    .map(|v| v.clamp(0.0, 1.0))
                    .collect::<Vec<f32>>()
                    .try_into()
                    .map_err(|_| GlError::invalid_value("border color"))?;
                return Ok(());
            }
            let value = values.first().copied().unwrap_or(0.0);
            let obj = self.sampler_mut(sampler)?;
            if obj.params.set_parameter_f(pname, value)? {
                Ok(())
            } else {
                Err(GlError::invalid_enum(pname))
            }
        })();
        self.finish(result)
    }

    fn sampler_mut(&mut self, sampler: u32) -> GlResult<&mut crate::gl::GlSamplerObject> {
        self.samplers.get_mut(&sampler).ok_or_else(|| {
            GlError::invalid_operation(format!("sampler {sampler} is not a live sampler object"))
        })
    }

    pub fn get_sampler_parameteri(&mut self, sampler: u32, pname: u32) -> GlResult<i32> {
        let result = (|| {
            let obj = self.samplers.get(&sampler).ok_or_else(|| {
                GlError::invalid_operation(format!("sampler {sampler} is not live"))
            })?;
            obj.params
                .get_parameter_i(pname)
                .ok_or_else(|| GlError::invalid_enum(pname))
        })();
        self.finish(result)
    }

    pub fn get_sampler_parameterf(&mut self, sampler: u32, pname: u32) -> GlResult<f32> {
        let result = (|| {
            let obj = self.samplers.get(&sampler).ok_or_else(|| {
                GlError::invalid_operation(format!("sampler {sampler} is not live"))
            })?;
            obj.params
                .get_parameter_f(pname)
                .ok_or_else(|| GlError::invalid_enum(pname))
        })();
        self.finish(result)
    }

    // -- pixel store ---------------------------------------------------------------------------

    pub fn pixel_storei(&mut self, pname: u32, value: i32) -> GlResult<()> {
        let result = (|| {
            let store = &mut self.pixel_store;
            match pname {
                GL_UNPACK_SWAP_BYTES => store.unpack_swap_bytes = value != 0,
                GL_UNPACK_LSB_FIRST => {
                    if value != 0 {
                        return Err(GlError::unsupported(
                            "GL_UNPACK_LSB_FIRST=GL_TRUE (bit-reversed client data) has no CPU decode path; set it to GL_FALSE",
                        ));
                    }
                    store.unpack_lsb_first = false;
                }
                GL_UNPACK_ROW_LENGTH => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_UNPACK_ROW_LENGTH must be non-negative",
                        ));
                    }
                    store.unpack_row_length = value;
                }
                GL_UNPACK_SKIP_ROWS => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_UNPACK_SKIP_ROWS must be non-negative",
                        ));
                    }
                    store.unpack_skip_rows = value;
                }
                GL_UNPACK_SKIP_PIXELS => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_UNPACK_SKIP_PIXELS must be non-negative",
                        ));
                    }
                    store.unpack_skip_pixels = value;
                }
                GL_UNPACK_ALIGNMENT => {
                    if !matches!(value, 1 | 2 | 4 | 8) {
                        return Err(GlError::invalid_value(format!(
                            "GL_UNPACK_ALIGNMENT {value} is invalid (must be 1, 2, 4 or 8)"
                        )));
                    }
                    store.unpack_alignment = value;
                }
                GL_PACK_SWAP_BYTES => store.pack_swap_bytes = value != 0,
                GL_PACK_LSB_FIRST => {
                    if value != 0 {
                        return Err(GlError::unsupported(
                            "GL_PACK_LSB_FIRST=GL_TRUE has no CPU encode path; set it to GL_FALSE",
                        ));
                    }
                    store.pack_lsb_first = false;
                }
                GL_PACK_ROW_LENGTH => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_PACK_ROW_LENGTH must be non-negative",
                        ));
                    }
                    store.pack_row_length = value;
                }
                GL_PACK_SKIP_ROWS => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_PACK_SKIP_ROWS must be non-negative",
                        ));
                    }
                    store.pack_skip_rows = value;
                }
                GL_PACK_SKIP_PIXELS => {
                    if value < 0 {
                        return Err(GlError::invalid_value(
                            "GL_PACK_SKIP_PIXELS must be non-negative",
                        ));
                    }
                    store.pack_skip_pixels = value;
                }
                GL_PACK_ALIGNMENT => {
                    if !matches!(value, 1 | 2 | 4 | 8) {
                        return Err(GlError::invalid_value(format!(
                            "GL_PACK_ALIGNMENT {value} is invalid (must be 1, 2, 4 or 8)"
                        )));
                    }
                    store.pack_alignment = value;
                }
                _ => return Err(GlError::invalid_enum(pname)),
            }
            Ok(())
        })();
        self.finish(result)
    }

    pub fn pixel_storef(&mut self, pname: u32, value: f32) -> GlResult<()> {
        // GL only documents the integer-targeted PixelStoref conversions for
        // alignment-style parameters; accept them by truncation.
        self.pixel_storei(pname, value as i32)
    }

    pub fn get_pixel_storei(&self, pname: u32) -> GlResult<i32> {
        let store = &self.pixel_store;
        Ok(match pname {
            GL_UNPACK_SWAP_BYTES => i32::from(store.unpack_swap_bytes),
            GL_UNPACK_LSB_FIRST => i32::from(store.unpack_lsb_first),
            GL_UNPACK_ROW_LENGTH => store.unpack_row_length,
            GL_UNPACK_SKIP_ROWS => store.unpack_skip_rows,
            GL_UNPACK_SKIP_PIXELS => store.unpack_skip_pixels,
            GL_UNPACK_ALIGNMENT => store.unpack_alignment,
            GL_PACK_SWAP_BYTES => i32::from(store.pack_swap_bytes),
            GL_PACK_LSB_FIRST => i32::from(store.pack_lsb_first),
            GL_PACK_ROW_LENGTH => store.pack_row_length,
            GL_PACK_SKIP_ROWS => store.pack_skip_rows,
            GL_PACK_SKIP_PIXELS => store.pack_skip_pixels,
            GL_PACK_ALIGNMENT => store.pack_alignment,
            _ => return Err(GlError::invalid_enum(pname)),
        })
    }

    // -- image textures (explicit unsupported) ---------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn bind_image_texture(
        &mut self,
        unit: u32,
        texture: u32,
        level: i32,
        layered: bool,
        layer: i32,
        access: u32,
        format: u32,
    ) -> GlResult<()> {
        let _ = (unit, texture, level, layered, layer, access, format);
        let result = Err(GlError::unsupported(
            "glBindImageTexture has no CPU image-load/store path in NexArch (Phase 5); nearest supported alternative is sampling the texture via glBindTexture + a sampler uniform in the lowered program",
        ));
        self.finish(result)
    }

    // -- sampling ------------------------------------------------------------------------------------

    /// Sample the texture bound on `unit` for the active-state target.
    pub fn sample_bound(&mut self, unit: u32, u: f32, v: f32, lod: f32) -> GlResult<Rgba8> {
        let active = self.active_unit;
        let result = (|| {
            let target = self
                .bound_textures
                .get(&unit)
                .and_then(|m| {
                    m.get(&GL_TEXTURE_2D)
                        .or_else(|| m.get(&GL_TEXTURE_3D))
                        .or_else(|| m.get(&GL_TEXTURE_1D))
                        .or_else(|| m.values().next())
                })
                .copied()
                .unwrap_or(0);
            if target == 0 {
                return Err(GlError::invalid_operation(format!(
                    "no texture bound on unit {unit} to sample"
                )));
            }
            self.sample_texture_id_at(target, u, v, 0.5, lod, Some(unit))
        })();
        let _ = active;
        self.finish(result)
    }

    /// Queue-free sampling (used by the fragment evaluator in `gl_fbo`).
    #[must_use]
    pub fn sample_bound_at(&self, unit: u32, u: f32, v: f32, lod: f32) -> GlResult<Rgba8> {
        let target = self
            .bound_textures
            .get(&unit)
            .and_then(|m| {
                m.get(&GL_TEXTURE_2D)
                    .or_else(|| m.get(&GL_TEXTURE_3D))
                    .or_else(|| m.get(&GL_TEXTURE_1D))
                    .or_else(|| m.values().next())
            })
            .copied()
            .unwrap_or(0);
        if target == 0 {
            return Err(GlError::invalid_operation(format!(
                "no texture bound on unit {unit} to sample"
            )));
        }
        self.sample_texture_id_at(target, u, v, 0.5, lod, Some(unit))
    }

    pub fn sample_texture_id(&mut self, id: u32, u: f32, v: f32, lod: f32) -> GlResult<Rgba8> {
        let result = self.sample_texture_id_at(id, u, v, 0.5, lod, None);
        self.finish(result)
    }

    fn sample_texture_id_at(
        &self,
        id: u32,
        u: f32,
        v: f32,
        w: f32,
        lod: f32,
        unit: Option<u32>,
    ) -> GlResult<Rgba8> {
        let tex = self
            .textures
            .get(&id)
            .ok_or_else(|| GlError::invalid_operation(format!("texture {id} is not live")))?;
        let params = match unit {
            Some(unit) => self.effective_params(tex, unit),
            None => tex.params,
        };
        Ok(sample_with_params(tex, &params, u, v, w, lod))
    }

    fn effective_params(&self, tex: &GlTexture, unit: u32) -> GlSamplerParams {
        if let Some(&sid) = self.bound_samplers.get(&unit) {
            if sid != 0 {
                if let Some(obj) = self.samplers.get(&sid) {
                    return obj.params;
                }
            }
        }
        tex.params
    }

    // -- readback of texture levels ---------------------------------------------------------------------

    pub fn get_tex_image(
        &mut self,
        target: u32,
        level: i32,
        format: u32,
        ty: u32,
    ) -> GlResult<Vec<u8>> {
        let result = (|| {
            let bound = self.bound_texture(target);
            if bound == 0 {
                return Err(GlError::invalid_operation(format!(
                    "no texture bound to target {:#06x} for GetTexImage",
                    target
                )));
            }
            if level < 0 {
                return Err(GlError::invalid_value(
                    "GetTexImage level must be non-negative",
                ));
            }
            let store = self.pixel_store;
            let tex = self
                .textures
                .get(&bound)
                .ok_or_else(|| GlError::invalid_operation("bound texture is missing"))?;
            let (_, img) = find_level_image(tex, level as u32).ok_or_else(|| {
                GlError::invalid_operation(format!("GetTexImage level {level} is not defined"))
            })?;
            pack_image(img, format, ty, &store)
        })();
        self.finish(result)
    }

    /// Decoded RGBA texels of one level image (slice 0), primary target.
    pub fn texture_level_pixels(&self, id: u32, level: u32, layer: i32) -> GlResult<Vec<Rgba8>> {
        let tex = self
            .textures
            .get(&id)
            .ok_or_else(|| GlError::invalid_operation(format!("texture {id} is not live")))?;
        let img = if layer == 0 {
            find_level_image(tex, level).map(|(_, i)| i)
        } else {
            tex.images.values().find(|_| false)
        };
        let img = img.ok_or_else(|| {
            GlError::invalid_operation(format!("texture {id} level {level} is not defined"))
        })?;
        Ok(img.decode_rgba()[..(img.width * img.height) as usize].to_vec())
    }

    /// Build a `gfx_tex::Texture` (RGBA8, full chain) from a GL texture for
    /// the `GraphicsDevice` bridge. Missing levels are transparent-filled
    /// at their chain dimensions.
    pub fn to_gfx_texture(&self, id: u32) -> GlResult<Texture> {
        let tex = self
            .textures
            .get(&id)
            .ok_or_else(|| GlError::invalid_operation(format!("texture {id} is not live")))?;
        if tex.width == 0 || tex.height == 0 {
            return Err(GlError::invalid_operation(format!(
                "texture {id} has no base image to convert"
            )));
        }
        let full = mip_chain_count(tex.width, tex.height, 1);
        let mut levels = Vec::new();
        for lod in 0..full {
            let (lw, lh) = (mip_dim(tex.width, lod), mip_dim(tex.height, lod));
            let mut data = vec![0u8; (lw * lh * 4) as usize];
            if let Some((_, img)) = find_level_image(tex, lod) {
                for (i, c) in img
                    .decode_rgba()
                    .into_iter()
                    .take((lw * lh) as usize)
                    .enumerate()
                {
                    data[i * 4..i * 4 + 4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
                }
            }
            levels.push(MipLevel::new(lw, lh, data));
        }
        Ok(Texture {
            width: tex.width,
            height: tex.height,
            format: gfx_tex::Format::Rgba8,
            levels,
        })
    }
}

pub(crate) fn sample_with_params(
    tex: &GlTexture,
    params: &GlSamplerParams,
    u: f32,
    v: f32,
    w: f32,
    lod: f32,
) -> Rgba8 {
    let base = params.base_level.max(0) as u32;
    let available = chain_levels(tex, base);
    if available == 0 {
        return Rgba8::TRANSPARENT;
    }
    let deepest = base + available - 1;
    let max_level = (params.max_level.max(0) as u32).min(deepest);
    let is_1d = tex
        .bound_target
        .is_some_and(|t| normalize_texture_target(t) == GL_TEXTURE_1D);
    let fetch = |level: u32, bilinear: bool, uu: f32, vv: f32| -> Rgba8 {
        let Some((_, img)) = find_level_image(tex, level) else {
            return Rgba8::TRANSPARENT;
        };
        if bilinear {
            fetch_bilinear(img, uu, vv, w, params, is_1d)
        } else {
            fetch_nearest(img, uu, vv, w, params, is_1d)
        }
    };
    let sampled = if !params.min_filter.is_mipmap() {
        fetch(base, !params.min_filter.uses_nearest_base(), u, v)
    } else {
        let requested = if lod.is_nan() { 0.0 } else { lod };
        let biased = requested + params.lod_bias;
        let clamped = biased.clamp(params.min_lod, params.max_lod);
        let level_f = clamped.clamp(base as f32, max_level as f32);
        if params.min_filter.uses_linear_levels() {
            let lo = level_f.floor();
            let frac = level_f - lo;
            let l0 = lo as u32;
            let l1 = (l0 + 1).min(max_level);
            let a = fetch(l0, !params.min_filter.uses_nearest_base(), u, v);
            if l0 == l1 || frac <= 0.0 {
                a
            } else {
                let b = fetch(l1, !params.min_filter.uses_nearest_base(), u, v);
                a.lerp(b, frac)
            }
        } else {
            let level = level_f.round() as u32;
            fetch(level, !params.min_filter.uses_nearest_base(), u, v)
        }
    };
    apply_swizzle(sampled, params)
}

fn border_rgba(params: &GlSamplerParams) -> Rgba8 {
    Rgba8::from_f32(
        params.border_color[0],
        params.border_color[1],
        params.border_color[2],
        params.border_color[3],
    )
}

fn apply_swizzle(color: Rgba8, params: &GlSamplerParams) -> Rgba8 {
    let channels = [color.r, color.g, color.b, color.a];
    let pick = |code: u32| -> u8 {
        match code {
            GL_RED => channels[0],
            GL_GREEN => channels[1],
            GL_BLUE => channels[2],
            GL_ALPHA => channels[3],
            GL_ONE => 255,
            GL_ZERO => 0,
            _ => channels[0],
        }
    };
    Rgba8::new(
        pick(params.swizzle[0]),
        pick(params.swizzle[1]),
        pick(params.swizzle[2]),
        pick(params.swizzle[3]),
    )
}

fn fetch_texel(
    img: &GlImage,
    ix: i32,
    iy: i32,
    iz: i32,
    params: &GlSamplerParams,
    border: Rgba8,
) -> Rgba8 {
    let (Some(x), Some(y), Some(z)) = (
        wrap_texel_index(ix, img.width, params.wrap_s),
        wrap_texel_index(iy, img.height, params.wrap_t),
        wrap_texel_index(iz, img.depth.max(1), params.wrap_r),
    ) else {
        return border;
    };
    img.texel(x, y, z)
}

fn fetch_nearest(
    img: &GlImage,
    u: f32,
    v: f32,
    w: f32,
    params: &GlSamplerParams,
    is_1d: bool,
) -> Rgba8 {
    let ix = (u * img.width as f32).floor() as i32;
    let iy = if is_1d {
        0
    } else {
        (v * img.height as f32).floor() as i32
    };
    let iz = (w * img.depth.max(1) as f32).floor() as i32;
    fetch_texel(img, ix, iy, iz, params, border_rgba(params))
}

fn fetch_bilinear(
    img: &GlImage,
    u: f32,
    v: f32,
    w: f32,
    params: &GlSamplerParams,
    is_1d: bool,
) -> Rgba8 {
    let fx = u * img.width as f32 - 0.5;
    let fy = v * img.height as f32 - 0.5;
    let x0 = fx.floor() as i32;
    let y0 = if is_1d { 0 } else { fy.floor() as i32 };
    let tx = (fx - fx.floor()).clamp(0.0, 1.0);
    let ty = if is_1d {
        0.0
    } else {
        (fy - fy.floor()).clamp(0.0, 1.0)
    };
    let iz = (w * img.depth.max(1) as f32).floor() as i32;
    let border = border_rgba(params);
    let c00 = fetch_texel(img, x0, y0, iz, params, border);
    let c10 = fetch_texel(img, x0 + 1, y0, iz, params, border);
    let c01 = fetch_texel(img, x0, y0 + 1, iz, params, border);
    let c11 = fetch_texel(img, x0 + 1, y0 + 1, iz, params, border);
    let blend = |a: u8, b: u8, c: u8, d: u8| -> u8 {
        let a = f32::from(a);
        let b = f32::from(b);
        let c = f32::from(c);
        let d = f32::from(d);
        let val =
            a * (1.0 - tx) * (1.0 - ty) + b * tx * (1.0 - ty) + c * (1.0 - tx) * ty + d * tx * ty;
        val.round().clamp(0.0, 255.0) as u8
    };
    Rgba8::new(
        blend(c00.r, c10.r, c01.r, c11.r),
        blend(c00.g, c10.g, c01.g, c11.g),
        blend(c00.b, c10.b, c01.b, c11.b),
        blend(c00.a, c10.a, c01.a, c11.a),
    )
}

fn pack_image(
    img: &GlImage,
    format: u32,
    ty: u32,
    store: &crate::gl::GlPixelStore,
) -> GlResult<Vec<u8>> {
    if store.pack_lsb_first {
        return Err(GlError::unsupported(
            "GL_PACK_LSB_FIRST=GL_TRUE has no CPU encode path; set it to GL_FALSE",
        ));
    }
    let comps = client_components(format)?;
    let cbytes = match ty {
        GL_BYTE | GL_UNSIGNED_BYTE => 1usize,
        GL_SHORT | GL_UNSIGNED_SHORT | GL_HALF_FLOAT => 2,
        GL_INT | GL_UNSIGNED_INT | GL_FLOAT => 4,
        GL_UNSIGNED_SHORT_5_6_5 => 2,
        other => {
            return Err(GlError::unsupported(format!(
                "client pixel type {other:#06x} has no CPU encode path for GetTexImage/ReadPixels; use UNSIGNED_BYTE, UNSIGNED_SHORT or FLOAT"
            )));
        }
    };
    if ty == GL_HALF_FLOAT {
        return Err(GlError::unsupported(
            "GL_HALF_FLOAT GetTexImage/ReadPixels encode has no CPU path; use FLOAT or UNSIGNED_BYTE",
        ));
    }
    let bpp = if ty == GL_UNSIGNED_SHORT_5_6_5 {
        2
    } else {
        comps * cbytes
    };
    let row_texels = if store.pack_row_length > 0 {
        store.pack_row_length as usize
    } else {
        img.width as usize
    };
    let row_bytes = align_up_usize(row_texels * bpp, store.pack_alignment.max(1) as usize);
    let header = store.pack_skip_rows.max(0) as usize * row_bytes;
    let depth = img.depth.max(1) as usize;
    let total = header + depth * (img.height.max(1) as usize) * row_bytes;
    let mut out = vec![0u8; total];
    for slice in 0..depth {
        for y in 0..img.height {
            for x in 0..img.width {
                let at = header
                    + slice * (img.height.max(1) as usize) * row_bytes
                    + y as usize * row_bytes
                    + (store.pack_skip_pixels.max(0) as usize + x as usize) * bpp;
                if ty == GL_UNSIGNED_SHORT_5_6_5 {
                    let c = img.texel(x, y, slice as u32);
                    let word = ((u32::from(c.r) >> 3) << 11)
                        | ((u32::from(c.g) >> 2) << 5)
                        | (u32::from(c.b) >> 3);
                    out[at..at + 2].copy_from_slice(&(word as u16).to_le_bytes());
                    continue;
                }
                let values = texel_components(img, x, y, slice as u32, format);
                for (i, value) in values.iter().enumerate() {
                    let dst = at + i * cbytes;
                    let bytes = encode_component(*value, ty);
                    let mut bytes = bytes.to_vec();
                    if store.pack_swap_bytes && cbytes > 1 {
                        bytes.reverse();
                    }
                    out[dst..dst + cbytes].copy_from_slice(&bytes[..cbytes]);
                }
            }
        }
    }
    Ok(out)
}

pub(crate) fn texel_components(img: &GlImage, x: u32, y: u32, z: u32, format: u32) -> Vec<f32> {
    let c = img.texel(x, y, z);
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
        GL_DEPTH_COMPONENT => vec![img.depth_at(x, y, z)],
        GL_STENCIL_INDEX => vec![stencil_at(img, x, y, z)],
        _ => vec![n(c.r), n(c.g), n(c.b), n(c.a)],
    }
}

pub(crate) fn stencil_at(img: &GlImage, x: u32, y: u32, z: u32) -> f32 {
    let w = img.width.max(1) as usize;
    let h = img.height.max(1) as usize;
    let i = (z as usize * h + y as usize) * w + x as usize;
    match &img.storage {
        GlImageStorage::Stencil(v) => f32::from(v.get(i).copied().unwrap_or(0)) / 255.0,
        GlImageStorage::DepthStencil { stencil, .. } => {
            f32::from(stencil.get(i).copied().unwrap_or(0)) / 255.0
        }
        _ => 0.0,
    }
}

fn encode_component(value: f32, ty: u32) -> Vec<u8> {
    let v = value.clamp(0.0, 1.0);
    match ty {
        GL_UNSIGNED_BYTE => vec![(v * 255.0).round() as u8],
        GL_BYTE => vec![((v * 255.0).round() as u8) as i8 as u8],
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with_2x2() -> (GlContext, u32) {
        let mut ctx = GlContext::new(8, 8);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        let data: Vec<u8> = vec![
            255, 0, 0, 255, // bottom-left red
            0, 255, 0, 255, // bottom-right green
            0, 0, 255, 255, // top-left blue
            255, 255, 255, 255, // top-right white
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
        (ctx, id)
    }

    #[test]
    fn upload_and_nearest_linear_samples() {
        let (mut ctx, id) = ctx_with_2x2();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 0.25, 0.25, 0.0).unwrap(),
            Rgba8::RED
        );
        assert_eq!(
            ctx.sample_texture_id(id, 0.75, 0.25, 0.0).unwrap(),
            Rgba8::GREEN
        );
        assert_eq!(
            ctx.sample_texture_id(id, 0.25, 0.75, 0.0).unwrap(),
            Rgba8::BLUE
        );
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR as i32)
            .unwrap();
        let centre = ctx.sample_texture_id(id, 0.5, 0.5, 0.0).unwrap();
        assert!(
            (127..=128).contains(&centre.r) && (127..=128).contains(&centre.g),
            "{centre:?}"
        );
        assert_eq!(centre.a, 255);
    }

    #[test]
    fn wrap_modes_repeat_mirror_clamp_border() {
        let (mut ctx, id) = ctx_with_2x2();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_REPEAT as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 1.25, 0.25, 0.0).unwrap(),
            Rgba8::RED
        );
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_MIRRORED_REPEAT as i32)
            .unwrap();
        // u=1.25 mirrored -> texel x=1 (green) at v bottom.
        assert_eq!(
            ctx.sample_texture_id(id, 1.25, 0.25, 0.0).unwrap(),
            Rgba8::GREEN
        );
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 5.0, 0.25, 0.0).unwrap(),
            Rgba8::GREEN
        );
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_BORDER as i32)
            .unwrap();
        ctx.tex_parameterfv(
            GL_TEXTURE_2D,
            GL_TEXTURE_BORDER_COLOR,
            &[0.0, 1.0, 0.0, 1.0],
        )
        .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 5.0, 0.25, 0.0).unwrap(),
            Rgba8::GREEN
        );
    }

    #[test]
    fn mipmap_generation_and_trilinear() {
        let (mut ctx, id) = ctx_with_2x2();
        ctx.generate_mipmap(GL_TEXTURE_2D).unwrap();
        let tex = ctx.textures.get(&id).unwrap();
        assert_eq!(tex.images.len(), 2, "level0 + generated 1x1");
        ctx.tex_parameteri(
            GL_TEXTURE_2D,
            GL_TEXTURE_MIN_FILTER,
            GL_LINEAR_MIPMAP_LINEAR as i32,
        )
        .unwrap();
        let c = ctx.sample_texture_id(id, 0.5, 0.5, 1.0).unwrap();
        // 1x1 mip is the average (127,127,127,255) within rounding.
        assert!(
            (126..=129).contains(&c.r) && (126..=129).contains(&c.g) && (126..=129).contains(&c.b),
            "{c:?}"
        );
        assert_eq!(c.a, 255);
    }

    #[test]
    fn subimage_storage_and_compressed_paths() {
        let mut ctx = GlContext::new(4, 4);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        ctx.tex_storage_2d(GL_TEXTURE_2D, 1, GL_RGBA8, 2, 2)
            .unwrap();
        // TexImage on immutable storage is a precise error.
        let err = ctx
            .tex_image_2d(
                GL_TEXTURE_2D,
                0,
                GL_RGBA8,
                2,
                2,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                Some(&[0; 16]),
            )
            .unwrap_err();
        assert!(err.message.contains("immutable"), "{err}");
        // SubImage works on immutable storage.
        ctx.tex_sub_image_2d(
            GL_TEXTURE_2D,
            0,
            1,
            0,
            1,
            1,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            &[255, 0, 0, 255],
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 0.75, 0.25, 0.0).unwrap(),
            Rgba8::RED
        );

        // BC1 upload decodes, ETC is a precise rejection (never black).
        let mut bc1 = [0u8; 8];
        bc1[0..2].copy_from_slice(&0xF800u16.to_le_bytes());
        bc1[2..4].copy_from_slice(&0xF800u16.to_le_bytes());
        let id2 = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id2).unwrap();
        ctx.compressed_tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_COMPRESSED_RGBA_S3TC_DXT1_EXT,
            4,
            4,
            0,
            &bc1,
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id2, 0.5, 0.5, 0.0).unwrap(),
            Rgba8::RED
        );
        let err = ctx
            .compressed_tex_image_2d(GL_TEXTURE_2D, 1, GL_ETC1_RGB8_OES, 4, 4, 0, &[0u8; 8])
            .unwrap_err();
        assert_eq!(err.code, GL_INVALID_ENUM, "{err}");
        assert!(err.message.contains("ETC1"), "{err}");
        // Short compressed data is rejected with sizes.
        assert!(
            ctx.compressed_tex_image_2d(
                GL_TEXTURE_2D,
                1,
                GL_COMPRESSED_RGBA_S3TC_DXT1_EXT,
                4,
                4,
                0,
                &[0u8; 4]
            )
            .is_err()
        );
    }

    #[test]
    fn sampler_object_overrides_texture_params() {
        let (mut ctx, id) = ctx_with_2x2();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE as i32)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        let s = ctx.gen_samplers(1).unwrap()[0];
        ctx.sampler_parameteri(s, GL_TEXTURE_WRAP_S, GL_REPEAT as i32)
            .unwrap();
        ctx.sampler_parameteri(s, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        ctx.bind_sampler(0, s).unwrap();
        // Sampler repeat wins over texture clamp.
        assert_eq!(ctx.sample_bound_at(0, 1.25, 0.25, 0.0).unwrap(), Rgba8::RED);
        ctx.bind_sampler(0, 0).unwrap();
        assert_eq!(
            ctx.sample_bound_at(0, 1.25, 0.25, 0.0).unwrap(),
            Rgba8::GREEN
        );
        let _ = id;
    }

    #[test]
    fn pixel_store_alignment_row_length() {
        let mut ctx = GlContext::new(4, 4);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        ctx.pixel_storei(GL_UNPACK_ALIGNMENT, 4).unwrap();
        ctx.pixel_storei(GL_UNPACK_ROW_LENGTH, 4).unwrap();
        // 2x1 RGB rows padded to 4 texels (12 bytes at alignment 4).
        let mut data = vec![255, 0, 0, 0, 255, 0];
        data.resize(12, 0xEE);
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_RGB8,
            2,
            1,
            0,
            GL_RGB,
            GL_UNSIGNED_BYTE,
            Some(&data),
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 0.25, 0.5, 0.0).unwrap(),
            Rgba8::RED
        );
        assert_eq!(
            ctx.sample_texture_id(id, 0.75, 0.5, 0.0).unwrap(),
            Rgba8::GREEN
        );
        assert!(ctx.pixel_storei(GL_UNPACK_ALIGNMENT, 3).is_err());
        assert!(ctx.pixel_storei(GL_UNPACK_LSB_FIRST, 1).is_err());
    }

    #[test]
    fn copy_tex_from_default_framebuffer() {
        let mut ctx = GlContext::new(4, 4);
        ctx.default_framebuffer.set_texel(1, 0, Rgba8::BLUE);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        ctx.copy_tex_image_2d(GL_TEXTURE_2D, 0, GL_RGBA8, 2, 1, 0, 0, 0)
            .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 0.75, 0.5, 0.0).unwrap(),
            Rgba8::BLUE
        );
    }

    #[test]
    fn formats_red_luminance_depth() {
        let mut ctx = GlContext::new(4, 4);
        let id = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id).unwrap();
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_RED,
            1,
            1,
            0,
            GL_LUMINANCE,
            GL_UNSIGNED_BYTE,
            Some(&[200]),
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        assert_eq!(
            ctx.sample_texture_id(id, 0.5, 0.5, 0.0).unwrap(),
            Rgba8::rgb(200, 0, 0)
        );
        // Depth texture.
        let id2 = ctx.gen_textures(1).unwrap()[0];
        ctx.bind_texture(GL_TEXTURE_2D, id2).unwrap();
        ctx.tex_image_2d(
            GL_TEXTURE_2D,
            0,
            GL_DEPTH_COMPONENT24,
            1,
            1,
            0,
            GL_DEPTH_COMPONENT,
            GL_FLOAT,
            Some(&0.5f32.to_le_bytes()),
        )
        .unwrap();
        ctx.tex_parameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST as i32)
            .unwrap();
        let d = ctx.sample_texture_id(id2, 0.5, 0.5, 0.0).unwrap();
        assert!((126..=129).contains(&d.r), "{d:?}");
    }
}
