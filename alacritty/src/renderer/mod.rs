use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::{CStr, CString};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fmt, ptr};

use ahash::RandomState;
use crossfont::Metrics;
use glutin::context::{ContextApi, GlContext, PossiblyCurrentContext};
use glutin::display::{GetGlDisplay, GlDisplay};
use log::{LevelFilter, debug, info};
use unicode_width::UnicodeWidthChar;

use alacritty_terminal::index::Point;
use alacritty_terminal::term::cell::Flags;

use crate::config::debug::RendererPreference;
use crate::display::SizeInfo;
use crate::display::color::Rgb;
use crate::display::content::RenderableCell;
use crate::gl;
use crate::layout::Rect;
use crate::renderer::rects::{RectRenderer, RenderRect};
use crate::renderer::shader::ShaderError;

pub mod platform;
pub mod rects;
mod shader;
mod text;

pub use text::{GlyphCache, LoaderApi};

use shader::ShaderVersion;
use text::{Gles2Renderer, Glsl3Renderer, TextRenderer};

/// Whether the OpenGL functions have been loaded.
pub static GL_FUNS_LOADED: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
pub enum Error {
    /// Shader error.
    Shader(ShaderError),

    /// Other error.
    Other(String),
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Shader(err) => err.source(),
            Error::Other(_) => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Shader(err) => {
                write!(f, "There was an error initializing the shaders: {err}")
            },
            Error::Other(err) => {
                write!(f, "{err}")
            },
        }
    }
}

impl From<ShaderError> for Error {
    fn from(val: ShaderError) -> Self {
        Error::Shader(val)
    }
}

impl From<String> for Error {
    fn from(val: String) -> Self {
        Error::Other(val)
    }
}

#[derive(Debug)]
enum TextRendererProvider {
    Gles2(Gles2Renderer),
    Glsl3(Glsl3Renderer),
}

/// Renderer for the terminals of a window.
///
/// Terminals are rendered to the entire window, with the viewport and projection of the last
/// [`Self::resize`]. Only between [`Self::begin_pane`] and [`Self::end_pane`] everything is
/// rendered to the rectangle of a pane instead.
#[derive(Debug)]
pub struct Renderer {
    text_renderer: TextRendererProvider,
    rect_renderer: RectRenderer,
    robustness: bool,

    /// Offset of the pane which is rendered currently.
    offset: RenderOffset,
}

/// Wrapper around gl::GetString with error checking and reporting.
fn gl_get_string(
    string_id: gl::types::GLenum,
    description: &str,
) -> Result<Cow<'static, str>, Error> {
    unsafe {
        let string_ptr = gl::GetString(string_id);
        match gl::GetError() {
            gl::NO_ERROR if !string_ptr.is_null() => {
                Ok(CStr::from_ptr(string_ptr as *const _).to_string_lossy())
            },
            gl::INVALID_ENUM => {
                Err(format!("OpenGL error requesting {description}: invalid enum").into())
            },
            error_id => Err(format!("OpenGL error {error_id} requesting {description}").into()),
        }
    }
}

/// Offset of a pane from the origin of its window.
///
/// This uses the window coordinates of OpenGL, which have their origin in the bottom-left corner.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub struct RenderOffset {
    pub x: i32,
    pub y: i32,
}

impl RenderOffset {
    /// Offset of a pane's rectangle inside of a window with the supplied height.
    pub fn new(rect: Rect, window_height: u32) -> Self {
        let to_offset = |pixels: u32| i32::try_from(pixels).unwrap_or(i32::MAX);

        // Distance between the bottom of the pane and the bottom of the window.
        let bottom = rect.y.saturating_add(rect.height);
        let y = window_height.saturating_sub(bottom);

        Self { x: to_offset(rect.x), y: to_offset(y) }
    }
}

