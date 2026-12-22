//! Videos: play video files.
//!
//!     cargo run -p neo-videos -- clip.mp4
//!     cargo run -p neo-videos -- --snapshot target/snapshots
//!
//! Space or a click plays and pauses. Left and Right skip five seconds, Up
//! and Down change the volume, and M mutes.

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod player;

use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

use neo::frp::{self, Behavior, Listener, Mut, Sink};
use neo::prelude::*;
use neo::{Color, Cx, CursorIcon, DrawCx, Event, EventCx, Image, Inputs, Key, KeyEvent, Limits, Outputs, PointerButton, Reactive, Rect, Size, Status, Widget};
use neo_desktop::control::Commands;
use neo_desktop::reactive::Shared;
use neo_desktop::{Desktop, DesktopMsg};
use serde_json::json;

use player::{Player, Status as PlayerStatus};

/// How far the arrow keys skip, in seconds.
const SKIP: f64 = 5.0;

#[derive(Clone, Debug)]
enum Msg {
    Toggle,
    Seek(f32),
    Skip(f64),
    Volume(f32),
    Mute,
    /// Changes the volume by this much, from where it is.
    VolumeBy(f32),
    /// Opens this file to be watched, in place of the one open.
    Open(PathBuf),
    /// The Settings entry and panel every Neo app has.
    Desktop(DesktopMsg),
}

/// What Videos can be asked to do by name: from a key in its settings
/// file, a hook, or `neo run videos.…`.
fn commands() -> Commands<Msg> {
    Commands::new("neo-videos", "videos")
        .with("open", "PATH", "Opens the video at PATH and plays it.", |a| Ok(Msg::Open(a.path(0)?)))
        .add("play-pause", "Plays the video, or pauses it.", || Msg::Toggle)
        .with("seek", "SECONDS", "Goes to SECONDS from the start.", |a| Ok(Msg::Seek(a.number(0)? as f32)))
        .add("start", "Goes back to the start.", || Msg::Seek(0.0))
        .add("forward", "Skips five seconds ahead.", || Msg::Skip(SKIP))
        .add("back", "Skips five seconds back.", || Msg::Skip(-SKIP))
        .with("skip", "SECONDS", "Skips SECONDS ahead, or back if SECONDS is negative.", |a| Ok(Msg::Skip(a.number(0)?)))
        .with("volume", "LEVEL", "Sets the volume, from 0 for silent to 1 for full.", |a| Ok(Msg::Volume(a.number(0)? as f32)))
        .add("volume.up", "Turns the volume up a tenth.", || Msg::VolumeBy(0.1))
        .add("volume.down", "Turns the volume down a tenth.", || Msg::VolumeBy(-0.1))
        .add("mute", "Mutes the sound, or brings it back.", || Msg::Mute)
        .event("opened", "path", "A video was opened.")
        .event("played", "path, position", "The video started playing; position is in seconds.")
        .event("paused", "path, position", "The video was paused before its end.")
        .event("ended", "path", "The video played to its end.")
        .event("failed", "path, error", "The video could not be played.")
        .desktop(Msg::Desktop)
}

/// `1:05` or `1:02:05`.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// How loud: a fold over the volume and mute choices, independent of the
/// video, which is given the level whenever it changes.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sound {
    volume: f32,
    muted: bool,
}

impl Sound {
    const FULL: Sound = Sound { volume: 1.0, muted: false };

    fn level(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }

    fn step(&self, m: &Msg) -> Sound {
        match m {
            Msg::Volume(v) => Sound { volume: v.clamp(0.0, 1.0), muted: false },
            Msg::VolumeBy(by) => Sound { volume: (self.volume + by).clamp(0.0, 1.0), muted: false },
            Msg::Mute => Sound { muted: !self.muted, ..*self },
            _ => *self,
        }
    }
}

/// What changes the video: the app's own messages, a look at the player's
/// clock and picture, and the app ending.
#[derive(Clone, Debug)]
enum Input {
    /// Open this file to be watched, at this level.
    Open(PathBuf, f32),
    Toggle,
    Seek(f64),
    Skip(f64),
    Level(f32),
    /// Only a look at the player.
    Look,
    Exit,
}

/// What a step of the video says happened, for `neo watch` and hooks.
#[derive(Clone, Debug, PartialEq)]
enum Happened {
    Opened(String),
    Played(String, f64),
    Paused(String, f64),
    Ended(String),
    Failed(Option<String>, String),
}

