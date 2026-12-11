//! Runs an egui program in an Intuition window on AROS.
//!
//! The window, input, repaint timers and the text clipboard come from winit's AROS backend and
//! egui-winit (with the AROS crate patches this repository applies); the frame is drawn by a
//! CPU renderer ([`raster`]) and copied into the window. [`run`] returns when the window has
//! closed: the program decides what happens next (saving, ending its worker threads, exiting).
//!
//! Lifetime contract:
//! - [`run`] owns the event loop and the window. It returns after the window is closed and every
//!   texture is freed.
//! - Repaint requests from other threads ([`egui::Context::request_repaint`]) wake the loop
//!   through a handle that is disabled before the loop ends: a request made after that, or
//!   during the shutdown, does nothing.
//! - [`WindowHandle`] (for requesters, the title, the busy pointer) holds the window weakly;
//!   once the window is gone its calls do nothing and return `None`/`false`.
//! - The library never exits the process and does not stop thread pools.

pub mod raster;

#[cfg(feature = "glow")]
mod gl;

#[cfg(feature = "asl")]
pub mod asl;
pub mod clipboard_image;
pub mod launch;
/// Program start (Workbench data, paths, quiet DOS): the egui-free `aros-startup` crate, which
/// command-line programs use directly.
pub use aros_startup as startup;
pub use clipboard_image::{clipboard_image, set_clipboard_image, ClipboardImage};

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use egui::{ViewportCommand, ViewportEvent, ViewportId, ViewportInfo};
use winit::application::ApplicationHandler;
use winit::event::{StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

#[cfg(target_os = "aros")]
mod sys {
    use std::ffi::c_char;
    extern "C" {
        pub fn ea_present(win: *mut std::ffi::c_void, rgba: *const u8, width: i32, height: i32, stride: i32);
        #[allow(clippy::too_many_arguments)]
        pub fn ea_present_rect(win: *mut std::ffi::c_void, rgba: *const u8, width: i32, height: i32, stride: i32, x: i32, y: i32, w: i32, h: i32);
        pub fn ea_set_busy(win: *mut std::ffi::c_void, busy: i32);
        #[cfg_attr(not(feature = "asl"), allow(dead_code))]
        pub fn ea_file_request(
            win: *mut std::ffi::c_void,
            save: i32,
            mode: i32,
            title: *const c_char,
            dir: *const c_char,
            file: *const c_char,
            pattern: *const c_char,
            out: *mut c_char,
            outlen: i32,
        ) -> i32;
        pub fn ea_task_sigalloc() -> u32;
        pub fn ea_open_url(url: *const c_char) -> i32;
        pub fn ea_beep();
        pub fn ea_set_task_priority(pri: i32) -> i32;
    }
}

/// Microseconds on the clock input events are stamped with. On AROS that is the system time
/// (`CurrentTime`), and an input event's time is when input.device made it, so latency includes
/// the time the event waited in the window's port. Elsewhere it is the time since the first
/// call, and an event's time is when the loop received it.
fn clock_us() -> i64 {
    #[cfg(target_os = "aros")]
    {
        let (mut s, mut m) = (0u32, 0u32);
        // SAFETY: two out-parameters.
        unsafe { aros_gui_sys::aros_gui_system_time(&mut s, &mut m) };
        s as i64 * 1_000_000 + m as i64
    }
    #[cfg(not(target_os = "aros"))]
    {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_micros() as i64
    }
}

/// The time of the input event being handled (see [`clock_us`]).
fn event_time_us() -> i64 {
    #[cfg(target_os = "aros")]
    {
        let (mut s, mut m) = (0u32, 0u32);
        // SAFETY: two out-parameters; called on the loop's task while winit handles the message.
        unsafe { aros_gui_sys::aros_gui_last_message_time(&mut s, &mut m) };
        s as i64 * 1_000_000 + m as i64
    }
    #[cfg(not(target_os = "aros"))]
    clock_us()
}

/// Opens a URL with the system's `OpenURL` command; `false` if the command failed.
pub fn open_url(url: &str) -> bool {
    #[cfg(target_os = "aros")]
    {
        let Ok(url) = std::ffi::CString::new(shell_safe_url(url)) else { return false };
        // SAFETY: a NUL-terminated string that outlives the call.
        unsafe { sys::ea_open_url(url.as_ptr()) != 0 }
    }
    #[cfg(not(target_os = "aros"))]
    {
        let _ = url;
        false
    }
}

/// The Workbench screen's size in pixels, for choosing a window size before [`run`]; `None` if
/// the screen cannot be locked (or on other systems).
pub fn screen_size() -> Option<(u32, u32)> {
    #[cfg(target_os = "aros")]
    {
        let (mut w, mut h) = (0, 0);
        // SAFETY: two out-parameters.
        if unsafe { aros_gui_sys::aros_gui_screen_size(&mut w, &mut h) } == 0 {
            return Some((w.max(0) as u32, h.max(0) as u32));
        }
        None
    }
    #[cfg(not(target_os = "aros"))]
    None
}

/// Flashes the screen (`DisplayBeep`), AROS's beep.
pub fn beep() {
    #[cfg(target_os = "aros")]
    // SAFETY: no arguments.
    unsafe {
        sys::ea_beep()
    };
}

/// Sets the calling task's priority and returns the previous one; a program that runs
/// background work at priority 0 can step its loop aside with -1 meanwhile. `None` elsewhere.
pub fn set_task_priority(pri: i32) -> Option<i32> {
    #[cfg(target_os = "aros")]
    // SAFETY: changes the calling task only.
    return Some(unsafe { sys::ea_set_task_priority(pri) });
    #[cfg(not(target_os = "aros"))]
    {
        let _ = pri;
        None
    }
}

/// Whether Caps Lock was on when the last input event the loop read was made (winit's
/// modifiers do not include it). Read it from the loop's thread.
pub fn caps_lock() -> bool {
    #[cfg(target_os = "aros")]
    // SAFETY: reads a value the glue keeps for the loop's task.
    return unsafe { aros_gui_sys::aros_gui_last_message_qualifier() } & aros_gui_sys::IEQUALIFIER_CAPSLOCK != 0;
    #[cfg(not(target_os = "aros"))]
    false
}

/// The system clipboard's text (clipboard.device unit 0, IFF FTXT), for programs that read it
/// outside egui's own paste (which goes through egui-winit's clipboard, the same code): bytes in
/// the system character set, or UTF-8 under an FTXT CSET of 106. `None` when the clipboard holds
/// no text (empty, or only a picture).
pub fn clipboard_text() -> Option<String> {
    #[cfg(target_os = "aros")]
    return aros_gui_sys::clipboard::read_text();
    #[cfg(not(target_os = "aros"))]
    None
}

/// Writes text to the system clipboard as [`clipboard_text`] reads it: in the system character
/// set when it holds every character (so every AROS program reads it), else as UTF-8 with CSET
/// 106. `false` if the clipboard could not be written.
pub fn set_clipboard_text(text: &str) -> bool {
    #[cfg(target_os = "aros")]
    return aros_gui_sys::clipboard::write_text(text);
    #[cfg(not(target_os = "aros"))]
    {
        let _ = text;
        false
    }
}

/// The system character set keys, titles and clipboard text are converted with, read once
/// from ENV:CHARSET through codesets.library ([`aros_gui_sys::charset`]).
pub fn system_charset() -> &'static aros_gui_sys::charset::Charset {
    aros_gui_sys::charset::system()
}