/// Viewport for rendering the cells of a terminal, which excludes its padding.
///
/// Returns the position of the viewport followed by its width and height.
fn cell_viewport(size: &SizeInfo, offset: RenderOffset) -> [i32; 4] {
    [
        offset.x.saturating_add(size.padding_x() as i32),
        offset.y.saturating_add(size.padding_y() as i32),
        size.width() as i32 - 2 * size.padding_x() as i32,
        size.height() as i32 - 2 * size.padding_y() as i32,
    ]
}

/// Viewport for rendering the rectangles of a terminal, which includes its padding.
///
/// Returns the position of the viewport followed by its width and height.
fn rect_viewport(size: &SizeInfo, offset: RenderOffset) -> [i32; 4] {
    [offset.x, offset.y, size.width() as i32, size.height() as i32]
}

/// Check if a viewport has room for rendering anything.
fn is_drawable([_, _, width, height]: [i32; 4]) -> bool {
    width > 0 && height > 0
}

impl Renderer {
    /// Create a new renderer.
    ///
    /// This will automatically pick between the GLES2 and GLSL3 renderer based on the GPU's
    /// supported OpenGL version.
    pub fn new(
        context: &PossiblyCurrentContext,
        renderer_preference: Option<RendererPreference>,
    ) -> Result<Self, Error> {
        // We need to load OpenGL functions once per instance, but only after we make our context
        // current due to WGL limitations.
        if !GL_FUNS_LOADED.swap(true, Ordering::Relaxed) {
            let gl_display = context.display();
            gl::load_with(|symbol| {
                let symbol = CString::new(symbol).unwrap();
                gl_display.get_proc_address(symbol.as_c_str()).cast()
            });
        }

        let shader_version = gl_get_string(gl::SHADING_LANGUAGE_VERSION, "shader version")?;
        let gl_version = gl_get_string(gl::VERSION, "OpenGL version")?;
        let renderer = gl_get_string(gl::RENDERER, "renderer version")?;

        info!("Running on {renderer}");
        info!("OpenGL version {gl_version}, shader_version {shader_version}");

        // Check if robustness is supported.
        let robustness = Self::supports_robustness();

        let is_gles_context = matches!(context.context_api(), ContextApi::Gles(_));

        // Use the config option to enforce a particular renderer configuration.
        let (use_glsl3, allow_dsb) = match renderer_preference {
            Some(RendererPreference::Glsl3) => (true, true),
            Some(RendererPreference::Gles2) => (false, true),
            Some(RendererPreference::Gles2Pure) => (false, false),
            None => (shader_version.as_ref() >= "3.3" && !is_gles_context, true),
        };

        let (text_renderer, rect_renderer) = if use_glsl3 {
            let text_renderer = TextRendererProvider::Glsl3(Glsl3Renderer::new()?);
            let rect_renderer = RectRenderer::new(ShaderVersion::Glsl3)?;
            (text_renderer, rect_renderer)
        } else {
            let text_renderer =
                TextRendererProvider::Gles2(Gles2Renderer::new(allow_dsb, is_gles_context)?);
            let rect_renderer = RectRenderer::new(ShaderVersion::Gles2)?;
            (text_renderer, rect_renderer)
        };

        // Enable debug logging for OpenGL as well.
        if log::max_level() >= LevelFilter::Debug && GlExtensions::contains("GL_KHR_debug") {
            debug!("Enabled debug logging for OpenGL");
            unsafe {
                gl::Enable(gl::DEBUG_OUTPUT);
                gl::Enable(gl::DEBUG_OUTPUT_SYNCHRONOUS);
                gl::DebugMessageCallback(Some(gl_debug_log), ptr::null_mut());
            }
        }

        Ok(Self { text_renderer, rect_renderer, robustness, offset: Default::default() })
    }

    pub fn draw_cells<I: Iterator<Item = RenderableCell>>(
        &mut self,
        size_info: &SizeInfo,
        glyph_cache: &mut GlyphCache,
        cells: I,
    ) {
        match &mut self.text_renderer {
            TextRendererProvider::Gles2(renderer) => {
                renderer.draw_cells(size_info, glyph_cache, cells)
            },
            TextRendererProvider::Glsl3(renderer) => {
                renderer.draw_cells(size_info, glyph_cache, cells)
            },
        }
    }