impl Happened {
    fn name(&self) -> &'static str {
        match self {
            Happened::Opened(_) => "opened",
            Happened::Played(..) => "played",
            Happened::Paused(..) => "paused",
            Happened::Ended(_) => "ended",
            Happened::Failed(..) => "failed",
        }
    }

    fn fields(&self) -> serde_json::Value {
        match self {
            Happened::Opened(path) | Happened::Ended(path) => json!({ "path": path }),
            Happened::Played(path, position) | Happened::Paused(path, position) => json!({ "path": path, "position": position }),
            Happened::Failed(path, error) => json!({ "path": path, "error": error }),
        }
    }
}

/// The open video: a player (programs and threads, which cannot be
/// cloned), so changed in place by what the app is asked and by looks at
/// the player, each of which copies its clock and newest frame.
struct Video {
    path: Option<PathBuf>,
    player: Option<Player>,
    frame: Option<Image>,
    /// Why the file cannot be played.
    error: Option<String>,
    /// Copies of the player's clock, refreshed at every look so the view
    /// can stay a plain function of state.
    position: f64,
    duration: Option<f64>,
    playing: bool,
    /// Start playing as soon as the file is ready: it was opened to be
    /// watched, from Files or a notification, not to be looked at paused.
    autoplay: bool,
    /// What the last step said happened.
    happened: Vec<Happened>,
}

impl Video {
    fn new(path: Option<PathBuf>) -> Self {
        let mut v = Self { path: None, player: None, frame: None, error: None, position: 0.0, duration: None, playing: false, autoplay: false, happened: vec![] };
        if let Some(p) = path {
            v.open(p, Sound::FULL.level());
        }
        v
    }

    /// Opens `path` in place of whatever was open, paused at its start.
    fn open(&mut self, path: PathBuf, level: f32) {
        (self.frame, self.error, self.position, self.duration, self.playing) = (None, None, 0.0, None, false);
        self.player = None;
        match Player::open(&path) {
            Ok(mut player) => {
                // A file opened after another keeps the volume set for it.
                if level < 1.0 {
                    player.set_volume(level);
                }
                self.player = Some(player);
            }
            Err(e) => self.error = Some(e),
        }
        self.path = Some(path);
    }

    fn path_text(&self) -> String {
        self.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
    }

    /// Whether the player wants a slow look: open, and not playing.
    fn waiting(&self) -> bool {
        self.player.is_some() && !self.playing
    }

    /// Takes `input`, then looks at the player, as every step does.
    fn step(&mut self, input: Input) {
        self.happened.clear();
        match input {
            Input::Open(path, level) => {
                let path = std::path::absolute(&path).unwrap_or(path);
                self.open(path, level);
                self.happened.push(Happened::Opened(self.path_text()));
                // Opened to be watched, as from Files.
                self.autoplay = self.player.is_some();
            }
            Input::Toggle => {
                if let Some(p) = &mut self.player {
                    let play = !p.playing();
                    // Play at the end starts again from the beginning.
                    if play && p.duration().is_some_and(|d| p.position() >= d - 0.05) {
                        p.seek(0.0);
                    }
                    p.set_playing(play);
                }
            }
            Input::Seek(to) => {
                if let Some(p) = &mut self.player {
                    p.seek(to);
                }
            }
            Input::Skip(by) => {
                if let Some(p) = &mut self.player {
                    let to = (p.position() + by).clamp(0.0, p.duration().unwrap_or(f64::MAX));
                    p.seek(to);
                }
            }
            Input::Level(level) => {
                if let Some(p) = &mut self.player {
                    p.set_volume(level);
                }
            }
            Input::Look => {}
            // Closing the window stops the video, sound and all: the
            // programs that play it would otherwise carry on without a window.
            Input::Exit => {
                self.player = None;
                self.playing = false;
                return;
            }
        }
        self.sync();
    }

