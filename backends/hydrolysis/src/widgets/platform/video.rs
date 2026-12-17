//! The video leaves on the web: the browser's own `<video>` element.
//!
//! The page's media element is the web's native player, the counterpart of
//! `AVPlayer` on Apple platforms. Each `Video` and `VideoPlayer` mounts one
//! `<video>` as hosted content: the engine places it on a DOM plane at the
//! leaf's laid-out frame, clip and stacking order, and the browser decodes,
//! composites and draws its controls. Its pixels never reach the engine, so
//! GPU effects do not apply to them.
//!
//! The bridge plays what the element plays. Progressive sources play
//! everywhere; an HLS source plays where the element reports it can; DASH
//! fails with a playback error. DRM-protected sources are realized through W3C
//! Encrypted Media Extensions (EME): the coordinator selects a browser key
//! system from the media's initialization data, exchanges license and
//! provisioning messages through `DrmConfiguration` over Fetch, manages the
//! `MediaKeys` and `MediaKeySession` lifecycle per loaded source, and fails
//! fast when EME is unavailable or the required key system is unsupported. The
//! browser owns buffering, so the playback policy's buffering hints have no
//! counterpart here, the element cannot step by frame, and it exposes no
//! embedded audio or video tracks to select. Sidecar subtitle tracks become
//! `<track>` children of the element.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Computed, Signal};
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use waterui_capture::ContentLedger;
use waterui_capture::content_ledger::OwedContent;
use waterui_core::{Environment, Native, OneOf3, View, contract_violation};
use waterui_video::video::{
    AudioTrackSelection, BoundVideoEventHandler, ContentMode, NativeVideoConfig,
    NativeVideoPlayerConfig, PlaybackConfiguration, PlaybackOutputPath, PlaybackPowerPolicy,
    SubtitleSelection, SubtitleTrackInfo, SubtitleTrackOrigin, TrackCatalog, VideoConfig,
    VideoEvent, VideoPlayerConfig, VideoProjection, VideoTrackSelection,
};
use waterui_video::{
    Delivery, DrmConfiguration, LiveWindow, MediaItem, OfflineDrmKeySet, PlaybackMetrics,
    PlaybackPhase, PlayerController, RepeatMode, Video, VideoPlayer, Volume, fit_video,
};
use web_sys::{
    Headers, HtmlElement, HtmlTrackElement, HtmlVideoElement, MediaEncryptedEvent,
    MediaKeyMessageEvent, MediaKeyMessageType, MediaKeySession, MediaKeySessionType,
    MediaKeySystemAccess, MediaKeySystemConfiguration, MediaKeySystemMediaCapability, MediaKeys,
    MediaKeysRequirement, Navigator, Request, RequestInit, RequestMode, Response, TextTrackMode,
};

use super::video_eme;
use crate::time::Instant;
use crate::{HostedContent, HostedObject, HostedOcclusion, HostedView};

/// The MIME type an HLS playlist is offered to the element as.
const HLS_MIME: &str = "application/vnd.apple.mpegurl";

/// The playback contract as the leaves receive it, its event handler bound
/// to the environment the view was realized in.
type BoundPlayback = PlaybackConfiguration<Option<BoundVideoEventHandler>>;

/// Why the browser's `<video>` element failed to decode or load its source.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct WebVideoLoadError(String);

/// The `Video` realization.
pub fn video(config: NativeVideoConfig, env: &Environment) -> impl View {
    let VideoConfig {
        playback,
        content_mode,
        projection,
    } = config;
    leaf::<Video>(playback, content_mode, &projection, false, env)
}

/// The `VideoPlayer` realization.
pub fn video_player(config: NativeVideoPlayerConfig, env: &Environment) -> impl View {
    let VideoPlayerConfig {
        playback,
        content_mode,
        projection,
        show_controls,
    } = config;
    leaf::<VideoPlayer>(playback, content_mode, &projection, show_controls, env)
}

/// One leaf: the element, the coordinator mirroring the playback contract
/// into it, and the hosted view that places it.
fn leaf<V: 'static>(
    playback: BoundPlayback,
    content_mode: Option<ContentMode>,
    projection: &VideoProjection,
    controls: bool,
    env: &Environment,
) -> impl View + use<V> {
    // A configuration this realization cannot honour is a contract violation
    // by the app: it is reported and the video is not drawn.
    if projection.is_spherical() {
        contract_violation!(
            "spherical video projection is not supported by the web video element realization; the video is not drawn"
        );
        return OneOf3::A(());
    }
    match playback.playback_policy.get_power() {
        PlaybackPowerPolicy::PlatformManaged => {}
        PlaybackPowerPolicy::RequireAudioOffload
        | PlaybackPowerPolicy::RequireAudioVideoTunneling => {
            contract_violation!(
                "{:?} cannot be satisfied by the web video element realization; the video is not drawn",
                playback.playback_policy.get_power()
            );
            return OneOf3::A(());
        }
        other => {
            contract_violation!(
                "hydrolysis web video: unsupported playback power policy {other:?}; the video is not drawn"
            );
            return OneOf3::A(());
        }
    }
    let object_fit = match content_mode {
        Some(ContentMode::Fit) => "contain",
        Some(ContentMode::Fill) => "cover",
        None => "fill",
    };
    let owe_first_frame: fn(&Environment, String) -> Option<OwedContent> = ContentLedger::owe::<V>;
    let Some(element) = video_element(object_fit, controls) else {
        let initial_url = playback.source.snapshot().source().to_string();
        if let Some(owed) = owe_first_frame(env, initial_url) {
            owed.fail(WebVideoLoadError(String::from(
                "failed to create a <video> element",
            )));
        }
        return OneOf3::A(());
    };
    let player = Player::new(element, playback, env, owe_first_frame);
    let aspect = player.aspect.clone().into();
    let natural_width = player.natural_width.clone().into();
    let hosted = Native::new(HostedView::new(VideoContent { player }));
    match content_mode {
        Some(ContentMode::Fit) => OneOf3::B(fit_video(hosted, aspect, natural_width)),
        Some(ContentMode::Fill) | None => OneOf3::C(hosted),
    }
}

/// Carries on past a failed DOM call: the element belongs to the browser, and
/// a call it refuses leaves it as it was. The failure is logged.
fn dom_call<T>(result: Result<T, JsValue>, what: &str) -> Option<T> {
    result
        .inspect_err(|error| tracing::error!(?error, "hydrolysis web video: {what} failed"))
        .ok()
}

/// A `<video>` element with the CSS `object-fit` of the content mode and the
/// browser's controls when `controls` is set. `None` (logged) when the page
/// gives no element to create.
fn video_element(object_fit: &str, controls: bool) -> Option<HtmlVideoElement> {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        tracing::error!("hydrolysis web video: the page has no document; the video is not drawn");
        return None;
    };
    let element: HtmlVideoElement = dom_call(
        document.create_element("video"),
        "creating a <video> element",
    )?
    .unchecked_into();
    element.set_controls(controls);
    element.set_preload("auto");
    // Inline on iOS Safari, which otherwise takes playback fullscreen.
    dom_call(
        element.set_attribute("playsinline", ""),
        "marking the element inline",
    );
    let style = element.style();
    for (property, value) in [
        ("object-fit", object_fit),
        // A player letterboxes on black, as the platform players do; a bare
        // video shows whatever lies behind its letterbox.
        (
            "background-color",
            if controls { "black" } else { "transparent" },
        ),
    ] {
        dom_call(style.set_property(property, value), "styling the element");
    }
    Some(element)
}

