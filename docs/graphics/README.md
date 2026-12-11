# Windows graphics translation

`crates/graphics` translates Windows graphics commands to the CPU renderer.
There is no Vulkan or OpenGL ES backend and no GPU dependency.

- D3D9/10/11/12 command translators map a documented subset of tokens to
  `D3DCommand`; unsupported tokens return `NexError::Unsupported`.
- `ShaderTranslator` reads DXBC chunks and lowers supported tokens into a
  `gfx_shade::MaterialKey`; unsupported tokens are rejected explicitly.
- `GraphicsDevice<S: Surface>` batches commands into a frame on the existing
  `gfx_engine::Device`, which rasterizes and shades on the CPU and posts damage
  to the surface.

Texture, buffer and framebuffer helpers live in the matching modules. The
renderer's locked interfaces are in `cpu/docs/CONTRACTS.md`; this layer only
consumes them.