    /// Copies the player's clock and newest frame.
    fn sync(&mut self) {
        let Some(p) = &mut self.player else { return };
        match p.status() {
            PlayerStatus::Failed(e) => {
                self.happened.push(Happened::Failed(self.path.as_ref().map(|p| p.display().to_string()), e.clone()));
                self.error = Some(e);
                self.player = None;
                self.playing = false;
                return;
            }
            // Ready, and opened to be watched: play, once.
            PlayerStatus::Ready if std::mem::take(&mut self.autoplay) => p.set_playing(true),
            _ => {}
        }
        if let Some(next) = p.frame(self.frame.as_ref()) {
            self.frame = Some(next);
        }
        self.position = p.position();
        self.duration = p.duration();
        let was = std::mem::replace(&mut self.playing, p.playing());
        if was != self.playing {
            let (path, position) = (self.path_text(), self.position);
            let at_end = self.duration.is_some_and(|d| position >= d - 0.05);
            self.happened.push(match (self.playing, at_end) {
                (true, _) => Happened::Played(path, position),
                (false, true) => Happened::Ended(path),
                (false, false) => Happened::Paused(path, position),
            });
        }
    }
}

/// How often a paused video is looked at: still often enough to pick up
/// the picture after a seek.
const LOOK: Duration = Duration::from_millis(120);

/// An occurrence every `period` while `on` holds, from a timer that runs
/// only then, and what to call when `on` may have changed.
fn every_while(period: Duration, on: Behavior<bool>) -> (frp::Event<()>, impl Fn() + 'static) {
    let out = Sink::new();
    let ticks = out.event();
    let timer: RefCell<Option<Listener>> = RefCell::default();
    let check = move || {
        let mut timer = timer.borrow_mut();
        match (on.sample(), timer.is_some()) {
            (true, false) => {
                let out = out.clone();
                *timer = Some(frp::every(period).listen(move |()| out.send(())));
            }
            (false, true) => *timer = None,
            _ => {}
        }
    };
    check();
    (ticks, check)
}

/// Videos, as it starts.
struct Videos {
    desktop: Desktop,
    video: Video,
}

impl Videos {
    fn new(path: Option<PathBuf>) -> Self {
        Self { desktop: Desktop::load(), video: Video::new(path) }
    }
}

/// What a running Videos holds, for tests and snapshots to look at.
#[cfg_attr(not(test), allow(dead_code))]
struct Running {
    video: Mut<Video>,
    sound: Behavior<Sound>,
    /// Whether the view depends on time: while the video plays.
    playing: Behavior<bool>,
    shared: Shared<Msg>,
}

impl Reactive for Videos {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        let shared = Shared::with(&io, self.desktop, commands(), io.ui.filter_map(|m| if let Msg::Desktop(d) = m { Some(d) } else { None }));

        // How loud, and the level the video is given each time it changes.
        let sound_msgs = io.ui.filter(|m| matches!(m, Msg::Volume(_) | Msg::VolumeBy(_) | Msg::Mute));
        let sound = sound_msgs.fold(Sound::FULL, |s, m| s.step(&m));
        let levels = sound_msgs.snapshot(&sound, |m, s| s.step(&m).level());

        // The video, and what changes it. While it plays it is looked at
        // before every frame, and frames are drawn only then; while it is
        // open and paused, at a slower pace.
        let video = Mut::new(self.video);
        let playing = video.map(|v| v.playing);
        let asked = io
            .ui
            .snapshot(&sound, |m, s| match m {
                Msg::Open(path) => Some(Input::Open(path, s.level())),
                Msg::Toggle => Some(Input::Toggle),
                Msg::Seek(to) => Some(Input::Seek(to as f64)),
                Msg::Skip(by) => Some(Input::Skip(by)),
                _ => None,
            })
            .filter_map(|i| i)
            .merge(&levels.map(Input::Level));
        let frames = io.frames.gate(&playing).map(|_| Input::Look);
        let exits = io.exiting.map(|()| Input::Exit);
        let (looks, look_again) = every_while(LOOK, video.map(|v| v.waiting()));
        let inputs = asked.merge(&frames).merge(&looks.map(|()| Input::Look)).merge(&exits);
        video.on(&inputs, |v, input| {
            v.step(input);
            true
        });
        // After each step: the slow look runs only while it is wanted, and
        // what the step said happened is said to `neo watch` and hooks.
        let (said, control) = (video.clone(), shared.control.clone());
        inputs
            .listen(move |_| {
                look_again();
                said.with(|v| control.with(|c| v.happened.iter().for_each(|h| c.emit(h.name(), h.fields()))));
            })
            .forever();
        // The file it was started with, now that someone can hear of it.
        let started_on = io.started.snapshot(&video.map(|v| v.path.as_ref().map(|p| p.display().to_string())), |_, p| p).filter_map(|p| p);
        shared.emit(&started_on, "opened", |path| json!({ "path": path }));

