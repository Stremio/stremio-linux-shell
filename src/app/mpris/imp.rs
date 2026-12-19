use std::cell::{Cell, RefCell};
use std::{rc::Rc, sync::OnceLock, time::Duration};

use gtk::glib::JoinHandle;
use gtk::glib::{self, subclass::Signal};
use gtk::{glib::clone, prelude::*, subclass::prelude::*};
use mpris_server::{Metadata, PlaybackStatus, Player, Time};
use tracing::error;

use crate::app::config::{APP_ID, APP_NAME};
use crate::spawn_local;

fn mpv_time(seconds: f64) -> Time {
    Time::from_micros((seconds.max(0.0) * 1_000_000.0).round() as i64)
}

#[derive(Default)]
pub struct Mpris {
    player: RefCell<Option<Rc<Player>>>,
    task: RefCell<Option<JoinHandle<()>>>,
    metadata: RefCell<Metadata>,
    duration_timeout: Cell<Option<glib::SourceId>>,
    position: Cell<Time>,
    paused: Cell<Option<bool>>,
}

#[glib::object_subclass]
impl ObjectSubclass for Mpris {
    const NAME: &'static str = "Mpris";
    type Type = super::Mpris;
    type ParentType = glib::Object;
}

impl ObjectImpl for Mpris {
    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("paused")
                    .param_types([bool::static_type()])
                    .build(),
                Signal::builder("raise").build(),
            ]
        })
    }
}

impl Mpris {
    pub fn start(&self) {
        self.stop();

        let object = self.obj();

        let emit_paused = clone!(
            #[weak]
            object,
            move |paused: bool| {
                object.emit_by_name::<()>("paused", &[&paused]);
            }
        );

        let emit_raise = clone!(
            #[weak]
            object,
            move || {
                object.emit_by_name::<()>("raise", &[]);
            }
        );

        let task = spawn_local!(clone!(
            #[weak]
            object,
            async move {
                let player = Player::builder(APP_NAME)
                    .identity(APP_NAME)
                    .desktop_entry(APP_ID)
                    .can_play(true)
                    .can_pause(true)
                    .can_raise(true)
                    .can_go_previous(false)
                    .can_go_next(false)
                    .build()
                    .await
                    .expect("Failed to start MPRIS server");

                let emit = emit_paused.clone();
                player.connect_play_pause(move |player| {
                    let paused = matches!(player.playback_status(), PlaybackStatus::Playing);
                    emit(paused);
                });

                let emit = emit_paused.clone();
                player.connect_play(move |_| emit(false));

                let emit = emit_paused.clone();
                player.connect_pause(move |_| emit(true));

                let emit = emit_paused.clone();
                player.connect_stop(move |_| emit(true));

                player.connect_raise(move |_| emit_raise());

                let player = Rc::new(player);

                // mpv and the web UI can both send updates while the bus name is acquired.
                let mpris = object.imp();
                player.set_position(mpris.position.get());
                mpris.player.replace(Some(player.clone()));
                mpris.publish_metadata();
                if let Some(paused) = mpris.paused.get() {
                    mpris.set_status(paused);
                }

                player.run().await;
            }
        ));

        self.task.replace(Some(task));
    }

    pub fn stop(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }

        self.cancel_duration_update();
        self.player.replace(None);
        self.metadata.take();
        self.position.set(Time::ZERO);
        self.paused.set(None);
    }

    pub fn set_status(&self, paused: bool) {
        self.paused.set(Some(paused));
        if let Some(player) = self.player.borrow().clone() {
            spawn_local!(async move {
                let status = match paused {
                    true => PlaybackStatus::Paused,
                    false => PlaybackStatus::Playing,
                };

                if let Err(e) = player.set_playback_status(status).await {
                    error!("Failed to set playback status: {e}");
                }
            });
        }
    }

    pub fn set_position(&self, seconds: f64, seeked: bool) {
        let position = mpv_time(seconds);
        self.position.set(position);
        if let Some(player) = self.player.borrow().as_ref() {
            player.set_position(position);
            if seeked {
                let player = player.clone();
                spawn_local!(async move {
                    if let Err(e) = player.seeked(position).await {
                        error!("Failed to emit Seeked: {e}");
                    }
                });
            }
        }
    }

    fn cancel_duration_update(&self) {
        if let Some(timeout) = self.duration_timeout.take() {
            timeout.remove();
        }
    }

    pub fn set_duration(&self, seconds: Option<f64>) {
        self.cancel_duration_update();
        let length = seconds.map(mpv_time).filter(|time| *time > Time::ZERO);
        let previous = self.metadata.borrow().length();
        if previous == length {
            return;
        }
        if previous.is_some() {
            self.metadata.borrow_mut().set_length(None);
            self.publish_metadata();
        }
        let Some(length) = length else {
            return;
        };

        // For streams without a fixed length, mpv can report the end of the
        // buffer as a continuously growing duration. Wait for it to settle.
        let timeout = glib::timeout_add_local_once(
            Duration::from_millis(500),
            clone!(
                #[weak(rename_to = mpris)]
                self,
                move || {
                    mpris.duration_timeout.take();
                    mpris.metadata.borrow_mut().set_length(Some(length));
                    mpris.publish_metadata();
                }
            ),
        );
        self.duration_timeout.set(Some(timeout));
    }

    pub fn set_metadata(&self, title: String, artist: Option<String>, art_url: Option<String>) {
        {
            let mut metadata = self.metadata.borrow_mut();
            metadata.set_title(Some(title));
            metadata.set_artist(Some(artist));
            metadata.set_art_url(art_url);
        }
        self.publish_metadata();
    }

    fn publish_metadata(&self) {
        if let Some(player) = self.player.borrow().clone() {
            let metadata = self.metadata.borrow().clone();
            spawn_local!(async move {
                if let Err(e) = player.set_metadata(metadata).await {
                    error!("Failed to set metadata: {e}");
                }
            });
        }
    }
}
