//! Keeping the headphones, the cable and the mic open, whatever comes and goes. One thread, the
//! supervisor, looks after all of them: it opens and closes the devices, notices when one has
//! died, and frees the sounds that are over. While one hangs at opening, the others only play on.
//! A device that nobody needs rests: it's closed on purpose, until somebody does.
//!
//! Every device has a `Line`. What is different from device to device is in its `End`. The mic's
//! end also has the voice's way: its callback only passes the packets on to a thread of their
//! own, because the `VoiceChain` there allocates.

use super::devices::{self, DeviceList, DeviceWatcher, choose, pick_mic};
use super::engine::{
    CableCallback, Desk, HeadphonesCallback, InUse, MixerEnd, Output, TOO_LATE, VoicePlug,
    VoiceSocket, at_desk, voice_socket,
};
use super::{Mixer, RATE, Shared, Source, VoiceChain, VoiceParams, VoiceReader, voice_pair};
use crate::log::note;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, DeviceId, ErrorKind, HostId, SampleFormat, StreamConfig};
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::Cell;
use std::f64::consts::TAU;
use std::fmt::{self, Display};
use std::io;
use std::mem;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle, Thread};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};

/// How often the supervisor looks after its streams. That's also how often finished sounds are
/// freed. While there's no room for more of them, a mixer can't even stop.
pub(super) const ROUND: Duration = Duration::from_millis(200);
/// Windows changes its devices in several steps. By then it should be through.
const SETTLING: Duration = Duration::from_millis(300);
/// A stream that stands still for this long is dead. One that has worked for as long is tried
/// again at once when it breaks.
pub(super) const SECOND: Duration = Duration::from_secs(1);
/// A mic may take this long for its first packet: a Bluetooth headset has to switch to call mode
/// before that.
pub(crate) const FIRST_PACKET: Duration = Duration::from_secs(5);
/// The time between tries to open a device doubles from the first of these to the second.
pub(super) const FIRST_DELAY: Duration = Duration::from_millis(250);
const LONGEST_DELAY: Duration = Duration::from_secs(2);
/// How long the last fade needs until it has left the device.
const LAST_FADE: Duration = Duration::from_millis(80);

/// The voice still flows if the last samples came less than so many ms ago.
const FLOWS: u64 = 300;
/// So many packets of a mic can wait for the voice thread. Their samples have room for a second.
const PACKETS: usize = 1_000;
/// The tone of the long test. A lost packet of 10 ms would leave no trace in one of 1000 Hz.
const TONE_HZ: f64 = 1_009.0;
const TONE_LEVEL: f64 = 0.25;

/// Whether the voice really gets through to the friends, from how many ms ago samples last came
/// to the mic, to the voice thread and to the cable. Silence counts: some mics send nothing else
/// while nobody talks.
pub fn flowing(mic_ms: u64, voice_ms: u64, cable_ms: u64) -> bool {
    [mic_ms, voice_ms, cable_ms].iter().all(|ms| *ms < FLOWS)
}

/// Decides when a device is opened, and which one, and when sounds have waited too long for it.
/// It knows nothing of cpal and gets the time passed in, so tests can make up both.
struct Keeper {
    /// The device that is open.
    device: Option<String>,
    /// When to look for the right device next, if there is a reason to.
    look_at: Option<Instant>,
    /// The time until the next try after another failure.
    delay: Duration,
    /// How long a new stream may take until it moves for the first time.
    to_begin: Duration,
    opened_at: Instant,
    /// The stream has worked for a second.
    proven: bool,
    /// The stream's counter, and when it was first seen there.
    ticks: u64,
    moved_at: Instant,
    checked_at: Instant,
    /// The last time a stream worked for sure.
    alive_at: Instant,
    gave_up: bool,
    /// Nobody needs the device, so it's closed on purpose.
    rests: bool,
}

impl Keeper {
    fn new(now: Instant) -> Keeper {
        Keeper {
            device: None,
            look_at: Some(now),
            delay: FIRST_DELAY,
            to_begin: SECOND,
            opened_at: now,
            proven: false,
            ticks: 0,
            moved_at: now,
            checked_at: now,
            alive_at: now,
            gave_up: false,
            rests: false,
        }
    }

    /// Nobody needs the device any more, and its stream is closed. There is nothing to try, but
    /// news still leads to a look at what there is.
    fn let_rest(&mut self) {
        self.rests = true;
        self.device = None;
        self.proven = false;
        self.delay = FIRST_DELAY;
    }

    /// Somebody has needed the device since then, so all begins as at the start.
    fn wake(&mut self, since: Instant) {
        let to_begin = self.to_begin;
        *self = Keeper {
            to_begin,
            ..Keeper::new(since)
        };
    }

    /// How long there is nothing to do, unless news comes.
    fn pause(&self, now: Instant) -> Duration {
        let look = self.look_at.map(|at| at.saturating_duration_since(now));
        look.map_or(ROUND, |look| look.min(ROUND))
    }

    /// Takes in the stream's counter, which goes up while the stream works.
    fn check(&mut self, now: Instant, ticks: u64) {
        if self.ticks != ticks {
            self.ticks = ticks;
            self.moved_at = now;
            // It can have moved right after the last check. If the PC slept since then, that
            // was long ago.
            self.alive_at = self.checked_at;
            self.gave_up = false;
            if self.device.is_some() && now.duration_since(self.opened_at) >= SECOND {
                self.proven = true;
                self.delay = FIRST_DELAY;
            }
        }
        self.checked_at = now;
    }

    /// Whether the stream stands still. A device that is slow gets up to 2 seconds, as the tries
    /// become slower.
    fn stalled(&self, now: Instant) -> bool {
        let has_begun = self.moved_at > self.opened_at;
        let patience = if has_begun { SECOND } else { self.to_begin };
        self.device.is_some() && now.duration_since(self.moved_at) >= patience.max(self.delay)
    }

    fn devices_changed(&mut self, now: Instant) {
        self.look_by(now + SETTLING);
    }

    fn look_by(&mut self, at: Instant) {
        self.look_at = Some(self.look_at.map_or(at, |earlier| earlier.min(at)));
    }

    /// Whether it's time to look for the right device.
    fn due(&mut self, now: Instant) -> bool {
        let due = self.look_at.is_some_and(|at| at <= now);
        if due {
            self.look_at = None;
        }
        due
    }

    fn needs_opening(&self, device: &str) -> bool {
        self.device.as_deref() != Some(device)
    }

    fn opened(&mut self, now: Instant, device: &str, ticks: u64) {
        self.device = Some(device.into());
        self.proven = false;
        self.ticks = ticks;
        (self.opened_at, self.moved_at, self.checked_at) = (now, now, now);
    }

    /// The stream broke. One that never worked for long doesn't get another try at once.
    fn lost(&mut self, now: Instant) {
        if mem::take(&mut self.proven) {
            self.device = None;
            self.look_by(now);
        } else {
            self.failed(now);
        }
    }

    /// The device couldn't be opened, or there is none.
    fn failed(&mut self, now: Instant) {
        self.device = None;
        self.proven = false; // That was about the stream before.
        self.look_by(now + self.delay);
        self.delay = LONGEST_DELAY.min(self.delay * 2);
    }

    /// Whether to drop the sounds that were playing. It says so once.
    fn gives_up(&mut self, now: Instant) -> bool {
        let is_away = self.device.is_none() && !self.rests;
        let gives_up = is_away && !self.gave_up && self.too_late(now);
        self.gave_up |= gives_up;
        gives_up
    }

    fn too_late(&self, now: Instant) -> bool {
        now.duration_since(self.alive_at) >= TOO_LATE
    }
}

/// How a device has its samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
    pub sample: SampleFormat,
}

impl Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = if self.channels == 1 { "" } else { "s" };
        write!(
            f,
            "{} Hz, {} channel{s}, {}",
            self.rate, self.channels, self.sample
        )
    }
}