/// The URL with spaces, quotes, `*`, every control character and every non-ASCII byte
/// percent-encoded. It is quoted on an `OpenURL` command line: an unescaped quote would end the
/// argument and let the rest of the URL run as further Shell input, and the ABIv11 Shell
/// miscounts `*"` escapes, so the characters are encoded rather than escaped. (From the WordCraft
/// AROS shell.)
#[cfg_attr(not(target_os = "aros"), allow(dead_code))]
fn shell_safe_url(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for b in url.bytes() {
        if b.is_ascii_graphic() && b != b'"' && b != b'*' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::shell_safe_url;

    #[test]
    fn auto_closes_software_gl_and_gpu_keeps_it() {
        use super::{RendererRequest as R, auto_keeps_gl as keeps};
        assert!(!keeps(R::Auto, Some(true)));
        assert!(keeps(R::Auto, Some(false)));
        assert!(keeps(R::Auto, None));
        assert!(keeps(R::Gpu, Some(true)));
    }

    #[test]
    fn software_renderers_are_recognised() {
        use super::is_software_renderer as sw;
        assert_eq!(sw("softpipe"), Some(true));
        assert_eq!(sw("Gallium 0.4 on llvmpipe (LLVM 15.0, 256 bits)"), Some(true));
        assert_eq!(sw("Mesa X11 swrast"), Some(true));
        assert_eq!(sw("Software Rasterizer"), Some(true));
        assert_eq!(sw("NV134 (nouveau)"), Some(false));
        assert_eq!(sw("AMD Radeon RX 6600"), Some(false));
        assert_eq!(sw("virgl"), None);
    }

    #[test]
    fn urls_cannot_leave_their_quotes() {
        assert_eq!(shell_safe_url("https://example.org/a?b=c#d"), "https://example.org/a?b=c#d");
        assert_eq!(shell_safe_url("x\" ; Delete SYS:"), "x%22%20;%20Delete%20SYS:");
        assert_eq!(shell_safe_url("a*b\n\u{e9}"), "a%2Ab%0A%C3%A9");
    }
}

/// Which renderer a program asks for ([`Options::renderer`]). The `glow` feature only decides
/// whether OpenGL is compiled in; this decides, at run time, whether it is used.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RendererRequest {
    /// The CPU renderer. OpenGL is not touched (no glutin, gl.library or Mesa), even when the
    /// `glow` feature is compiled in.
    #[default]
    Cpu,
    /// Hardware OpenGL if a context can be made, else the CPU renderer; the reason is in
    /// [`RendererInfo::reason`]. A context on a software rasterizer (softpipe, llvmpipe) is closed
    /// again: under AROS it draws egui several times slower than the CPU renderer.
    Auto,
    /// OpenGL or nothing: without a context [`run`] returns [`Error::Renderer`] before any frame
    /// is drawn. Never falls back to the CPU silently.
    Gpu,
}

/// The renderer that draws the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RendererKind {
    Cpu,
    OpenGl,
}

/// What [`run`] chose and why ([`renderer_info`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RendererInfo {
    pub requested: RendererRequest,
    pub actual: RendererKind,
    /// Why OpenGL is not used when it was asked for (`Auto`), or why it failed (`Gpu`).
    pub reason: Option<String>,
    pub gl_vendor: Option<String>,
    pub gl_renderer: Option<String>,
    pub gl_version: Option<String>,
    pub glsl_version: Option<String>,
    /// `true` when GL_RENDERER names a software rasterizer (softpipe, llvmpipe, swrast,
    /// "Software"), `false` for a known hardware driver, `None` when it cannot be told (or no GL).
    pub software: Option<bool>,
}

