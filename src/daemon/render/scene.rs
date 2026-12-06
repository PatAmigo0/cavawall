//! What the bar program draws with, as plain data: its uniforms, storage
//! buffers and textures. Cavawall's own GL takes them from here, and so does
//! the Hyprland plugin, so neither path reads the other's state back

use std::ffi::CStr;

/// A uniform's value, by its GLSL type
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Float(f32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
    /// Ints and samplers, which name a texture unit
    Int(i32),
}

/// One uniform, by the name the shaders declare
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Uniform {
    pub name: &'static CStr,
    pub value: Value,
}

impl Uniform {
    pub const fn new(name: &'static CStr, value: Value) -> Self {
        Self { name, value }
    }
}

/// A texture's texel format
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// One 8-bit integer: the occluder mask of up to eight occluders
    R8ui,
    /// One 16-bit integer: the occluder mask past eight
    R16ui,
    /// The reveal image
    Rgba8,
}

/// A texture's contents, rows from the bottom up
pub struct Texture<'a> {
    pub unit: u32,
    pub format: Format,
    pub size: (u32, u32),
    pub data: &'a [u8],
}

/// Set `u` on `program`, which must be the one in use. A uniform the
/// program does not use is skipped, as compiled-out features leave them
///
/// # Safety
/// A GL context is current with `program` in use
pub unsafe fn set(program: u32, u: &Uniform) {
    // SAFETY: the caller guarantees the context; the name is NUL-terminated
    unsafe {
        let at = gl::GetUniformLocation(program, u.name.as_ptr());
        if at < 0 {
            return;
        }
        match u.value {
            Value::Float(v) => gl::Uniform1f(at, v),
            Value::Vec2([x, y]) => gl::Uniform2f(at, x, y),
            Value::Vec3([x, y, z]) => gl::Uniform3f(at, x, y, z),
            Value::Vec4([x, y, z, w]) => gl::Uniform4f(at, x, y, z, w),
            Value::Int(v) => gl::Uniform1i(at, v),
        }
    }
}

/// `u16`s as the bytes GL and the plugin read, native order
pub const fn u16_bytes(values: &[u16]) -> &[u8] {
    // SAFETY: u8 has no alignment or validity requirement, and the slice
    // covers exactly the u16s' own bytes
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), std::mem::size_of_val(values)) }
}

/// `f32` vectors as bytes, native order
pub const fn f32x4_bytes(values: &[[f32; 4]]) -> &[u8] {
    // SAFETY: as `u16_bytes`; [f32; 4] has no padding
    unsafe { std::slice::from_raw_parts(values.as_ptr().cast(), std::mem::size_of_val(values)) }
}