/// A DOM event listener, registered while it is held.
type Listener = Closure<dyn FnMut(web_sys::Event)>;

/// What one media event does to the coordinator.
type Handler = fn(&Rc<Player>);

/// The bindings the coordinator watches and writes, lifted off
/// [`PlaybackConfiguration`].
struct Bindings {
    source: Computed<MediaItem>,
    subtitle_selection: Binding<SubtitleSelection>,
    audio_track_selection: Binding<AudioTrackSelection>,
    video_track_selection: Binding<VideoTrackSelection>,
    track_catalog: Binding<TrackCatalog>,
    live_window: Binding<Option<LiveWindow>>,
    has_next: Binding<bool>,
    volume: Binding<Volume>,
    muted: Binding<bool>,
    playback_rate: Binding<f32>,
    preserve_pitch: Binding<bool>,
    desired_playing: Binding<bool>,
    seek_target_seconds: Binding<f64>,
    seek_generation: Binding<u64>,
    step_forward_generation: Binding<u64>,
    step_backward_generation: Binding<u64>,
    position_seconds: Binding<f64>,
    duration_seconds: Binding<f64>,
    phase: Binding<PlaybackPhase>,
    repeat: Binding<RepeatMode>,
}

/// The coordinator: one per element. Every DOM listener and binding watcher
/// holds it weakly; the hosted content owns it.
///
/// No borrow is held across a binding write or an emitted event, so a
/// handler or watcher that writes back into the coordinator never finds it
/// borrowed.
struct Player {
    element: HtmlVideoElement,
    bindings: Bindings,
    controller: PlayerController,
    emit: Option<Rc<dyn Fn(VideoEvent)>>,
    /// The `(url, delivery, drm)` of the loaded source; a repeated source is
    /// not reloaded.
    source_key: RefCell<Option<(String, Delivery, Option<DrmConfiguration>)>>,
    /// Incremented on every load, failure, and release so stale async EME
    /// tasks stop mutating the coordinator.
    load_generation: Cell<u64>,
    /// Active EME state for the current DRM-protected source, if any.
    active_drm: RefCell<Option<ActiveDrm>>,
    /// Whether `ReadyToPlay` was reported for the current source.
    ready: Cell<bool>,
    /// Whether the current source's end was handled.
    ended: Cell<bool>,
    /// Whether the element is waiting for data after reporting
    /// `Buffering`; the stall ends with `BufferingEnded`.
    stalled: Cell<bool>,
    /// When the current source began loading, for the metrics' start-up
    /// time.
    loaded_at: Cell<Instant>,
    last_buffer_level_ms: Cell<Option<u32>>,
    seen_seek_generation: Cell<u64>,
    seen_step_forward: Cell<u64>,
    seen_step_backward: Cell<u64>,
    /// The `<track>` children the current source's sidecar subtitles added.
    tracks: RefCell<Vec<HtmlTrackElement>>,
    focused: Binding<bool>,
    /// The source's width-to-height ratio, 16:9 until it reports its size.
    aspect: Binding<f32>,
    /// The source's own width, once it reports its size.
    natural_width: Binding<Option<f32>>,
    listeners: RefCell<Vec<Listener>>,
    /// Hit-taking surfaces over the content painted above the element.
    shields: RefCell<Option<crate::platform::OcclusionShields>>,
    guards: RefCell<Vec<BoxWatcherGuard>>,
    ledger_env: Environment,
    owe_first_frame: fn(&Environment, String) -> Option<OwedContent>,
    owed_first_frame: RefCell<Option<OwedContent>>,
}

impl Player {
    fn new(
        element: HtmlVideoElement,
        playback: BoundPlayback,
        env: &Environment,
        owe_first_frame: fn(&Environment, String) -> Option<OwedContent>,
    ) -> Rc<Self> {
        let bindings = Bindings {
            source: playback.source,
            subtitle_selection: playback.subtitle_selection,
            audio_track_selection: playback.audio_track_selection,
            video_track_selection: playback.video_track_selection,
            track_catalog: playback.track_catalog,
            live_window: playback.live_window,
            has_next: playback.has_next,
            volume: playback.volume,
            muted: playback.muted,
            playback_rate: playback.playback_rate,
            preserve_pitch: playback.preserve_pitch,
            desired_playing: playback.desired_playing,
            seek_target_seconds: playback.seek_target_seconds,
            seek_generation: playback.seek_generation,
            step_forward_generation: playback.step_forward_generation,
            step_backward_generation: playback.step_backward_generation,
            position_seconds: playback.position_seconds,
            duration_seconds: playback.duration_seconds,
            phase: playback.phase,
            repeat: playback.repeat,
        };
        let player = Rc::new(Self {
            seen_seek_generation: Cell::new(bindings.seek_generation.snapshot()),
            seen_step_forward: Cell::new(bindings.step_forward_generation.snapshot()),
            seen_step_backward: Cell::new(bindings.step_backward_generation.snapshot()),
            element,
            bindings,
            controller: playback.controller,
            emit: playback.on_event.map(|handler| -> Rc<dyn Fn(VideoEvent)> {
                Rc::new(move |event| handler.call(event))
            }),
            source_key: RefCell::new(None),
            load_generation: Cell::new(0),
            active_drm: RefCell::new(None),
            ready: Cell::new(false),
            ended: Cell::new(false),
            stalled: Cell::new(false),
            loaded_at: Cell::new(Instant::now()),
            last_buffer_level_ms: Cell::new(None),
            tracks: RefCell::new(Vec::new()),
            focused: nami::binding(false),
            aspect: nami::binding(waterui_video::DEFAULT_ASPECT),
            natural_width: nami::binding(None),
            listeners: RefCell::new(Vec::new()),
            shields: RefCell::new(None),
            guards: RefCell::new(Vec::new()),
            ledger_env: env.clone(),
            owe_first_frame,
            owed_first_frame: RefCell::new(None),
        });
        player.listen();
        player.watch();
        player.emit(VideoEvent::PlaybackOutputPathChanged {
            path: PlaybackOutputPath::PlatformManaged,
        });
        player.apply_audio();
        player.load(&player.bindings.source.snapshot());
        player
    }

    fn emit(&self, event: VideoEvent) {
        if let Some(emit) = &self.emit {
            emit(event);
        }
    }

    fn emit_error(&self, message: impl Into<String>) {
        self.emit(VideoEvent::Error {
            message: message.into(),
        });
    }

    fn set_phase(&self, phase: PlaybackPhase) {
        if self.bindings.phase.snapshot() != phase {
            self.bindings.phase.set(phase);
        }
    }

    fn fulfil_first_frame(&self) {
        if let Some(owed) = self.owed_first_frame.borrow_mut().take() {
            owed.fulfil();
        }
    }

    fn fail_first_frame(&self, message: &str) {
        if let Some(owed) = self.owed_first_frame.borrow_mut().take() {
            owed.fail(WebVideoLoadError(message.to_owned()));
        }
    }

    /// Fails the current source: tears down any EME session, emits an error
    /// event, enters the failed phase, and leaves the element unloaded.
    fn fail(&self, message: impl Into<String>) {
        let message = message.into();
        self.clear_drm();
        self.fail_first_frame(&message);
        dom_call(self.element.remove_attribute("src"), "clearing the source");
        self.element.load();
        self.emit_error(message);
        self.set_phase(PlaybackPhase::Failed);
    }