impl RendererInfo {
    fn cpu(requested: RendererRequest, reason: Option<String>) -> Self {
        Self {
            requested,
            actual: RendererKind::Cpu,
            reason,
            gl_vendor: None,
            gl_renderer: None,
            gl_version: None,
            glsl_version: None,
            software: None,
        }
    }

    /// One line for logs: the request, the renderer, the reason and the GL strings.
    pub fn summary(&self) -> String {
        let mut out = format!("renderer: requested {:?}, using {:?}", self.requested, self.actual);
        if let Some(reason) = &self.reason {
            out += &format!(", reason: {reason}");
        }
        if self.gl_renderer.is_some() || self.actual == RendererKind::OpenGl {
            let s = |v: &Option<String>| v.clone().unwrap_or_else(|| "?".to_owned());
            out += &format!(
                ", GL_VENDOR {}, GL_RENDERER {}, GL_VERSION {}, GLSL {}, software {}",
                s(&self.gl_vendor),
                s(&self.gl_renderer),
                s(&self.gl_version),
                s(&self.glsl_version),
                self.software.map_or("unknown", |b| if b { "yes" } else { "no" })
            );
        }
        out
    }
}

/// Whether a context made for `requested` is used: always for `Gpu`, and for `Auto` unless it
/// is known to be a software rasterizer (an unknown driver may be hardware, so it is kept).
#[cfg_attr(not(feature = "glow"), allow(dead_code))]
fn auto_keeps_gl(requested: RendererRequest, software: Option<bool>) -> bool {
    requested == RendererRequest::Gpu || software != Some(true)
}

/// Whether a GL_RENDERER string names a software rasterizer (`Some(true)`), a known hardware
/// driver (`Some(false)`), or neither (`None`).
pub fn is_software_renderer(gl_renderer: &str) -> Option<bool> {
    let r = gl_renderer.to_ascii_lowercase();
    const SOFTWARE: [&str; 5] = ["softpipe", "llvmpipe", "lavapipe", "swrast", "software"];
    const HARDWARE: [&str; 12] =
        ["nouveau", "radeon", "amd", "intel", "nvidia", "geforce", "quadro", "mali", "adreno", "vc4", "v3d", "apple"];
    if SOFTWARE.iter().any(|k| r.contains(k)) {
        Some(true)
    } else if HARDWARE.iter().any(|k| r.contains(k)) {
        Some(false)
    } else {
        None
    }
}

static RENDERER: Mutex<Option<RendererInfo>> = Mutex::new(None);

/// The texture side egui may use with the CPU renderer, and the upper bound with OpenGL.
const CPU_MAX_TEXTURE_SIDE: usize = 16384;

fn set_renderer_info(info: RendererInfo) {
    log::info!("{}", info.summary());
    *RENDERER.lock().unwrap_or_else(PoisonError::into_inner) = Some(info);
}

/// The renderer [`run`] chose, once it has decided (`None` before that).
pub fn renderer_info() -> Option<RendererInfo> {
    RENDERER.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Which renderer draws the window: "CPU", "CPU (reason)", or "OpenGL: vendor / renderer /
/// version". Known once the window is open (before that, "CPU").
pub fn renderer_name() -> String {
    match renderer_info() {
        Some(i) if i.actual == RendererKind::OpenGl => format!(
            "OpenGL: {} / {} / {}",
            i.gl_vendor.unwrap_or_default(),
            i.gl_renderer.unwrap_or_default(),
            i.gl_version.unwrap_or_default()
        ),
        Some(RendererInfo { reason: Some(reason), requested: RendererRequest::Auto, .. }) => format!("CPU ({reason})"),
        _ => "CPU".to_owned(),
    }
}

/// The task's allocated signals (`tc_SigAlloc`), for leak checks; 0 on other systems.
pub fn task_signals() -> u32 {
    #[cfg(target_os = "aros")]
    // SAFETY: reads a field of the calling task.
    return unsafe { sys::ea_task_sigalloc() };
    #[cfg(not(target_os = "aros"))]
    0
}

/// How the window opens and how the loop behaves.
#[derive(Clone, Debug)]
pub struct Options {
    pub title: String,
    pub inner_size: (u32, u32),
    pub min_inner_size: Option<(u32, u32)>,
    /// Background the frame is cleared to before painting.
    pub clear_color: [u8; 3],
    /// Longest sleep when nothing asks for a repaint, so that [`App::logic`] still gets a turn
    /// for background work. `None`: sleep until an event or a repaint request.
    pub idle_poll: Option<Duration>,
    /// Collect the renderer's per-kind statistics ([`raster::Renderer::stats`]); costs a little.
    pub measure_paint: bool,
    /// Appended to every window title, the first one and those egui sets (a build label).
    pub title_suffix: String,
    /// CPU (the default), OpenGL if possible, or OpenGL only; see [`RendererRequest`].
    pub renderer: RendererRequest,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            title: "egui".to_owned(),
            inner_size: (800, 600),
            min_inner_size: None,
            clear_color: [0, 0, 0],
            idle_poll: None,
            measure_paint: false,
            title_suffix: String::new(),
            renderer: RendererRequest::Cpu,
        }
    }
}

