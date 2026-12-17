mod imp;

use adw::subclass::prelude::*;
use gtk::{
    Widget,
    gdk::prelude::{DisplayExt, MonitorExt, SurfaceExt},
    gio,
    glib::{self, object::IsA},
    prelude::{GtkWindowExt, NativeExt, WidgetExt},
};

use crate::app::Application;

use imp::SavedFrame;

const MINI_PLAYER_MIN_WIDTH: i32 = 320;
const MINI_PLAYER_MIN_HEIGHT: i32 = 180;
const MINI_PLAYER_SCREEN_PERCENT: i32 = 30;
const MINI_PLAYER_FALLBACK_WIDTH: i32 = 640;

glib::wrapper! {
    pub struct Window(ObjectSubclass<imp::Window>)
    @extends gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow, gtk::Widget,
    @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::ShortcutManager, gtk::Native, gtk::Root;
}

impl Window {
    pub fn new(application: &Application) -> Self {
        glib::Object::builder()
            .property("application", application)
            .build()
    }

    pub fn set_underlay(&self, widget: &impl IsA<Widget>) {
        let window = self.imp();

        window.overlay.set_child(Some(widget));
    }

    pub fn set_overlay(&self, widget: &impl IsA<Widget>) {
        let window = self.imp();

        window.overlay.add_overlay(&graphics_offload(widget));
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        // Fullscreen replaces the mini player
        if fullscreen {
            self.set_picture_in_picture(false);
        }

        self.imp().show_header(!fullscreen);
        self.set_fullscreened(fullscreen);
    }

    /// Enters or leaves the mini player for the web's picture in picture control: the window
    /// shrinks to a small 16:9 size and gets its previous size back afterwards. It isn't kept
    /// on top or moved: on Wayland that is up to the user (e.g. "Always on Top" in GNOME).
    pub fn set_picture_in_picture(&self, enabled: bool) {
        let window = self.imp();
        if enabled == window.picture_in_picture.get() {
            return;
        }

        if enabled {
            let (width_request, height_request) = self.size_request();
            window.pip_restore.set(Some(SavedFrame {
                width: self.default_width(),
                height: self.default_height(),
                maximized: self.is_maximized(),
                width_request,
                height_request,
            }));

            if self.is_fullscreen() {
                self.set_fullscreen(false);
            }
            self.unmaximize();

            let header_height = window.header_height();
            let (width, height) = self.mini_player_size(header_height);
            self.set_size_request(
                MINI_PLAYER_MIN_WIDTH,
                MINI_PLAYER_MIN_HEIGHT + header_height,
            );
            self.set_default_size(width, height);
        } else if let Some(saved) = window.pip_restore.take() {
            self.set_size_request(saved.width_request, saved.height_request);
            self.set_default_size(saved.width, saved.height);
            if saved.maximized {
                self.maximize();
            }
        }

        window.picture_in_picture.set(enabled);
        self.notify_picture_in_picture();
    }

    /// 16:9 video area plus the header, a share of the monitor's width
    fn mini_player_size(&self, header_height: i32) -> (i32, i32) {
        let monitor_width = self
            .surface()
            .and_then(|surface| surface.display().monitor_at_surface(&surface))
            .map(|monitor| monitor.geometry().width())
            .unwrap_or(0);

        let width = if monitor_width > 0 {
            (monitor_width * MINI_PLAYER_SCREEN_PERCENT / 100).max(MINI_PLAYER_MIN_WIDTH)
        } else {
            MINI_PLAYER_FALLBACK_WIDTH
        };

        (width, width * 9 / 16 + header_height)
    }

    pub fn connect_visibility<T: Fn(bool) + 'static>(&self, callback: T) {
        self.connect_visible_notify(move |window| {
            callback(window.is_visible());
        });
    }

    fn request_backgound(&self) {
        self.imp().request_backgound();
    }

    pub fn disable_idling(&self) {
        self.imp().disable_idling();
    }

    pub fn enable_idling(&self) {
        self.imp().enable_idling();
    }

    pub fn open_uri(&self, uri: String) {
        self.imp().open_uri(uri);
    }

    pub fn open_file(&self, file_path: String) {
        self.imp().open_file(file_path);
    }
}

fn graphics_offload(widget: &impl IsA<Widget>) -> gtk::GraphicsOffload {
    gtk::GraphicsOffload::builder()
        .vexpand(true)
        .hexpand(true)
        .child(widget)
        .build()
}