/// A packet from a mic: the samples of all channels in turn.
#[derive(Clone, Copy, Debug)]
pub enum Samples<'a> {
    F32(&'a [f32]),
    I16(&'a [i16]),
    I32(&'a [i32]),
}

/// The devices and the log, as the supervisor sees them. Tests have made-up ones.
pub(super) trait Host: Send + 'static {
    /// An open device. Dropping it closes the device and drops what it was opened with.
    type Stream;
    /// Reports changes until it is dropped.
    type Watcher;

    fn list(&self) -> DeviceList;
    fn watch(&self, on_change: impl Fn() + Send + Sync + 'static) -> Self::Watcher;
    /// The device's name and its own format.
    fn describe(&self, id: &str) -> Result<(String, Format), cpal::Error>;
    /// Opens an output, which stays silent until `play`.
    fn open(
        &self,
        id: &str,
        fill: impl FnMut(&mut [f32]) + Send + 'static,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<Self::Stream, cpal::Error>;
    /// Opens a mic in its own format, which it was asked for just before. It hears nothing until
    /// `play`. The error is `PermissionDenied` if Windows doesn't let apps use mics.
    fn open_mic(
        &self,
        id: &str,
        format: &Format,
        hear: impl FnMut(Samples<'_>) + Send + 'static,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<Self::Stream, cpal::Error>;
    fn play(&self, stream: &Self::Stream) -> Result<(), cpal::Error>;
    fn note(&self, text: impl Display);
}

/// The real devices.
pub(super) struct Windows;

fn device(id: &str) -> Result<cpal::Device, cpal::Error> {
    let device = cpal::default_host().device_by_id(&DeviceId::new(HostId::Wasapi, id));
    Ok(device.ok_or(ErrorKind::DeviceNotAvailable)?)
}

/// cpal has nothing special for a mic that Windows' privacy settings block. Only the text of its
/// error ends in the number for "access denied".
fn mic_error(error: cpal::Error) -> cpal::Error {
    let denied = format!("(os error {})", E_ACCESSDENIED.0);
    match error.message() {
        Some(text) if text.contains(&denied) => {
            cpal::Error::with_message(ErrorKind::PermissionDenied, text.to_string())
        }
        _ => error,
    }
}

impl Host for Windows {
    type Stream = cpal::Stream;
    type Watcher = DeviceWatcher;

    fn list(&self) -> DeviceList {
        devices::list()
    }

    fn watch(&self, on_change: impl Fn() + Send + Sync + 'static) -> DeviceWatcher {
        devices::watch(on_change)
    }

    fn describe(&self, id: &str) -> Result<(String, Format), cpal::Error> {
        let device = device(id)?;
        let format = if device.supports_output() {
            device.default_output_config()?
        } else {
            device.default_input_config().map_err(mic_error)?
        };
        let format = Format {
            rate: format.sample_rate(),
            channels: format.channels(),
            sample: format.sample_format(),
        };
        Ok((device.description()?.name().into(), format))
    }

    fn open(
        &self,
        id: &str,
        mut fill: impl FnMut(&mut [f32]) + Send + 'static,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::Error> {
        // Windows converts this to what the device wants.
        let config = StreamConfig {
            channels: 2,
            sample_rate: RATE,
            buffer_size: BufferSize::Default,
        };
        let fill = move |out: &mut [f32], _: &_| fill(out);
        let stream = device(id)?.build_output_stream(config, fill, on_error, None)?;
        if let Err(error) = devices::stay_loud_in_calls(id) {
            note(format_args!("Calls may turn the sounds down: {error}"));
        }
        Ok(stream)
    }

    fn open_mic(
        &self,
        id: &str,
        format: &Format,
        mut hear: impl FnMut(Samples<'_>) + Send + 'static,
        on_error: impl FnMut(cpal::Error) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::Error> {
        let device = device(id)?;
        // Windows doesn't convert what comes from a mic.
        let config = StreamConfig {
            channels: format.channels,
            sample_rate: format.rate,
            buffer_size: BufferSize::Default,
        };
        let stream = match format.sample {
            SampleFormat::F32 => {
                let hear = move |samples: &[f32], _: &_| hear(Samples::F32(samples));
                device.build_input_stream(config, hear, on_error, None)
            }
            SampleFormat::I16 => {
                let hear = move |samples: &[i16], _: &_| hear(Samples::I16(samples));
                device.build_input_stream(config, hear, on_error, None)
            }
            SampleFormat::I32 => {
                let hear = move |samples: &[i32], _: &_| hear(Samples::I32(samples));
                device.build_input_stream(config, hear, on_error, None)
            }
            other => {
                let text = format!("its samples are {other}, which isn't supported");
                Err(cpal::Error::with_message(
                    ErrorKind::UnsupportedConfig,
                    text,
                ))
            }
        };
        stream.map_err(mic_error)
    }

    fn play(&self, stream: &cpal::Stream) -> Result<(), cpal::Error> {
        stream.play()
    }

    fn note(&self, text: impl Display) {
        note(text);
    }
}

/// What the supervisor wakes up for.
pub(super) enum News {
    /// Windows has other devices, or uses another one.
    Devices,
    /// The user picked other devices.
    Picked,
    /// Somebody needs a device that has been resting.
    Needed,
    /// Stream number so-and-so had one.
    Error {
        number: u64,
        error: cpal::Error,
    },
    Shutdown,
}

/// What the supervisor needs for every device.
pub(super) struct Tools<H> {
    host: H,
    desk: Arc<Mutex<Option<Desk>>>,
    shared: Arc<Shared>,
    news: mpsc::Sender<News>,
    /// Counts the streams of all devices.
    streams: Cell<u64>,
}

impl<H> Tools<H> {
    pub(super) fn new(
        host: H,
        desk: Arc<Mutex<Option<Desk>>>,
        shared: Arc<Shared>,
        news: mpsc::Sender<News>,
    ) -> Tools<H> {
        Tools {
            host,
            desk,
            shared,
            news,
            streams: Cell::new(0),
        }
    }

    /// For stream number so-and-so.
    fn on_error(&self, number: u64) -> impl FnMut(cpal::Error) + Send + 'static + use<H> {
        let news = self.news.clone();
        move |error| {
            // This one only says that a piece of the sound is missing, and a mic's first packet
            // always comes with it. It's left out here because sending allocates, and this runs
            // on the audio thread.
            if error.kind() != ErrorKind::Xrun {
                let _ = news.send(News::Error { number, error });
            }
        }
    }
}

/// What is different from device to device.
trait End<H: Host> {
    /// What the log says when there is no such device.
    fn none(&self) -> &'static str;
    /// This goes up with every call of the stream's callback.
    fn ticks<'a>(&self, shared: &'a Shared) -> &'a AtomicU64;
    /// How long a new stream may take until the first of these calls.
    fn to_begin(&self) -> Duration {
        SECOND
    }
    /// Since when somebody needs it. `None` lets it rest.
    fn needed(&self, desk: &Desk) -> Option<Instant>;
    /// Nobody needs it any more, and it closes next.
    fn rest(&mut self, _desk: &mut Desk, _now: Instant) {}
    /// Whether it's to be found soon after it comes, even while nobody needs it.
    fn is_missed(&self, _list: &DeviceList) -> bool {
        false
    }
    /// Whether the others open before it while somebody waits for the voice. They are its way.
    fn lets_the_voice_go_first(&self) -> bool {
        false
    }
    /// The right device among these.
    fn find(&self, desk: &Desk, list: &DeviceList) -> Option<InUse>;
    /// Opens the device. Also returns what the log says when it works.
    fn open(
        &mut self,
        tools: &Tools<H>,
        device: &InUse,
        number: u64,
    ) -> Result<(H::Stream, String), cpal::Error>;
    /// The stream is open and starts next. If it's `too_late`, old sounds don't come back.
    fn opened(&mut self, _desk: &mut Desk, _too_late: bool) {}
    /// The stream closes next, if there is one. This is when one last worked for sure.
    fn closing(&mut self, _desk: &mut Desk, _alive_at: Instant) {}
    /// The stream is closed, and has dropped its callback.
    fn closed(&mut self, _tools: &Tools<H>) {}
    /// What has to be done every now and then. `gives_up` drops the sounds that have waited too
    /// long for a stream.
    fn tidy(&mut self, tools: &Tools<H>, gives_up: bool);
    /// The device that is in use now, or why there is none.
    fn report(&self, _desk: &mut Desk, _device: Result<InUse, ErrorKind>) {}
}

/// The supervisor's end of the sounds for an output.
struct Sounds {
    /// Finds the desk's end.
    output: fn(&mut Desk) -> &mut Output,
    /// Only here while no stream has it.
    mixer: Option<Mixer>,
    hand_back: mpsc::Sender<Mixer>,
    handed_back: mpsc::Receiver<Mixer>,
    /// Sounds that the mixer is done with.
    finished: Consumer<Source>,
}

impl Sounds {
    fn new(output: fn(&mut Desk) -> &mut Output, (mixer, finished): MixerEnd) -> Sounds {
        let (hand_back, handed_back) = mpsc::channel();
        Sounds {
            output,
            mixer: Some(mixer),
            hand_back,
            handed_back,
            finished,
        }
    }

    /// The mixer for the next stream. It carries on with the sounds that were playing.
    fn take_mixer(&mut self, desk: &Mutex<Option<Desk>>) -> Mixer {
        let mixer = self.mixer.take();
        mixer.unwrap_or_else(|| self.fresh_mixer(desk))
    }

    /// A mixer that plays nothing yet, with a new way to it from the desk. What the old one was
    /// playing is over.
    fn fresh_mixer(&mut self, desk: &Mutex<Option<Desk>>) -> Mixer {
        let (mut output, (mixer, finished)) = Output::new(Instant::now());
        at_desk(desk, |desk| {
            let old = (self.output)(desk);
            output.away_since = old.away_since;
            output.rests = old.rests;
            *old = output;
        });
        self.finished = finished;
        mixer
    }

    fn rest(&mut self, desk: &mut Desk, now: Instant) {
        (self.output)(desk).rest(now);
    }

    fn opened(&mut self, desk: &mut Desk, too_late: bool) {
        (self.output)(desk).opens(too_late);
    }

    fn closing(&mut self, desk: &mut Desk, alive_at: Instant) {
        // From now on nothing starts any more, unless it rests.
        (self.output)(desk).closes(alive_at);
    }

    /// The sounds that are playing wait for the next stream.
    fn closed(&mut self, desk: &Mutex<Option<Desk>>) {
        if let Ok(mixer) = self.handed_back.try_recv() {
            self.mixer = Some(mixer);
        }
        // At the desk, so that a stop can't get in between.
        at_desk(desk, |desk| {
            // What is pressed while it rests waits as well, and would be lost by this.
            if let Some(mixer) = &mut self.mixer
                && !(self.output)(desk).rests()
            {
                mixer.output_closed();
            }
        });
    }

    fn tidy(&mut self, desk: &Mutex<Option<Desk>>, gives_up: bool) {
        if gives_up {
            at_desk(desk, |desk| (self.output)(desk).gives_up());
            self.mixer = Some(self.fresh_mixer(desk));
        }
        while self.finished.pop().is_ok() {}
    }
}

struct Headphones(Sounds);

impl<H: Host> End<H> for Headphones {
    fn none(&self) -> &'static str {
        "There are no headphones or speakers"
    }

    fn ticks<'a>(&self, shared: &'a Shared) -> &'a AtomicU64 {
        &shared.headphones_ticks
    }

    fn needed(&self, desk: &Desk) -> Option<Instant> {
        desk.needs.outputs_since
    }

    fn rest(&mut self, desk: &mut Desk, now: Instant) {
        self.0.rest(desk, now);
    }

    fn lets_the_voice_go_first(&self) -> bool {
        true
    }

    fn find(&self, desk: &Desk, list: &DeviceList) -> Option<InUse> {
        let windows = list.windows_output.as_deref();
        let choice = choose(desk.wanted.headphones.as_deref(), windows, &list.headphones)?;
        InUse::new(choice, windows, &list.headphones)
    }

    fn open(
        &mut self,
        tools: &Tools<H>,
        device: &InUse,
        number: u64,
    ) -> Result<(H::Stream, String), cpal::Error> {
        let mixer = self.0.take_mixer(&tools.desk);
        let back = self.0.hand_back.clone();
        let mut callback = HeadphonesCallback::new(mixer, back, tools.shared.clone());
        let fill = move |out: &mut [f32]| callback.fill(out);
        let stream = tools.host.open(&device.id, fill, tools.on_error(number))?;
        tools.shared.headphones_open.store(true, Ordering::Relaxed);
        Ok((stream, format!("Playing through {}", device.name)))
    }

    fn opened(&mut self, desk: &mut Desk, too_late: bool) {
        self.0.opened(desk, too_late);
    }

    fn closing(&mut self, desk: &mut Desk, alive_at: Instant) {
        self.0.closing(desk, alive_at);
    }

    fn closed(&mut self, tools: &Tools<H>) {
        tools.shared.headphones_open.store(false, Ordering::Relaxed);
        self.0.closed(&tools.desk);
    }

    fn tidy(&mut self, tools: &Tools<H>, gives_up: bool) {
        self.0.tidy(&tools.desk, gives_up);
    }

    fn report(&self, desk: &mut Desk, device: Result<InUse, ErrorKind>) {
        desk.status.headphones = device.ok();
    }
}

/// The cable to the friends, for the sounds and the voice.
struct Friends {
    sounds: Sounds,
    /// Only here while no stream has it.
    socket: Option<VoiceSocket>,
    hand_back: mpsc::Sender<VoiceSocket>,
    handed_back: mpsc::Receiver<VoiceSocket>,
}

impl<H: Host> End<H> for Friends {
    fn none(&self) -> &'static str {
        "The cable isn't there"
    }

    fn ticks<'a>(&self, shared: &'a Shared) -> &'a AtomicU64 {
        &shared.cable_ticks
    }

    fn needed(&self, desk: &Desk) -> Option<Instant> {
        desk.needs.outputs_since
    }

    fn rest(&mut self, desk: &mut Desk, now: Instant) {
        self.sounds.rest(desk, now);
    }

    /// Without its id nobody can see who listens.
    fn is_missed(&self, list: &DeviceList) -> bool {
        list.cable.is_none()
    }

    fn find(&self, _: &Desk, list: &DeviceList) -> Option<InUse> {
        let cable = list.cable.as_ref()?;
        Some(InUse {
            id: cable.playback.clone(),
            name: "the cable".into(),
            fallback: false,
            is_windows_default: false,
            is_speakers: false,
        })
    }

    fn open(
        &mut self,
        tools: &Tools<H>,
        device: &InUse,
        number: u64,
    ) -> Result<(H::Stream, String), cpal::Error> {
        let about = tools.host.describe(&device.id);
        let mixer = self.sounds.take_mixer(&tools.desk);
        let mixer_back = self.sounds.hand_back.clone();
        // It's always back by now. If not, friends would still hear the sounds.
        let socket = self.socket.take().unwrap_or_else(|| voice_socket().1);
        let socket_back = self.hand_back.clone();
        let shared = tools.shared.clone();
        let mut callback = CableCallback::new(mixer, mixer_back, socket, socket_back, shared);
        let fill = move |out: &mut [f32]| callback.fill(out);
        let stream = tools.host.open(&device.id, fill, tools.on_error(number))?;
        let works = match about {
            Ok((name, format)) => format!("Playing to friends through {name}: {format}"),
            Err(_) => "Playing to friends through the cable".into(),
        };
        Ok((stream, works))
    }

    fn opened(&mut self, desk: &mut Desk, too_late: bool) {
        self.sounds.opened(desk, too_late);
    }

    fn closing(&mut self, desk: &mut Desk, alive_at: Instant) {
        self.sounds.closing(desk, alive_at);
    }

    fn closed(&mut self, tools: &Tools<H>) {
        self.sounds.closed(&tools.desk);
        if let Ok(socket) = self.handed_back.try_recv() {
            self.socket = Some(socket);
        }
    }

    fn tidy(&mut self, tools: &Tools<H>, gives_up: bool) {
        self.sounds.tidy(&tools.desk, gives_up);
    }
}