/// What one frame cost, for programs that measure themselves.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameReport {
    /// Frames shown so far, this one included.
    pub frame: u64,
    pub width: u32,
    pub height: u32,
    /// Input events delivered since the previous frame, and of which kind.
    pub events: u32,
    pub moves: u32,
    pub keys: u32,
    pub wheels: u32,
    pub buttons: u32,
    /// From the oldest and the newest of those events' arrival to the frame being shown.
    pub latency_oldest: Option<Duration>,
    pub latency_newest: Option<Duration>,
    /// The loop slept this long before the frame, with this timeout (`None`: until an event),
    /// and the timeout ended the sleep rather than an event or a wake-up.
    pub waited: Duration,
    pub wait_timeout: Option<Duration>,
    pub woke_by_timeout: bool,
    /// How far past its due time the repaint that started this frame was (`None`: no repaint
    /// was due; the frame is for input).
    pub repaint_late: Option<Duration>,
    pub logic: Duration,
    pub ui: Duration,
    pub tessellate: Duration,
    pub textures: Duration,
    pub raster: Duration,
    pub present: Duration,
    /// CPU renderer: the frame's tiles ([`raster::TILE`] pixels square) and how many of them had
    /// changed and were painted again; both 0 with OpenGL.
    pub tiles: u32,
    pub tiles_repainted: u32,
    pub vertices: u32,
    pub texture_pixels: u64,
    /// The next repaint egui asked for, if any (`Duration::ZERO`: at once).
    pub next_repaint: Option<Duration>,
}

/// The program. Every method runs on the thread that called [`run`].
pub trait App {
    /// Called once, before the first frame, with a handle to the window.
    fn started(&mut self, _window: WindowHandle) {}

    /// Called before [`Self::ui`] in every frame; no drawing here.
    fn logic(&mut self, _ctx: &egui::Context) {}

    fn ui(&mut self, ui: &mut egui::Ui);

    /// A last look at the frame's input before egui sees it.
    fn raw_input_hook(&mut self, _raw: &mut egui::RawInput) {}

    /// The close gadget was used. Return `false` to keep the window open (to ask about unsaved
    /// changes first, for instance); close it later with [`ViewportCommand::Close`] or by
    /// returning `true` from [`Self::quit_requested`].
    fn close_requested(&mut self) -> bool {
        true
    }

    /// Checked after every frame: `true` closes the window.
    fn quit_requested(&self) -> bool {
        false
    }

    /// After a frame is shown. With the CPU renderer `renderer.frame` holds the frame's pixels;
    /// with OpenGL only when [`Self::wants_pixels`] said so before the frame.
    fn frame_done(&mut self, _report: &FrameReport, _renderer: &raster::Renderer) {}

    /// Asked before each frame: read the frame's pixels back for [`Self::frame_done`] (OpenGL
    /// only; a screenshot, for instance).
    fn wants_pixels(&self) -> bool {
        false
    }
}