        // The view follows the video, and moves with time while it plays.
        let time = io.time.clone();
        let ticking = playing.map(move |p| if p { time.map(|_| ()) } else { Behavior::constant(()) }).switch();
        let content = video.map_with(&sound, |v, s| v.content(s)).zip(&ticking, |e, ()| e);

        let mut out = Outputs::new(shared.with_settings(&content, "Videos Settings", Msg::Desktop));
        out.title = video.map(|v| match v.path.as_ref().and_then(|p| p.file_name()) {
            Some(name) => format!("{} — Videos", name.to_string_lossy()),
            None => "Videos".into(),
        });
        out.window = WindowSettings { size: Size::new(1040.0, 700.0), min_size: Some(Size::new(480.0, 320.0)), app_id: Some("org.neo.Videos".into()), ..Default::default() };
        let loud = sound.clone();
        out.on_key = shared.on_key(move |k: &KeyEvent| match &k.key {
            Key::Space | Key::Enter => Some(Msg::Toggle),
            Key::Left => Some(Msg::Skip(-SKIP)),
            Key::Right => Some(Msg::Skip(SKIP)),
            Key::Up => Some(Msg::Volume((loud.sample().volume + 0.1).min(1.0))),
            Key::Down => Some(Msg::Volume((loud.sample().volume - 0.1).max(0.0))),
            Key::Home => Some(Msg::Seek(0.0)),
            Key::Character(c) if c == "m" => Some(Msg::Mute),
            _ => None,
        });
        shared.dress(&mut out, &io, Msg::Desktop);
        (out, Running { video, sound, playing, shared })
    }
}

impl Video {
    /// The window's content, which the settings panel goes over.
    fn content(&self, sound: Sound) -> Element<Msg> {
        let body: Element<Msg> = match (&self.error, &self.player) {
            (Some(e), _) => message(icons::FILM, "This video can't be played", e.clone()),
            (None, Some(p)) => Element::new(Screen { frame: self.frame.clone(), turns: p.turns() }),
            (None, None) => message(icons::CLAPPERBOARD, "No video open", "Open a video from Files, or start Videos with a file.".into()),
        };
        let ready = self.player.is_some();
        let duration = self.duration.unwrap_or(0.0);
        let silent = sound.muted || sound.volume <= 0.0;
        let controls = row()
            .spacing(12.0)
            .align(Align::Center)
            .width(Length::Fill)
            .padding([14.0, 10.0])
            .push(icon_button(if self.playing { icons::PAUSE } else { icons::PLAY }, 40.0).kind(ButtonKind::Accent).on_press_maybe(ready.then_some(Msg::Toggle)))
            .push(text(clock(self.position)).mono().role(TextRole::Caption).align(Align::End).width(58.0))
            .push(slider(0.0..=(duration.max(0.1) as f32), self.position as f32, Msg::Seek))
            .push(text(if duration > 0.0 { clock(duration) } else { "–:––".into() }).mono().role(TextRole::Caption).tone(Tone::Muted).width(58.0))
            .push(icon_button(if silent { icons::VOLUME_X } else if sound.volume < 0.5 { icons::VOLUME_1 } else { icons::VOLUME_2 }, 34.0).kind(ButtonKind::Ghost).on_press_maybe(ready.then_some(Msg::Mute)))
            .push(container(slider(0.0..=1.0, sound.level(), Msg::Volume)).width(110.0));
        let pane = container(column().width(Length::Fill).height(Length::Fill).push(body).push(Divider::horizontal()).push(controls)).surface(Surface::Card).width(Length::Fill).height(Length::Fill);
        container(pane).padding([0.0, 12.0, 12.0, 12.0]).width(Length::Fill).height(Length::Fill).into()
    }
}

fn message(glyph: neo::theme::Icon, title: &str, detail: String) -> Element<Msg> {
    let col = column().spacing(8.0).align(Align::Center).push(icon(glyph).size(36.0).tone(Tone::Faint)).push(text(title).role(TextRole::Strong)).push(container(text(detail).tone(Tone::Muted).align(Align::Center)).max_width(420.0));
    container(col).width(Length::Fill).height(Length::Fill).center().into()
}

