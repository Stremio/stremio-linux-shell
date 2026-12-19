use std::{
    env,
    ffi::{c_char, c_int, c_void},
    ptr,
};

use libloading::os::unix::Library;

type XOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type XCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type XFlush = unsafe extern "C" fn(*mut c_void) -> c_int;
type XScreenSaverQueryExtension =
    unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_int;
type XScreenSaverSuspend = unsafe extern "C" fn(*mut c_void, c_int);

/// Inhibits the X11 screen saver and DPMS timer while this value is alive.
///
/// The suspension is tied to the X11 connection, so the X server automatically
/// releases it if the process crashes or exits.
pub struct X11ScreenSaver {
    display: *mut c_void,
    suspend: XScreenSaverSuspend,
    close_display: XCloseDisplay,
    flush: XFlush,
    _x11: Library,
    _xss: Library,
}

impl X11ScreenSaver {
    pub fn inhibit() -> Result<Self, String> {
        if env::var_os("DISPLAY").is_none() {
            return Err("DISPLAY is not set".to_string());
        }

        let x11 = load_library(&["libX11.so.6", "libX11.so"])?;
        let xss = load_library(&["libXss.so.1", "libXss.so"])?;

        let open_display: XOpenDisplay = load_symbol(&x11, b"XOpenDisplay\0")?;
        let close_display: XCloseDisplay = load_symbol(&x11, b"XCloseDisplay\0")?;
        let flush: XFlush = load_symbol(&x11, b"XFlush\0")?;
        let query_extension: XScreenSaverQueryExtension =
            load_symbol(&xss, b"XScreenSaverQueryExtension\0")?;
        let suspend: XScreenSaverSuspend = load_symbol(&xss, b"XScreenSaverSuspend\0")?;

        let display = unsafe { open_display(ptr::null()) };
        if display.is_null() {
            return Err("XOpenDisplay failed".to_string());
        }

        let mut event_base = 0;
        let mut error_base = 0;
        if unsafe { query_extension(display, &mut event_base, &mut error_base) } == 0 {
            unsafe { close_display(display) };
            return Err("MIT-SCREEN-SAVER extension is unavailable".to_string());
        }

        unsafe {
            suspend(display, 1);
            flush(display);
        }

        Ok(Self {
            display,
            suspend,
            close_display,
            flush,
            _x11: x11,
            _xss: xss,
        })
    }
}

impl Drop for X11ScreenSaver {
    fn drop(&mut self) {
        unsafe {
            (self.suspend)(self.display, 0);
            (self.flush)(self.display);
            (self.close_display)(self.display);
        }
    }
}

fn load_library(names: &[&str]) -> Result<Library, String> {
    let mut last_error = String::new();

    for name in names {
        match unsafe { Library::new(*name) } {
            Ok(library) => return Ok(library),
            Err(e) => last_error = format!("{name}: {e}"),
        }
    }

    Err(format!("Failed to load X11 library ({last_error})"))
}

fn load_symbol<T: Copy>(library: &Library, name: &[u8]) -> Result<T, String> {
    unsafe { library.get::<T>(name) }
        .map(|symbol| *symbol)
        .map_err(|e| {
            let name = String::from_utf8_lossy(&name[..name.len().saturating_sub(1)]);
            format!("Failed to resolve {name}: {e}")
        })
}