    /// Draw a string in a variable location. Used for printing the render timer, warnings and
    /// errors.
    pub fn draw_string(
        &mut self,
        point: Point<usize>,
        fg: Rgb,
        bg: Rgb,
        string_chars: impl Iterator<Item = char>,
        size_info: &SizeInfo,
        glyph_cache: &mut GlyphCache,
    ) {
        let mut wide_char_spacer = false;
        let cells = string_chars.enumerate().filter_map(|(i, character)| {
            let flags = if wide_char_spacer {
                wide_char_spacer = false;
                return None;
            } else if character.width() == Some(2) {
                // The spacer is always following the wide char.
                wide_char_spacer = true;
                Flags::WIDE_CHAR
            } else {
                Flags::empty()
            };

            Some(RenderableCell {
                point: Point::new(point.line, point.column + i),
                character,
                extra: None,
                flags,
                bg_alpha: 1.0,
                fg,
                bg,
                underline: fg,
            })
        });

        self.draw_cells(size_info, glyph_cache, cells);
    }

    pub fn with_loader<F, T>(&mut self, func: F) -> T
    where
        F: FnOnce(LoaderApi<'_>) -> T,
    {
        match &mut self.text_renderer {
            TextRendererProvider::Gles2(renderer) => renderer.with_loader(func),
            TextRendererProvider::Glsl3(renderer) => renderer.with_loader(func),
        }
    }

    /// Draw all rectangles simultaneously to prevent excessive program swaps.
    pub fn draw_rects(&mut self, size_info: &SizeInfo, metrics: &Metrics, rects: Vec<RenderRect>) {
        if rects.is_empty() {
            return;
        }

        // Prepare rect rendering state.
        unsafe {
            // Remove padding from viewport.
            let [x, y, width, height] = rect_viewport(size_info, self.offset);
            gl::Viewport(x, y, width, height);
            gl::BlendFuncSeparate(gl::SRC_ALPHA, gl::ONE_MINUS_SRC_ALPHA, gl::SRC_ALPHA, gl::ONE);
        }

        self.rect_renderer.draw(size_info, metrics, rects, self.offset);

        // Activate regular state again.
        unsafe {
            // Reset blending strategy.
            gl::BlendFunc(gl::SRC1_COLOR, gl::ONE_MINUS_SRC1_COLOR);

            // Restore viewport with padding.
            self.set_viewport(size_info);
        }
    }

    /// Fill the entire window with `color` and `alpha`, even if a pane was rendered last.
    pub fn clear_window(&self, color: Rgb, alpha: f32) {
        unsafe {
            gl::Disable(gl::SCISSOR_TEST);
        }

        self.clear(color, alpha);
    }

    /// Fill the window with `color` and `alpha`.
    ///
    /// While a pane is rendered, only the rectangle of the pane is filled.
    pub fn clear(&self, color: Rgb, alpha: f32) {
        unsafe {
            gl::ClearColor(
                (f32::from(color.r) / 255.0).min(1.0) * alpha,
                (f32::from(color.g) / 255.0).min(1.0) * alpha,
                (f32::from(color.b) / 255.0).min(1.0) * alpha,
                alpha,
            );
            gl::Clear(gl::COLOR_BUFFER_BIT);
        }
    }

    /// Get the context reset status.
    pub fn was_context_reset(&self) -> bool {
        // If robustness is not supported, don't use its functions.
        if !self.robustness {
            return false;
        }

        let status = unsafe { gl::GetGraphicsResetStatus() };
        if status == gl::NO_ERROR {
            false
        } else {
            let reason = match status {
                gl::GUILTY_CONTEXT_RESET_KHR => "guilty",
                gl::INNOCENT_CONTEXT_RESET_KHR => "innocent",
                gl::UNKNOWN_CONTEXT_RESET_KHR => "unknown",
                _ => "invalid",
            };

            info!("GPU reset ({reason})");

            true
        }
    }

    fn supports_robustness() -> bool {
        let mut notification_strategy = 0;
        if GlExtensions::contains("GL_KHR_robustness") {
            unsafe {
                gl::GetIntegerv(gl::RESET_NOTIFICATION_STRATEGY_KHR, &mut notification_strategy);
            }
        } else {
            notification_strategy = gl::NO_RESET_NOTIFICATION_KHR as gl::types::GLint;
        }

        if notification_strategy == gl::LOSE_CONTEXT_ON_RESET_KHR as gl::types::GLint {
            info!("GPU reset notifications are enabled");
            true
        } else {
            info!("GPU reset notifications are disabled");
            false
        }
    }

    pub fn finish(&self) {
        unsafe {
            gl::Finish();
        }
    }

    /// Set the viewport for cell rendering.
    #[inline]
    pub fn set_viewport(&self, size: &SizeInfo) {
        let [x, y, width, height] = cell_viewport(size, self.offset);
        unsafe {
            gl::Viewport(x, y, width, height);
        }
    }

    /// Resize the renderer.
    pub fn resize(&self, size_info: &SizeInfo) {
        self.set_viewport(size_info);
        match &self.text_renderer {
            TextRendererProvider::Gles2(renderer) => renderer.resize(size_info),
            TextRendererProvider::Glsl3(renderer) => renderer.resize(size_info),
        }
    }

    /// Start rendering a pane which doesn't fill its entire window.
    ///
    /// Until [`Self::end_pane`] is called, everything is rendered to `rect` and nothing outside
    /// of it is changed. The size of the pane's terminal must be the one of the rectangle.
    ///
    /// Returns `false` if the pane has no room for its content, in which case nothing but
    /// [`Self::clear`] may be used to render it.
    #[must_use]
    pub fn begin_pane(&mut self, rect: Rect, size_info: &SizeInfo, window_height: u32) -> bool {
        self.offset = RenderOffset::new(rect, window_height);

        unsafe {
            let [x, y, width, height] = rect_viewport(size_info, self.offset);
            gl::Enable(gl::SCISSOR_TEST);
            gl::Scissor(x, y, width, height);
        }

        // Without any cells, there is neither a valid viewport nor a projection.
        let drawable = is_drawable(cell_viewport(size_info, self.offset));
        if drawable {
            self.resize(size_info);
        }

        drawable
    }

    /// Stop rendering a pane, which restores the viewport and projection of the window.
    pub fn end_pane(&mut self, window_size: &SizeInfo) {
        self.offset = RenderOffset::default();

        unsafe {
            gl::Disable(gl::SCISSOR_TEST);
        }

        self.resize(window_size);
    }
}

struct GlExtensions;

impl GlExtensions {
    /// Check if the given `extension` is supported.
    ///
    /// This function will lazily load OpenGL extensions.
    fn contains(extension: &str) -> bool {
        static OPENGL_EXTENSIONS: OnceLock<HashSet<&'static str, RandomState>> = OnceLock::new();

        OPENGL_EXTENSIONS.get_or_init(Self::load_extensions).contains(extension)
    }