    /// Tears down any active EME sessions and detaches `MediaKeys` from the
    /// element while invalidating in-flight async EME tasks.
    fn clear_drm(&self) {
        self.load_generation
            .set(self.load_generation.get().wrapping_add(1));
        if let Some(active) = self.active_drm.take() {
            for session in active.sessions {
                session.close();
            }
            if active.media_keys.is_some() {
                ignore_promise(self.element.set_media_keys(None));
            }
        }
    }

    fn is_drm_current(&self, generation: u64) -> bool {
        self.load_generation.get() == generation
            && self
                .active_drm
                .borrow()
                .as_ref()
                .is_some_and(|drm| drm.generation == generation)
    }

    fn fail_if_drm_current(&self, generation: u64, message: impl Into<String>) {
        if self.is_drm_current(generation) {
            self.fail(message);
        }
    }

    /// Loads `media` into the element, unless it is the source already
    /// loaded.
    fn load(self: &Rc<Self>, media: &MediaItem) {
        let url = media.source().to_string();
        let key = (url.clone(), media.get_delivery(), media.get_drm().cloned());
        if self.source_key.borrow().as_ref() == Some(&key) {
            return;
        }
        self.source_key.replace(Some(key));
        self.clear_drm();
        let generation = self.load_generation.get();
        // Register the new source's entry before dropping any previous one so
        // the ledger's pending count never dips to zero mid-transition.
        let replacement = (self.owe_first_frame)(&self.ledger_env, url.clone());
        *self.owed_first_frame.borrow_mut() = replacement;
        self.ready.set(false);
        self.ended.set(false);
        self.stalled.set(false);
        self.last_buffer_level_ms.set(None);
        self.loaded_at.set(Instant::now());
        self.bindings.duration_seconds.set(0.0);
        self.bindings.position_seconds.set(0.0);
        self.bindings.live_window.set(None);
        self.bindings.track_catalog.set(TrackCatalog::default());
        self.aspect.set(waterui_video::DEFAULT_ASPECT);
        self.natural_width.set(None);
        for track in self.tracks.take() {
            track.remove();
        }

        if media.get_delivery() == Delivery::Dash {
            self.fail("MPEG-DASH is not supported by the web video element realization");
            return;
        }
        if media.get_delivery() == Delivery::Hls && self.element.can_play_type(HLS_MIME).is_empty()
        {
            self.fail("this browser's video element does not play HLS");
            return;
        }
        if let Some(drm) = media.get_drm() {
            if let Err(reason) = video_eme::validate_drm_spec(drm_spec(drm)) {
                self.fail(reason);
                return;
            }
            if let Err(reason) = eme_navigator() {
                self.fail(reason);
                return;
            }
            self.active_drm
                .replace(Some(ActiveDrm::new(generation, drm.clone())));
            if let Some(offline_key_set) = drm.resolved_offline_key_set() {
                self.add_subtitle_tracks(media);
                self.set_phase(PlaybackPhase::Preparing);
                let player = Rc::clone(self);
                let key_set_bytes = offline_key_set.as_bytes().to_vec();
                wasm_bindgen_futures::spawn_local(async move {
                    restore_offline_drm(player, generation, key_set_bytes, url).await;
                });
                return;
            }
        }

        self.element.set_src(&url);
        self.add_subtitle_tracks(media);
        self.set_phase(PlaybackPhase::Preparing);
    }

    /// Handles the `<video>` element's `encrypted` event by selecting a key
    /// system, acquiring `MediaKeys` once per source, and opening an EME
    /// session for each distinct initialization payload.
    fn on_encrypted(self: &Rc<Self>, event: web_sys::Event) {
        if self.active_drm.borrow().is_none() {
            if self.source_key.borrow().is_some()
                && self.bindings.phase.snapshot() != PlaybackPhase::Failed
            {
                self.fail("encrypted media source requires a DrmConfiguration");
            }
            return;
        }
        let Ok(encrypted) = event.dyn_into::<MediaEncryptedEvent>() else {
            return;
        };
        let init_data_type = encrypted.init_data_type();
        let init_data = match encrypted.init_data() {
            Ok(Some(buffer)) => js_sys::Uint8Array::new(&buffer).to_vec(),
            Ok(None) => Vec::new(),
            Err(error) => {
                self.fail(format!(
                    "failed to read encrypted media initialization data: {}",
                    js_error_message(&error)
                ));
                return;
            }
        };
        if init_data.is_empty() {
            self.fail(format!(
                "encrypted media event for `{init_data_type}` carried empty initialization data"
            ));
            return;
        }

        let mut active_borrow = self.active_drm.borrow_mut();
        let Some(active) = active_borrow.as_mut() else {
            return;
        };
        let generation = active.generation;
        if generation != self.load_generation.get() {
            return;
        }
        if active
            .seen_init_data
            .iter()
            .any(|(kind, data)| kind == &init_data_type && data == &init_data)
        {
            return;
        }
        active
            .seen_init_data
            .push((init_data_type.clone(), init_data.clone()));

        if let Some(media_keys) = active.media_keys.clone() {
            drop(active_borrow);
            let player = Rc::clone(self);
            wasm_bindgen_futures::spawn_local(async move {
                open_streaming_session(player, generation, media_keys, init_data_type, init_data)
                    .await;
            });
            return;
        }
        if active.acquiring_keys {
            active.pending_init_data.push((init_data_type, init_data));
            return;
        }
        let candidates = match video_eme::select_key_systems(&init_data_type, &init_data) {
            Ok(candidates) => candidates,
            Err(reason) => {
                drop(active_borrow);
                self.fail(reason);
                return;
            }
        };
        active.acquiring_keys = true;
        drop(active_borrow);

        let player = Rc::clone(self);
        wasm_bindgen_futures::spawn_local(async move {
            acquire_keys_and_open_sessions(
                player,
                generation,
                candidates,
                init_data_type,
                init_data,
            )
            .await;
        });
    }

    /// The source's sidecar subtitles, as `<track>` children and as the
    /// catalog's subtitle slice.
    fn add_subtitle_tracks(&self, media: &MediaItem) {
        let Some(document) = self.element.owner_document() else {
            tracing::error!(
                "hydrolysis web video: the element has no document; its subtitle tracks are not added"
            );
            return;
        };
        let mut infos = Vec::with_capacity(media.subtitle_tracks().len());
        let mut tracks = Vec::with_capacity(media.subtitle_tracks().len());
        for (index, track) in media.subtitle_tracks().iter().enumerate() {
            let Some(element) = dom_call(
                document.create_element("track"),
                "creating a <track> element",
            ) else {
                continue;
            };
            let element: HtmlTrackElement = element.unchecked_into();
            element.set_kind("subtitles");
            element.set_src(track.source().as_ref());
            if let Some(language) = track.get_language() {
                element.set_srclang(language);
            }
            let label = track
                .get_label()
                .or_else(|| track.get_language())
                .map_or_else(|| format!("Subtitles {}", index + 1), ToOwned::to_owned);
            element.set_label(&label);
            if dom_call(
                self.element.append_child(&element),
                "adding a subtitle track",
            )
            .is_none()
            {
                continue;
            }
            infos.push(SubtitleTrackInfo::new(
                label,
                track.get_language().map(ToOwned::to_owned),
                Vec::new(),
                track.get_forced(),
                SubtitleTrackOrigin::Sidecar,
            ));
            tracks.push(element);
        }
        self.tracks.replace(tracks);
        let catalog = self
            .bindings
            .track_catalog
            .snapshot()
            .replacing_subtitles(infos);
        self.bindings.track_catalog.set(catalog);
        self.apply_subtitle_selection();
    }

