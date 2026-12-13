use gdk_wayland::{WaylandDisplay, wayland_client::Proxy};
use gtk::{
    gdk::GLContext,
    gio::Settings,
    glib::{self, Propagation, Properties, Variant, clone, subclass::Signal},
    prelude::*,
    subclass::prelude::*,
};
use libmpv2::{
    Error, Format, Mpv, SetData,
    events::{Event, PropertyData},
    mpv_end_file_reason,
    render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType},
};
use shellexpand::tilde;
use std::{cell::RefCell, env, os::raw::c_void, sync::OnceLock};
use tracing::{error, warn};

use crate::{app::config::APP_ID, spawn_local};

fn get_proc_address(_context: &GLContext, name: &str) -> *mut c_void {
    epoxy::get_proc_addr(name) as _
}

enum EventCallback {
    Render,
    Events,
}

#[derive(Properties)]
#[properties(wrapper_type = super::Video)]
pub struct Video {
    mpv: RefCell<Mpv>,
    render_context: RefCell<Option<RenderContext>>,
}

impl Default for Video {
    fn default() -> Self {
        let msg_level = match env::var("RUST_LOG").as_deref() {
            Ok("error") => "all=error",
            Ok("warn") => "all=warn",
            Ok("info") => "all=info",
            Ok("debug") => "all=debug",
            Ok("trace") => "all=trace",
            _ => "all=no",
        };

        // Required for libmpv to work alongside GTK
        gettextrs::setlocale(gettextrs::LocaleCategory::LcNumeric, "C")
            .expect("Failed to set LC_NUMERIC to C");

        let settings = Settings::new(APP_ID);
        let mpv_config_location = settings.string("mpv-config-location");
        let config_path = tilde(&mpv_config_location).to_string();

        let mpv = Mpv::with_initializer(|init| {
            if let Err(e) = init.set_property("include", config_path) {
                warn!("Failed to load config file: {e}");
            }

            init.set_property("vo", "libmpv")?;
            init.set_property("video-timing-offset", "0")?;
            init.set_property("video-sync", "audio")?;
            // Enable zero-copy hardware decoding by default. mpv otherwise
            // defaults to software decoding, and the web UI only ever asks for
            // the copy-back path (`hwdec=auto-copy`, remapped in mod.rs). Our GL
            // render context is created with the Wayland display, so mpv can use
            // the EGL/dmabuf interop (VAAPI on Mesa) and keep frames on the GPU.
            // `auto-safe` falls back to software when no safe interop exists.
            init.set_property("hwdec", "auto-safe")?;
            init.set_property("terminal", "yes")?;
            init.set_property("msg-level", msg_level)?;
            Ok(())
        })
        .expect("Failed to create mpv");

        mpv.disable_deprecated_events().ok();

        Self {
            mpv: RefCell::new(mpv),
            render_context: Default::default(),
        }
    }
}

impl Video {
    fn on_event<T: FnMut(Event)>(&self, mut callback: T) {
        while let Some(result) = self.mpv.borrow().wait_event(0.0) {
            match result {
                Ok(event) => callback(event),
                Err(Error::Raw(e)) => {
                    error!("MPV errored with: {e}");
                    self.obj()
                        .emit_by_name::<()>("playback-ended", &[&"error".to_string()]);
                }
                Err(e) => error!("Failed to wait for event: {e}"),
            }
        }
    }

    fn unobserve_properties(&self) {
        if let Err(e) = self.mpv.borrow().unobserve_property(0) {
            error!("Failed to unobserve properties: {e}");
        }
    }

    pub fn send_command(&self, name: &str, args: &[&str]) {
        if let Err(e) = self.mpv.borrow().command(name, args) {
            error!("Failed to send command {name}: {e}");
        }
    }

    pub fn observe_property(&self, name: &str, format: Format) {
        if let Err(e) = self.mpv.borrow().observe_property(name, format, 0) {
            error!("Failed to observe property {name}: {e}");
        }
    }

    pub fn set_property<T: SetData>(&self, name: &str, value: T) {
        if let Err(e) = self.mpv.borrow().set_property(name, value) {
            error!("Failed to set property {name}: {e}");
        }
    }
}

#[glib::object_subclass]
impl ObjectSubclass for Video {
    const NAME: &'static str = "Video";
    type Type = super::Video;
    type ParentType = gtk::GLArea;
}

