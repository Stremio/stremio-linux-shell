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
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    env,
    os::raw::c_void,
    sync::OnceLock,
};
use tracing::{error, warn};

use crate::{app::config::APP_ID, spawn_local};

fn get_proc_address(_context: &GLContext, name: &str) -> *mut c_void {
    epoxy::get_proc_addr(name) as _
}

enum EventCallback {
    Render,
    Events,
}

type Submit = Box<dyn FnOnce(&Mpv, u64) -> libmpv2::Result<()>>;

struct Control {
    name: String,
    submit: Submit,
    absolute_seek: bool,
}

impl Control {
    fn is_absolute_seek(name: &str, args: &[String]) -> bool {
        name == "seek"
            && matches!(args, [_, flags, ..] if matches!(
                flags.split('+').next(),
                Some("absolute" | "absolute-percent")
            ))
    }

    fn queue(self, controls: &mut VecDeque<Self>) {
        // Only replace the unsent tail. Relative seeks and intervening controls
        // may depend on the previous target.
        if self.absolute_seek && controls.back().is_some_and(|last| last.absolute_seek) {
            controls.pop_back();
        }
        controls.push_back(self);
    }

    fn is_subtitle(&self) -> bool {
        matches!(self.name.as_str(), "sub-add" | "sub-remove")
    }
}

#[derive(Properties)]
#[properties(wrapper_type = super::Video)]
pub struct Video {
    mpv: RefCell<Mpv>,
    render_context: RefCell<Option<RenderContext>>,
    controls: RefCell<VecDeque<Control>>,
    pending_control: RefCell<Option<(u64, String)>>,
    pending_subtitle: Cell<Option<u64>>,
    next_request: Cell<u64>,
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
            controls: Default::default(),
            pending_control: Default::default(),
            pending_subtitle: Default::default(),
            next_request: Default::default(),
        }
    }
}

impl Video {
    fn on_event<T: Fn(Event)>(&self, callback: T) {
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

    fn dispatch(&self) {
        while self.pending_control.borrow().is_none() {
            let control = {
                let mut controls = self.controls.borrow_mut();
                let subtitle_pending = self.pending_subtitle.get().is_some();
                controls
                    .iter()
                    .position(|control| !subtitle_pending || !control.is_subtitle())
                    .and_then(|index| controls.remove(index))
            };
            let Some(control) = control else {
                break;
            };

            let id = self.next_request.get();
            self.next_request.set(id + 1);

            match (control.submit)(&self.mpv.borrow(), id) {
                Ok(()) if control.name == "sub-add" => self.pending_subtitle.set(Some(id)),
                Ok(()) => *self.pending_control.borrow_mut() = Some((id, control.name)),
                Err(e) => error!("Failed to send {}: {e}", control.name),
            }
        }
    }

    fn enqueue(&self, control: Control) {
        control.queue(&mut self.controls.borrow_mut());
        self.dispatch();
    }

    fn on_reply(&self, id: u64, result: libmpv2::Result<()>) {
        let name = if self.pending_subtitle.get() == Some(id) {
            self.pending_subtitle.set(None);
            Some("sub-add".to_owned())
        } else {
            self.pending_control
                .borrow_mut()
                .take_if(|(pending, _)| *pending == id)
                .map(|(_, name)| name)
        };

        if let (Some(name), Err(e)) = (name, result) {
            error!("Failed to send {name}: {e}");
        }

        self.dispatch();
    }

    pub fn send_command(&self, name: String, args: Vec<String>) {
        if matches!(name.as_str(), "loadfile" | "stop") {
            self.controls
                .borrow_mut()
                .retain(|control| !control.is_subtitle());
        }

        let command = name.clone();
        self.enqueue(Control {
            absolute_seek: Control::is_absolute_seek(&name, &args),
            name,
            submit: Box::new(move |mpv, id| {
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                mpv.command_async(&command, &args, id)
            }),
        });
    }

    pub fn observe_property(&self, name: &str, format: Format) {
        if let Err(e) = self.mpv.borrow().observe_property(name, format, 0) {
            error!("Failed to observe property {name}: {e}");
        }
    }

    pub fn set_property<T: SetData + 'static>(&self, name: &str, value: T) {
        let property = name.to_owned();
        self.enqueue(Control {
            absolute_seek: matches!(name, "time-pos" | "percent-pos"),
            name: name.to_owned(),
            submit: Box::new(move |mpv, id| mpv.set_property_async(&property, value, id)),
        });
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
                    while let Ok(event) = receiver.recv_async().await {
                        match event {
                            EventCallback::Render => {
                                object.queue_render();
                            }
                            EventCallback::Events => {
                                video.on_event(|event| match event {
                                    Event::StartFile => {
                                        object.emit_by_name::<()>("playback-started", &[]);
                                    }
                                    Event::PropertyChange { name, change, .. } => {
                                        let value = match change {
                                            PropertyData::Str(v) => Some(v.to_variant()),
                                            PropertyData::Flag(v) => Some(v.to_variant()),
                                            PropertyData::Double(v) => Some(v.to_variant()),
                                            _ => None,
                                        };

                                        if let Some(value) = value {
                                            object.emit_by_name::<()>(
                                                "property-changed",
                                                &[&name, &value],
                                            );
                                        }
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
                                    Event::CommandReply {
                                        reply_userdata,
                                        result,
                                    }
                                    | Event::SetPropertyReply {
                                        reply_userdata,
                                        result,
                                    } => video.on_reply(reply_userdata, result),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &str, args: &[&str]) -> Control {
        let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        Control {
            name: name.into(),
            absolute_seek: Control::is_absolute_seek(name, &args),
            submit: Box::new(|_, _| unreachable!()),
        }
    }

    #[test]
    fn keeps_latest_queued_target() {
        let mut queue = VecDeque::new();
        command("seek", &["30", "absolute"]).queue(&mut queue);
        command("seek", &["10", "absolute+exact"]).queue(&mut queue);
        let mut latest = command("seek", &["40", "absolute-percent"]);
        latest.name = "latest".into();
        latest.queue(&mut queue);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].name, "latest");
    }

    #[test]
    fn preserves_relative_seeks_and_ordering() {
        for barrier in [
            command("seek", &["5"]),
            command("seek", &["5", "relative+exact"]),
            command("seek", &["5", "relative-percent"]),
            command("cycle", &["pause"]),
            command("loadfile", &["movie"]),
            command("stop", &[]),
        ] {
            let mut queue = VecDeque::new();
            command("seek", &["30", "absolute"]).queue(&mut queue);
            barrier.queue(&mut queue);
            command("seek", &["40", "absolute"]).queue(&mut queue);
            assert_eq!(queue.len(), 3);
        }
    }
}