/// Where a frame of `image` size is drawn in `bounds`: as large as fits, centred.
fn fit(image: Size, bounds: Rect) -> Rect {
    if image.w <= 0.0 || image.h <= 0.0 {
        return bounds;
    }
    let scale = (bounds.w / image.w).min(bounds.h / image.h);
    let (w, h) = (image.w * scale, image.h * scale);
    Rect::new(bounds.x + (bounds.w - w) * 0.5, bounds.y + (bounds.h - h) * 0.5, w, h)
}

/// The picture: the current frame on black. A click plays or pauses.
struct Screen {
    frame: Option<Image>,
    turns: u8,
}

impl Widget<Msg> for Screen {
    fn width(&self) -> Length {
        Length::Fill
    }

    fn height(&self) -> Length {
        Length::Fill
    }

    fn layout(&mut self, _cx: &mut Cx, limits: Limits) -> Size {
        limits.max
    }

    fn draw(&self, cx: &mut DrawCx) {
        let b = cx.bounds();
        cx.scene.fill(b, 0.0, Color::BLACK, None);
        if let Some(frame) = &self.frame {
            let (w, h) = (frame.width() as f32, frame.height() as f32);
            // Turned on its side, the frame's height becomes its width.
            let shown = if self.turns % 2 == 1 { Size::new(h, w) } else { Size::new(w, h) };
            cx.scene.push_clip(b);
            cx.scene.image_turned(frame, fit(shown, b), self.turns);
            cx.scene.pop_clip();
        }
        cx.scene.push_layer();
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, event: &Event) -> Status {
        let b = cx.bounds();
        match event {
            Event::PointerMoved { pos } if b.contains(*pos) => {
                cx.set_cursor(CursorIcon::Pointer);
                Status::Ignored
            }
            Event::PointerPressed { pos, button: PointerButton::Primary } if b.contains(*pos) => {
                cx.emit(Msg::Toggle);
                Status::Captured
            }
            _ => Status::Ignored,
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        snapshots(PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "target/snapshots".into())), args.get(i + 2).map(PathBuf::from));
        return;
    }
    let path = args.first().map(PathBuf::from).map(|p| std::path::absolute(&p).unwrap_or(p));
    if let Some(p) = &path
        && !p.is_file()
    {
        eprintln!("neo-videos: {} is not a file", p.display());
        std::process::exit(2);
    }
    let mut app = Videos::new(path);
    // Given a video to open, it is played without being asked twice.
    app.video.autoplay = app.video.player.is_some();
    if let Err(e) = neo::run_reactive(app) {
        eprintln!("neo-videos: {e}");
        std::process::exit(1);
    }
}

/// Renders the empty window, and the player on `video` if one is given:
/// `neo-videos --snapshot DIR [VIDEO]`.
fn snapshots(dir: PathBuf, video: Option<PathBuf>) {
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    let mut shots = vec![("videos-empty", None, neo_desktop::SchemePref::Light)];
    if let Some(v) = video {
        shots.push(("videos-playing", Some(v), neo_desktop::SchemePref::Dark));
    }
    for (name, video, scheme) in shots {
        let playing = video.is_some();
        let mut app = Videos::new(video);
        // As when opened on a file: it plays once it is ready.
        app.video.autoplay = app.video.player.is_some();
        app.desktop.appearance.scheme = scheme;
        let mut h = harness(app, Size::new(1040.0, 700.0));
        if playing {
            h.app_mut().send(Msg::Volume(0.0));
            // Let it load, play for a moment, and report what happened.
            for _ in 0..80 {
                player::pump(0.025);
                // A frame drawn small, only for the look at the player before it.
                h.frame(Duration::from_millis(25), 0.1);
            }
            h.app().handle().video.with(|a| {
                let by = a.player.as_ref().map(|p| if p.by_ffmpeg() { "ffmpeg" } else { "the system's player" });
                println!("played by {by:?}: position {:.2} of {:?}, playing {}, frame {:?}, error {:?}", a.position, a.duration, a.playing, a.frame.as_ref().map(|f| (f.width(), f.height())), a.error);
            });
        }
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 1.0).expect("write png");
        println!("wrote {}", path.display());
    }
}

