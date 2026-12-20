//! Optional SDL2 framebuffer window for `hydra-doom-host --sdl`.
//!
//! The real window (320x200 RGBA display + keyboard polling, dlopen
//! based exactly like `gameboy/src/sdl_window.rs`) only compiles
//! under the `sdl2` Cargo feature, so headless builds and CI never
//! require SDL2 installed. Without the feature, `--sdl` prints a
//! clear message and the match runs headless.

pub const FB_WIDTH: usize = 320;
pub const FB_HEIGHT: usize = 200;

/// Window handle. With `--features sdl2` this owns an SDL2 window;
/// otherwise it is a no-op stub.
pub struct SdlWindow {
    #[cfg(feature = "sdl2")]
    inner: Option<sdl2_impl::Window>,
    #[cfg(not(feature = "sdl2"))]
    _private: (),
}

// The SDL window is only ever touched from the match coordinator
// thread (checkpoint hook), never concurrently.
#[cfg(feature = "sdl2")]
unsafe impl Send for SdlWindow {}

impl SdlWindow {
    pub fn new(title: &str) -> Result<Self, String> {
        #[cfg(feature = "sdl2")]
        {
            Ok(Self { inner: Some(sdl2_impl::Window::new(title)?) })
        }
        #[cfg(not(feature = "sdl2"))]
        {
            let _ = title;
            Err("SDL2 window unavailable: this hydra-doom-host was built \
                 headless (rebuild with `--features sdl2` to enable --sdl); \
                 running headless instead"
                .to_string())
        }
    }

    /// Present one 320x200 RGBA frame. Returns `false` when the user
    /// asked to quit (Esc / window close).
    pub fn present(&mut self, rgba: &[u8]) -> bool {
        #[cfg(feature = "sdl2")]
        {
            match self.inner.as_mut() {
                Some(w) => w.present(rgba),
                None => true,
            }
        }
        #[cfg(not(feature = "sdl2"))]
        {
            let _ = rgba;
            true
        }
    }

    pub fn is_headless_build() -> bool {
        !cfg!(feature = "sdl2")
    }
}

/// Show a single static framebuffer and wait until quit (used by the
/// single-player `--sdl` path after the run).
pub fn show_framebuffer(rgba: &[u8]) -> Result<(), String> {
    let mut win = SdlWindow::new("hydra-doom-host")?;
    loop {
        if !win.present(rgba) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(16));
    }
    Ok(())
}

#[cfg(feature = "sdl2")]
mod sdl2_impl {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::ptr;

    const SDL_INIT_VIDEO: u32 = 0x0000_0020;
    const SDL_WINDOWPOS_CENTERED: c_int = 0x2FFF_0000u32 as c_int;
    const SDL_WINDOW_SHOWN: u32 = 0x0000_0004;
    const SDL_WINDOW_RESIZABLE: u32 = 0x0000_0020;
    const SDL_RENDERER_ACCELERATED: u32 = 0x0000_0002;
    const SDL_RENDERER_PRESENTVSYNC: u32 = 0x0000_0004;
    const SDL_PIXELFORMAT_RGBA32: u32 = 0x1710_1801;
    const SDL_TEXTUREACCESS_STREAMING: c_int = 1;
    const SDL_QUIT: u32 = 0x100;
    const SC_ESCAPE: usize = 41;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SdlEvent {
        type_: u32,
        pad: [u8; 60],
    }
    impl Default for SdlEvent {
        fn default() -> Self {
            Self { type_: 0, pad: [0u8; 60] }
        }
    }

    type Cfn<A> = unsafe extern "C" fn(A) -> c_int;