/// Why [`run`] could not run the program.
#[derive(Debug)]
pub enum Error {
    EventLoop(winit::error::EventLoopError),
    Window(String),
    /// [`RendererRequest::Gpu`] and no OpenGL context (or OpenGL not compiled in).
    Renderer(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::EventLoop(e) => write!(f, "event loop: {e}"),
            Error::Window(e) => write!(f, "window: {e}"),
            Error::Renderer(e) => write!(f, "renderer: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// A handle to the open window for services that need it as a parent (requesters) or change it
/// (title, busy pointer). Holds the window weakly: after it closes, calls do nothing.
#[derive(Clone)]
pub struct WindowHandle(Weak<Window>);

thread_local! {
    /// The window [`run`] opened on this thread, for [`window`].
    static CURRENT_WINDOW: std::cell::RefCell<Option<WindowHandle>> = const { std::cell::RefCell::new(None) };
}

/// The window [`run`] has open on this thread, as [`App::started`] got it: for code that has no
/// handle of its own, such as the `rfd` replacement whose requesters need a parent window.
/// `None` on another thread, before the window opens and after it closes.
pub fn window() -> Option<WindowHandle> {
    CURRENT_WINDOW.with(|w| w.borrow().clone()).filter(WindowHandle::is_open)
}

impl WindowHandle {
    /// The Intuition `struct Window *` while the window is open.
    pub fn raw(&self) -> Option<*mut std::ffi::c_void> {
        #[cfg_attr(not(target_os = "aros"), allow(unused_imports))]
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        let window = self.0.upgrade()?;
        match window.window_handle().ok()?.as_raw() {
            #[cfg(target_os = "aros")]
            RawWindowHandle::Aros(h) => Some(h.window.as_ptr()),
            _ => None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.0.strong_count() > 0
    }

    pub fn set_title(&self, title: &str) {
        if let Some(window) = self.0.upgrade() {
            window.set_title(title);
        }
    }

    /// The system busy pointer over the window.
    pub fn set_busy(&self, busy: bool) {
        #[cfg(target_os = "aros")]
        if let Some(win) = self.raw() {
            // SAFETY: `win` is the open window; the call only changes its pointer.
            unsafe { sys::ea_set_busy(win, busy as i32) };
        }
        #[cfg(not(target_os = "aros"))]
        let _ = busy;
    }
}

/// Wakes the loop from other threads. Disabled (under its lock, so no wake is in flight) when
/// the loop ends; later requests are ignored.
struct Waker {
    proxy: Mutex<Option<EventLoopProxy<()>>>,
}

impl Waker {
    fn wake(&self) {
        if let Some(proxy) = self.proxy.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            let _ = proxy.send_event(());
        }
    }

    fn disable(&self) {
        self.proxy.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// The earliest repaint egui asked for, from any thread.
struct Repaint {
    due: Mutex<Option<Instant>>,
    waker: Waker,
    ui_thread: std::thread::ThreadId,
}

impl Repaint {
    fn request(&self, at: Instant) {
        let mut due = self.due.lock().unwrap_or_else(PoisonError::into_inner);
        *due = Some(due.map_or(at, |d| d.min(at)));
        drop(due);
        // Only another thread has to wake the loop. A request made on the loop's own thread comes
        // during a frame or an event (the caret's next blink, a tooltip's delay), and the loop
        // reads `due` before it sleeps; a signal as well would end every sleep at once, and a
        // requested delay would never happen.
        if std::thread::current().id() != self.ui_thread {
            self.waker.wake();
        }
    }

    /// The due time, if a repaint is due by `now` (and then no longer pending).
    fn take_due(&self, now: Instant) -> Option<Instant> {
        let mut due = self.due.lock().unwrap_or_else(PoisonError::into_inner);
        match *due {
            Some(t) if t <= now => {
                *due = None;
                Some(t)
            }
            _ => None,
        }
    }

    fn next(&self) -> Option<Instant> {
        *self.due.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Running {
    // Dropped before the window.
    #[cfg(feature = "glow")]
    gl: Option<gl::Gl>,
    window: Rc<Window>,
    state: egui_winit::State,
    renderer: raster::Renderer,
    info: ViewportInfo,
    close_requested: bool,
    busy: bool,
    /// Times ([`clock_us`]) of the oldest and newest input event since the last frame, and
    /// their number.
    events: Option<(i64, i64, u32)>,
    /// Moves, keys, wheels, buttons since the last frame.
    kinds: [u32; 4],
}

struct Runner<'a> {
    options: Options,
    ctx: egui::Context,
    app: &'a mut dyn App,
    repaint: Arc<Repaint>,
    running: Option<Running>,
    error: Option<Error>,
    start: Instant,
    frames: u64,
    slept_since: Instant,
    /// A redraw is pending in winit's queue.
    redraw_queued: bool,
    /// The next frame copies the whole picture to the window, not only what it repainted:
    /// at the start, and after anything but pointer and key input (a resize, the window
    /// uncovered or activated, a redraw the system asked for).
    present_all: bool,
    /// The last sleep's timeout and what ended it.
    wait_timeout: Option<Duration>,
    woke_by_timeout: bool,
    /// The due time of the repaint that queued the pending redraw.
    due_taken: Option<Instant>,
    /// A panic caught in a callback, resumed by `run` once the window is closed.
    panic: Option<Box<dyn std::any::Any + Send>>,
}

impl Runner<'_> {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<(), Error> {
        let (w, h) = self.options.inner_size;
        let mut attributes = Window::default_attributes()
            .with_title(format!("{}{}", self.options.title, self.options.title_suffix))
            .with_inner_size(winit::dpi::PhysicalSize::new(w, h));
        if let Some((w, h)) = self.options.min_inner_size {
            attributes = attributes.with_min_inner_size(winit::dpi::PhysicalSize::new(w, h));
        }
        let requested = self.options.renderer;
        #[cfg(feature = "glow")]
        let (window, gl) = if requested == RendererRequest::Cpu {
            let window = event_loop.create_window(attributes).map_err(|e| Error::Window(e.to_string()))?;
            set_renderer_info(RendererInfo::cpu(requested, None));
            (window, None)
        } else {
            let (window, gl) = gl::open(event_loop, attributes);
            match gl {
                Ok(gl) => {
                    let window = window.ok_or_else(|| Error::Window("Intuition could not open the window".into()))?;
                    let software = gl.renderer.as_deref().and_then(is_software_renderer);
                    let keep = auto_keeps_gl(requested, software);
                    set_renderer_info(RendererInfo {
                        requested,
                        actual: if keep { RendererKind::OpenGl } else { RendererKind::Cpu },
                        reason: (!keep).then(|| "OpenGL is a software rasterizer, slower than the CPU renderer".to_owned()),
                        gl_vendor: gl.vendor.clone(),
                        gl_renderer: gl.renderer.clone(),
                        gl_version: gl.version.clone(),
                        glsl_version: gl.glsl_version.clone(),
                        software,
                    });
                    if keep {
                        (window, Some(gl))
                    } else {
                        // The window stays; the context goes, and Mesa with it, before any frame.
                        drop(gl);
                        gl::close_library();
                        (window, None)
                    }
                }
                Err(e) if requested == RendererRequest::Gpu => {
                    // The window (if glutin opened it) closes here, before any frame is drawn.
                    drop(window);
                    set_renderer_info(RendererInfo::cpu(requested, Some(e.clone())));
                    return Err(Error::Renderer(e));
                }
                Err(e) => {
                    let window = window.ok_or_else(|| Error::Window("Intuition could not open the window".into()))?;
                    set_renderer_info(RendererInfo::cpu(requested, Some(format!("OpenGL failed: {e}"))));
                    (window, None)
                }
            }
        };
        #[cfg(not(feature = "glow"))]
        let window = {
            const NO_GL: &str = "built without OpenGL (feature glow)";
            if requested == RendererRequest::Gpu {
                set_renderer_info(RendererInfo::cpu(requested, Some(NO_GL.to_owned())));
                return Err(Error::Renderer(NO_GL.to_owned()));
            }
            let window = event_loop.create_window(attributes).map_err(|e| Error::Window(e.to_string()))?;
            let reason = (requested == RendererRequest::Auto).then(|| NO_GL.to_owned());
            set_renderer_info(RendererInfo::cpu(requested, reason));
            window
        };
        let window = Rc::new(window);
        let size = window.inner_size();
        // The CPU renderer takes any size up to 16384; with OpenGL the driver sets the limit
        // (8192 on some hardware drivers), and egui_glow panics on a texture above it.
        #[cfg(feature = "glow")]
        let max_texture_side = gl.as_ref().map_or(CPU_MAX_TEXTURE_SIDE, |gl| gl.max_texture_side().min(CPU_MAX_TEXTURE_SIDE));
        #[cfg(not(feature = "glow"))]
        let max_texture_side = CPU_MAX_TEXTURE_SIDE;
        log::info!("max texture side {max_texture_side}");
        let state = egui_winit::State::new(self.ctx.clone(), ViewportId::ROOT, event_loop, Some(1.0), None, Some(max_texture_side));
        let mut info = ViewportInfo::default();
        egui_winit::update_viewport_info(&mut info, &self.ctx, &window, true);
        CURRENT_WINDOW.with(|w| *w.borrow_mut() = Some(WindowHandle(Rc::downgrade(&window))));
        self.app.started(WindowHandle(Rc::downgrade(&window)));
        self.running = Some(Running {
            #[cfg(feature = "glow")]
            gl,
            window,
            state,
            renderer: {
                let mut renderer = raster::Renderer::new(size.width as usize, size.height as usize);
                renderer.measure = self.options.measure_paint;
                renderer
            },
            info,
            close_requested: false,
            busy: false,
            events: None,
            kinds: [0; 4],
        });
        self.queue_redraw();
        Ok(())
    }

    fn queue_redraw(&mut self) {
        if let Some(r) = &self.running {
            if !self.redraw_queued {
                self.redraw_queued = true;
                r.window.request_redraw();
            }
        }
    }

    /// One frame: input, the app, tessellation, the CPU renderer, presentation. Returns whether
    /// the window should close.
    fn frame(&mut self) -> bool {
        let Some(r) = self.running.as_mut() else { return false };
        let began = Instant::now();
        let waited = began.saturating_duration_since(self.slept_since);
        let mut raw = r.state.take_egui_input(&r.window);
        raw.time = Some(self.start.elapsed().as_secs_f64());
        egui_winit::update_viewport_info(&mut r.info, &self.ctx, &r.window, false);
        let close_requested = std::mem::take(&mut r.close_requested);
        let mut info = r.info.clone();
        if close_requested {
            info.events.push(ViewportEvent::Close);
        }
        raw.viewports.insert(ViewportId::ROOT, info);
        self.app.raw_input_hook(&mut raw);
        let events = r.events.take();
        let kinds = std::mem::take(&mut r.kinds);
        let repaint_late = self.due_taken.take().map(|due| began.saturating_duration_since(due));

        let input_done = Instant::now();
        let mut logic_done = input_done;
        let app = &mut *self.app;
        let out = self.ctx.run_ui(raw, |ui| {
            app.logic(ui.ctx());
            logic_done = Instant::now();
            app.ui(ui);
        });
        let ui_done = Instant::now();

        let r = self.running.as_mut().expect("the window is open during a frame");
        let mut platform_output = out.platform_output;
        // egui-winit opens URLs with the `webbrowser` crate, which does not know AROS.
        platform_output.commands.retain(|cmd| match cmd {
            egui::OutputCommand::OpenUrl(open) => {
                if !open_url(&open.url) {
                    log::warn!("could not open {}", open.url);
                }
                false
            }
            _ => true,
        });
        // The AROS winit backend has no pointer shapes; the busy pointer is the one that matters.
        let busy = platform_output.cursor_icon == egui::CursorIcon::Wait;
        if busy != r.busy {
            r.busy = busy;
            WindowHandle(Rc::downgrade(&r.window)).set_busy(busy);
        }
        r.state.handle_platform_output(&r.window, platform_output);
        let mut closing = close_requested && self.app.close_requested();
        let mut next_repaint = None;
        if let Some(vo) = out.viewport_output.get(&ViewportId::ROOT) {
            let mut commands = Vec::new();
            for cmd in &vo.commands {
                match cmd {
                    ViewportCommand::Close => closing = true,
                    ViewportCommand::CancelClose => closing = false,
                    ViewportCommand::Title(title) if !self.options.title_suffix.is_empty() => {
                        commands.push(ViewportCommand::Title(format!("{title}{}", self.options.title_suffix)))
                    }
                    other => commands.push(other.clone()),
                }
            }
            let mut actions = Vec::new();
            egui_winit::process_viewport_commands(&self.ctx, &mut r.info, commands, &r.window, &mut r.state, &mut actions);
            if vo.repaint_delay < Duration::from_secs(3600) {
                next_repaint = Some(vo.repaint_delay);
                self.repaint.request(Instant::now() + vo.repaint_delay);
            }
        }

        let size = r.window.inner_size();
        let (w, h) = (size.width.max(1) as usize, size.height.max(1) as usize);
        let paint_start = Instant::now();
        let primitives = self.ctx.tessellate(out.shapes, out.pixels_per_point);
        let tessellated = Instant::now();
        let mut textures_delta = out.textures_delta;
        let texture_pixels = textures_delta.set.iter().flat_map(|(_, ds)| ds.iter()).map(|d| (d.image.width() * d.image.height()) as u64).sum();
        #[cfg(feature = "glow")]
        let gl_frame = r.gl.is_some();
        #[cfg(not(feature = "glow"))]
        let gl_frame = false;
        let (uploaded, rasterized);
        let mut changed = raster::Changed::default();
        if gl_frame {
            #[cfg(feature = "glow")]
            {
                let wants_pixels = self.app.wants_pixels();
                let gl = r.gl.as_mut().expect("checked");
                if (w, h) != (r.renderer.width, r.renderer.height) {
                    gl.resize([w as u32, h as u32]);
                    r.renderer.width = w;
                    r.renderer.height = h;
                }
                uploaded = Instant::now();
                gl.paint([w as u32, h as u32], self.options.clear_color, out.pixels_per_point, &primitives, &mut textures_delta);
                if wants_pixels {
                    r.renderer.frame = gl.read_pixels([w as u32, h as u32]);
                }
                rasterized = Instant::now();
                gl.present();
            }
            #[cfg(not(feature = "glow"))]
            unreachable!();
        } else {
            if (w, h) != (r.renderer.width, r.renderer.height) {
                r.renderer.resize(w, h);
            }
            r.renderer.update_textures(&textures_delta);
            uploaded = Instant::now();
            changed = r.renderer.paint_changed(self.options.clear_color, &primitives, out.pixels_per_point);
            r.renderer.free_textures(&textures_delta);
            textures_delta.clear();
            rasterized = Instant::now();
            let all = std::mem::take(&mut self.present_all) || changed.repainted == changed.tiles;
            match (all, changed.rect) {
                (true, _) => present(&r.window, &r.renderer, None),
                (false, Some(rect)) => present(&r.window, &r.renderer, Some(rect)),
                // Nothing changed: the window already shows this picture.
                (false, None) => {}
            }
        }
        let shown = Instant::now();
        let shown_us = clock_us();
        self.frames += 1;

        let report = FrameReport {
            frame: self.frames,
            width: w as u32,
            height: h as u32,
            events: events.map_or(0, |e| e.2),
            moves: kinds[0],
            keys: kinds[1],
            wheels: kinds[2],
            buttons: kinds[3],
            latency_oldest: events.map(|e| Duration::from_micros((shown_us - e.0.min(e.1)).max(0) as u64)),
            latency_newest: events.map(|e| Duration::from_micros((shown_us - e.0.max(e.1)).max(0) as u64)),
            waited,
            wait_timeout: self.wait_timeout,
            woke_by_timeout: self.woke_by_timeout,
            repaint_late,
            logic: logic_done - input_done,
            ui: ui_done - logic_done,
            tessellate: tessellated - paint_start,
            textures: uploaded - tessellated,
            raster: rasterized - uploaded,
            present: shown - rasterized,
            vertices: primitives
                .iter()
                .map(|p| match &p.primitive {
                    egui::epaint::Primitive::Mesh(m) => m.vertices.len() as u32,
                    egui::epaint::Primitive::Callback(_) => 0,
                })
                .sum(),
            texture_pixels,
            next_repaint,
            tiles: changed.tiles,
            tiles_repainted: changed.repainted,
        };
        self.app.frame_done(&report, &r.renderer);
        closing || self.app.quit_requested()
    }

    fn close(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(mut r) = self.running.take() {
            // Textures belong to the renderer; nothing of the window outlives this.
            r.renderer.free_all();
            #[cfg(feature = "glow")]
            drop(r.gl.take());
            drop(r);
        }
        event_loop.exit();
    }
}

/// Copies the frame, or the part of it in `rect` (x0, y0, x1, y1), to the window.
fn present(window: &Window, renderer: &raster::Renderer, rect: Option<[u32; 4]>) {
    #[cfg(target_os = "aros")]
    {
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        if let Ok(handle) = window.window_handle() {
            if let RawWindowHandle::Aros(h) = handle.as_raw() {
                // SAFETY: the window is open (we hold it) and the frame is width x height RGBA
                // with the given stride.
                unsafe {
                    match rect {
                        None => sys::ea_present(
                            h.window.as_ptr(),
                            renderer.frame.as_ptr(),
                            renderer.width as i32,
                            renderer.height as i32,
                            renderer.stride() as i32,
                        ),
                        Some([x0, y0, x1, y1]) => sys::ea_present_rect(
                            h.window.as_ptr(),
                            renderer.frame.as_ptr(),
                            renderer.width as i32,
                            renderer.height as i32,
                            renderer.stride() as i32,
                            x0 as i32,
                            y0 as i32,
                            (x1 - x0) as i32,
                            (y1 - y0) as i32,
                        ),
                    }
                };
            }
        }
    }
    #[cfg(not(target_os = "aros"))]
    let _ = (window, renderer, rect);
}

impl Runner<'_> {
    fn on_new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if !matches!(cause, StartCause::Poll) {
            self.woke_by_timeout = matches!(cause, StartCause::ResumeTimeReached { .. });
        }
        if let StartCause::WaitCancelled { .. } | StartCause::ResumeTimeReached { .. } | StartCause::Poll = cause {
            if let Some(due) = self.repaint.take_due(Instant::now()) {
                self.due_taken.get_or_insert(due);
                self.queue_redraw();
            }
        }
    }

    fn on_resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.running.is_none() && self.error.is_none() {
            if let Err(e) = self.open(event_loop) {
                self.error = Some(e);
                event_loop.exit();
            }
        }
    }

    fn on_user_event(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(due) = self.repaint.take_due(Instant::now()) {
            self.due_taken.get_or_insert(due);
            self.queue_redraw();
        }
    }

    fn on_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        if self.running.is_none() {
            return;
        }
        match event {
            WindowEvent::RedrawRequested => {
                if !self.redraw_queued {
                    self.present_all = true;
                }
                self.redraw_queued = false;
                if self.frame() {
                    self.close(event_loop);
                }
            }
            WindowEvent::CloseRequested => {
                if let Some(r) = self.running.as_mut() {
                    r.close_requested = true;
                }
                self.queue_redraw();
            }
            WindowEvent::Destroyed => {}
            event => {
                let now = event_time_us();
                let kind = match event {
                    WindowEvent::CursorMoved { .. } => Some(0),
                    WindowEvent::KeyboardInput { .. } => Some(1),
                    WindowEvent::MouseWheel { .. } => Some(2),
                    WindowEvent::MouseInput { .. } => Some(3),
                    _ => None,
                };
                let Some(r) = self.running.as_mut() else { return };
                let response = r.state.on_window_event(&r.window, &event);
                if kind.is_none() {
                    self.present_all = true;
                }
                if let Some(kind) = kind {
                    r.kinds[kind] += 1;
                    r.events = Some(r.events.map_or((now, now, 1), |(old, new, n)| (old.min(now), new.max(now), n + 1)));
                }
                if response.repaint {
                    self.queue_redraw();
                }
            }
        }
    }