#[glib::derived_properties]
impl ObjectImpl for Video {
    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("property-changed")
                    .param_types([str::static_type(), Variant::static_type()])
                    .build(),
                Signal::builder("playback-started").build(),
                Signal::builder("seeked")
                    .param_types([f64::static_type()])
                    .build(),
                Signal::builder("playback-ended")
                    .param_types([str::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for Video {
    fn realize(&self) {
        self.parent_realize();

        let object = self.obj();
        object.make_current();

        if object.error().is_some() {
            return;
        }

        if let Some(context) = object.context() {
            let mut mpv = self.mpv.borrow_mut();
            let (sender, receiver) = flume::unbounded::<EventCallback>();

            spawn_local!(clone!(
                #[weak(rename_to = video)]
                self,
                #[weak]
                object,
                async move {
                    let mut seeking = false;
                    while let Ok(event) = receiver.recv_async().await {
                        match event {
                            EventCallback::Render => {
                                object.queue_render();
                            }
                            EventCallback::Events => {
                                video.on_event(|event| match event {
                                    Event::StartFile => {
                                        seeking = false;
                                        object.emit_by_name::<()>("playback-started", &[]);
                                    }
                                    Event::Seek => seeking = true,
                                    Event::PlaybackRestart if seeking => {
                                        seeking = false;
                                        if let Ok(position) =
                                            video.mpv.borrow().get_property::<f64>("time-pos")
                                        {
                                            object.emit_by_name::<()>("seeked", &[&position]);
                                        }
                                    }
                                    Event::PropertyChange { name, change, .. } => {
                                        let value = match change {
                                            PropertyData::Str(v) => Some(v.to_variant()),
                                            PropertyData::Flag(v) => Some(v.to_variant()),
                                            PropertyData::Double(v) => Some(v.to_variant()),
                                            PropertyData::None => None,
                                            _ => return,
                                        };

                                        object.emit_by_name::<()>(
                                            "property-changed",
                                            &[&name, &value],
                                        );
                                    }
                                    Event::EndFile(reason) => {
                                        let reason = match reason {
                                            mpv_end_file_reason::Eof => "eof".to_string(),
                                            mpv_end_file_reason::Stop => "stop".to_string(),
                                            mpv_end_file_reason::Redirect => "redirect".to_string(),
                                            mpv_end_file_reason::Error => "error".to_string(),
                                            mpv_end_file_reason::Quit => "quit".to_string(),
                                            _ => "other".to_string(),
                                        };

                                        object.emit_by_name::<()>("playback-ended", &[&reason]);
                                        video.unobserve_properties();
                                    }
                                    _ => {}
                                });
                            }
                        }
                    }
                }
            ));

            let wakeup_sender = sender.clone();
            mpv.set_wakeup_callback(move || {
                wakeup_sender.send(EventCallback::Events).ok();
            });

            let mut render_params = vec![
                RenderParam::ApiType(RenderParamApiType::OpenGl),
                RenderParam::InitParams(OpenGLInitParams {
                    get_proc_address,
                    ctx: context,
                }),
            ];

            let display = object.display();
            if let Ok(display) = display.downcast::<WaylandDisplay>()
                && let Some(display) = display.wl_display()
            {
                render_params.push(RenderParam::WaylandDisplay(
                    display.id().as_ptr() as *const c_void
                ));
            }

            let mpv_handle = unsafe { mpv.ctx.as_mut() };
            let mut render_context = RenderContext::new(mpv_handle, render_params)
                .expect("Failed to create render context");

            let render_sender = sender.clone();
            render_context.set_update_callback(move || {
                render_sender.send(EventCallback::Render).ok();
            });

            *self.render_context.borrow_mut() = Some(render_context);
        }
    }

    fn unrealize(&self) {
        self.obj().make_current();
        if let Some(render_context) = self.render_context.borrow_mut().take() {
            drop(render_context);
        }

        self.parent_unrealize();
    }
}

impl GLAreaImpl for Video {
    fn render(&self, _context: &GLContext) -> Propagation {
        let object = self.obj();

        let mut fbo = 0;
        unsafe {
            epoxy::GetIntegerv(epoxy::FRAMEBUFFER_BINDING, &mut fbo);
        }

        let scale_factor = object.scale_factor();
        let width = object.width() * scale_factor;
        let height = object.height() * scale_factor;

        if let Some(ref render_context) = *self.render_context.borrow() {
            render_context
                .render::<GLContext>(fbo, width, height, true)
                .expect("Failed to render");
        }

        Propagation::Stop
    }
}