struct Mic {
    plug: VoicePlug,
    /// The long test's tone takes the place of what it hears.
    tone: bool,
    /// Every voice thread holds one of these until it is done.
    running: mpsc::Sender<()>,
}

impl<H: Host> End<H> for Mic {
    fn none(&self) -> &'static str {
        "There is no mic"
    }

    fn ticks<'a>(&self, shared: &'a Shared) -> &'a AtomicU64 {
        &shared.mic_ticks
    }

    fn to_begin(&self) -> Duration {
        FIRST_PACKET
    }

    fn needed(&self, desk: &Desk) -> Option<Instant> {
        desk.needs.mic_since
    }

    fn find(&self, desk: &Desk, list: &DeviceList) -> Option<InUse> {
        let choice = pick_mic(list, desk.wanted.mic.as_deref())?;
        InUse::new(choice, list.windows_mic.as_deref(), &list.mics)
    }

    fn open(
        &mut self,
        tools: &Tools<H>,
        device: &InUse,
        number: u64,
    ) -> Result<(H::Stream, String), cpal::Error> {
        let (name, format) = tools.host.describe(&device.id)?;
        let (shared, running) = (tools.shared.clone(), self.running.clone());
        let voice = start_voice(&format, self.tone, shared, running);
        let (mut callback, reader) = voice.map_err(|error| {
            cpal::Error::with_message(ErrorKind::BackendError, error.to_string())
        })?;
        let hear = move |samples: Samples<'_>| callback.hear(samples);
        let on_error = tools.on_error(number);
        let stream = tools.host.open_mic(&device.id, &format, hear, on_error)?;
        self.plug.plug_in(reader);
        Ok((stream, format!("Listening to {name}: {format}")))
    }

    fn closing(&mut self, desk: &mut Desk, _: Instant) {
        desk.status.mic = None;
    }

    fn tidy(&mut self, _: &Tools<H>, _: bool) {
        self.plug.tidy();
    }

    fn report(&self, desk: &mut Desk, device: Result<InUse, ErrorKind>) {
        desk.status.mic_blocked = device == Err(ErrorKind::PermissionDenied);
        desk.status.mic = device.ok();
    }
}