fn harness(app: Videos, size: Size) -> neo::testing::ReactiveHarness<Videos> {
    neo::testing::reactive(app, size).expect("GPU")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test clip made with ffmpeg, where there is one; a kind it plays
    /// itself, so the test does not need the main thread's run loop.
    fn clip(name: &str, args: &[&str]) -> Option<PathBuf> {
        let path = std::env::temp_dir().join(format!("neo-videos-{}-{name}.mkv", std::process::id()));
        let made = std::process::Command::new(neo_desktop::fs::tool("ffmpeg")).args(["-y", "-loglevel", "error"]).args(args).arg(&path).status().is_ok_and(|s| s.success());
        made.then_some(path)
    }

    /// Lets the slow look at a paused video come round.
    fn look(h: &mut neo::testing::ReactiveHarness<Videos>) {
        h.advance(Duration::from_millis(130));
        h.advance(Duration::from_millis(130));
    }

    fn state<R>(h: &neo::testing::ReactiveHarness<Videos>, f: impl FnOnce(&Video) -> R) -> R {
        h.app().handle().video.with(f)
    }

    /// Whether a timer for the slow look is running.
    fn looking() -> bool {
        neo::frp::timers().iter().any(|(_, period)| *period == LOOK)
    }

    #[test]
    fn a_video_opened_to_be_watched_starts_playing_when_it_is_ready() {
        let Some(path) = clip("autoplay", &["-f", "lavfi", "-i", "testsrc=duration=2:size=160x120:rate=12", "-pix_fmt", "yuv420p"]) else { return };
        let size = Size::new(640.0, 480.0);
        // Opened and left alone, as from inside the app: it waits.
        let mut still = harness(Videos::new(Some(path.clone())), size);
        look(&mut still);
        assert!(state(&still, |v| !v.playing && !v.autoplay));
        // Opened to be watched: the first look with the file ready plays it.
        let mut app = Videos::new(Some(path.clone()));
        app.video.autoplay = true;
        let mut h = harness(app, size);
        look(&mut h);
        assert!(state(&h, |v| v.playing && !v.autoplay), "playing, and not to be started again");
        // Pausing it afterwards stays paused.
        h.app_mut().send(Msg::Toggle);
        look(&mut h);
        assert!(state(&h, |v| !v.playing));
        // With nothing to play there is nothing to start.
        let mut empty = Videos::new(None);
        empty.video.autoplay = empty.video.player.is_some();
        let mut empty = harness(empty, size);
        look(&mut empty);
        assert!(state(&empty, |v| !v.playing && !v.autoplay));
        drop((still, h, empty));
        let _ = std::fs::remove_file(path);
    }

    #[cfg(unix)]
    #[test]
    fn closing_the_app_stops_the_picture_and_the_sound() {
        // With sound, so there is something to be left playing.
        let Some(path) = clip("closing", &["-f", "lavfi", "-i", "testsrc=duration=30:size=160x120:rate=12", "-f", "lavfi", "-i", "sine=frequency=440:duration=30", "-pix_fmt", "yuv420p", "-shortest"]) else { return };
        // The programs playing this file, by its name on their command lines.
        let playing = || std::process::Command::new("pgrep").arg("-f").arg(path.file_name().unwrap()).output().map(|o| String::from_utf8_lossy(&o.stdout).lines().count()).unwrap_or(0);
        let mut app = Videos::new(Some(path.clone()));
        app.video.autoplay = true;
        let mut h = harness(app, Size::new(640.0, 480.0));
        h.app_mut().send(Msg::Volume(0.0));
        assert!(state(&h, |v| v.playing));
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while playing() < 2 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(playing() >= 2, "one program for the picture and one for the sound: {}", playing());
        // The app ends, as when its window is closed or Quit is chosen.
        h.exit();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while playing() > 0 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(playing(), 0, "nothing is left playing it");
        assert!(state(&h, |v| v.player.is_none() && !v.playing));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn frames_are_drawn_while_it_plays_and_a_slow_look_runs_while_it_waits() {
        let empty = harness(Videos::new(None), Size::new(640.0, 480.0));
        assert!(!looking(), "nothing open: nothing to look at");
        drop(empty);
        let Some(path) = clip("frames", &["-f", "lavfi", "-i", "testsrc=duration=30:size=160x120:rate=12", "-pix_fmt", "yuv420p"]) else { return };
        let mut h = harness(Videos::new(Some(path.clone())), Size::new(640.0, 480.0));
        let playing = h.app().handle().playing.clone();
        assert!(looking() && !playing.sample(), "paused: looked at now and then");
        h.frame(Duration::from_millis(16), 1.0);
        assert!(!h.wants_frame(), "paused: no frames");
        let (tx, rx) = std::sync::mpsc::channel();
        h.app().handle().shared.control.with(|c| c.watch(tx));
        h.app_mut().send(Msg::Toggle);
        assert!(playing.sample());
        // The timer is let go of, and gone once it would have fired.
        look(&mut h);
        assert!(!looking(), "playing: no timer");
        h.frame(Duration::from_millis(16), 1.0);
        assert!(h.wants_frame(), "playing: frame after frame");
        // Each frame looks at the player, whose clock goes on.
        std::thread::sleep(Duration::from_millis(100));
        h.frame(Duration::from_millis(100), 1.0);
        assert!(state(&h, |v| v.position) > 0.05);
        h.app_mut().send(Msg::Toggle);
        assert!(looking() && !playing.sample());
        // Each was said to have happened, where it happened.
        let said: Vec<String> = rx.try_iter().collect();
        assert!(said.len() == 2 && said[0].contains("videos.played") && said[1].contains("videos.paused"), "{said:?}");
        drop(h);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_sound_is_a_fold_of_the_volume_choices() {
        let mut h = harness(Videos::new(None), Size::new(640.0, 480.0));
        let sound = h.app().handle().sound.clone();
        h.app_mut().send(Msg::Volume(0.4));
        assert_eq!(sound.sample(), Sound { volume: 0.4, muted: false });
        h.app_mut().send(Msg::Mute);
        assert_eq!(sound.sample().level(), 0.0);
        // Turning it up brings the sound back, from where it was.
        h.key(Key::Up, neo::Modifiers::default());
        assert!((sound.sample().volume - 0.5).abs() < 1e-6 && !sound.sample().muted, "{:?}", sound.sample());
        h.app_mut().send(Msg::VolumeBy(-1.0));
        assert_eq!(sound.sample().volume, 0.0);
    }

    #[test]
    fn every_command_without_arguments_resolves() {
        use neo_desktop::control::Invocation;
        let all = commands();
        for info in all.commands().filter(|i| i.args.is_empty()) {
            assert!(all.resolve(&Invocation::new(&info.name)).is_ok(), "{} does not resolve", info.name);
        }
    }

    #[test]
    fn seek_and_skip_take_seconds() {
        use neo_desktop::control::Invocation;
        let all = commands();
        let run = |v: serde_json::Value| all.resolve(&Invocation::from_value(&v).unwrap());
        assert!(matches!(run(json!(["videos.seek", 90])), Ok(Msg::Seek(s)) if s == 90.0));
        assert!(matches!(run(json!(["videos.skip", "-10"])), Ok(Msg::Skip(s)) if s == -10.0));
        assert!(matches!(run(json!(["videos.open", "/tmp/clip.mp4"])), Ok(Msg::Open(p)) if p == std::path::Path::new("/tmp/clip.mp4")));
        assert!(run(json!(["videos.volume", "loud"])).is_err(), "volume needs a number");
    }

    #[test]
    fn formats_the_clock() {
        assert_eq!(clock(65.4), "1:05");
        assert_eq!(clock(3725.0), "1:02:05");
        assert_eq!(clock(-3.0), "0:00");
    }

    #[test]
    fn fits_the_frame_in_the_screen() {
        let screen = Rect::new(0.0, 0.0, 1000.0, 500.0);
        // 16:9 in a wider screen: full height, bars left and right.
        let r = fit(Size::new(1920.0, 1080.0), screen);
        assert!((r.w - 888.889).abs() < 0.01 && (r.x - 55.556).abs() < 0.01 && r.h == 500.0 && r.y == 0.0, "{r:?}");
        // A small clip is scaled up to fill what it can.
        assert_eq!(fit(Size::new(100.0, 100.0), screen), Rect::new(250.0, 0.0, 500.0, 500.0));
    }

    #[test]
    fn a_missing_file_is_reported_not_played() {
        let video = Video::new(Some(PathBuf::from("/nonexistent/clip.mp4")));
        // macOS finds out when the file fails to load; ffmpeg platforms at once.
        assert!(video.error.is_some() || video.player.is_some());
        assert!(!video.playing);
    }
}