    pub struct Window {
        handle: *mut c_void,
        window: *mut c_void,
        renderer: *mut c_void,
        texture: *mut c_void,
        sdl_quit: unsafe extern "C" fn(),
        sdl_destroy_window: unsafe extern "C" fn(*mut c_void),
        sdl_destroy_renderer: unsafe extern "C" fn(*mut c_void),
        sdl_destroy_texture: unsafe extern "C" fn(*mut c_void),
        sdl_update_texture: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, c_int) -> c_int,
        sdl_render_clear: unsafe extern "C" fn(*mut c_void) -> c_int,
        sdl_render_copy: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> c_int,
        sdl_render_present: unsafe extern "C" fn(*mut c_void),
        sdl_poll_event: unsafe extern "C" fn(*mut SdlEvent) -> c_int,
        sdl_get_keyboard_state: unsafe extern "C" fn(*mut c_int) -> *const u8,
        sdl_get_error: unsafe extern "C" fn() -> *const c_char,
    }

    #[cfg(windows)]
    unsafe extern "system" {
        fn LoadLibraryA(name: *const c_char) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    unsafe fn lib_open(path: *const c_char) -> *mut c_void {
        #[cfg(unix)]
        {
            unsafe { libc::dlopen(path, libc::RTLD_LAZY | libc::RTLD_LOCAL) }
        }
        #[cfg(windows)]
        {
            unsafe { LoadLibraryA(path) }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            ptr::null_mut()
        }
    }

    unsafe fn lib_close(handle: *mut c_void) {
        #[cfg(unix)]
        unsafe {
            libc::dlclose(handle);
        }
        #[cfg(windows)]
        unsafe {
            FreeLibrary(handle);
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = handle;
        }
    }

    unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T, String> {
        let c = CString::new(name).map_err(|e| e.to_string())?;
        let sym = unsafe {
            #[cfg(unix)]
            {
                libc::dlsym(handle, c.as_ptr())
            }
            #[cfg(windows)]
            {
                GetProcAddress(handle, c.as_ptr())
            }
            #[cfg(not(any(unix, windows)))]
            {
                ptr::null_mut()
            }
        };
        if sym.is_null() {
            return Err(format!("missing SDL2 symbol '{name}'"));
        }
        Ok(unsafe { std::mem::transmute_copy(&sym) })
    }

    impl Window {
        pub fn new(title: &str) -> Result<Self, String> {
            #[cfg(unix)]
            let candidates = [
                "/opt/homebrew/lib/libSDL2.dylib",
                "/usr/local/lib/libSDL2.dylib",
                "libSDL2.dylib",
                "libSDL2-2.0.0.dylib",
                "libSDL2-2.0.so.0",
                "libSDL2.so",
            ];
            #[cfg(windows)]
            let candidates = ["SDL2.dll", "libSDL2-2.0.0.dll", "libSDL2.dll"];
            #[cfg(not(any(unix, windows)))]
            let candidates: [&str; 0] = [];
            let mut handle = ptr::null_mut();
            for cand in &candidates {
                let cpath = CString::new(*cand).unwrap();
                let h = unsafe { lib_open(cpath.as_ptr()) };
                if !h.is_null() {
                    handle = h;
                    break;
                }
            }
            if handle.is_null() {
                return Err("could not load libSDL2 via dlopen (install via `brew install sdl2` or your distro SDL2 package)".into());
            }
            unsafe {
                let sdl_init: Cfn<u32> = load_sym(handle, "SDL_Init")?;
                let sdl_create_window: unsafe extern "C" fn(*const c_char, c_int, c_int, c_int, c_int, u32) -> *mut c_void =
                    load_sym(handle, "SDL_CreateWindow")?;
                let sdl_create_renderer: unsafe extern "C" fn(*mut c_void, c_int, u32) -> *mut c_void =
                    load_sym(handle, "SDL_CreateRenderer")?;
                let sdl_create_texture: unsafe extern "C" fn(*mut c_void, u32, c_int, c_int, c_int) -> *mut c_void =
                    load_sym(handle, "SDL_CreateTexture")?;
                let sdl_get_error: unsafe extern "C" fn() -> *const c_char = load_sym(handle, "SDL_GetError")?;
                let err = |w: &Window| -> String {
                    let p = (w.sdl_get_error)();
                    if p.is_null() {
                        "SDL2 error".to_string()
                    } else {
                        unsafe { CStr::from_ptr(p) }.to_string_lossy().to_string()
                    }
                };
                if sdl_init(SDL_INIT_VIDEO) != 0 {
                    return Err("SDL_Init(VIDEO) failed".into());
                }
                let mut win = Window {
                    handle,
                    window: ptr::null_mut(),
                    renderer: ptr::null_mut(),
                    texture: ptr::null_mut(),
                    sdl_quit: load_sym(handle, "SDL_Quit")?,
                    sdl_destroy_window: load_sym(handle, "SDL_DestroyWindow")?,
                    sdl_destroy_renderer: load_sym(handle, "SDL_DestroyRenderer")?,
                    sdl_destroy_texture: load_sym(handle, "SDL_DestroyTexture")?,
                    sdl_update_texture: load_sym(handle, "SDL_UpdateTexture")?,
                    sdl_render_clear: load_sym(handle, "SDL_RenderClear")?,
                    sdl_render_copy: load_sym(handle, "SDL_RenderCopy")?,
                    sdl_render_present: load_sym(handle, "SDL_RenderPresent")?,
                    sdl_poll_event: load_sym(handle, "SDL_PollEvent")?,
                    sdl_get_keyboard_state: load_sym(handle, "SDL_GetKeyboardState")?,
                    sdl_get_error,
                };
                let ctitle = CString::new(title).unwrap();
                win.window = sdl_create_window(
                    ctitle.as_ptr(),
                    SDL_WINDOWPOS_CENTERED,
                    SDL_WINDOWPOS_CENTERED,
                    (super::FB_WIDTH * 3) as c_int,
                    (super::FB_HEIGHT * 3) as c_int,
                    SDL_WINDOW_SHOWN | SDL_WINDOW_RESIZABLE,
                );
                if win.window.is_null() {
                    let m = err(&win);
                    return Err(format!("SDL_CreateWindow failed: {m}"));
                }
                win.renderer = sdl_create_renderer(win.window, -1, SDL_RENDERER_ACCELERATED | SDL_RENDERER_PRESENTVSYNC);
                if win.renderer.is_null() {
                    win.renderer = sdl_create_renderer(win.window, -1, 0);
                }
                if win.renderer.is_null() {
                    let m = err(&win);
                    return Err(format!("SDL_CreateRenderer failed: {m}"));
                }
                win.texture = sdl_create_texture(
                    win.renderer,
                    SDL_PIXELFORMAT_RGBA32,
                    SDL_TEXTUREACCESS_STREAMING,
                    super::FB_WIDTH as c_int,
                    super::FB_HEIGHT as c_int,
                );
                if win.texture.is_null() {
                    let m = err(&win);
                    return Err(format!("SDL_CreateTexture failed: {m}"));
                }
                Ok(win)
            }
        }

        pub fn present(&mut self, rgba: &[u8]) -> bool {
            unsafe {
                let mut ev = SdlEvent::default();
                while (self.sdl_poll_event)(&mut ev) != 0 {
                    if ev.type_ == SDL_QUIT {
                        return false;
                    }
                }
                let mut numkeys: c_int = 0;
                let keys_ptr = (self.sdl_get_keyboard_state)(&mut numkeys);
                if !keys_ptr.is_null() && numkeys as usize > SC_ESCAPE {
                    let keys = std::slice::from_raw_parts(keys_ptr, numkeys as usize);
                    if keys[SC_ESCAPE] != 0 {
                        return false;
                    }
                }
                if rgba.len() >= super::FB_WIDTH * super::FB_HEIGHT * 4 {
                    (self.sdl_update_texture)(
                        self.texture,
                        ptr::null(),
                        rgba.as_ptr() as *const c_void,
                        (super::FB_WIDTH * 4) as c_int,
                    );
                }
                (self.sdl_render_clear)(self.renderer);
                (self.sdl_render_copy)(self.renderer, self.texture, ptr::null_mut(), ptr::null_mut());
                (self.sdl_render_present)(self.renderer);
                true
            }
        }
    }

    impl Drop for Window {
        fn drop(&mut self) {
            unsafe {
                if !self.texture.is_null() {
                    (self.sdl_destroy_texture)(self.texture);
                }
                if !self.renderer.is_null() {
                    (self.sdl_destroy_renderer)(self.renderer);
                }
                if !self.window.is_null() {
                    (self.sdl_destroy_window)(self.window);
                }
                (self.sdl_quit)();
                if !self.handle.is_null() {
                    lib_close(self.handle);
                }
            }
        }
    }
}