/// When a packet came from the mic, and how many frames it has.
struct Packet {
    at: Instant,
    frames: usize,
}

/// What the mic's audio callback does: it makes one channel out of all, and passes each packet
/// on to the voice thread.
pub struct MicCallback {
    channels: usize,
    rate: f64,
    tone: bool,
    /// The frames that the mic has ever brought.
    heard: u64,
    shared: Arc<Shared>,
    samples: Producer<f32>,
    packets: Producer<Packet>,
    /// Comes last: when this is dropped, the thread wakes up and finds that the rest is gone.
    voice: Waker,
}

struct Waker(Thread);

impl Drop for Waker {
    fn drop(&mut self) {
        self.0.unpark();
    }
}

impl MicCallback {
    fn new(
        format: &Format,
        tone: bool,
        shared: Arc<Shared>,
        (samples, packets): (Producer<f32>, Producer<Packet>),
        voice: Thread,
    ) -> MicCallback {
        MicCallback {
            channels: format.channels.max(1).into(),
            rate: format.rate.into(),
            tone,
            heard: 0,
            shared,
            samples,
            packets,
            voice: Waker(voice),
        }
    }

    /// Takes the next packet. It never allocates, locks or waits.
    pub fn hear(&mut self, samples: Samples<'_>) {
        let now = Instant::now();
        self.shared.mic_ticks.fetch_add(1, Ordering::Relaxed);
        match samples {
            Samples::F32(samples) => self.pass_on(now, samples, |sample| sample),
            Samples::I16(samples) => {
                self.pass_on(now, samples, |sample| f32::from(sample) / 32_768.0);
            }
            Samples::I32(samples) => {
                self.pass_on(now, samples, |sample| sample as f32 / 2_147_483_648.0);
            }
        }
    }

    fn pass_on<T: Copy>(&mut self, at: Instant, samples: &[T], level: impl Fn(T) -> f32) {
        let frames = samples.chunks_exact(self.channels);
        let count = frames.len();
        if count == 0 {
            return;
        }
        self.shared.mic_heard.set(at);
        // The tone goes on during a packet that gets lost, so that one leaves a hole in it.
        let first = self.heard;
        self.heard += count as u64;
        if self.packets.is_full() {
            return;
        }
        let Ok(room) = self.samples.write_chunk_uninit(count) else {
            return;
        };
        let level = |frame: &[T], number: u64| {
            if self.tone {
                tone(number, self.rate)
            } else {
                frame.iter().map(|sample| level(*sample)).sum::<f32>() / self.channels as f32
            }
        };
        let frames = frames.zip(first..);
        room.fill_from_iter(frames.map(|(frame, number)| level(frame, number)));
        let _ = self.packets.push(Packet { at, frames: count }); // there is room
        self.voice.0.unpark();
    }
}

fn tone(frame: u64, rate: f64) -> f32 {
    let turns = (frame as f64 * TONE_HZ / rate).fract();
    (TONE_LEVEL * (turns * TAU).sin()) as f32
}

/// Makes the way of the voice for a mic with this format. What the callback hears goes through a
/// thread of its own, and comes out of the reader. The thread ends when the callback is dropped,
/// and holds `running` until then.
pub fn start_voice(
    format: &Format,
    tone: bool,
    shared: Arc<Shared>,
    running: mpsc::Sender<()>,
) -> io::Result<(MicCallback, VoiceReader)> {
    let (chain, reader) = voice_pair(format.rate);
    let (samples_in, samples) = RingBuffer::new(format.rate as usize);
    let (packets_in, packets) = RingBuffer::new(PACKETS);
    let voice = spawn_voice(chain, (samples, packets), shared.clone(), running)?;
    let rings = (samples_in, packets_in);
    let callback = MicCallback::new(format, tone, shared, rings, voice.thread().clone());
    Ok((callback, reader))
}

fn spawn_voice(
    chain: VoiceChain,
    rings: (Consumer<f32>, Consumer<Packet>),
    shared: Arc<Shared>,
    running: mpsc::Sender<()>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name("voice".into()).spawn(move || {
        let _running = running;
        // Above anything that a game does.
        let priority = THREAD_PRIORITY_TIME_CRITICAL;
        if let Err(error) = unsafe { SetThreadPriority(GetCurrentThread(), priority) } {
            note(format_args!("The voice may stutter on a busy PC: {error}"));
        }
        pass_voice_on(chain, rings, &shared);
    })
}

/// Puts the packets into the chain one by one, until the callback that they come from is gone.
fn pass_voice_on(
    mut chain: VoiceChain,
    (mut samples, mut packets): (Consumer<f32>, Consumer<Packet>),
    shared: &Shared,
) {
    let mut mono = Vec::new();
    loop {
        // Asked before looking, so that the last packets still get through.
        let is_over = packets.is_abandoned();
        while let Ok(Packet { at, frames }) = packets.pop() {
            mono.resize(frames, 0.0);
            if samples.pop_entire_slice(&mut mono).is_err() {
                break; // can't be, because the samples go in first
            }
            let params = VoiceParams {
                gain: shared.mic.get(),
                muted: shared.muted.load(Ordering::Relaxed),
                cleanup: shared.cleanup.load(Ordering::Relaxed),
            };
            shared.mic_peak.raise(chain.push(&mono, params, at));
            shared.voice_made.set(Instant::now());
            shared.voice_ticks.fetch_add(1, Ordering::Relaxed);
        }
        if is_over {
            return;
        }
        thread::park();
    }
}

/// The supervisor's side of a device, whichever it is.
struct Line<H: Host> {
    /// Comes first, so that it's also dropped first: its callback hands things back to `end`.
    stream: Option<H::Stream>,
    /// Tells an old stream's errors from the new one's.
    number: u64,
    end: Box<dyn End<H>>,
    keeper: Keeper,
    /// The name of the device, and what the log says when it works.
    name: String,
    works: String,
    /// The log says that it failed, and no stream has worked for a second since then.
    in_trouble: bool,
}

impl<H: Host> Line<H> {
    fn new(now: Instant, end: impl End<H> + 'static) -> Line<H> {
        let keeper = Keeper {
            to_begin: end.to_begin(),
            ..Keeper::new(now)
        };
        Line {
            stream: None,
            number: 0,
            end: Box::new(end),
            keeper,
            name: String::new(),
            works: String::new(),
            in_trouble: false,
        }
    }

    fn check(&mut self, tools: &Tools<H>, now: Instant) {
        let ticks = self.end.ticks(&tools.shared).load(Ordering::Relaxed);
        self.keeper.check(now, ticks);
    }