    /// `subtitle_selection` onto the element's text tracks: `Auto` leaves
    /// the browser's own choice, `Off` disables every track, `Track(i)`
    /// shows the `i`-th alone.
    fn apply_subtitle_selection(&self) {
        let selection = self.bindings.subtitle_selection.snapshot();
        let Some(list) = self.element.text_tracks() else {
            return;
        };
        let count = list.length();
        match selection {
            SubtitleSelection::Auto => {}
            SubtitleSelection::Off => {
                for index in 0..count {
                    if let Some(track) = list.get(index) {
                        track.set_mode(TextTrackMode::Disabled);
                    }
                }
            }
            SubtitleSelection::Track(selected) => {
                if selected >= crate::num_cast::u64_as_usize(u64::from(count)) {
                    self.emit_error(format!(
                        "subtitle track {selected} is out of range ({count} tracks)"
                    ));
                    return;
                }
                for index in 0..count {
                    if let Some(track) = list.get(index) {
                        track.set_mode(
                            if crate::num_cast::u64_as_usize(u64::from(index)) == selected {
                                TextTrackMode::Showing
                            } else {
                                TextTrackMode::Disabled
                            },
                        );
                    }
                }
            }
        }
    }

    /// The element exposes no embedded audio or video tracks, so the
    /// catalog lists none and only `Auto` can be met.
    fn apply_track_selections(&self) {
        if let AudioTrackSelection::Track(index) = self.bindings.audio_track_selection.snapshot() {
            self.emit_error(format!("audio track {index} is out of range (0 tracks)"));
        }
        if let VideoTrackSelection::Track(index) = self.bindings.video_track_selection.snapshot() {
            self.emit_error(format!("video track {index} is out of range (0 tracks)"));
        }
    }

    /// Volume, mute, rate and pitch onto the element.
    fn apply_audio(&self) {
        self.element
            .set_volume(f64::from(self.bindings.volume.snapshot().level()));
        self.element.set_muted(self.bindings.muted.snapshot());
        let rate = self.bindings.playback_rate.snapshot();
        if rate > 0.0 {
            self.element.set_playback_rate(f64::from(rate));
        }
        dom_call(
            js_sys::Reflect::set(
                &self.element,
                &JsValue::from_str("preservesPitch"),
                &JsValue::from_bool(self.bindings.preserve_pitch.snapshot()),
            ),
            "setting preservesPitch",
        );
    }

    /// Starts playback. A browser that refuses — an autoplay policy waiting
    /// for a user gesture — reports it as a playback error, and the request
    /// is withdrawn so the bindings say what the element does.
    fn start_playing(self: &Rc<Self>) {
        let promise = match self.element.play() {
            Ok(promise) => promise,
            Err(error) => {
                let message = js_sys::Error::from(error).message();
                self.emit_error(format!("the browser refused to play: {message}"));
                self.bindings.desired_playing.set(false);
                return;
            }
        };
        let weak = Rc::downgrade(self);
        wasm_bindgen_futures::spawn_local(async move {
            if let Err(error) = wasm_bindgen_futures::JsFuture::from(promise).await
                && let Some(player) = weak.upgrade()
            {
                let message = js_sys::Error::from(error).message();
                player.emit_error(format!("the browser refused to play: {message}"));
                player.bindings.desired_playing.set(false);
            }
        });
    }

    fn apply_desired_playing(self: &Rc<Self>, desired: bool) {
        if desired {
            if self.ready.get() && self.element.paused() {
                self.start_playing();
            }
        } else if !self.element.paused() {
            dom_call(self.element.pause(), "HTMLMediaElement.pause");
        }
    }

    /// A seek request, deduplicated by generation and clamped into the last
    /// seekable range, or `[0, duration]`.
    fn apply_seek(&self, generation: u64) {
        if generation == self.seen_seek_generation.replace(generation) {
            return;
        }
        let target = self.bindings.seek_target_seconds.snapshot();
        let seekable = self.element.seekable();
        let clamped = if seekable.length() > 0 {
            let last = seekable.length() - 1;
            target.clamp(
                seekable.start(last).unwrap_or(0.0),
                seekable.end(last).unwrap_or(target),
            )
        } else {
            let duration = self.element.duration();
            if duration.is_finite() {
                target.clamp(0.0, duration)
            } else {
                target.max(0.0)
            }
        };
        self.element.set_current_time(clamped);
        self.bindings.position_seconds.set(clamped);
    }

    fn apply_step(&self, forward: bool, generation: u64) {
        let seen = if forward {
            &self.seen_step_forward
        } else {
            &self.seen_step_backward
        };
        if generation == seen.replace(generation) {
            return;
        }
        self.emit_error("the web video element cannot step by frame");
    }

    /// The element's duration, when finite; a live stream's is infinite and
    /// leaves the binding at zero.
    fn report_duration(&self) {
        let duration = self.element.duration();
        if duration.is_finite() && duration >= 0.0 {
            self.bindings.duration_seconds.set(duration);
        }
        self.update_live_window();
    }

    /// A live stream's timeline, from the element's seekable range.
    fn update_live_window(&self) {
        if self.element.duration().is_finite() {
            return;
        }
        let seekable = self.element.seekable();
        if seekable.length() == 0 {
            return;
        }
        let last = seekable.length() - 1;
        let start = seekable.start(0).unwrap_or(0.0).max(0.0);
        let end = seekable.end(last).unwrap_or(start).max(start);
        let seconds = core::time::Duration::from_secs_f64;
        self.bindings.live_window.set(Some(LiveWindow::new(
            seconds(start),
            seconds(end),
            seconds(end),
            seconds(end),
        )));
    }

    /// The source's size, once the element reports it: the `Fit` leaf
    /// answers by its aspect ratio.
    fn report_size(&self) {
        let (width, height) = (self.element.video_width(), self.element.video_height());
        if width == 0 || height == 0 {
            return;
        }
        let width = crate::num_cast::u32_as_f32(width);
        let aspect = width / crate::num_cast::u32_as_f32(height);
        if self.aspect.snapshot().to_bits() != aspect.to_bits() {
            self.aspect.set(aspect);
        }
        if self.natural_width.snapshot() != Some(width) {
            self.natural_width.set(Some(width));
        }
    }

    /// The buffered extent ahead of the playhead, in milliseconds.
    fn buffered_ahead_ms(&self) -> u32 {
        let position = self.element.current_time();
        let buffered = self.element.buffered();
        (0..buffered.length())
            .find_map(|index| {
                let start = buffered.start(index).ok()?;
                let end = buffered.end(index).ok()?;
                (start <= position && position <= end).then_some(end - position)
            })
            .map_or(0, |ahead| {
                crate::num_cast::f64_as_u32((ahead * 1000.0).round())
            })
    }

    /// The playhead moved: position, buffer level and metrics.
    fn tick(&self) {
        let position = self.element.current_time();
        self.bindings.position_seconds.set(position);
        let buffered_ms = self.buffered_ahead_ms();
        if self.last_buffer_level_ms.replace(Some(buffered_ms)) != Some(buffered_ms) {
            self.emit(VideoEvent::BufferLevel { buffered_ms });
        }
        let mut metrics = PlaybackMetrics::new(
            core::time::Duration::from_secs_f64(position.max(0.0)),
            core::time::Duration::from_millis(u64::from(buffered_ms)),
            self.loaded_at.get().elapsed(),
        );
        let quality = self.element.get_video_playback_quality();
        metrics = metrics.dropped_video_frames(u64::from(quality.dropped_video_frames()));
        self.emit(VideoEvent::PlaybackMetrics { metrics });
    }

