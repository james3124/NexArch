# Shader assets

Cooked shader blobs and DXBC translation fixtures are stored here at runtime.
The shader translator in `crates/graphics/src/shaders.rs` consumes DXBC bytes;
it never requires external GPU shader compilers.