    /// Closes the device if nobody needs it any more, and has it opened when somebody does again.
    fn go_by_needs(&mut self, tools: &Tools<H>, now: Instant) {
        let needed = at_desk(&tools.desk, |desk| {
            let since = self.end.needed(desk);
            // At once, so that a press between this and the closing isn't lost.
            if since.is_none() && !self.keeper.rests {
                self.end.rest(desk, now);
            }
            Some(since)
        });
        match needed {
            Some(Some(since)) if self.keeper.rests => self.keeper.wake(since),
            Some(None) if !self.keeper.rests => self.rest(tools),
            _ => {} // nothing new, or shut down
        }
    }

    /// Closes the device on purpose. That's no trouble, and any trouble that it had is over.
    fn rest(&mut self, tools: &Tools<H>) {
        let was_open = self.stream.is_some();
        self.close(tools);
        if was_open {
            let text = format_args!("{} is closed until it's needed", self.name);
            tools.host.note(text);
        }
        self.keeper.let_rest();
        self.in_trouble = false;
        let none = Err(ErrorKind::DeviceNotAvailable);
        at_desk(&tools.desk, |desk| self.end.report(desk, none));
    }

    /// Notices if the stream has died, drops sounds that have waited too long for the next one,
    /// and frees what is over.
    fn look_after(&mut self, tools: &Tools<H>, now: Instant) {
        if self.keeper.stalled(now) {
            self.lost(tools, now, "it stopped, and Windows didn't say why");
        } else if self.keeper.proven && mem::take(&mut self.in_trouble) {
            tools.host.note(&self.works);
        }
        self.end.tidy(tools, self.keeper.gives_up(now));
    }

    /// The stream has broken.
    fn lost(&mut self, tools: &Tools<H>, now: Instant, why: impl Display) {
        let text = format!("Lost {}: {why}", self.name);
        if self.keeper.proven {
            tools.host.note(text);
        } else {
            self.note_failure(tools, text);
        }
        self.close(tools);
        self.keeper.lost(now);
    }

    /// Notes the first failure of a row. The others would only fill the log.
    fn note_failure(&mut self, tools: &Tools<H>, text: impl Display) {
        if !mem::replace(&mut self.in_trouble, true) {
            tools.host.note(text);
        }
    }

    /// Finds the right device among these, and sees to it that it's open. While it rests, this
    /// look was only for the list.
    fn look(&mut self, tools: &Tools<H>, list: &DeviceList) {
        if self.keeper.rests {
            if self.end.is_missed(list) {
                self.keeper.failed(Instant::now());
            }
            return;
        }
        let device = at_desk(&tools.desk, |desk| Some(self.end.find(desk, list)));
        let Some(device) = device else {
            return; // shut down
        };
        // Often only Windows' news tells of that, and no error. If no other device takes over,
        // the log says that there is none.
        let has_gone = |open: &String| !list.has(open);
        if device.is_some() && self.keeper.device.as_ref().is_some_and(has_gone) {
            let text = format_args!("Lost {}: it isn't there any more", self.name);
            tools.host.note(text);
        }
        let device = self.switch_to(tools, device);
        at_desk(&tools.desk, |desk| self.end.report(desk, device));
    }

    /// Opens this device, unless it is open already. Returns it if it works.
    fn switch_to(&mut self, tools: &Tools<H>, device: Option<InUse>) -> Result<InUse, ErrorKind> {
        if let Some(device) = &device
            && !self.keeper.needs_opening(&device.id)
        {
            return Ok(device.clone());
        }
        self.close(tools);
        let (why, text) = match device {
            Some(device) => match self.open(tools, &device) {
                Ok(()) => return Ok(device),
                Err(error) => (error.kind(), format!("Can't open {}: {error}", device.name)),
            },
            None => (ErrorKind::DeviceNotAvailable, self.end.none().into()),
        };
        self.close(tools);
        self.note_failure(tools, text);
        self.keeper.failed(Instant::now());
        Err(why)
    }

    /// Opens the device. After a failure there is still something to close.
    fn open(&mut self, tools: &Tools<H>, device: &InUse) -> Result<(), cpal::Error> {
        self.number = tools.streams.get() + 1;
        tools.streams.set(self.number);
        let (stream, works) = self.end.open(tools, device, self.number)?;
        let stream = self.stream.insert(stream);

        // Opening can take long, and old sounds don't come back after that.
        let now = Instant::now();
        let too_late = self.keeper.too_late(now);
        let ticks = self.end.ticks(&tools.shared).load(Ordering::Relaxed);
        self.keeper.opened(now, &device.id, ticks);
        let is_wanted = at_desk(&tools.desk, |desk| {
            self.end.opened(desk, too_late);
            true
        });
        // After a shutdown it stays silent, and is closed right away.
        if is_wanted {
            tools.host.play(stream)?;
            self.name = device.name.clone();
            self.works = works;
            if !self.in_trouble {
                tools.host.note(&self.works);
            }
        }
        Ok(())
    }

    /// Closes the device, if one is open.
    fn close(&mut self, tools: &Tools<H>) {
        let alive_at = self.keeper.alive_at;
        at_desk(&tools.desk, |desk| self.end.closing(desk, alive_at));
        self.stream = None;
        self.end.closed(tools);
    }
}

pub(super) struct Supervisor<H: Host> {
    tools: Tools<H>,
    lines: Vec<Line<H>>,
    /// The log has it that Windows refused an audio thread its priority.
    denied: bool,
}

impl<H: Host> Supervisor<H> {
    /// Without a mixer for the headphones they stay closed. Every thread that is started later
    /// holds `running` until it is done. With `tone` the mic is only a clock.
    pub(super) fn new(
        tools: Tools<H>,
        headphones: Option<MixerEnd>,
        cable: MixerEnd,
        running: mpsc::Sender<()>,
        tone: bool,
    ) -> Supervisor<H> {
        let now = Instant::now();
        let (plug, socket) = voice_socket();
        let (hand_back, handed_back) = mpsc::channel();
        let headphones = headphones.map(|mixer| {
            let sounds = Sounds::new(|desk| &mut desk.headphones, mixer);
            Line::new(now, Headphones(sounds))
        });
        let friends = Friends {
            sounds: Sounds::new(|desk| &mut desk.cable, cable),
            socket: Some(socket),
            hand_back,
            handed_back,
        };
        let mic = Mic {
            plug,
            tone,
            running,
        };
        let mut lines = Vec::from_iter(headphones);
        lines.extend([Line::new(now, friends), Line::new(now, mic)]);
        Supervisor {
            tools,
            lines,
            denied: false,
        }
    }