    /// Data flows again: a reported stall ends.
    fn end_stall(&self) {
        if self.stalled.replace(false) {
            self.emit(VideoEvent::BufferingEnded);
        }
    }

    fn loaded_data(&self) {
        self.report_size();
        self.fulfil_first_frame();
    }

    fn can_play(self: &Rc<Self>) {
        self.end_stall();
        self.fulfil_first_frame();
        if self.ready.replace(true) {
            return;
        }
        self.report_duration();
        self.emit(VideoEvent::ReadyToPlay);
        self.set_phase(PlaybackPhase::Ready);
        self.apply_subtitle_selection();
        self.apply_track_selections();
        if self.bindings.desired_playing.snapshot() {
            self.start_playing();
        }
    }

    fn playing(&self) {
        self.end_stall();
        self.set_phase(PlaybackPhase::Playing);
        self.emit(VideoEvent::PlaybackStateChanged { playing: true });
        // The browser's own controls started it.
        if !self.bindings.desired_playing.snapshot() {
            self.bindings.desired_playing.set(true);
        }
    }

    fn paused(&self) {
        // The end of the source pauses the element too; `ended` handles it.
        if self.element.ended() {
            return;
        }
        if matches!(
            self.bindings.phase.snapshot(),
            PlaybackPhase::Playing | PlaybackPhase::Buffering
        ) {
            self.set_phase(PlaybackPhase::Paused);
        }
        self.emit(VideoEvent::PlaybackStateChanged { playing: false });
        // Loading a new source pauses the element before it is ready; only
        // a pause of a ready source withdraws the request to play, so a
        // playlist that advances keeps playing.
        if self.ready.get() && self.bindings.desired_playing.snapshot() {
            self.bindings.desired_playing.set(false);
        }
    }

    fn waiting(&self) {
        if !self.stalled.replace(true) {
            self.emit(VideoEvent::Buffering);
            self.set_phase(PlaybackPhase::Buffering);
        }
    }

    /// The end of the source: loop, repeat, advance, or stop.
    fn ended(self: &Rc<Self>) {
        if self.ended.replace(true) {
            return;
        }
        self.emit(VideoEvent::Ended);
        let repeat = self.bindings.repeat.snapshot();
        if repeat == RepeatMode::One {
            self.element.set_current_time(0.0);
            self.ended.set(false);
            self.start_playing();
            return;
        }
        if (repeat == RepeatMode::All || self.bindings.has_next.snapshot())
            && self.controller.next().is_ok()
        {
            return;
        }
        self.set_phase(PlaybackPhase::Ended);
    }

    fn failed(&self) {
        let message = self.element.error().map_or_else(
            || String::from("the video element failed without an error"),
            |error| {
                let message = error.message();
                if message.is_empty() {
                    format!(
                        "the video element failed (MediaError code {})",
                        error.code()
                    )
                } else {
                    message
                }
            },
        );
        self.clear_drm();
        self.fail_first_frame(&message);
        self.emit_error(message);
        self.set_phase(PlaybackPhase::Failed);
    }

    /// The browser's controls changed the volume or mute state.
    fn volume_changed(&self) {
        let level = crate::num_cast::f64_as_f32(self.element.volume());
        if self.bindings.volume.snapshot().level().to_bits() != level.to_bits() {
            self.bindings.volume.set(Volume::new(level));
        }
        let muted = self.element.muted();
        if self.bindings.muted.snapshot() != muted {
            self.bindings.muted.set(muted);
        }
    }

    /// The browser's controls changed the playback rate.
    fn rate_changed(&self) {
        let rate = crate::num_cast::f64_as_f32(self.element.playback_rate());
        if self.bindings.playback_rate.snapshot().to_bits() != rate.to_bits() {
            self.bindings.playback_rate.set(rate);
        }
    }

    /// Registers the element's media, picture-in-picture and focus events.
    fn listen(self: &Rc<Self>) {
        let handlers: [(&str, Handler); 18] = [
            ("loadeddata", |player| player.loaded_data()),
            ("canplay", Self::can_play),
            ("playing", |player| player.playing()),
            ("pause", |player| player.paused()),
            ("waiting", |player| player.waiting()),
            ("timeupdate", |player| player.tick()),
            ("loadedmetadata", |player| {
                player.report_duration();
                player.report_size();
            }),
            ("resize", |player| player.report_size()),
            ("durationchange", |player| player.report_duration()),
            ("progress", |player| player.update_live_window()),
            ("ended", Self::ended),
            ("error", |player| player.failed()),
            ("volumechange", |player| player.volume_changed()),
            ("ratechange", |player| player.rate_changed()),
            ("enterpictureinpicture", |player| {
                player.emit(VideoEvent::PictureInPictureChanged { active: true });
            }),
            ("leavepictureinpicture", |player| {
                player.emit(VideoEvent::PictureInPictureChanged { active: false });
            }),
            ("focusin", |player| player.focused.set(true)),
            ("focusout", |player| player.focused.set(false)),
        ];
        let mut listeners = self.listeners.borrow_mut();
        for (name, handler) in handlers {
            let weak = Rc::downgrade(self);
            let closure = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event| {
                if let Some(player) = weak.upgrade() {
                    handler(&player);
                }
            });
            if dom_call(
                self.element
                    .add_event_listener_with_callback(name, closure.as_ref().unchecked_ref()),
                &format!("listening for {name}"),
            )
            .is_none()
            {
                continue;
            }
            listeners.push(closure);
        }

        let weak = Rc::downgrade(self);
        let encrypted = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
            if let Some(player) = weak.upgrade() {
                player.on_encrypted(event);
            }
        });
        if dom_call(
            self.element
                .add_event_listener_with_callback("encrypted", encrypted.as_ref().unchecked_ref()),
            "listening for encrypted",
        )
        .is_some()
        {
            listeners.push(encrypted);
        }
    }

    /// Watches every binding the element follows.
    fn watch(self: &Rc<Self>) {
        let bindings = &self.bindings;
        let mut guards = self.guards.borrow_mut();
        guards.push(Box::new(bindings.source.watch(watcher(
            self,
            |player, media| {
                player.load(&media);
            },
        ))));
        guards.push(Box::new(bindings.desired_playing.watch(watcher(
            self,
            |player, desired| {
                player.apply_desired_playing(desired);
            },
        ))));
        guards.push(Box::new(
            bindings
                .volume
                .watch(watcher(self, |player, _: Volume| player.apply_audio())),
        ));
        guards.push(Box::new(
            bindings
                .muted
                .watch(watcher(self, |player, _: bool| player.apply_audio())),
        ));
        guards.push(Box::new(
            bindings
                .playback_rate
                .watch(watcher(self, |player, _: f32| player.apply_audio())),
        ));
        guards.push(Box::new(
            bindings
                .preserve_pitch
                .watch(watcher(self, |player, _: bool| player.apply_audio())),
        ));
        guards.push(Box::new(bindings.seek_generation.watch(watcher(
            self,
            |player, generation| {
                player.apply_seek(generation);
            },
        ))));
        guards.push(Box::new(bindings.step_forward_generation.watch(watcher(
            self,
            |player, generation| {
                player.apply_step(true, generation);
            },
        ))));
        guards.push(Box::new(bindings.step_backward_generation.watch(watcher(
            self,
            |player, generation| {
                player.apply_step(false, generation);
            },
        ))));
        guards.push(Box::new(bindings.subtitle_selection.watch(watcher(
            self,
            |player, _: SubtitleSelection| {
                player.apply_subtitle_selection();
            },
        ))));
        guards.push(Box::new(bindings.audio_track_selection.watch(watcher(
            self,
            |player, _: AudioTrackSelection| {
                player.apply_track_selections();
            },
        ))));
        guards.push(Box::new(bindings.video_track_selection.watch(watcher(
            self,
            |player, _: VideoTrackSelection| {
                player.apply_track_selections();
            },
        ))));
    }

    /// Stops the element and releases its source, DRM sessions, listeners and shields.
    fn release(&self) {
        self.clear_drm();
        self.owed_first_frame.borrow_mut().take();
        dom_call(self.element.pause(), "HTMLMediaElement.pause");
        dom_call(self.element.remove_attribute("src"), "clearing the source");
        self.element.load();
        self.guards.take();
        self.shields.take();
        for closure in self.listeners.take() {
            drop(closure);
        }
    }
}

