use std::ffi::CStr;
use std::fmt;

use crate::gl;
use crate::gl::types::*;

/// A wrapper for a shader program id, with automatic lifetime management.
#[derive(Debug)]
pub struct ShaderProgram(GLuint);

#[derive(Copy, Clone, Debug)]
pub enum ShaderVersion {
    /// OpenGL 3.3 core shaders.
    Glsl3,

    /// OpenGL ES 2.0 shaders.
    Gles2,
}

impl ShaderVersion {
    // Header to which we concatenate the entire shader. The newlines are required.
    fn shader_header(&self) -> &'static str {
        match self {
            Self::Glsl3 => "#version 330 core\n",
            Self::Gles2 => "#version 100\n#define GLES2_RENDERER\n",
        }
    }
}

impl ShaderProgram {
    pub fn new(
        shader_version: ShaderVersion,
        shader_header: Option<&str>,
        vertex_shader: &'static str,
        fragment_shader: &'static str,
    ) -> Result<Self, ShaderError> {
        let vertex_shader =
            Shader::new(shader_version, shader_header, gl::VERTEX_SHADER, vertex_shader)?;
        let fragment_shader =
            Shader::new(shader_version, shader_header, gl::FRAGMENT_SHADER, fragment_shader)?;

        // SAFETY: OpenGL context is current on this thread.
        let program = unsafe { Self(gl::CreateProgram()) };

        let mut success: GLint = 0;
        // SAFETY: `program`, `vertex_shader`, and `fragment_shader` are valid GL handles on the
        // current context, and `&mut success` is a valid aligned output pointer.
        unsafe {
            gl::AttachShader(program.id(), vertex_shader.id());
            gl::AttachShader(program.id(), fragment_shader.id());
            gl::LinkProgram(program.id());
            gl::GetProgramiv(program.id(), gl::LINK_STATUS, &mut success);
        }

        if success != i32::from(gl::TRUE) {
            return Err(ShaderError::Link(get_program_info_log(program.id())));
        }

        Ok(program)
    }

    /// Get uniform location by name. Panic if failed.
    pub fn get_uniform_location(&self, name: &'static CStr) -> Result<GLint, ShaderError> {
        // SAFETY: `name` is a static NUL-terminated `CStr` and `self.0` is a live GL program.
        let ret = unsafe { gl::GetUniformLocation(self.id(), name.as_ptr()) };
        if ret == -1 {
            return Err(ShaderError::Uniform(name));
        }
        Ok(ret)
    }

    /// Get the shader program id.
    pub fn id(&self) -> GLuint {
        self.0
    }
}

impl Drop for ShaderProgram {
    fn drop(&mut self) {
        // SAFETY: OpenGL context is current when `ShaderProgram` is dropped; `self.0` is owned.
        unsafe { gl::DeleteProgram(self.0) }
    }
}

/// A wrapper for a shader id, with automatic lifetime management.
#[derive(Debug)]
struct Shader(GLuint);

impl Shader {
    fn new(
        shader_version: ShaderVersion,
        shader_header: Option<&str>,
        kind: GLenum,
        source: &'static str,
    ) -> Result<Self, ShaderError> {
        let version_header = shader_version.shader_header();
        let mut sources = Vec::<*const GLchar>::with_capacity(3);
        let mut lengths = Vec::<GLint>::with_capacity(3);
        sources.push(version_header.as_ptr().cast());
        lengths.push(version_header.len() as GLint);

        if let Some(shader_header) = shader_header {
            sources.push(shader_header.as_ptr().cast());
            lengths.push(shader_header.len() as GLint);
        }

        sources.push(source.as_ptr().cast());
        lengths.push(source.len() as GLint);

        // SAFETY: OpenGL context is current on this thread.
        let shader = unsafe { Self(gl::CreateShader(kind)) };

        let mut success: GLint = 0;
        // SAFETY: `sources` and `lengths` have identical length and point to live UTF-8 slices
        // whose lengths match `lengths`; `&mut success` is a valid output pointer.
        unsafe {
            gl::ShaderSource(
                shader.id(),
                lengths.len() as GLint,
                sources.as_ptr().cast(),
                lengths.as_ptr(),
            );
            gl::CompileShader(shader.id());
            gl::GetShaderiv(shader.id(), gl::COMPILE_STATUS, &mut success);
        }

        if success == GLint::from(gl::TRUE) {
            Ok(shader)
        } else {
            Err(ShaderError::Compile(get_shader_info_log(shader.id())))
        }
    }

    fn id(&self) -> GLuint {
        self.0
    }
}