    pub(super) fn run(mut self, news: &mpsc::Receiver<News>) {
        let sender = self.tools.news.clone();
        let _watcher = self.tools.host.watch(move || {
            let _ = sender.send(News::Devices);
        });
        loop {
            let now = Instant::now();
            let pauses = self.lines.iter().map(|line| line.keeper.pause(now));
            match news.recv_timeout(pauses.min().unwrap_or(ROUND)) {
                Ok(News::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(news) => self.round(Some(news)),
                Err(RecvTimeoutError::Timeout) => self.round(None),
            }
        }
        // `shutdown` has told sounds and voice to fade out. The devices close after that.
        if self.lines.iter().any(|line| line.stream.is_some()) {
            thread::sleep(LAST_FADE);
        }
    }

    /// Takes in the news and does everything that is due.
    fn round(&mut self, news: Option<News>) {
        let now = Instant::now();
        for line in &mut self.lines {
            line.check(&self.tools, now);
            match news {
                Some(News::Devices) => line.keeper.devices_changed(now),
                Some(News::Picked) => line.keeper.look_by(now),
                _ => {}
            }
        }
        if let Some(News::Error { number, error }) = news {
            self.stream_error(now, number, &error);
        }
        at_desk(&self.tools.desk, |desk| desk.settle(now));
        for line in &mut self.lines {
            // In this order, or a sound from before the PC slept would rest with its device and
            // come back with it.
            line.look_after(&self.tools, now);
            line.go_by_needs(&self.tools, now);
        }
        self.look(now);
    }

    fn stream_error(&mut self, now: Instant, number: u64, error: &cpal::Error) {
        let had_it = |line: &&mut Line<H>| line.stream.is_some() && line.number == number;
        let Some(line) = self.lines.iter_mut().find(had_it) else {
            return; // It came from a stream that is closed by now.
        };
        match error.kind() {
            // It plays all the same.
            ErrorKind::RealtimeDenied => {
                if !mem::replace(&mut self.denied, true) {
                    let text = format_args!("Sounds may crackle on a busy PC: {error}");
                    self.tools.host.note(text);
                }
            }
            _ => line.lost(&self.tools, now, error),
        }
    }

    /// Finds the right device for every line that is due, and sees to it that it's open. One can
    /// take seconds to open, and the next has to wait for it.
    fn look(&mut self, now: Instant) {
        let lines = self.lines.iter_mut();
        let mut due: Vec<_> = lines
            .filter_map(|line| line.keeper.due(now).then_some(line))
            .collect();
        if due.is_empty() {
            return;
        }
        let list = self.tools.host.list();
        let (list, voice) = at_desk(&self.tools.desk, |desk| {
            (desk.found(list, now), desk.needs.mic_since.is_some())
        });
        // Whoever listens misses every word until the voice gets there. After a press alone
        // nobody listens, and it's the headphones that somebody waits for.
        if voice {
            due.sort_by_key(|line| line.end.lets_the_voice_go_first());
        }
        for line in due {
            line.look(&self.tools, &list);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::testing::play_an_audio_thread;
    use rtrb::RingBuffer;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{E_FAIL, HANDLE};
    use windows::Win32::System::Threading::GetThreadPriority;

    // The supervisor's decisions, at made-up times.

    /// `at(250)` is 250 ms after the start.
    fn clock() -> impl Fn(u64) -> Instant {
        let start = Instant::now();
        move |ms| start + Duration::from_millis(ms)
    }

    /// Its stream on "a" works from one time until another.
    fn work(keeper: &mut Keeper, at: &impl Fn(u64) -> Instant, from: u64, until: u64) {
        assert!(keeper.due(at(from)));
        keeper.opened(at(from), "a", from);
        for ms in (from + 200..=until).step_by(200) {
            keeper.check(at(ms), ms);
            assert!(!keeper.stalled(at(ms)));
        }
        assert!(!keeper.gives_up(at(until)));
    }

    /// One whose first try succeeded, and that has been working until this time.
    fn working(at: &impl Fn(u64) -> Instant, until: u64) -> Keeper {
        let mut keeper = Keeper::new(at(0));
        work(&mut keeper, at, 0, until);
        keeper
    }

    /// How many ms from `now` it looks at the devices again.
    fn wait(keeper: &mut Keeper, at: &impl Fn(u64) -> Instant, now: u64) -> u64 {
        (0..10_000).find(|ms| keeper.due(at(now + ms))).unwrap()
    }

    #[test]
    fn a_broken_stream_is_tried_again_at_once_and_then_ever_slower() {
        let at = clock();
        let mut keeper = working(&at, 5_000);
        let mut now = 5_000;
        assert!(!keeper.due(at(now)));
        for _ in 0..2 {
            keeper.lost(at(now));
            assert!(keeper.needs_opening("a"));
            let waits = [(); 7].map(|_| {
                let ms = wait(&mut keeper, &at, now);
                now += ms;
                keeper.failed(at(now));
                ms
            });
            assert_eq!(waits, [0, 250, 500, 1_000, 2_000, 2_000, 2_000]);
            // It all starts over after a stream that has worked again.
            work(&mut keeper, &at, now + 2_000, now + 3_000);
            now += 3_000;
        }
    }

    #[test]
    fn a_stream_that_dies_right_away_is_not_tried_without_a_pause() {
        let at = clock();
        let mut keeper = Keeper::new(at(0));
        let mut now = wait(&mut keeper, &at, 0);
        let waits = [(); 6].map(|_| {
            keeper.opened(at(now), "a", 7);
            keeper.check(at(now + 10), 8);
            now += 10;
            keeper.lost(at(now));
            let ms = wait(&mut keeper, &at, now);
            now += ms;
            ms
        });
        assert_eq!(waits, [250, 500, 1_000, 2_000, 2_000, 2_000]);

        // One that has worked for a second counts as good again.
        keeper.opened(at(now), "a", 8);
        keeper.check(at(now + 500), 9);
        keeper.check(at(now + 1_000), 10);
        keeper.lost(at(now + 1_010));
        assert_eq!(wait(&mut keeper, &at, now + 1_010), 0);
    }

    #[test]
    fn device_news_gets_300_ms_to_settle() {
        let at = clock();
        let mut keeper = working(&at, 5_000);
        for ms in [5_000, 5_100, 5_290] {
            keeper.devices_changed(at(ms)); // one change comes as several
        }
        assert_eq!(keeper.pause(at(5_290)), Duration::from_millis(10));
        assert_eq!(wait(&mut keeper, &at, 5_000), 300);
        assert!(!keeper.due(at(9_000))); // looked at, and that's it
        keeper.devices_changed(at(9_000));
        assert_eq!(wait(&mut keeper, &at, 9_000), 300);

        // News brings the next try forward, and never puts it off.
        let mut now = 10_000;
        for _ in 0..4 {
            keeper.failed(at(now));
            now += wait(&mut keeper, &at, now);
        }
        keeper.failed(at(now)); // the next one is 2 seconds away
        keeper.devices_changed(at(now));
        assert_eq!(wait(&mut keeper, &at, now), 300);
        keeper.lost(at(20_000));
        keeper.look_by(at(20_000));
        keeper.devices_changed(at(20_000));
        assert_eq!(wait(&mut keeper, &at, 20_000), 0);
    }

    #[test]
    fn a_stream_that_dies_right_away_doesnt_put_off_what_the_news_asked_for() {
        let at = clock();
        let mut keeper = Keeper::new(at(0));
        let mut now = 0;
        for _ in 0..5 {
            now += wait(&mut keeper, &at, now);
            keeper.failed(at(now));
        }
        now += wait(&mut keeper, &at, now);
        keeper.opened(at(now), "a", 7); // after another failure the next try is 2 seconds away
        keeper.devices_changed(at(now + 10));
        keeper.lost(at(now + 20));
        assert_eq!(wait(&mut keeper, &at, now + 20), 290);
    }

    #[test]
    fn only_another_device_or_a_broken_stream_needs_opening() {
        let at = clock();
        let mut keeper = working(&at, 1_000);
        assert!(!keeper.needs_opening("a"));
        assert!(keeper.needs_opening("b"));
        keeper.opened(at(1_100), "b", 1_000);
        assert!(!keeper.needs_opening("b"));
        keeper.lost(at(1_200));
        assert!(keeper.needs_opening("b"));
    }

    #[test]
    fn a_counter_that_stands_still_for_a_second_means_a_dead_stream() {
        let at = clock();
        let mut keeper = working(&at, 5_000);
        for ms in (5_200..6_000).step_by(200) {
            keeper.check(at(ms), 5_000);
            assert!(!keeper.stalled(at(ms)));
        }
        keeper.check(at(6_000), 5_000);
        assert!(keeper.stalled(at(6_000)));
        keeper.lost(at(6_000));
        assert!(!keeper.stalled(at(9_000))); // there's no stream that could be

        // The same goes for one that never starts, whatever the counter did before it.
        keeper.opened(at(10_000), "a", 5_100);
        keeper.check(at(10_900), 5_100);
        assert!(!keeper.stalled(at(10_900)));
        keeper.check(at(11_000), 5_100);
        assert!(keeper.stalled(at(11_000)));
    }

    #[test]
    fn a_slow_device_gets_more_time_as_the_tries_become_slower() {
        let at = clock();
        let mut keeper = Keeper::new(at(0));
        let mut now = 0;
        let times = [(); 5].map(|()| {
            now += wait(&mut keeper, &at, now);
            keeper.opened(at(now), "a", 7);
            let ms = (0..).find(|ms| keeper.stalled(at(now + ms))).unwrap();
            now += ms;
            keeper.lost(at(now));
            ms
        });
        assert_eq!(times, [1_000, 1_000, 1_000, 2_000, 2_000]);
    }

    #[test]
    fn a_mic_gets_5_seconds_for_its_first_packet_and_then_one() {
        let at = clock();
        let mut keeper = Keeper {
            to_begin: FIRST_PACKET,
            ..Keeper::new(at(0))
        };
        keeper.opened(at(0), "m", 7);
        keeper.check(at(4_900), 7);
        assert!(!keeper.stalled(at(4_900)));
        keeper.check(at(5_000), 7);
        assert!(keeper.stalled(at(5_000)));

        keeper.opened(at(10_000), "m", 7);
        keeper.check(at(14_900), 8); // here it is
        keeper.check(at(15_800), 8);
        assert!(!keeper.stalled(at(15_800)));
        keeper.check(at(15_900), 8);
        assert!(keeper.stalled(at(15_900)));
    }

    #[test]
    fn sounds_are_given_up_after_3_seconds_without_a_stream() {
        let at = clock();
        let mut keeper = working(&at, 5_000);
        keeper.lost(at(5_100));
        let gives_up = |keeper: &mut Keeper, ms| {
            keeper.check(at(ms), 5_000);
            keeper.failed(at(ms));
            keeper.gives_up(at(ms))
        };
        // 3 seconds after it worked for sure, which is the look before the last sign of life.
        assert!(!gives_up(&mut keeper, 7_700));
        assert!(gives_up(&mut keeper, 7_800));
        assert!(!gives_up(&mut keeper, 9_000)); // once is enough

        // A stream that opens but never plays anything doesn't count.
        let mut keeper = working(&at, 5_000);
        keeper.lost(at(5_100));
        keeper.opened(at(6_000), "a", 5_000);
        assert!(!keeper.too_late(at(7_000)));
        assert!(keeper.too_late(at(8_000)));
        keeper.lost(at(8_000));
        assert!(keeper.gives_up(at(8_000)));

        // After one that works, it starts from there.
        keeper.opened(at(10_000), "a", 5_000);
        keeper.check(at(10_200), 5_001);
        keeper.lost(at(10_300));
        assert!(!keeper.gives_up(at(12_900)));
        assert!(keeper.gives_up(at(13_000)));
    }

    #[test]
    fn after_sleeping_old_sounds_are_dropped_before_the_next_try() {
        const MORNING: u64 = 8 * 60 * 60 * 1_000;
        let at = clock();
        // After the last look the counter may have moved on a little, before the PC slept.
        for ticks in [5_000, 5_019] {
            let mut keeper = working(&at, 5_000);
            let mut looks = (MORNING..).step_by(200);
            let noticed = looks.find(|&ms| {
                keeper.check(at(ms), ticks);
                keeper.stalled(at(ms))
            });
            let noticed = noticed.unwrap();
            assert!(noticed <= MORNING + 1_000);
            keeper.lost(at(noticed));
            assert!(keeper.gives_up(at(noticed)));
            assert!(keeper.due(at(noticed)));
        }

        // Or Windows says at once that the stream is gone.
        let mut keeper = working(&at, 5_000);
        keeper.check(at(MORNING), 5_019);
        keeper.lost(at(MORNING));
        assert!(keeper.gives_up(at(MORNING)));

        // A stream that survived the night is left alone.
        let mut keeper = working(&at, 5_000);
        for step in 0..10 {
            keeper.check(at(MORNING + step * 200), 5_019 + step);
            assert!(!keeper.stalled(at(MORNING + step * 200)));
        }
        keeper.lost(at(MORNING + 2_000));
        assert!(!keeper.gives_up(at(MORNING + 2_000)));
    }

    #[test]
    fn a_keeper_that_rests_never_gives_up_or_tries() {
        const HOUR: u64 = 60 * 60 * 1_000;
        let at = clock();
        let mut keeper = working(&at, 5_000);
        keeper.let_rest();
        assert!(keeper.needs_opening("a")); // its stream is closed
        for ms in (5_200..HOUR).step_by(200) {
            keeper.check(at(ms), 5_001); // the old stream may have moved it once more
            assert!(!keeper.due(at(ms)), "{ms}");
            assert!(!keeper.gives_up(at(ms)), "{ms}");
            assert!(!keeper.stalled(at(ms)), "{ms}");
        }
        // Windows' news still counts, because the list of devices has to stay right.
        keeper.devices_changed(at(HOUR));
        assert_eq!(wait(&mut keeper, &at, HOUR), 300);
        assert!(!keeper.due(at(2 * HOUR)));
        // So does what came just before.
        let mut keeper = working(&at, 5_000);
        keeper.devices_changed(at(5_000));
        keeper.let_rest();
        assert_eq!(wait(&mut keeper, &at, 5_000), 300);
    }

    #[test]
    fn needed_again_it_starts_anew() {
        const LATER: u64 = 10 * 60 * 1_000;
        let at = clock();
        // It had failed so often that it was only tried every 2 seconds, and had given up.
        let mut keeper = working(&at, 5_000);
        let mut now = 5_000;
        for _ in 0..6 {
            keeper.failed(at(now));
            now += wait(&mut keeper, &at, now);
        }
        assert!(keeper.gives_up(at(now)));
        keeper.let_rest();
        keeper.check(at(LATER), 5_000);
        keeper.wake(at(LATER));
        let mut now = LATER;
        let waits = [(); 6].map(|()| {
            let ms = wait(&mut keeper, &at, now);
            now += ms;
            keeper.failed(at(now));
            ms
        });
        assert_eq!(waits, [0, 250, 500, 1_000, 2_000, 2_000]);

        // What waits for it is dropped 3 seconds after it was needed, and not before.
        let mut keeper = working(&at, 5_000);
        keeper.let_rest();
        keeper.wake(at(LATER));
        keeper.check(at(LATER + 200), 5_001);
        assert!(!keeper.too_late(at(LATER + 2_999)));
        assert!(!keeper.gives_up(at(LATER + 2_999)));
        assert!(keeper.gives_up(at(LATER + 3_000)));
        assert!(!keeper.gives_up(at(LATER + 3_200)));
        // The supervisor may only hear of it once a device that hung has answered.
        keeper.let_rest();
        keeper.wake(at(2 * LATER));
        keeper.check(at(2 * LATER + 5_000), 5_001);
        assert!(keeper.gives_up(at(2 * LATER + 5_000)));

        // A mic has as long for its first packet as before.
        let mut keeper = Keeper {
            to_begin: FIRST_PACKET,
            ..working(&at, 5_000)
        };
        keeper.let_rest();
        keeper.wake(at(LATER));
        keeper.opened(at(LATER), "m", 5_000);
        assert!(!keeper.stalled(at(LATER + 4_900)));
        assert!(keeper.stalled(at(LATER + 5_000)));
    }

    #[test]
    fn it_looks_at_the_counter_and_the_finished_sounds_several_times_a_second() {
        let at = clock();
        let keeper = working(&at, 5_000);
        assert!(keeper.pause(at(5_000)) < Duration::from_millis(250));
    }

    #[test]
    fn the_voice_only_flows_while_all_three_get_samples() {
        assert!(flowing(0, 0, 0));
        assert!(flowing(299, 299, 299));
        for still in [300, 5_000, u64::MAX] {
            assert!(!flowing(still, 10, 10));
            assert!(!flowing(10, still, 10));
            assert!(!flowing(10, 10, still));
        }
    }

    // The mic's callback and the voice thread.

    const STEREO: Format = Format {
        rate: 48_000,
        channels: 2,
        sample: SampleFormat::F32,
    };

    /// What a mic's callback puts into its rings, which have this much room.
    struct MicRig {
        callback: MicCallback,
        samples: Consumer<f32>,
        packets: Consumer<Packet>,
        shared: Arc<Shared>,
    }

    impl MicRig {
        fn new(format: Format, tone: bool, room: usize) -> MicRig {
            let (samples_in, samples) = RingBuffer::new(room);
            let (packets_in, packets) = RingBuffer::new(4);
            let shared = Arc::<Shared>::default();
            let rings = (samples_in, packets_in);
            let thread = thread::current();
            MicRig {
                callback: MicCallback::new(&format, tone, shared.clone(), rings, thread),
                samples,
                packets,
                shared,
            }
        }

        /// The next packet as the voice thread gets it.
        fn next(&mut self) -> Option<Vec<f32>> {
            let mut packet = vec![0.0; self.packets.pop().ok()?.frames];
            self.samples.pop_entire_slice(&mut packet).unwrap();
            Some(packet)
        }
    }

    #[test]
    fn a_mics_channels_become_one_whatever_their_format() {
        let mut rig = MicRig::new(STEREO, false, 100);
        rig.callback.hear(Samples::F32(&[0.5, -0.25, 1.0, 1.0]));
        assert_eq!(rig.next().unwrap(), [0.125, 1.0]);
        rig.callback
            .hear(Samples::I16(&[16_384, 0, -32_768, -32_768]));
        assert_eq!(rig.next().unwrap(), [0.25, -1.0]);
        rig.callback
            .hear(Samples::I32(&[1 << 30, 1 << 29, i32::MIN, i32::MIN]));
        assert_eq!(rig.next().unwrap(), [0.375, -1.0]);

        for channels in [1, 4] {
            let format = Format { channels, ..STEREO };
            let mut rig = MicRig::new(format, false, 100);
            rig.callback.hear(Samples::F32(&[1.0, 0.0, 0.0, 1.0]));
            let expected: &[f32] = if channels == 1 {
                &[1.0, 0.0, 0.0, 1.0]
            } else {
                &[0.5]
            };
            assert_eq!(rig.next().unwrap(), expected);
        }
    }

    #[test]
    fn packets_stay_apart_and_keep_their_own_time() {
        let mut rig = MicRig::new(STEREO, false, 100);
        let before = Instant::now();
        rig.callback.hear(Samples::F32(&[0.1; 20]));
        rig.callback.hear(Samples::F32(&[])); // says nothing about the sound
        thread::sleep(Duration::from_millis(5));
        rig.callback.hear(Samples::F32(&[0.2; 60]));
        assert_eq!(rig.shared.mic_ticks.load(Ordering::Relaxed), 3); // it's alive all the same
        let packets: Vec<Packet> = std::iter::from_fn(|| rig.packets.pop().ok()).collect();
        assert_eq!(
            packets.iter().map(|p| p.frames).collect::<Vec<_>>(),
            [10, 30]
        );
        assert!(before <= packets[0].at && packets[1].at <= Instant::now());
        assert!(packets[1].at - packets[0].at >= Duration::from_millis(5));
    }

    #[test]
    fn a_packet_that_has_no_room_is_left_out_whole() {
        let mut rig = MicRig::new(STEREO, false, 25);
        for level in [0.1, 0.2, 0.3] {
            rig.callback.hear(Samples::F32(&[level; 20])); // ten frames, and the third is too much
        }
        assert_eq!(rig.next().unwrap(), [0.1; 10]);
        assert_eq!(rig.next().unwrap(), [0.2; 10]);
        assert_eq!(rig.next(), None);
        assert_eq!(rig.samples.slots(), 0);
        // The other ring can be full too.
        for _ in 0..5 {
            rig.callback.hear(Samples::F32(&[0.4; 2]));
        }
        assert_eq!(std::iter::from_fn(|| rig.next()).count(), 4);
        assert_eq!(rig.samples.slots(), 0);
        rig.callback.hear(Samples::F32(&[0.5; 20]));
        assert_eq!(rig.next().unwrap(), [0.5; 10]);
    }

    #[test]
    fn the_tone_takes_the_place_of_the_mic_and_a_lost_packet_leaves_a_hole_in_it() {
        for rate in [48_000, 44_100] {
            let format = Format { rate, ..STEREO };
            let mut rig = MicRig::new(format, true, 1_000);
            let mut heard = Vec::new();
            for n in 0..100 {
                rig.callback.hear(Samples::F32(&[9.0; 2 * 441]));
                if n == 50 {
                    // Nobody takes this one out in time, and so the next two are lost.
                    rig.callback.hear(Samples::F32(&[9.0; 2 * 441]));
                    rig.callback.hear(Samples::F32(&[9.0; 2 * 441]));
                    rig.callback.hear(Samples::F32(&[9.0; 2 * 441]));
                    heard.extend(rig.next().unwrap());
                }
                heard.extend(rig.next().unwrap());
            }
            let expected = |n: usize| {
                let turns = (n as f64 * 1_009.0 / f64::from(rate)).fract();
                (0.25 * (turns * std::f64::consts::TAU).sin()) as f32
            };
            assert_eq!(heard.len(), 101 * 441);
            for (n, sample) in heard.iter().enumerate() {
                let n = if n < 52 * 441 { n } else { n + 2 * 441 };
                assert!((sample - expected(n)).abs() < 1e-6, "{n}");
            }
        }
    }

    #[test]
    fn the_voice_thread_ends_with_its_mic() {
        play_an_audio_thread();
        let shared = Arc::<Shared>::default();
        shared.cleanup.store(false, Ordering::Relaxed);
        let (running, ended) = mpsc::channel();
        let (mut callback, mut voice) =
            start_voice(&STEREO, false, shared.clone(), running).unwrap();
        let mut out = [0.0; 480];
        let mut heard = Vec::new();
        for n in 1..=50 {
            callback.hear(Samples::F32(&[0.5; 960]));
            while shared.voice_ticks.load(Ordering::Relaxed) < n {
                thread::yield_now();
            }
            voice.read(&mut out, Instant::now());
            heard.extend(out);
        }
        assert!((heard.last().unwrap() - 0.5).abs() < 0.001);
        let peak = shared.mic_peak.take();
        assert!((peak - 0.5).abs() < 0.01, "{peak}");
        assert_eq!(ended.try_recv(), Err(mpsc::TryRecvError::Empty));
        drop(callback);
        let end = ended.recv_timeout(Duration::from_secs(5));
        assert_eq!(end, Err(RecvTimeoutError::Disconnected));

        // Muting is up to the voice thread as well, and the level is what friends get.
        shared.muted.store(true, Ordering::Relaxed);
        let (running, _ended) = mpsc::channel();
        let (mut callback, _voice) = start_voice(&STEREO, false, shared.clone(), running).unwrap();
        for n in 51..=100 {
            callback.hear(Samples::F32(&[0.5; 960]));
            while shared.voice_ticks.load(Ordering::Relaxed) < n {
                thread::yield_now();
            }
        }
        assert_eq!(shared.mic_peak.take(), 0.0);
    }

    #[test]
    fn the_voice_is_cleaned_up_unless_that_is_switched_off() {
        play_an_audio_thread();
        // A level that never moves isn't a sound at all, and the clean-up takes it out.
        for (cleanup, expected) in [(false, 0.5), (true, 0.0)] {
            let shared = Arc::<Shared>::default();
            shared.cleanup.store(cleanup, Ordering::Relaxed);
            let (running, _ended) = mpsc::channel();
            let (mut callback, mut voice) =
                start_voice(&STEREO, false, shared.clone(), running).unwrap();
            let mut out = [0.0; 480];
            for n in 1..=100 {
                callback.hear(Samples::F32(&[0.5; 960]));
                while shared.voice_ticks.load(Ordering::Relaxed) < n {
                    thread::yield_now();
                }
                voice.read(&mut out, Instant::now());
            }
            let last = out[479];
            assert!(
                (last - expected).abs() < 0.05,
                "{last} instead of {expected}"
            );
        }
    }

    #[test]
    fn no_game_can_starve_the_voice() {
        let (samples_in, samples) = RingBuffer::new(1);
        let (packets_in, packets) = RingBuffer::new(1);
        let (chain, _voice) = voice_pair(48_000);
        let (running, _ended) = mpsc::channel();
        let voice = spawn_voice(chain, (samples, packets), Arc::default(), running).unwrap();
        let handle = HANDLE(voice.as_raw_handle());
        let started = Instant::now();
        while unsafe { GetThreadPriority(handle) } != THREAD_PRIORITY_TIME_CRITICAL.0 {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "it never got it"
            );
            thread::sleep(Duration::from_millis(1));
        }
        drop((samples_in, packets_in));
        voice.thread().unpark();
        voice.join().unwrap();
    }

    // The real devices, as far as that goes without opening any.

    #[test]
    fn a_mic_that_windows_blocks_is_told_from_one_that_fails() {
        // This is how cpal reports what Windows says.
        let error = |code| cpal::Error::from(windows::core::Error::from(code));
        assert_ne!(error(E_ACCESSDENIED).kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            mic_error(error(E_ACCESSDENIED)).kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(mic_error(error(E_FAIL)), error(E_FAIL));
        let busy = cpal::Error::from(ErrorKind::DeviceBusy);
        assert_eq!(mic_error(busy.clone()), busy);
    }

    #[test]
    fn a_format_reads_well_in_the_log() {
        assert_eq!(STEREO.to_string(), "48000 Hz, 2 channels, f32");
        let mono = Format {
            rate: 16_000,
            channels: 1,
            sample: SampleFormat::I16,
        };
        assert_eq!(mono.to_string(), "16000 Hz, 1 channel, i16");
    }
}