/// A binding watcher that reaches the coordinator through a weak handle.
fn watcher<T: 'static>(
    player: &Rc<Player>,
    apply: impl Fn(&Rc<Player>, T) + 'static,
) -> impl Fn(nami::watcher::Context<T>) + 'static {
    let weak: Weak<Player> = Rc::downgrade(player);
    move |context| {
        if let Some(player) = weak.upgrade() {
            apply(&player, context.into_value());
        }
    }
}

/// The hosted half of a video leaf.
struct VideoContent {
    player: Rc<Player>,
}

impl HostedContent for VideoContent {
    fn mount(&self, occlusion: HostedOcclusion) -> HostedObject {
        let element: HtmlElement = self.player.element.clone().unchecked_into();
        // Shields, not listeners on the element: the native controls take
        // input inside the element before any page listener sees it.
        self.player
            .shields
            .replace(Some(crate::platform::OcclusionShields::new(&occlusion)));
        let wheel = crate::platform::yield_wheel(&element);
        self.player.listeners.borrow_mut().push(wheel);
        cherenkov_gpu::interop::web::HostedElement::new(element)
    }

    fn unmount(&self) {
        self.player.release();
    }

    fn focused(&self) -> Computed<bool> {
        self.player.focused.clone().into()
    }

    fn request_focus(&self) {
        let _ = self.player.element.focus();
    }
}

/// An open EME `MediaKeySession` together with its registered DOM callbacks.
struct ManagedKeySession {
    session: MediaKeySession,
    _on_message: Listener,
    _on_key_statuses_change: Listener,
}

impl ManagedKeySession {
    fn close(self) {
        self.session.set_onmessage(None);
        self.session.set_onkeystatuseschange(None);
        ignore_promise(self.session.close());
    }
}

/// Per-source EME state owned by [`Player`].
struct ActiveDrm {
    generation: u64,
    config: DrmConfiguration,
    key_system: Option<String>,
    media_keys: Option<MediaKeys>,
    acquiring_keys: bool,
    pending_init_data: Vec<(String, Vec<u8>)>,
    seen_init_data: Vec<(String, Vec<u8>)>,
    sessions: Vec<ManagedKeySession>,
}

impl ActiveDrm {
    const fn new(generation: u64, config: DrmConfiguration) -> Self {
        Self {
            generation,
            config,
            key_system: None,
            media_keys: None,
            acquiring_keys: false,
            pending_init_data: Vec::new(),
            seen_init_data: Vec::new(),
            sessions: Vec::new(),
        }
    }
}

fn drm_spec(drm: &DrmConfiguration) -> video_eme::DrmSpec<'_> {
    video_eme::DrmSpec {
        license_url: drm.resolved_license_url().map(AsRef::as_ref),
        provisioning_url: drm.resolved_provisioning_url().map(AsRef::as_ref),
        request_headers: drm.request_headers(),
        max_response_bytes: drm.resolved_maximum_response_bytes().get(),
        offline_key_set: drm
            .resolved_offline_key_set()
            .map(OfflineDrmKeySet::as_bytes),
    }
}

fn ignore_promise(promise: js_sys::Promise) {
    wasm_bindgen_futures::spawn_local(async move {
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    });
}

fn js_error_message(error: &JsValue) -> String {
    if let Some(text) = error.as_string() {
        return text;
    }
    if let Some(js_err) = error.dyn_ref::<js_sys::Error>() {
        let message = String::from(js_err.message());
        if !message.is_empty() {
            return message;
        }
    }
    format!("{error:?}")
}

fn eme_navigator() -> Result<Navigator, &'static str> {
    let window = web_sys::window().ok_or("no browser window is available for EME")?;
    let navigator = window.navigator();
    let available = js_sys::Reflect::get(
        &navigator,
        &JsValue::from_str("requestMediaKeySystemAccess"),
    )
    .is_ok_and(|value| value.is_function());
    if available {
        Ok(navigator)
    } else {
        Err(
            "Encrypted Media Extensions (EME) are unavailable in this browser context \
             (a secure HTTPS or localhost origin is required)",
        )
    }
}

fn make_capabilities(content_types: &[&str], robustness: &str) -> js_sys::Array {
    let list = js_sys::Array::new();
    for content_type in content_types {
        let capability = MediaKeySystemMediaCapability::new();
        capability.set_content_type(content_type);
        if !robustness.is_empty() {
            capability.set_robustness(robustness);
        }
        list.push(&capability);
    }
    list
}

fn make_key_system_config(
    init_data_types: &[&str],
    session_type: MediaKeySessionType,
    robustness: &str,
    include_audio: bool,
) -> MediaKeySystemConfiguration {
    let config = MediaKeySystemConfiguration::new();
    let init_types = js_sys::Array::new();
    for init_type in init_data_types {
        init_types.push(&JsValue::from_str(init_type));
    }
    config.set_init_data_types(init_types.as_ref());

    let session_types = js_sys::Array::new();
    let session_type_name = match session_type {
        MediaKeySessionType::PersistentLicense => "persistent-license",
        _ => "temporary",
    };
    session_types.push(&JsValue::from_str(session_type_name));
    config.set_session_types(session_types.as_ref());
    config.set_persistent_state(match session_type {
        MediaKeySessionType::PersistentLicense => MediaKeysRequirement::Required,
        _ => MediaKeysRequirement::Optional,
    });

    let video_caps = make_capabilities(video_eme::VIDEO_CONTENT_TYPES, robustness);
    config.set_video_capabilities(video_caps.as_ref());
    if include_audio {
        let audio_caps = make_capabilities(video_eme::AUDIO_CONTENT_TYPES, robustness);
        config.set_audio_capabilities(audio_caps.as_ref());
    }
    config
}