    /// Load available OpenGL extensions.
    fn load_extensions() -> HashSet<&'static str, RandomState> {
        unsafe {
            let extensions = gl::GetString(gl::EXTENSIONS);

            if extensions.is_null() {
                let mut extensions_number = 0;
                gl::GetIntegerv(gl::NUM_EXTENSIONS, &mut extensions_number);

                (0..extensions_number as gl::types::GLuint)
                    .flat_map(|i| {
                        let extension = CStr::from_ptr(gl::GetStringi(gl::EXTENSIONS, i) as *mut _);
                        extension.to_str()
                    })
                    .collect()
            } else {
                match CStr::from_ptr(extensions as *mut _).to_str() {
                    Ok(ext) => ext.split_whitespace().collect(),
                    Err(_) => Default::default(),
                }
            }
        }
    }
}

extern "system" fn gl_debug_log(
    _: gl::types::GLenum,
    _: gl::types::GLenum,
    _: gl::types::GLuint,
    _: gl::types::GLenum,
    _: gl::types::GLsizei,
    msg: *const gl::types::GLchar,
    _: *mut std::os::raw::c_void,
) {
    let msg = unsafe { CStr::from_ptr(msg).to_string_lossy() };
    debug!("[gl_render] {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Terminal with cells of 9 by 18 pixels and a padding of 5 by 3 pixels.
    fn size_info(width: f32, height: f32) -> SizeInfo {
        SizeInfo::new(width, height, 9., 18., 5., 3., false)
    }

    #[test]
    fn pane_filling_window_has_no_offset() {
        let offset = RenderOffset::new(Rect::new(0, 0, 800, 600), 600);
        assert_eq!(offset, RenderOffset::default());
        assert_eq!(offset, RenderOffset { x: 0, y: 0 });
    }

    #[test]
    fn offset_is_measured_from_bottom_of_window() {
        // Panes at the top of a window with 800 by 600 pixels.
        assert_eq!(
            RenderOffset::new(Rect::new(0, 0, 400, 300), 600),
            RenderOffset { x: 0, y: 300 }
        );
        assert_eq!(
            RenderOffset::new(Rect::new(400, 0, 400, 300), 600),
            RenderOffset { x: 400, y: 300 }
        );

        // Panes at the bottom of the window.
        assert_eq!(
            RenderOffset::new(Rect::new(0, 300, 400, 300), 600),
            RenderOffset { x: 0, y: 0 }
        );
        assert_eq!(
            RenderOffset::new(Rect::new(400, 300, 400, 300), 600),
            RenderOffset { x: 400, y: 0 }
        );

        // Pane with a frame around it.
        assert_eq!(
            RenderOffset::new(Rect::new(2, 202, 396, 96), 600),
            RenderOffset { x: 2, y: 302 }
        );
    }

    #[test]
    fn offset_of_pane_outside_of_window_never_overflows() {
        let offset = RenderOffset::new(Rect::new(u32::MAX, 0, 10, 10), u32::MAX);
        assert_eq!(offset, RenderOffset { x: i32::MAX, y: i32::MAX });

        // A pane reaching beyond the bottom of its window is never moved below it.
        let offset = RenderOffset::new(Rect::new(0, 500, 10, 200), 600);
        assert_eq!(offset, RenderOffset { x: 0, y: 0 });

        let offset = RenderOffset::new(Rect::new(0, u32::MAX, 10, u32::MAX), 600);
        assert_eq!(offset, RenderOffset { x: 0, y: 0 });
    }

    #[test]
    fn viewports_of_pane_filling_window_are_unchanged() {
        let size = size_info(800., 600.);
        let offset = RenderOffset::default();

        // These are the viewports of a window without panes.
        assert_eq!(cell_viewport(&size, offset), [5, 3, 790, 594]);
        assert_eq!(rect_viewport(&size, offset), [0, 0, 800, 600]);
    }

    #[test]
    fn viewports_follow_offset_of_pane() {
        let size = size_info(400., 300.);
        let offset = RenderOffset { x: 400, y: 300 };

        assert_eq!(cell_viewport(&size, offset), [405, 303, 390, 294]);
        assert_eq!(rect_viewport(&size, offset), [400, 300, 400, 300]);
    }

    #[test]
    fn viewport_is_only_drawable_with_room_for_content() {
        let offset = RenderOffset { x: 400, y: 300 };

        assert!(is_drawable(cell_viewport(&size_info(400., 300.), offset)));
        assert!(is_drawable(cell_viewport(&size_info(11., 7.), offset)));

        // The padding takes up the entire pane.
        assert!(!is_drawable(cell_viewport(&size_info(10., 300.), offset)));
        assert!(!is_drawable(cell_viewport(&size_info(400., 6.), offset)));

        // The pane is smaller than its padding.
        assert!(!is_drawable(cell_viewport(&size_info(1., 1.), offset)));
        assert!(!is_drawable(cell_viewport(&size_info(4., 300.), offset)));
        assert!(!is_drawable(cell_viewport(&size_info(400., 2.), offset)));
    }
}