    fn on_about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if let Some(due) = self.repaint.take_due(now) {
            self.due_taken.get_or_insert(due);
            self.queue_redraw();
        }
        if self.redraw_queued {
            // winit delivers the redraw before it sleeps.
            self.wait_timeout = Some(Duration::ZERO);
            self.woke_by_timeout = false;
            self.slept_since = now;
            event_loop.set_control_flow(ControlFlow::Wait);
            return;
        }
        let poll = self.options.idle_poll.map(|d| now + d);
        let wake = match (self.repaint.next(), poll) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.slept_since = now;
        self.wait_timeout = wake.map(|w| w.saturating_duration_since(now));
        event_loop.set_control_flow(wake.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
        if poll.is_some_and(|p| wake == Some(p)) {
            // The idle poll is a repaint too: it is what gives `logic` its turn.
            self.repaint.request(poll.unwrap_or(now));
        }
    }

    fn on_exiting(&mut self) {
        // Before winit frees the loop's signal: no wake may reach it afterwards.
        self.repaint.waker.disable();
        if let Some(mut r) = self.running.take() {
            r.renderer.free_all();
            #[cfg(feature = "glow")]
            drop(r.gl.take());
        }
    }

    /// Runs one event-loop callback. A panic in it (the program's code or a renderer) closes the
    /// window while the loop still runs and ends the loop; `run` resumes the panic afterwards. A
    /// panic left to unwind through winit drops the window after the loop is gone, and on AROS
    /// that window then stays on screen after the program has ended.
    fn guarded(&mut self, event_loop: &ActiveEventLoop, f: impl FnOnce(&mut Self, &ActiveEventLoop)) {
        if self.panic.is_some() {
            return;
        }
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self, event_loop))) {
            self.panic = Some(payload);
            // A second panic while closing must not hide the first.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.close(event_loop)));
            event_loop.exit();
        }
    }
}