impl Drop for Shader {
    fn drop(&mut self) {
        // SAFETY: OpenGL context is current when `Shader` is dropped; `self.0` is owned.
        unsafe { gl::DeleteShader(self.0) }
    }
}

fn read_info_log(max_length: GLint, fill: impl FnOnce(GLint, &mut GLint, *mut GLchar)) -> String {
    let Ok(capacity) = usize::try_from(max_length) else {
        return String::new();
    };
    if capacity == 0 {
        return String::new();
    }

    let mut actual_length: GLint = 0;
    let mut buf = vec![0u8; capacity];
    fill(max_length, &mut actual_length, buf.as_mut_ptr().cast());

    let len = usize::try_from(actual_length).unwrap_or(0).min(buf.len());
    buf.truncate(len);

    String::from_utf8_lossy(&buf).into_owned()
}

fn get_program_info_log(program: GLuint) -> String {
    // Get expected log length.
    let mut max_length: GLint = 0;
    // SAFETY: `program` is a valid GL program handle and `&mut max_length` is a valid out-pointer.
    unsafe {
        gl::GetProgramiv(program, gl::INFO_LOG_LENGTH, &mut max_length);
    }

    // Read the info log.
    read_info_log(max_length, |max_len, actual_len, ptr| {
        // SAFETY: `ptr` points to a zero-initialized buffer of `max_len` bytes owned by
        // `read_info_log`, and `actual_len` is a valid mutable `GLint` reference.
        unsafe {
            gl::GetProgramInfoLog(program, max_len, actual_len, ptr);
        }
    })
}

fn get_shader_info_log(shader: GLuint) -> String {
    // Get expected log length.
    let mut max_length: GLint = 0;
    // SAFETY: `shader` is a valid GL shader handle and `&mut max_length` is a valid out-pointer.
    unsafe {
        gl::GetShaderiv(shader, gl::INFO_LOG_LENGTH, &mut max_length);
    }

    // Read the info log.
    read_info_log(max_length, |max_len, actual_len, ptr| {
        // SAFETY: `ptr` points to a zero-initialized buffer of `max_len` bytes owned by
        // `read_info_log`, and `actual_len` is a valid mutable `GLint` reference.
        unsafe {
            gl::GetShaderInfoLog(shader, max_len, actual_len, ptr);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_info_log_handles_non_positive_and_clamped_lengths() {
        assert_eq!(read_info_log(0, |_, _, _| panic!("should not invoke GL on zero length")), "");
        assert_eq!(
            read_info_log(-1, |_, _, _| panic!("should not invoke GL on negative length")),
            ""
        );

        let ok = read_info_log(16, |_max_len, actual_len, ptr| {
            let msg = b"compile ok";
            // SAFETY: `ptr` points to a 16-byte buffer, larger than `msg.len()` (10).
            unsafe {
                std::ptr::copy_nonoverlapping(msg.as_ptr(), ptr.cast::<u8>(), msg.len());
            }
            *actual_len = msg.len() as GLint;
        });
        assert_eq!(ok, "compile ok");

        let neg_actual = read_info_log(8, |_max_len, actual_len, _ptr| {
            *actual_len = -5;
        });
        assert_eq!(neg_actual, "");

        let clamped = read_info_log(4, |_max_len, actual_len, ptr| {
            let msg = b"abcd";
            // SAFETY: `ptr` points to a 4-byte buffer matching `msg.len()` (4).
            unsafe {
                std::ptr::copy_nonoverlapping(msg.as_ptr(), ptr.cast::<u8>(), msg.len());
            }
            *actual_len = 64;
        });
        assert_eq!(clamped, "abcd");

        let partial_overreport = read_info_log(4, |_max_len, actual_len, ptr| {
            let msg = b"hi";
            // SAFETY: `ptr` points to a 4-byte buffer, larger than `msg.len()` (2).
            unsafe {
                std::ptr::copy_nonoverlapping(msg.as_ptr(), ptr.cast::<u8>(), msg.len());
            }
            *actual_len = 64;
        });
        assert_eq!(partial_overreport, "hi\0\0");
    }
}

#[derive(Debug)]
pub enum ShaderError {
    /// Error compiling shader.
    Compile(String),

    /// Error linking shader.
    Link(String),

    /// Error getting uniform location.
    Uniform(&'static CStr),
}

impl std::error::Error for ShaderError {}

impl fmt::Display for ShaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Compile(reason) => write!(f, "Failed compiling shader: {reason}"),
            Self::Link(reason) => write!(f, "Failed linking shader: {reason}"),
            Self::Uniform(name) => write!(f, "Failed to get uniform location of {name:?}"),
        }
    }
}