fn build_key_system_configs(
    key_system: &str,
    init_data_types: &[&str],
    session_type: MediaKeySessionType,
) -> js_sys::Array {
    let configs = js_sys::Array::new();
    let robustness = video_eme::robustness_for_key_system(key_system);
    configs.push(&make_key_system_config(
        init_data_types,
        session_type,
        robustness,
        true,
    ));
    if !robustness.is_empty() {
        configs.push(&make_key_system_config(
            init_data_types,
            session_type,
            "",
            true,
        ));
    }
    configs.push(&make_key_system_config(
        init_data_types,
        session_type,
        robustness,
        false,
    ));
    configs
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn request_key_system_access(
    navigator: &Navigator,
    key_system: &str,
    init_data_types: &[&str],
    session_type: MediaKeySessionType,
) -> Result<MediaKeySystemAccess, String> {
    let configs = build_key_system_configs(key_system, init_data_types, session_type);
    let promise = navigator.request_media_key_system_access(key_system, configs.as_ref());
    let value = wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .map_err(|error| js_error_message(&error))?;
    value
        .dyn_into::<MediaKeySystemAccess>()
        .map_err(|_| format!("browser returned unexpected object for key system `{key_system}`"))
}

fn attach_session(
    player: &Rc<Player>,
    generation: u64,
    media_keys: &MediaKeys,
    session_type: MediaKeySessionType,
) -> Result<ManagedKeySession, String> {
    let session = media_keys
        .create_session_with_session_type(session_type)
        .map_err(|error| {
            format!(
                "failed to create EME key session: {}",
                js_error_message(&error)
            )
        })?;

    let weak_msg = Rc::downgrade(player);
    let session_for_msg = session.clone();
    let on_message = Closure::<dyn FnMut(web_sys::Event)>::new(move |event: web_sys::Event| {
        let Some(player) = weak_msg.upgrade() else {
            return;
        };
        if !player.is_drm_current(generation) {
            return;
        }
        let Ok(message_event) = event.dyn_into::<MediaKeyMessageEvent>() else {
            return;
        };
        let kind = match message_event.message_type() {
            MediaKeyMessageType::LicenseRequest => video_eme::MessageKind::LicenseRequest,
            MediaKeyMessageType::LicenseRenewal => video_eme::MessageKind::LicenseRenewal,
            MediaKeyMessageType::LicenseRelease => video_eme::MessageKind::LicenseRelease,
            MediaKeyMessageType::IndividualizationRequest => {
                video_eme::MessageKind::IndividualizationRequest
            }
            other => {
                player.fail_if_drm_current(
                    generation,
                    format!("unsupported EME key message type: {other:?}"),
                );
                return;
            }
        };
        let challenge = match message_event.message() {
            Ok(buffer) => js_sys::Uint8Array::new(&buffer),
            Err(error) => {
                player.fail_if_drm_current(
                    generation,
                    format!(
                        "failed to read EME license challenge payload: {}",
                        js_error_message(&error)
                    ),
                );
                return;
            }
        };
        let session_clone = session_for_msg.clone();
        wasm_bindgen_futures::spawn_local(async move {
            exchange_drm_message(
                player,
                generation,
                session_clone,
                session_type,
                kind,
                challenge,
            )
            .await;
        });
    });

    let weak_status = Rc::downgrade(player);
    let session_for_status = session.clone();
    let on_key_statuses_change = Closure::<dyn FnMut(web_sys::Event)>::new(move |_event| {
        let Some(player) = weak_status.upgrade() else {
            return;
        };
        if !player.is_drm_current(generation) {
            return;
        }
        let statuses = collect_key_statuses(&session_for_status);
        if let video_eme::KeyStatusOutcome::Fatal(reason) =
            video_eme::evaluate_key_statuses(statuses.iter().map(String::as_str))
        {
            player.fail_if_drm_current(generation, reason);
        }
    });

    session.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    session.set_onkeystatuseschange(Some(on_key_statuses_change.as_ref().unchecked_ref()));

    Ok(ManagedKeySession {
        session,
        _on_message: on_message,
        _on_key_statuses_change: on_key_statuses_change,
    })
}

fn collect_key_statuses(session: &MediaKeySession) -> Vec<String> {
    let mut statuses = Vec::new();
    let iter = session.key_statuses().values();
    while let Ok(next) = iter.next() {
        if next.done() {
            break;
        }
        if let Some(status) = next.value().as_string() {
            statuses.push(status);
        }
    }
    statuses
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn select_and_create_media_keys(
    candidates: &[&'static str],
    init_data_type: &str,
) -> Result<(String, MediaKeys), String> {
    let navigator = eme_navigator().map_err(str::to_owned)?;
    let mut selected = None;
    let mut last_error = String::new();
    for candidate in candidates {
        match request_key_system_access(
            &navigator,
            candidate,
            &[init_data_type],
            MediaKeySessionType::Temporary,
        )
        .await
        {
            Ok(access) => {
                selected = Some(access);
                break;
            }
            Err(error) => {
                last_error = error;
            }
        }
    }

    let Some(access) = selected else {
        return Err(format!(
            "no supported EME key system for `{init_data_type}` (tried: {}; last error: {last_error})",
            candidates.join(", ")
        ));
    };

    let key_system = access.key_system();
    let value = wasm_bindgen_futures::JsFuture::from(access.create_media_keys())
        .await
        .map_err(|error| {
            format!(
                "failed to create MediaKeys for `{key_system}`: {}",
                js_error_message(&error)
            )
        })?;
    let Ok(media_keys) = value.dyn_into::<MediaKeys>() else {
        return Err(format!(
            "browser returned unexpected MediaKeys for `{key_system}`"
        ));
    };
    Ok((key_system, media_keys))
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn acquire_keys_and_open_sessions(
    player: Rc<Player>,
    generation: u64,
    candidates: Vec<&'static str>,
    init_data_type: String,
    init_data: Vec<u8>,
) {
    let (key_system, media_keys) =
        match select_and_create_media_keys(&candidates, &init_data_type).await {
            Ok(pair) => pair,
            Err(reason) => {
                player.fail_if_drm_current(generation, reason);
                return;
            }
        };

    if !player.is_drm_current(generation) {
        return;
    }

    if let Err(error) =
        wasm_bindgen_futures::JsFuture::from(player.element.set_media_keys(Some(&media_keys))).await
    {
        player.fail_if_drm_current(
            generation,
            format!(
                "failed to attach MediaKeys to <video> element: {}",
                js_error_message(&error)
            ),
        );
        return;
    }

    let pending = {
        let mut active_borrow = player.active_drm.borrow_mut();
        let Some(active) = active_borrow.as_mut() else {
            return;
        };
        if active.generation != generation || player.load_generation.get() != generation {
            return;
        }
        active.key_system = Some(key_system);
        active.media_keys = Some(media_keys.clone());
        active.acquiring_keys = false;
        core::mem::take(&mut active.pending_init_data)
    };

    open_streaming_session(
        Rc::clone(&player),
        generation,
        media_keys.clone(),
        init_data_type,
        init_data,
    )
    .await;
    for (queued_type, queued_data) in pending {
        if !player.is_drm_current(generation) {
            return;
        }
        open_streaming_session(
            Rc::clone(&player),
            generation,
            media_keys.clone(),
            queued_type,
            queued_data,
        )
        .await;
    }
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn open_streaming_session(
    player: Rc<Player>,
    generation: u64,
    media_keys: MediaKeys,
    init_data_type: String,
    init_data: Vec<u8>,
) {
    let managed = match attach_session(
        &player,
        generation,
        &media_keys,
        MediaKeySessionType::Temporary,
    ) {
        Ok(managed) => managed,
        Err(reason) => {
            player.fail_if_drm_current(generation, reason);
            return;
        }
    };
    let session = managed.session.clone();
    {
        let mut active_borrow = player.active_drm.borrow_mut();
        let Some(active) = active_borrow.as_mut() else {
            managed.close();
            return;
        };
        if active.generation != generation || player.load_generation.get() != generation {
            managed.close();
            return;
        }
        active.sessions.push(managed);
    }

    let init_array = js_sys::Uint8Array::from(init_data.as_slice());
    if let Err(error) = wasm_bindgen_futures::JsFuture::from(
        session.generate_request_with_js_u8_array(&init_data_type, &init_array),
    )
    .await
    {
        player.fail_if_drm_current(
            generation,
            format!(
                "EME generateRequest failed for `{init_data_type}`: {}",
                js_error_message(&error)
            ),
        );
    }
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn restore_offline_drm(
    player: Rc<Player>,
    generation: u64,
    key_set_bytes: Vec<u8>,
    url: String,
) {
    let session_id = match video_eme::decode_offline_session_id(&key_set_bytes) {
        Ok(id) => id.to_owned(),
        Err(reason) => {
            player.fail_if_drm_current(generation, reason);
            return;
        }
    };
    let navigator = match eme_navigator() {
        Ok(navigator) => navigator,
        Err(reason) => {
            player.fail_if_drm_current(generation, reason);
            return;
        }
    };

    for &candidate in video_eme::OFFLINE_PROBE_KEY_SYSTEMS {
        if !player.is_drm_current(generation) {
            return;
        }
        let Ok(access) = request_key_system_access(
            &navigator,
            candidate,
            video_eme::offline_init_data_types(candidate),
            MediaKeySessionType::PersistentLicense,
        )
        .await
        else {
            continue;
        };
        let key_system = access.key_system();
        let Ok(keys_val) = wasm_bindgen_futures::JsFuture::from(access.create_media_keys()).await
        else {
            continue;
        };
        let Ok(media_keys) = keys_val.dyn_into::<MediaKeys>() else {
            continue;
        };
        if !player.is_drm_current(generation) {
            return;
        }
        if wasm_bindgen_futures::JsFuture::from(player.element.set_media_keys(Some(&media_keys)))
            .await
            .is_err()
        {
            continue;
        }
        let Ok(managed) = attach_session(
            &player,
            generation,
            &media_keys,
            MediaKeySessionType::PersistentLicense,
        ) else {
            ignore_promise(player.element.set_media_keys(None));
            continue;
        };
        let loaded = wasm_bindgen_futures::JsFuture::from(managed.session.load(&session_id))
            .await
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if loaded {
            let mut active_borrow = player.active_drm.borrow_mut();
            let Some(active) = active_borrow.as_mut() else {
                managed.close();
                return;
            };
            if active.generation != generation || player.load_generation.get() != generation {
                managed.close();
                return;
            }
            active.key_system = Some(key_system);
            active.media_keys = Some(media_keys);
            active.sessions.push(managed);
            drop(active_borrow);
            player.element.set_src(&url);
            return;
        }
        managed.close();
        ignore_promise(player.element.set_media_keys(None));
    }

    player.fail_if_drm_current(
        generation,
        format!("offline DRM session `{session_id}` was not found in any supported EME key system"),
    );
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn exchange_drm_message(
    player: Rc<Player>,
    generation: u64,
    session: MediaKeySession,
    session_type: MediaKeySessionType,
    kind: video_eme::MessageKind,
    challenge: js_sys::Uint8Array,
) {
    let (config, key_system) = {
        let active_borrow = player.active_drm.borrow();
        let Some(active) = active_borrow.as_ref() else {
            return;
        };
        if active.generation != generation || player.load_generation.get() != generation {
            return;
        }
        (
            active.config.clone(),
            active.key_system.clone().unwrap_or_default(),
        )
    };

    let spec = drm_spec(&config);
    let endpoint = match video_eme::endpoint_for_message(spec, kind) {
        Ok(url) => url.to_owned(),
        Err(reason) => {
            player.fail_if_drm_current(generation, reason);
            return;
        }
    };

    let response_bytes = match fetch_drm_response(&endpoint, &key_system, spec, &challenge).await {
        Ok(bytes) => bytes,
        Err(reason) => {
            player.fail_if_drm_current(generation, reason);
            return;
        }
    };

    if !player.is_drm_current(generation) {
        return;
    }

    if let Err(error) =
        wasm_bindgen_futures::JsFuture::from(session.update_with_js_u8_array(&response_bytes)).await
    {
        player.fail_if_drm_current(
            generation,
            format!(
                "EME session update failed for `{endpoint}`: {}",
                js_error_message(&error)
            ),
        );
        return;
    }

    if player.is_drm_current(generation) && session_type == MediaKeySessionType::PersistentLicense {
        let session_id = session.session_id();
        if !session_id.is_empty() {
            player.emit(VideoEvent::OfflineDrmKeySetChanged {
                key_set: OfflineDrmKeySet::new(session_id.into_bytes()),
            });
        }
    }
}

#[allow(
    clippy::future_not_send,
    reason = "wasm32 browser EME futures run on the single-threaded JS event loop"
)]
async fn fetch_drm_response(
    endpoint: &str,
    key_system: &str,
    spec: video_eme::DrmSpec<'_>,
    challenge: &js_sys::Uint8Array,
) -> Result<js_sys::Uint8Array, String> {
    let window =
        web_sys::window().ok_or_else(|| String::from("no browser window for DRM fetch"))?;
    let headers = Headers::new().map_err(|error| {
        format!(
            "failed to allocate DRM request headers: {}",
            js_error_message(&error)
        )
    })?;
    for (name, value) in spec.request_headers {
        headers.append(name, value).map_err(|error| {
            format!(
                "failed to set DRM request header `{name}`: {}",
                js_error_message(&error)
            )
        })?;
    }
    if let Some(content_type) = video_eme::default_content_type(key_system, spec.request_headers) {
        headers
            .append("Content-Type", content_type)
            .map_err(|error| {
                format!(
                    "failed to set default DRM Content-Type: {}",
                    js_error_message(&error)
                )
            })?;
    }

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::Cors);
    init.set_headers_headers(&headers);
    init.set_body_opt_u8_array(Some(challenge));

    let request = Request::new_with_str_and_init(endpoint, &init).map_err(|error| {
        format!(
            "failed to build DRM HTTP request for `{endpoint}`: {}",
            js_error_message(&error)
        )
    })?;

    let response_value = wasm_bindgen_futures::JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(|error| {
            format!(
                "DRM HTTP request to `{endpoint}` failed: {}",
                js_error_message(&error)
            )
        })?;
    let response: Response = response_value
        .dyn_into()
        .map_err(|_| format!("browser returned unexpected fetch response for `{endpoint}`"))?;

    if !response.ok() {
        let status = response.status();
        let status_text = response.status_text();
        return Err(format!(
            "DRM server returned HTTP {status} {status_text} for `{endpoint}`"
        ));
    }

    if let Ok(Some(length_header)) = response.headers().get("content-length")
        && let Ok(declared_len) = length_header.trim().parse::<usize>()
    {
        video_eme::validate_response_size(declared_len, spec.max_response_bytes)?;
    }

    let buffer_promise = response.array_buffer().map_err(|error| {
        format!(
            "failed to read DRM response body from `{endpoint}`: {}",
            js_error_message(&error)
        )
    })?;
    let buffer_value = wasm_bindgen_futures::JsFuture::from(buffer_promise)
        .await
        .map_err(|error| {
            format!(
                "failed to await DRM response body from `{endpoint}`: {}",
                js_error_message(&error)
            )
        })?;
    let buffer: js_sys::ArrayBuffer = buffer_value
        .dyn_into()
        .map_err(|_| format!("DRM response body from `{endpoint}` was not an ArrayBuffer"))?;
    let bytes = js_sys::Uint8Array::new(&buffer);
    let actual_len = crate::num_cast::u64_as_usize(u64::from(bytes.length()));
    video_eme::validate_response_size(actual_len, spec.max_response_bytes)?;
    Ok(bytes)
}