impl ApplicationHandler<()> for Runner<'_> {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.guarded(event_loop, |r, el| r.on_new_events(el, cause));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.guarded(event_loop, Self::on_resumed);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, _event: ()) {
        self.guarded(event_loop, Self::on_user_event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        self.guarded(event_loop, |r, el| r.on_window_event(el, event));
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.guarded(event_loop, Self::on_about_to_wait);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.on_exiting();
    }
}

/// Opens the window, runs the program until the window closes, and returns. `ctx` may be shared
/// with the program's threads; their repaint requests wake the loop while it runs.
pub fn run(options: Options, ctx: egui::Context, app: &mut dyn App) -> Result<(), Error> {
    log::info!("{}", system_charset().describe());
    let event_loop = EventLoop::<()>::with_user_event().build().map_err(Error::EventLoop)?;
    let repaint = Arc::new(Repaint {
        due: Mutex::new(None),
        waker: Waker { proxy: Mutex::new(Some(event_loop.create_proxy())) },
        ui_thread: std::thread::current().id(),
    });
    {
        let repaint = repaint.clone();
        ctx.set_request_repaint_callback(move |info| repaint.request(Instant::now() + info.delay));
    }
    // One window: every egui viewport (deferred or immediate, such as floating panels a program
    // shows as native windows elsewhere) is drawn inside it. egui's default is already `true`;
    // set it anyway, since the context comes from the program.
    ctx.set_embed_viewports(true);
    let now = Instant::now();
    let mut runner = Runner {
        options,
        ctx: ctx.clone(),
        app,
        repaint: repaint.clone(),
        running: None,
        error: None,
        start: now,
        frames: 0,
        slept_since: now,
        redraw_queued: false,
        present_all: true,
        wait_timeout: None,
        woke_by_timeout: false,
        due_taken: None,
        panic: None,
    };
    let result = event_loop.run_app(&mut runner).map_err(Error::EventLoop);
    // Also covers a loop that ended without `exiting` (an error before the window opened).
    repaint.waker.disable();
    // The callback holds the repaint state; requests after this point go nowhere.
    ctx.set_request_repaint_callback(|_| {});
    let error = runner.error.take();
    let panic = runner.panic.take();
    drop(runner);
    // The GL context and window went with the runner.
    #[cfg(feature = "glow")]
    gl::close_library();
    if let Some(payload) = panic {
        std::panic::resume_unwind(payload);
    }
    result?;
    error.map_or(Ok(()), Err)
}

/// Shared single-threaded state, for programs that keep their [`WindowHandle`] in services.
pub type SharedHandle = Rc<RefCell<Option<WindowHandle>>>;
