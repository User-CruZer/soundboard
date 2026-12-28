//! Turning a press into sound: for the user from the headphones or speakers, and for the friends
//! through the cable, together with the voice. And keeping that up when devices come and go.
//!
//! - A press only puts commands into the rings of the audio callbacks, one for each output. That
//!   happens at the desk, and nobody holds the desk's lock while a file is read or a device is
//!   opened or closed.
//! - The supervisor thread opens and closes the devices, and frees the sounds that are over. It
//!   has a file of its own. What it has to keep open is up to the desk's `Needs`.
//! - The callbacks run on audio threads and take no lock. Each has a mixer, and hands it back
//!   when its stream is closed. So the next stream carries on with the same sounds.

use super::clips::{Clip, ClipError, Clips, Loaded, Loading};
use super::devices::{Choice, DeviceInfo, DeviceList};
use super::disk::Disk;
use super::needs::Needs;
use super::supervisor::{Host, News, Supervisor, Tools, Windows, flowing};
use super::{
    Frame, Limiter, MixCommand, Mixer, PlayBoard, Playing, PressAction, RATE, Shared, Source,
    VoiceReader, press_action,
};
use crate::library::{Pad, PadId};
use crate::sound::mute_sound;
use rtrb::{Consumer, Producer, PushError, RingBuffer};
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// The bytes that whole sounds may take in memory: 64 MB.
const MEMORY: usize = 64 * 1024 * 1024;
/// How many commands can wait for a callback, and how many finished sounds to be freed.
const COMMANDS: usize = 1_024;
const FINISHED: usize = 256;

/// A second press this soon is a key that bounces. It also takes about this long until the
/// board shows a sound that was just started.
pub(crate) const BOUNCE: Duration = Duration::from_millis(30);
/// Fades in ms.
const START_OVER_FADE: u16 = 10;
const STOP_FADE: u16 = 30;
const STOP_ALL_FADE: u16 = 150;

/// Sounds don't wait any longer than this for a stream to begin or to carry on with.
pub(super) const TOO_LATE: Duration = Duration::from_secs(3);
/// A cable that takes no sound for so long doesn't work. Until then the supervisor may still get
/// it going again.
const CABLE_IS_STUCK: Duration = Duration::from_secs(3);
/// How long `shutdown` waits for the threads.
const PATIENCE: Duration = Duration::from_millis(800);

/// A preview plays under this id instead of its pad's, so that nobody takes it for a press. Ids
/// are random, so no pad has this one.
const PREVIEW: PadId = PadId(u64::MAX);
/// The notes at Mute mic. No pad has this id either.
const MUTE_SOUND: PadId = PadId(u64::MAX - 1);

/// Nothing on the cable gets louder than this: -1 dBFS.
const CEILING: f32 = 0.891_250_9;
/// The voice's last fade, which is as long as `STOP_FADE`, in frames.
const LAST_VOICE: u32 = STOP_FADE as u32 * (RATE / 1_000);
/// So many frames of voice are read at once: 100 ms. No device asks for more.
const VOICE_PIECE: usize = RATE as usize / 10;

/// A device that is in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InUse {
    /// Windows' id for it.
    pub id: String,
    pub name: String,
    /// It stands in for the one that the user picked, which isn't there.
    pub fallback: bool,
    pub is_windows_default: bool,
    pub is_speakers: bool,
}

impl InUse {
    pub(super) fn new(
        choice: Choice,
        windows: Option<&str>,
        devices: &[DeviceInfo],
    ) -> Option<InUse> {
        let device = devices.iter().find(|device| device.id == choice.id)?;
        Some(InUse {
            is_windows_default: windows == Some(&choice.id),
            id: choice.id,
            name: device.name.clone(),
            fallback: choice.fallback,
            is_speakers: device.is_speakers,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioStatus {
    /// `None` while no output works.
    pub headphones: Option<InUse>,
    pub mic: Option<InUse>,
    /// Both ends of the cable are there.
    pub cable: bool,
    /// They are, and somebody needs it, but for 3 seconds the cable has taken no sound at all.
    pub cable_stuck: bool,
    pub mic_blocked: bool,
    pub voice_flowing: bool,
}

pub struct EngineOptions {
    pub sounds_dir: PathBuf,
    /// Windows' ids of the devices that the user picked. `None` follows Windows.
    pub mic: Option<String>,
    pub headphones: Option<String>,
    /// The last mic that Windows itself used in an earlier run.
    pub last_real_mic: Option<String>,
    /// For the long test: a tone takes the place of what the mic hears.
    pub tone_instead_of_mic: bool,
    /// Also for that one. They stay closed, so that nobody has to listen to an hour of tone.
    pub no_headphones: bool,
    /// It starts with its window. Without one nothing opens until somebody needs it.
    pub window: bool,
}

/// Plays the pads, and passes the voice on. Clones share one engine, and it shuts down with the
/// last of them.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    /// `None` after `shutdown`, and then every call does nothing.
    desk: Arc<Mutex<Option<Desk>>>,
    shared: Arc<Shared>,
    news: mpsc::Sender<News>,
    /// Each thread holds the other end until it is done.
    ended: Mutex<mpsc::Receiver<()>>,
}

/// A panic ends the whole app, so it doesn't matter if one happened under a lock.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Does something at the desk. It has to be quick, because a hotkey may be waiting.
pub(super) fn at_desk<T: Default>(
    desk: &Mutex<Option<Desk>>,
    work: impl FnOnce(&mut Desk) -> T,
) -> T {
    lock(desk).as_mut().map(work).unwrap_or_default()
}

impl Engine {
    /// Returns at once. The devices that somebody needs open in the background, and presses count
    /// from then on.
    pub fn start(options: EngineOptions) -> Engine {
        Self::start_with(options, Windows)
    }

    fn start_with(options: EngineOptions, host: impl Host) -> Engine {
        let (running, ended) = mpsc::channel();
        let (news, received) = mpsc::channel();
        let shared = Arc::<Shared>::default();
        let started = Instant::now();
        let (headphones, for_you) = Output::new(started);
        let (cable, for_friends) = Output::new(started);
        let disk = Disk::start(running.clone());
        let mut desk = Desk::new(options.sounds_dir, disk, headphones, cable);
        desk.wanted = Wanted {
            mic: options.mic,
            headphones: options.headphones,
        };
        desk.devices.last_real_mic = options.last_real_mic;
        desk.needs = Needs::new(options.window);
        desk.needs.settle(started);
        let inner = Inner {
            desk: Arc::new(Mutex::new(Some(desk))),
            shared,
            news,
            ended: Mutex::new(ended),
        };
        let (desk, shared, news) = (inner.desk.clone(), inner.shared.clone(), inner.news.clone());
        let for_you = (!options.no_headphones).then_some(for_you);
        let tone = options.tone_instead_of_mic;
        thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let tools = Tools::new(host, desk, shared, news);
                let _running = running.clone();
                let supervisor = Supervisor::new(tools, for_you, for_friends, running, tone);
                supervisor.run(&received);
            })
            .expect("can't start the audio thread");
        Engine {
            inner: Arc::new(inner),
        }
    }

    fn at_desk<T: Default>(&self, work: impl FnOnce(&mut Desk) -> T) -> T {
        at_desk(&self.inner.desk, work)
    }

    /// Does something at the desk after which a device may be needed that nobody needed before.
    /// The supervisor hears of that at once, and of nothing else.
    fn at_desk_and_wake(&self, work: impl FnOnce(&mut Desk, Instant)) {
        let wakes = self.at_desk(|desk| {
            let now = Instant::now();
            work(desk, now);
            desk.needs.settle(now)
        });
        if wakes {
            let _ = self.inner.news.send(News::Needed);
        }
    }

    /// The window shows, or it's minimized or gone. This may come with every frame.
    pub fn window_shows(&self, shows: bool) {
        self.at_desk_and_wake(|desk, _| desk.needs.window = shows);
    }

    /// Whether anyone may be listening to the cable, after every look.
    pub fn someone_listens(&self, listens: bool) {
        self.at_desk_and_wake(|desk, now| desk.needs.someone_listens(listens, now));
    }

    /// Adds a pad, or changes it in any way. A changed volume is heard at once, all else from
    /// the next press on. If this fails, the pad can't be pressed. It may have to read the
    /// pad's file, but nobody else waits for that.
    pub fn put_pad(&self, pad: &Pad) -> Result<(), ClipError> {
        let Some(loading) = self.at_desk(|desk| desk.begin_put(pad)) else {
            return Ok(());
        };
        let loaded = loading.read();
        let result = self.at_desk(|desk| Some(desk.finish_put(loaded)));
        result.unwrap_or(Ok(()))
    }

    /// Stops the pad's sound and forgets the pad.
    pub fn remove_pad(&self, id: PadId) {
        self.at_desk(|desk| desk.remove(id));
    }

    pub fn press(&self, id: PadId) {
        self.at_desk_and_wake(|desk, now| desk.press(id, now));
    }

    /// Plays the pad from the start, only in the headphones.
    pub fn preview(&self, id: PadId) {
        self.at_desk_and_wake(|desk, now| desk.preview(id, now));
    }

    /// Stops the pad's preview, with the usual fade. A press of the pad plays on.
    pub fn stop_preview(&self, id: PadId) {
        self.at_desk(|desk| desk.stop_preview(id));
    }

    /// The pad whose preview is playing right now.
    pub fn previewing(&self) -> Option<PadId> {
        self.at_desk(|desk| desk.previewing(Instant::now()))
    }

    pub fn stop_all(&self) {
        self.at_desk(Desk::stop_all);
    }

    /// Tells the user by ear that the mic is muted now, or on again. Only the headphones play it.
    pub fn mute_sound(&self, muted: bool) {
        self.at_desk_and_wake(|desk, now| desk.mute_sound(muted, now));
    }

    /// The pads that you or your friends hear right now, previews too.
    pub fn playing(&self) -> Vec<Playing> {
        self.at_desk(|desk| desk.playing(Instant::now()))
    }

    pub fn shared(&self) -> &Shared {
        &self.inner.shared
    }

    /// What is in memory of the sounds, the notes at Mute mic too. Read it away from the desk,
    /// where a hotkey may be waiting.
    pub(crate) fn sounds(&self) -> Vec<Arc<[i16]>> {
        self.at_desk(|desk| {
            let all = desk.clips.samples().chain(&desk.mute_sounds);
            all.cloned().collect()
        })
    }

    pub fn status(&self) -> AudioStatus {
        self.status_at(Instant::now())
    }

    fn status_at(&self, now: Instant) -> AudioStatus {
        let shared = &self.inner.shared;
        let last_times = [&shared.mic_heard, &shared.voice_made, &shared.cable_fed];
        let [mic, voice, cable] = last_times.map(|time| time.ms_ago(now));
        let played = Duration::from_millis(shared.cable_played.ms_ago(now));
        self.at_desk(|desk| AudioStatus {
            voice_flowing: flowing(mic, voice, cable),
            cable_stuck: desk.cable_there_for(now).min(played) >= CABLE_IS_STUCK,
            ..desk.status(now)
        })
    }

    /// How long the mic has been needed and nothing has come from any, not even silence.
    pub fn without_mic(&self) -> Duration {
        self.without_mic_at(Instant::now())
    }

    fn without_mic_at(&self, now: Instant) -> Duration {
        let heard = self.inner.shared.mic_heard.ms_ago(now);
        let needed = self.at_desk(|desk| desk.needs.mic_since);
        let needed = needed.map_or(Duration::ZERO, |since| now.duration_since(since));
        needed.min(Duration::from_millis(heard))
    }

    /// The devices that Windows had when the supervisor last looked. This never asks Windows.
    pub fn devices(&self) -> DeviceList {
        self.at_desk(|desk| desk.devices.clone())
    }

    /// Uses other devices from now on. `None` follows Windows.
    pub fn set_devices(&self, mic: Option<String>, headphones: Option<String>) {
        self.at_desk(|desk| desk.wanted = Wanted { mic, headphones });
        let _ = self.inner.news.send(News::Picked);
    }

    /// Fades out, closes the devices and ends the threads. It takes less than a second, even
    /// if a device hangs. After this, every other call does nothing.
    pub fn shutdown(&self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn shutdown(&self) {
        // Whoever comes second waits here. Otherwise it might end the process before the first
        // one has closed the devices.
        let ended = lock(&self.ended);
        let Some(mut desk) = lock(&self.desk).take() else {
            return;
        };
        desk.fade_out(STOP_FADE);
        self.shared.closing.store(true, Ordering::Relaxed); // the voice fades out too
        drop(desk); // and with it the way to the disk thread, which ends that
        let _ = self.news.send(News::Shutdown);
        // If a device hangs, the supervisor ends by itself as soon as that is over.
        let _ = ended.recv_timeout(PATIENCE);
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The devices that the user picked. `None` follows Windows.
#[derive(Default)]
pub(super) struct Wanted {
    pub(super) mic: Option<String>,
    pub(super) headphones: Option<String>,
}

/// What a press needs, all in one place.
pub(super) struct Desk {
    clips: Clips,
    disk: Disk,
    pub(super) headphones: Output,
    /// For the friends.
    pub(super) cable: Output,
    /// When each pad was last pressed.
    pressed: HashMap<PadId, Instant>,
    /// The pad that was last previewed, and since when. `None` once that has been stopped.
    preview: Option<(PadId, Instant)>,
    /// The notes at Mute mic: those for muted, and those for back on.
    mute_sounds: [Arc<[i16]>; 2],
    pub(super) wanted: Wanted,
    pub(super) status: AudioStatus,
    /// What Windows had when the supervisor last looked.
    devices: DeviceList,
    /// Since when it has had a cable.
    cable_since: Option<Instant>,
    pub(super) needs: Needs,
}

impl Desk {
    fn new(sounds: PathBuf, disk: Disk, headphones: Output, cable: Output) -> Desk {
        Desk {
            clips: Clips::new(sounds, MEMORY),
            disk,
            headphones,
            cable,
            pressed: HashMap::new(),
            preview: None,
            mute_sounds: [true, false].map(|muted| {
                let samples = mute_sound(muted).into_iter();
                samples.map(|x| (x * 32_768.0).round() as i16).collect()
            }),
            wanted: Wanted::default(),
            status: AudioStatus::default(),
            devices: DeviceList::default(),
            cable_since: None,
            needs: Needs::new(true),
        }
    }

    /// Takes in what Windows has now, and gives it back with the last real mic filled in.
    pub(super) fn found(&mut self, mut devices: DeviceList, now: Instant) -> DeviceList {
        // The cable is never among the mics.
        let is_real = |id: &String| devices.mics.iter().any(|mic| mic.id == *id);
        let windows = devices.windows_mic.clone().filter(is_real);
        devices.last_real_mic = windows.or_else(|| self.devices.last_real_mic.take());
        let has_cable = devices.cable.is_some();
        self.cable_since = has_cable.then(|| self.cable_since.unwrap_or(now));
        self.status.cable = has_cable;
        self.devices = devices.clone();
        devices
    }

    /// How long there has been a cable that somebody needs.
    fn cable_there_for(&self, now: Instant) -> Duration {
        let both = self.cable_since.zip(self.needs.outputs_since);
        both.map_or(Duration::ZERO, |(there, needed)| {
            now.duration_since(there.max(needed))
        })
    }

    /// Finds out who needs the devices now. Whatever plays keeps the outputs open.
    pub(super) fn settle(&mut self, now: Instant) {
        if !self.playing(now).is_empty() {
            self.needs.played = Some(now);
        }
        self.needs.settle(now);
    }

    fn press(&mut self, id: PadId, now: Instant) {
        let Some(clip) = self.clips.get(id) else {
            return;
        };
        // While its sound still waits, the user can't know whether the last press has counted.
        if let Some(last) = self.pressed.get(&id)
            && (now.duration_since(*last) < BOUNCE || self.waits(*last))
        {
            return;
        }
        // Decided once, so that both outputs do the same.
        let mut action = press_action(&clip.pad, self.is_playing(id, now));
        self.pressed.insert(id, now);
        self.needs.played = Some(now);
        if self.previewing(now) == Some(id) {
            // The user has listened to it, and now everyone is to hear it.
            self.preview = None;
            self.headphones.stop(PREVIEW, START_OVER_FADE);
            if action == PressAction::Stop {
                action = PressAction::StartOver;
            }
        }
        for output in [&mut self.headphones, &mut self.cable] {
            match action {
                PressAction::Start => output.start(id, clip, &self.disk),
                PressAction::StartOver => output.start_over(id, clip, &self.disk),
                PressAction::Stop => output.stop(id, STOP_FADE),
            }
        }
    }

    /// Whether what was started then waits for an output that was resting. Once a stream has
    /// taken it, its board shows it.
    fn waits(&self, started: Instant) -> bool {
        let outputs = [&self.headphones, &self.cable];
        let works = |output: &&Output| output.away_since.is_none() && !output.rests();
        !outputs.iter().any(works) && outputs.iter().any(|output| output.waits(started))
    }

    /// The outputs whose sounds count as playing. Sounds that wait for a device to come back
    /// only count while no output works.
    fn counting(&self) -> impl Iterator<Item = &Output> {
        let outputs = [&self.headphones, &self.cable];
        let none_works = outputs.iter().all(|output| output.away_since.is_some());
        let counts = move |output: &&Output| none_works || output.away_since.is_none();
        outputs.into_iter().filter(counts)
    }

    /// Whether anyone hears this pad, a preview aside.
    fn is_playing(&self, id: PadId, now: Instant) -> bool {
        self.counting().any(|output| output.is_playing(id, now))
    }

    fn preview(&mut self, id: PadId, now: Instant) {
        if let Some(clip) = self.clips.get(id)
            && self.headphones.takes_sounds()
        {
            self.headphones.start_over(PREVIEW, clip, &self.disk);
            self.preview = Some((id, now));
            self.needs.played = Some(now);
        }
    }

    fn stop_preview(&mut self, id: PadId) {
        if self.preview.take_if(|(pad, _)| *pad == id).is_some() {
            self.headphones.stop(PREVIEW, STOP_FADE);
        }
    }

    fn previewing(&self, now: Instant) -> Option<PadId> {
        let (pad, started) = self.preview?;
        // The board may not show it yet.
        let is_new = now.duration_since(started) < BOUNCE || self.headphones.waits(started);
        (is_new || self.headphones.is_playing(PREVIEW, now)).then_some(pad)
    }

    fn mute_sound(&mut self, muted: bool, now: Instant) {
        // Also without a stream, or the earlier notes would come back with the next one and say
        // the opposite.
        self.headphones.stop(MUTE_SOUND, START_OVER_FADE);
        if self.headphones.takes_sounds() {
            let notes = self.mute_sounds[usize::from(!muted)].clone();
            self.headphones.play_once(MUTE_SOUND, notes);
            self.needs.played = Some(now);
        }
    }

    fn stop_all(&mut self) {
        // What waits is taken back, so the next press of its pad is the first one again.
        let mut pressed = std::mem::take(&mut self.pressed);
        pressed.retain(|_, pressed| !self.waits(*pressed));
        self.pressed = pressed;
        self.fade_out(STOP_ALL_FADE);
    }

    /// Everything that plays, previews too.
    fn fade_out(&mut self, fade_ms: u16) {
        self.preview = None;
        self.headphones.stop_all(fade_ms);
        self.cable.stop_all(fade_ms);
    }

    /// The pads that anyone hears, each once and as far as the headphones have it. This has to
    /// go by the same outputs as `is_playing`, or a press would stop what the user believes to
    /// be off.
    fn playing(&self, now: Instant) -> Vec<Playing> {
        let mut found: Vec<Playing> = Vec::new();
        for output in self.counting() {
            let mut playing = output.playing(now);
            // No pad stands for it.
            playing.retain(|playing| playing.pad != MUTE_SOUND);
            if let Some(place) = playing.iter().position(|playing| playing.pad == PREVIEW) {
                // Its pad shows it, unless a press of that plays there as well.
                let preview = playing.remove(place);
                playing.extend(self.preview.map(|(pad, _)| Playing { pad, ..preview }));
            }
            for playing in playing {
                if found.iter().all(|other| other.pad != playing.pad) {
                    found.push(playing);
                }
            }
        }
        found
    }

    /// If the pad's file has to be read, this returns what `finish_put` needs after that.
    fn begin_put(&mut self, pad: &Pad) -> Option<Loading> {
        self.change(pad.id, |clips| clips.begin(pad))
    }

    fn finish_put(&mut self, loaded: Loaded) -> Result<(), ClipError> {
        self.change(loaded.pad.id, |clips| clips.finish(loaded))
    }

    fn remove(&mut self, id: PadId) {
        self.change(id, |clips| clips.remove(id));
        self.pressed.remove(&id);
    }

    /// Changes this pad's clip, and tells the sounds of it that are playing.
    fn change<T>(&mut self, id: PadId, change: impl FnOnce(&mut Clips) -> T) -> T {
        let before = self.clips.get(id).map(Clip::gain);
        let result = change(&mut self.clips);
        let after = self.clips.get(id).map(Clip::gain);
        match (before, after) {
            (Some(before), Some(after)) if before != after => {
                self.headphones.set_gain(id, after);
                self.cable.set_gain(id, after);
                if self.preview.is_some_and(|(pad, _)| pad == id) {
                    self.headphones.set_gain(PREVIEW, after);
                }
            }
            (Some(_), None) => {
                self.headphones.stop(id, STOP_FADE);
                self.cable.stop(id, STOP_FADE);
                self.stop_preview(id);
            }
            _ => {}
        }
        result
    }

    fn status(&self, now: Instant) -> AudioStatus {
        let mut status = self.status.clone();
        if self.headphones.has_given_up(now) {
            status.headphones = None;
        }
        status
    }
}

/// The mixer of an output, and where that puts finished sounds.
pub(super) type MixerEnd = (Mixer, Consumer<Source>);

/// The desk's end of an output.
pub(super) struct Output {
    commands: Producer<MixCommand>,
    board: Arc<PlayBoard>,
    /// Since when no stream has been running. The mixer keeps its sounds for the next one, but
    /// not for long.
    pub(super) away_since: Option<Instant>,
    /// Since when it has been closed on purpose. It stays here until the stream after that has
    /// begun and closes again, so `rests()` is what counts.
    pub(super) rests: Option<Instant>,
}

impl Output {
    /// Also returns the other end, which no stream has yet.
    pub(super) fn new(away_since: Instant) -> (Output, MixerEnd) {
        let (commands, command_end) = RingBuffer::new(COMMANDS);
        let (finished_end, finished) = RingBuffer::new(FINISHED);
        let board = Arc::<PlayBoard>::default();
        let mixer = Mixer::new(command_end, finished_end, board.clone());
        let output = Output {
            commands,
            board,
            away_since: Some(away_since),
            rests: None,
        };
        (output, (mixer, finished))
    }

    /// Nobody needs it any more, and its stream closes next.
    pub(super) fn rest(&mut self, now: Instant) {
        self.away_since = Some(now);
        self.rests = Some(now);
    }

    /// Its stream closes next, if there is one. This is when one last worked for sure.
    pub(super) fn closes(&mut self, alive_at: Instant) {
        self.rests = self.resting_since();
        self.away_since = Some(alive_at);
    }

    /// A stream is open and starts next. If it's `too_late`, old sounds don't come back.
    pub(super) fn opens(&mut self, too_late: bool) {
        if too_late {
            self.gives_up();
            self.stop_all(0);
        }
        self.board.set_live(false);
        self.away_since = None;
    }

    /// It has been without a stream for too long, and so it's broken.
    pub(super) fn gives_up(&mut self) {
        self.rests = None;
    }

    /// Whether it was closed on purpose, and no stream has begun since then. What is started now
    /// waits for the next one. Without a stream for any other reason it's broken, and then
    /// nothing starts.
    pub(super) fn rests(&self) -> bool {
        self.resting_since().is_some()
    }

    fn resting_since(&self) -> Option<Instant> {
        let has_begun = self.away_since.is_none() && self.board.is_live();
        self.rests.filter(|_| !has_begun)
    }

    fn waits(&self, started: Instant) -> bool {
        self.resting_since().is_some_and(|since| since <= started)
    }

    fn takes_sounds(&self) -> bool {
        self.away_since.is_none() || self.rests()
    }

    fn send(&mut self, command: MixCommand) {
        // There's only no room after a thousand of these without a stream. A broken output plays
        // nothing of this anyway, and one that rests gets only a few until a press wakes it.
        let _ = self.commands.push(command);
    }

    /// Whether its sounds have waited too long for a stream.
    fn has_given_up(&self, now: Instant) -> bool {
        self.away_since
            .is_some_and(|since| now.duration_since(since) >= TOO_LATE)
    }

    fn playing(&self, now: Instant) -> Vec<Playing> {
        if self.has_given_up(now) {
            return Vec::new();
        }
        self.board.snapshot()
    }

    fn is_playing(&self, pad: PadId, now: Instant) -> bool {
        !self.has_given_up(now) && self.board.is_playing(pad)
    }

    /// Plays the clip under this id, its pad's or `PREVIEW`. If the output is broken this does
    /// nothing, or an old press would be heard later.
    fn start(&mut self, id: PadId, clip: &Clip, disk: &Disk) {
        if !self.takes_sounds() {
            return;
        }
        self.send(MixCommand::Start {
            pad: id,
            source: clip.source(disk),
            gain: clip.gain(),
            looped: clip.pad.looped,
            soft_start: clip.pad.start > 0,
        });
    }

    fn start_over(&mut self, id: PadId, clip: &Clip, disk: &Disk) {
        if self.takes_sounds() {
            self.stop(id, START_OVER_FADE);
            self.start(id, clip, disk);
        }
    }

    /// Plays these mono samples once and as they are. Only for an output that takes sounds.
    fn play_once(&mut self, id: PadId, samples: Arc<[i16]>) {
        let end = samples.len() as u32;
        self.send(MixCommand::Start {
            pad: id,
            source: Source::Memory {
                samples,
                stereo: false,
                start: 0,
                end,
            },
            gain: 1.0,
            looped: false,
            soft_start: false,
        });
    }

    /// Without a stream it counts all the same, or the sound would come back with the next one.
    fn stop(&mut self, pad: PadId, fade_ms: u16) {
        let fade_ms = self.fade(Some(pad), fade_ms);
        self.send(MixCommand::Stop { pad, fade_ms });
    }

    pub(super) fn stop_all(&mut self, fade_ms: u16) {
        let fade_ms = self.fade(None, fade_ms);
        self.send(MixCommand::StopAll { fade_ms });
    }

    /// Without a stream nobody hears a fade, and no callback takes the sounds off the board.
    fn fade(&self, pad: Option<PadId>, fade_ms: u16) -> u16 {
        if self.away_since.is_none() {
            return fade_ms;
        }
        self.board.clear_pad(pad);
        0
    }

    fn set_gain(&mut self, pad: PadId, gain: f32) {
        self.send(MixCommand::SetGain { pad, gain });
    }
}

/// Holds something for a callback, and sends it back when the callback is dropped.
pub(super) struct HandBack<T> {
    held: Option<T>,
    back: mpsc::Sender<T>,
}

impl<T> HandBack<T> {
    pub(super) fn new(held: T, back: mpsc::Sender<T>) -> HandBack<T> {
        let held = Some(held);
        HandBack { held, back }
    }
}

impl<T> Deref for HandBack<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.held.as_ref().expect("it is only taken out on drop")
    }
}

impl<T> DerefMut for HandBack<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.held.as_mut().expect("it is only taken out on drop")
    }
}

impl<T> Drop for HandBack<T> {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            let _ = self.back.send(held);
        }
    }
}

/// What the headphones' audio callback does.
pub struct HeadphonesCallback {
    mixer: HandBack<Mixer>,
    shared: Arc<Shared>,
}

impl HeadphonesCallback {
    /// When it is dropped, it sends the mixer through `back`.
    pub fn new(mixer: Mixer, back: mpsc::Sender<Mixer>, shared: Arc<Shared>) -> Self {
        let mixer = HandBack::new(mixer, back);
        HeadphonesCallback { mixer, shared }
    }

    /// Fills `out` with the next samples, left and right in turn. It never allocates, locks or
    /// waits.
    pub fn fill(&mut self, out: &mut [f32]) {
        let frames = out.as_chunks_mut().0;
        self.mixer.render(frames, self.shared.soundboard.get());
        self.shared.soundboard_peak.raise(loudest(frames));
        self.shared.headphones_ticks.fetch_add(1, Ordering::Relaxed);
    }
}

fn loudest(frames: &[Frame]) -> f32 {
    let levels = frames.iter().flatten().map(|sample| sample.abs());
    levels.fold(0.0, f32::max)
}

/// Connects the voice of one mic after the other to the cable's callback, which gets the socket.
pub fn voice_socket() -> (VoicePlug, VoiceSocket) {
    let (next_in, next) = RingBuffer::new(1);
    let (old_in, old) = RingBuffer::new(1);
    let plug = VoicePlug {
        waiting: None,
        next: next_in,
        old,
    };
    let socket = VoiceSocket {
        reader: None,
        silent: true,
        next,
        old: old_in,
    };
    (plug, socket)
}

/// The end of whoever opens the mics.
pub struct VoicePlug {
    /// Waits for room. If yet another one comes meanwhile, that takes its place.
    waiting: Option<VoiceReader>,
    next: Producer<VoiceReader>,
    old: Consumer<VoiceReader>,
}

impl VoicePlug {
    /// From now on friends hear this voice, once the one before is silent.
    pub fn plug_in(&mut self, voice: VoiceReader) {
        self.waiting = Some(voice);
        self.tidy();
    }

    /// Passes a voice on that had to wait, and frees the old ones. This has to be done every now
    /// and then.
    pub fn tidy(&mut self) {
        while self.old.pop().is_ok() {}
        if let Some(voice) = self.waiting.take()
            && let Err(PushError::Full(voice)) = self.next.push(voice)
        {
            self.waiting = Some(voice);
        }
    }
}

/// The end of the cable's callback. Only dropping it can free memory.
pub struct VoiceSocket {
    reader: Option<VoiceReader>,
    /// The last read brought nothing but silence.
    silent: bool,
    next: Consumer<VoiceReader>,
    /// Readers go back through this, to be freed elsewhere.
    old: Producer<VoiceReader>,
}

impl VoiceSocket {
    /// Goes over to the voice of the next mic if there is one. A voice whose mic is gone fades to
    /// silence by itself, and every voice begins softly. So it doesn't click in between.
    fn go_on(&mut self) {
        let has_room = self.reader.is_none() || !self.old.is_full();
        if self.silent
            && has_room
            && let Ok(next) = self.next.pop()
            && let Some(old) = self.reader.replace(next)
        {
            let _ = self.old.push(old); // there is room
        }
    }

    /// Frames of voice that are ready.
    fn waiting(&self) -> usize {
        self.reader.as_ref().map_or(0, VoiceReader::waiting)
    }

    fn read(&mut self, out: &mut [f32], now: Instant) {
        match &mut self.reader {
            Some(reader) => reader.read(out, now),
            None => out.fill(0.0),
        }
        self.silent = out.iter().all(|sample| *sample == 0.0);
    }
}

/// What the cable's audio callback does: it adds up what the friends hear.
pub struct CableCallback {
    mixer: HandBack<Mixer>,
    voice: HandBack<VoiceSocket>,
    /// For the voice, which is in mono.
    piece: Box<[f32]>,
    /// For the sum. The mixer has one of its own, which only knows the sounds.
    limiter: Limiter,
    /// The frames that are left of the voice's last fade.
    last: u32,
    shared: Arc<Shared>,
}

impl CableCallback {
    /// When it is dropped, it sends the mixer and the socket back.
    pub fn new(
        mixer: Mixer,
        mixer_back: mpsc::Sender<Mixer>,
        voice: VoiceSocket,
        voice_back: mpsc::Sender<VoiceSocket>,
        shared: Arc<Shared>,
    ) -> Self {
        CableCallback {
            mixer: HandBack::new(mixer, mixer_back),
            voice: HandBack::new(voice, voice_back),
            piece: [0.0; VOICE_PIECE].into(),
            limiter: Limiter::new(CEILING),
            last: LAST_VOICE,
            shared,
        }
    }

    /// Fills `out` with the next samples, left and right in turn. It never allocates, locks or
    /// waits.
    pub fn fill(&mut self, out: &mut [f32]) {
        self.fill_at(out, Instant::now());
    }

    fn fill_at(&mut self, out: &mut [f32], now: Instant) {
        let shared = &self.shared;
        let frames: &mut [Frame] = out.as_chunks_mut().0;
        let gain = shared.soundboard.get() * shared.friends.get();
        self.mixer.render(frames, gain);
        if !shared.headphones_open.load(Ordering::Relaxed) {
            shared.soundboard_peak.raise(loudest(frames));
        }

        self.voice.go_on();
        let waiting = self.voice.waiting();
        shared.voice_buffer.store(waiting as u32, Ordering::Relaxed);
        if waiting > 0 {
            shared.cable_fed.set(now);
        }
        let closing = shared.closing.load(Ordering::Relaxed);
        for frames in frames.chunks_mut(VOICE_PIECE) {
            let piece = &mut self.piece[..frames.len()];
            self.voice.read(piece, now);
            for (frame, voice) in frames.iter_mut().zip(piece) {
                if closing {
                    self.last = self.last.saturating_sub(1);
                    *voice *= self.last as f32 / LAST_VOICE as f32;
                }
                *frame = frame.map(|sample| sample + *voice);
            }
        }
        self.limiter.process(frames);
        shared.cable_played.set(now);
        shared.cable_ticks.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::audio::devices::{Cable, DeviceInfo, DeviceList};
    use crate::audio::supervisor::{FIRST_DELAY, Format, ROUND, SECOND, Samples};
    use crate::audio::testing::{noise, pad_with_wav, play_an_audio_thread};
    use crate::audio::{Frame, RATE, Source, VoiceChain, VoiceParams, voice_pair};
    use crate::library::PressAgain;
    use cpal::{ErrorKind, SampleFormat};
    use std::fmt::Display;
    use std::fs;
    use std::sync::MutexGuard;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
    use tempfile::{TempDir, tempdir};

    // The callback.

    fn mixer_with_a_loop() -> Mixer {
        let (mut commands, command_end) = RingBuffer::new(1);
        let (used_end, _) = RingBuffer::new(1);
        let start = MixCommand::Start {
            pad: PadId(1),
            source: Source::Memory {
                samples: vec![8_000; 1_000].into(),
                stereo: false,
                start: 0,
                end: 1_000,
            },
            gain: 1.0,
            looped: true,
            soft_start: false,
        };
        assert!(commands.push(start).is_ok());
        Mixer::new(command_end, used_end, Arc::default())
    }

    fn render(mixer: &mut Mixer, frames: usize) -> Vec<Frame> {
        let mut out = vec![[0.0; 2]; frames];
        mixer.render(&mut out, 1.0);
        out
    }

    #[test]
    fn playing_sounds_survive_a_device_change() {
        let (back, inbox) = mpsc::channel();
        drop(HandBack::new(mixer_with_a_loop(), back)); // cpal drops the callback the same way
        assert!(
            render(&mut inbox.try_recv().unwrap(), 480)
                .iter()
                .any(|f| f[0] != 0.0)
        );
    }

    #[test]
    fn the_callback_counts_and_measures_what_it_plays() {
        let shared = Arc::<Shared>::default();
        let (back, inbox) = mpsc::channel();
        let mut callback = HeadphonesCallback::new(mixer_with_a_loop(), back, shared.clone());
        let mut out = [9.0; 960];
        callback.fill(&mut out);
        let level = 8_000.0 / 32_768.0;
        assert_eq!(out[958..], [level; 2]);
        assert_eq!(shared.soundboard_peak.take(), level);
        assert_eq!(shared.headphones_ticks.load(Relaxed), 1);

        shared.soundboard.set(0.5);
        callback.fill(&mut out);
        callback.fill(&mut out);
        assert_eq!(out[958..], [level / 2.0; 2]);
        assert_eq!(shared.headphones_ticks.load(Relaxed), 3);
        drop(callback);
        assert!(inbox.try_recv().is_ok());
    }

    /// Whether there's no click in it: these samples move by less than this from one to the next.
    fn is_smooth(frames: &[Frame], most: f32) -> bool {
        let steps = frames
            .windows(2)
            .map(|pair| (pair[1][0] - pair[0][0]).abs());
        steps.fold(0.0, f32::max) < most
    }

    /// The cable's callback, at made-up times: every step is 10 ms.
    struct CableRig {
        callback: CableCallback,
        shared: Arc<Shared>,
        plug: VoicePlug,
        mixers: mpsc::Receiver<Mixer>,
        sockets: mpsc::Receiver<VoiceSocket>,
        now: Instant,
    }

    impl CableRig {
        fn new(mixer: Mixer) -> CableRig {
            let (plug, socket) = voice_socket();
            let shared = Arc::<Shared>::default();
            let (mixer_back, mixers) = mpsc::channel();
            let (socket_back, sockets) = mpsc::channel();
            CableRig {
                callback: CableCallback::new(
                    mixer,
                    mixer_back,
                    socket,
                    socket_back,
                    shared.clone(),
                ),
                shared,
                plug,
                mixers,
                sockets,
                now: Instant::now(),
            }
        }

        fn silent() -> CableRig {
            CableRig::new(Output::new(Instant::now()).1.0)
        }

        fn plug_in_a_mic(&mut self) -> VoiceChain {
            let (chain, voice) = voice_pair(RATE);
            self.plug.plug_in(voice);
            chain
        }

        /// The mics hear a steady sound for so many steps, each its own, and the cable plays.
        fn run(&mut self, steps: usize, mics: &mut [(&mut VoiceChain, f32)]) -> Vec<Frame> {
            let params = VoiceParams {
                gain: 1.0,
                muted: false,
                cleanup: false,
            };
            let mut heard = Vec::new();
            for _ in 0..steps {
                self.now += Duration::from_millis(10);
                for (chain, level) in mics.iter_mut() {
                    chain.push(&[*level; 480], params, self.now);
                }
                let mut out = [[9.0; 2]; 480];
                self.callback.fill_at(out.as_flattened_mut(), self.now);
                heard.extend(out);
            }
            heard
        }
    }

    fn is_about(frame: Frame, level: f32) -> bool {
        frame.iter().all(|sample| (sample - level).abs() < 0.001)
    }

    #[test]
    fn the_cable_gets_sounds_and_voice() {
        let mut rig = CableRig::new(mixer_with_a_loop());
        rig.shared.soundboard.set(0.5);
        rig.shared.friends.set(0.8);
        let sound = 8_000.0 / 32_768.0 * 0.5 * 0.8;
        assert!(is_about(rig.run(2, &mut [])[959], sound)); // without any mic
        assert_eq!(rig.shared.cable_ticks.load(Relaxed), 2);
        assert_eq!(rig.shared.voice_buffer.load(Relaxed), 0);
        assert_eq!(rig.shared.cable_fed.ms_ago(rig.now), u64::MAX);

        let mut mic = rig.plug_in_a_mic();
        assert!(is_about(
            rig.run(50, &mut [(&mut mic, 0.1)])[23_999],
            sound + 0.1
        ));
        let waiting = rig.callback.voice.waiting() as u32;
        assert!(waiting >= 480);
        rig.callback.fill_at(&mut [0.0; 960], rig.now);
        assert_eq!(rig.shared.voice_buffer.load(Relaxed), waiting); // from before it was read
        assert_eq!(rig.shared.cable_fed.ms_ago(rig.now), 0);

        // Whatever size the device asks for, also none.
        for frames in [0, 1, 441, 10_000] {
            let mut out = vec![9.0; 2 * frames];
            rig.callback.fill_at(&mut out, rig.now);
            assert!(out.iter().all(|sample| sample.abs() < 1.0));
        }

        let CableRig {
            callback,
            mixers,
            sockets,
            ..
        } = rig;
        drop(callback);
        assert!(mixers.try_recv().is_ok());
        assert!(sockets.try_recv().unwrap().reader.is_some());
    }

    #[test]
    fn nothing_makes_the_cable_louder_than_1_db_below_full() {
        let mut rig = CableRig::new(mixer_with_a_loop());
        rig.shared.friends.set(4.0);
        let mut mic = rig.plug_in_a_mic();
        rig.run(20, &mut [(&mut mic, 3.0)]);
        let heard = rig.run(20, &mut [(&mut mic, 3.0)]);
        let ceiling = 10_f32.powf(-1.0 / 20.0);
        assert!(
            heard
                .iter()
                .flatten()
                .all(|x| *x <= ceiling + 1e-6 && *x > ceiling - 0.01)
        );
    }

    #[test]
    fn the_cable_measures_sounds_only_while_there_are_no_headphones() {
        let mut rig = CableRig::new(mixer_with_a_loop());
        let mut mic = rig.plug_in_a_mic();
        rig.run(50, &mut [(&mut mic, 0.9)]);
        assert!((rig.shared.soundboard_peak.take() - 8_000.0 / 32_768.0).abs() < 0.001);
        rig.shared.headphones_open.store(true, Relaxed);
        rig.run(2, &mut []);
        assert_eq!(rig.shared.soundboard_peak.take(), 0.0);
    }

    #[test]
    fn another_voice_comes_in_without_a_click_and_the_old_one_goes_back() {
        let mut rig = CableRig::silent();
        let mut old = rig.plug_in_a_mic();
        let mut heard = rig.run(50, &mut [(&mut old, 0.5)]);
        assert!(is_about(heard[heard.len() - 1], 0.5));

        // The next one has to wait until the old one is silent.
        let mut new = rig.plug_in_a_mic();
        heard.extend(rig.run(20, &mut [(&mut old, 0.5), (&mut new, -0.5)]));
        assert!(is_about(heard[heard.len() - 1], 0.5));
        assert_eq!(rig.plug.old.slots(), 0);
        drop(old);
        heard.extend(rig.run(20, &mut [(&mut new, -0.5)]));
        assert!(is_about(heard[heard.len() - 1], -0.5));
        assert!(is_smooth(&heard, 0.003));

        // It's still there, so the callback hasn't freed it.
        assert_eq!(rig.plug.old.slots(), 1);
        // Until that has happened, there is no room for yet another one to go.
        drop(new);
        rig.plug.next.push(voice_pair(RATE).1).unwrap();
        rig.run(20, &mut []);
        assert_eq!(rig.plug.next.slots(), 0);
        rig.plug.tidy();
        assert_eq!(rig.plug.old.slots(), 0);
        rig.run(1, &mut []);
        assert_eq!((rig.plug.next.slots(), rig.plug.old.slots()), (1, 1));
        assert!(rig.callback.voice.reader.is_some());
    }

    #[test]
    fn without_a_cable_only_the_newest_voice_waits() {
        let mut rig = CableRig::silent();
        let mics = [(); 5].map(|()| rig.plug_in_a_mic());
        let mut mics = mics.into_iter();
        assert_eq!(rig.plug.next.slots(), 0); // the first one is in there
        let mut newest = mics.next_back().unwrap();
        drop(mics);
        let mut heard = Vec::new();
        for _ in 0..50 {
            heard.extend(rig.run(1, &mut [(&mut newest, 0.5)]));
            rig.plug.tidy(); // as the supervisor does every now and then
        }
        assert!(is_about(heard[heard.len() - 1], 0.5));
        assert!(is_smooth(&heard, 0.003));
    }

    #[test]
    fn the_voice_fades_out_when_the_app_closes() {
        let mut rig = CableRig::silent();
        let mut mic = rig.plug_in_a_mic();
        let mut heard = rig.run(50, &mut [(&mut mic, 0.5)]);
        rig.shared.closing.store(true, Relaxed);
        heard.extend(rig.run(4, &mut [(&mut mic, 0.5)]));
        assert!(is_about(heard[heard.len() - 1], 0.0));
        assert!(heard[heard.len() - 3 * 480][0] > 0.2); // not all at once
        assert!(is_smooth(&heard, 0.003));
        assert!(is_silent(&rig.run(10, &mut [(&mut mic, 0.5)])));
    }

    // What presses do, without any device or thread.

    struct DeskRig {
        desk: Desk,
        /// Where the mixers would get their commands.
        queue: Consumer<MixCommand>,
        friends_queue: Consumer<MixCommand>,
        folder: TempDir,
        start: Instant,
    }

    impl DeskRig {
        fn new() -> DeskRig {
            let folder = tempdir().unwrap();
            let (running, _) = mpsc::channel();
            let output = || {
                let (commands, queue) = RingBuffer::new(64);
                let output = Output {
                    commands,
                    board: Arc::default(),
                    away_since: None,
                    rests: None,
                };
                (output, queue)
            };
            let (headphones, queue) = output();
            let (cable, friends_queue) = output();
            let disk = Disk::start(running);
            DeskRig {
                desk: Desk::new(folder.path().into(), disk, headphones, cable),
                queue,
                friends_queue,
                folder,
                start: Instant::now(),
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.start + Duration::from_millis(ms)
        }

        /// The outputs have worked until then. Now nobody needs them, and they are closed.
        fn let_rest(&mut self, ms: u64) {
            let now = self.at(ms);
            for output in [&mut self.desk.headphones, &mut self.desk.cable] {
                output.board.set_live(true);
                output.rest(now);
            }
        }

        /// Adds a short pad at full volume, after `change`.
        fn add(&mut self, id: u64, change: impl FnOnce(&mut Pad)) -> Pad {
            let mut pad = pad_with_wav(self.folder.path(), id, 1, &noise(1_000));
            pad.volume = 100;
            change(&mut pad);
            self.put(&pad).unwrap();
            pad
        }

        fn put(&mut self, pad: &Pad) -> Result<(), ClipError> {
            match self.desk.begin_put(pad) {
                Some(loading) => self.desk.finish_put(loading.read()),
                None => Ok(()),
            }
        }

        /// As if the headphones' mixer were playing it.
        fn show_playing(&self, id: u64) {
            show(&self.desk.headphones, id, PadId(id));
        }

        /// The same for a preview.
        fn show_preview(&self) {
            show(&self.desk.headphones, 0, PREVIEW);
        }

        fn show_playing_for_friends(&self, id: u64) {
            show(&self.desk.cable, id, PadId(id));
        }

        fn playing(&self, ms: u64) -> Vec<u64> {
            let playing = self.desk.playing(self.at(ms));
            playing.iter().map(|playing| playing.pad.0).collect()
        }

        /// What the headphones were told since the last call, in words.
        fn queued(&mut self) -> Vec<String> {
            in_words(&mut self.queue)
        }

        fn queued_for_friends(&mut self) -> Vec<String> {
            in_words(&mut self.friends_queue)
        }

        /// The same for both, if it's the same.
        fn queued_for_both(&mut self) -> Vec<String> {
            let queued = self.queued();
            assert_eq!(self.queued_for_friends(), queued);
            queued
        }
    }

    fn show(output: &Output, place: u64, pad: PadId) {
        let playing = Playing {
            pad,
            position: 0.5,
            seconds_left: 1.0,
        };
        output.board.show(place as usize, place, playing);
    }

    fn in_words(queue: &mut Consumer<MixCommand>) -> Vec<String> {
        let name = |pad: PadId| match pad {
            PREVIEW => "the preview".to_string(),
            MUTE_SOUND => "the mute sound".to_string(),
            pad => pad.0.to_string(),
        };
        std::iter::from_fn(|| queue.pop().ok())
            .map(|command| match command {
                MixCommand::Start {
                    pad,
                    gain,
                    looped,
                    soft_start,
                    ..
                } => {
                    let looped = if looped { " looped" } else { "" };
                    let soft = if soft_start { " softly" } else { "" };
                    format!("start {} at {gain}{looped}{soft}", name(pad))
                }
                MixCommand::Stop { pad, fade_ms } => {
                    format!("stop {} in {fade_ms} ms", name(pad))
                }
                MixCommand::StopAll { fade_ms } => format!("stop all in {fade_ms} ms"),
                MixCommand::SetGain { pad, gain } => format!("{} to {gain}", name(pad)),
            })
            .collect()
    }

    #[test]
    fn a_press_does_what_the_pad_says() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.add(2, |pad| pad.press_again = PressAgain::Stop);
        rig.add(3, |pad| {
            pad.press_again = PressAgain::Overlap;
            pad.volume = 50;
            pad.start = 1;
        });
        rig.add(4, |pad| pad.looped = true);
        for id in 1..=4 {
            rig.desk.press(PadId(id), rig.at(0));
        }
        let starts = [
            "start 1 at 1",
            "start 2 at 1",
            "start 3 at 0.25 softly",
            "start 4 at 1 looped",
        ];
        assert_eq!(rig.queued_for_both(), starts);

        (1..=4).for_each(|id| rig.show_playing(id));
        assert_eq!(rig.playing(1_000), [1, 2, 3, 4]);
        for id in 1..=4 {
            rig.desk.press(PadId(id), rig.at(1_000));
        }
        let again = [
            "stop 1 in 10 ms",
            "start 1 at 1",
            "stop 2 in 30 ms",
            "start 3 at 0.25 softly",
            "stop 4 in 30 ms",
        ];
        assert_eq!(rig.queued_for_both(), again);

        rig.desk.stop_all();
        assert_eq!(rig.queued_for_both(), ["stop all in 150 ms"]);
        rig.desk.press(PadId(9), rig.at(2_000)); // there's no such pad
        assert!(rig.queued_for_both().is_empty());
    }

    #[test]
    fn a_press_decides_once_for_everyone() {
        let mut rig = DeskRig::new();
        rig.add(1, |pad| pad.looped = true);
        rig.add(2, |pad| pad.looped = true);
        // Each plays in one output only, because the other wasn't there when it was pressed.
        rig.show_playing(1);
        rig.show_playing_for_friends(2);
        for id in [1, 2] {
            rig.desk.press(PadId(id), rig.at(0));
            assert_eq!(rig.queued_for_both(), [format!("stop {id} in 30 ms")]);
        }

        // What waits for headphones to come back doesn't count while the friends hear nothing.
        rig.desk.headphones.away_since = Some(rig.at(1_000));
        rig.desk.press(PadId(1), rig.at(1_100));
        assert_eq!(rig.queued_for_friends(), ["start 1 at 1 looped"]);
        assert!(rig.queued().is_empty());
        // It does if nobody hears anything.
        rig.desk.cable.away_since = Some(rig.at(1_000));
        rig.desk.press(PadId(1), rig.at(1_200));
        assert_eq!(rig.queued_for_both(), ["stop 1 in 0 ms"]);
    }

    #[test]
    fn what_plays_is_what_anyone_hears() {
        let mut rig = DeskRig::new();
        rig.show_playing(1);
        rig.show_playing_for_friends(2);
        assert_eq!(rig.playing(0), [1, 2]);
        rig.desk.headphones.away_since = Some(rig.at(0));
        assert_eq!(rig.playing(0), [2]);
        rig.desk.cable.away_since = Some(rig.at(0));
        assert_eq!(rig.playing(2_999), [1, 2]); // they wait for their devices to come back
        assert!(rig.playing(3_000).is_empty());
        rig.desk.headphones.away_since = None;
        assert_eq!(rig.playing(0), [1]);
    }

    #[test]
    fn a_pad_that_plays_in_both_is_as_far_as_the_headphones_have_it() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        let show = |output: &Output, pad, position| {
            let playing = Playing {
                pad,
                position,
                seconds_left: 1.0,
            };
            output.board.show(0, 0, playing);
        };
        let shown = |rig: &DeskRig| {
            let playing = rig.desk.playing(rig.at(1_000));
            let shown = playing
                .iter()
                .map(|playing| (playing.pad.0, playing.position));
            shown.collect::<Vec<_>>()
        };
        show(&rig.desk.cable, PadId(1), 0.75);
        assert_eq!(shown(&rig), [(1, 0.75)]);
        show(&rig.desk.headphones, PadId(1), 0.25);
        assert_eq!(shown(&rig), [(1, 0.25)]);
        // The same goes for a preview, because that's what the user hears of it.
        rig.desk.preview(PadId(1), rig.at(1_000));
        show(&rig.desk.headphones, PREVIEW, 0.5);
        assert_eq!(shown(&rig), [(1, 0.5)]);
    }

    #[test]
    fn a_bouncing_key_is_one_press() {
        let mut rig = DeskRig::new();
        rig.add(1, |pad| pad.press_again = PressAgain::Overlap);
        rig.add(2, |_| {});
        let pressed_at = |rig: &mut DeskRig, id, ms| {
            rig.desk.press(PadId(id), rig.at(ms));
            rig.queued().len()
        };
        assert_eq!(pressed_at(&mut rig, 1, 0), 1);
        assert_eq!(pressed_at(&mut rig, 1, 29), 0);
        assert_eq!(pressed_at(&mut rig, 2, 29), 1); // another pad
        // Counted from the last press that did something, so mashing a key is never ignored.
        assert_eq!(pressed_at(&mut rig, 1, 30), 1);
        assert_eq!(pressed_at(&mut rig, 1, 59), 0);
        assert_eq!(pressed_at(&mut rig, 1, 60), 1);
    }

    #[test]
    fn a_preview_always_starts_over_and_is_only_for_the_headphones() {
        let mut rig = DeskRig::new();
        rig.add(1, |pad| pad.press_again = PressAgain::Stop);
        rig.show_playing_for_friends(1);
        for ms in [0, 1_000] {
            rig.desk.preview(PadId(1), rig.at(ms));
            let expected = ["stop the preview in 10 ms", "start the preview at 1"];
            assert_eq!(rig.queued(), expected);
            rig.show_preview();
        }
        rig.desk.stop_preview(PadId(1));
        assert_eq!(rig.queued(), ["stop the preview in 30 ms"]);
        rig.desk.preview(PadId(9), rig.at(2_000)); // there's no such pad
        assert_eq!(rig.desk.previewing(rig.at(2_000)), None);
        assert!(rig.queued_for_both().is_empty());
    }

    #[test]
    fn a_preview_is_known_from_its_start_to_its_end() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.add(2, |_| {});
        rig.show_playing(1); // a press is no preview
        assert_eq!(rig.desk.previewing(rig.at(0)), None);
        rig.desk.preview(PadId(2), rig.at(0));
        assert_eq!(rig.desk.previewing(rig.at(10)), Some(PadId(2))); // before the board has it
        rig.show_preview();
        assert_eq!(rig.desk.previewing(rig.at(1_000)), Some(PadId(2)));
        assert_eq!(rig.playing(1_000), [1, 2]); // its pad shows it
        rig.show_playing(2); // so does the press, and that goes first
        assert_eq!(rig.playing(1_000), [1, 2]);
        rig.desk.headphones.board.clear_pad(Some(PREVIEW));
        assert_eq!(rig.desk.previewing(rig.at(1_000)), None);
        assert_eq!(rig.playing(1_000), [1, 2]);

        rig.desk.preview(PadId(2), rig.at(2_000));
        rig.show_preview();
        rig.desk.stop_preview(PadId(1)); // that's another pad
        assert_eq!(rig.desk.previewing(rig.at(2_000)), Some(PadId(2)));
        rig.queued();
        rig.desk.stop_preview(PadId(2));
        assert_eq!(rig.desk.previewing(rig.at(2_000)), None);
        assert_eq!(rig.queued(), ["stop the preview in 30 ms"]);
        assert!(rig.queued_for_friends().is_empty());
    }

    #[test]
    fn a_press_ends_the_pads_preview_and_starts_it_whatever_it_says() {
        let mut rig = DeskRig::new();
        rig.add(1, |pad| pad.press_again = PressAgain::Stop);
        rig.add(2, |pad| pad.looped = true);
        rig.add(3, |pad| pad.press_again = PressAgain::Overlap);
        for (id, start) in [
            (1, "start 1 at 1"),
            (2, "start 2 at 1 looped"),
            (3, "start 3 at 1"),
        ] {
            let ms = id * 10_000;
            rig.desk.preview(PadId(id), rig.at(ms));
            rig.show_preview();
            rig.queued();
            rig.desk.press(PadId(id), rig.at(ms + 1_000));
            assert_eq!(rig.queued(), ["stop the preview in 10 ms", start]);
            assert_eq!(rig.queued_for_friends(), [start]);
            assert_eq!(rig.desk.previewing(rig.at(ms + 1_000)), None);

            // Also if the pad itself plays already.
            rig.show_playing(id);
            rig.desk.preview(PadId(id), rig.at(ms + 2_000));
            rig.queued();
            rig.desk.press(PadId(id), rig.at(ms + 3_000));
            let stop = format!("stop {id} in 10 ms");
            let mut expected = vec![stop.as_str(), start];
            if id == 3 {
                expected.remove(0); // as often as you like
            }
            assert_eq!(rig.queued_for_friends(), expected);
            expected.insert(0, "stop the preview in 10 ms");
            assert_eq!(rig.queued(), expected);
        }

        // Another pad's preview goes on.
        rig.desk.preview(PadId(1), rig.at(50_000));
        rig.queued();
        rig.desk.press(PadId(3), rig.at(50_000));
        assert_eq!(rig.queued(), ["start 3 at 1"]);
        assert_eq!(rig.desk.previewing(rig.at(50_000)), Some(PadId(1)));
    }

    #[test]
    fn changing_a_pad_reaches_its_preview_too() {
        let mut rig = DeskRig::new();
        let mut pad = rig.add(1, |_| {});
        let other = rig.add(2, |_| {});
        rig.desk.preview(PadId(1), rig.at(0));
        rig.show_preview();
        rig.queued();
        pad.volume = 50;
        rig.put(&pad).unwrap();
        assert_eq!(rig.queued(), ["1 to 0.25", "the preview to 0.25"]);
        assert_eq!(rig.queued_for_friends(), ["1 to 0.25"]);
        rig.put(&Pad {
            volume: 50,
            ..other
        })
        .unwrap();
        assert_eq!(rig.queued_for_both(), ["2 to 0.25"]);

        rig.desk.remove(PadId(2));
        assert_eq!(rig.queued_for_both(), ["stop 2 in 30 ms"]);
        assert_eq!(rig.desk.previewing(rig.at(0)), Some(PadId(1)));
        rig.desk.remove(PadId(1));
        assert_eq!(
            rig.queued(),
            ["stop 1 in 30 ms", "stop the preview in 30 ms"]
        );
        assert_eq!(rig.queued_for_friends(), ["stop 1 in 30 ms"]);
        assert_eq!(rig.desk.previewing(rig.at(0)), None);
    }

    #[test]
    fn the_mute_sound_is_for_the_headphones_alone_and_stops_nothing() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.add(2, |_| {});
        rig.show_playing(1);
        rig.desk.preview(PadId(2), rig.at(0));
        rig.show_preview();
        rig.queued();
        rig.desk.mute_sound(true, rig.at(1_000));
        // Only its own sound makes room, so a second one starts over.
        let expected = ["stop the mute sound in 10 ms", "start the mute sound at 1"];
        assert_eq!(rig.queued(), expected);
        assert!(rig.queued_for_friends().is_empty());
        assert_eq!(rig.desk.needs.played, Some(rig.at(1_000)));
        // No pad stands for it, and what played goes on.
        show(&rig.desk.headphones, 3, MUTE_SOUND); // in a place of its own
        assert_eq!(rig.playing(1_000), [1, 2]);
        assert_eq!(rig.desk.previewing(rig.at(1_000)), Some(PadId(2)));

        // A broken output gets none, or it would be heard much later.
        rig.desk.headphones.away_since = Some(rig.at(2_000));
        rig.desk.mute_sound(false, rig.at(2_000));
        assert_eq!(rig.queued(), ["stop the mute sound in 0 ms"]);
        assert!(rig.queued_for_friends().is_empty());
        assert_eq!(rig.desk.needs.played, Some(rig.at(1_000)));
    }

    #[test]
    fn stop_all_ends_a_preview() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.desk.preview(PadId(1), rig.at(0));
        rig.queued();
        rig.desk.stop_all();
        assert_eq!(rig.queued_for_both(), ["stop all in 150 ms"]);
        assert_eq!(rig.desk.previewing(rig.at(0)), None);
    }

    #[test]
    fn a_changed_pad_reaches_its_playing_sound() {
        let mut rig = DeskRig::new();
        let pad = rig.add(1, |_| {});
        assert!(rig.queued().is_empty());
        let mut changed = Pad {
            name: "New name".into(),
            end: 500,
            looped: true,
            ..pad
        };
        rig.put(&changed).unwrap();
        assert!(rig.queued().is_empty());
        changed.volume = 50;
        rig.put(&changed).unwrap();
        assert_eq!(rig.queued_for_both(), ["1 to 0.25"]);

        // With another file it is read again, and the volume still arrives.
        changed.file = rig.add(2, |_| {}).file;
        changed.volume = 100;
        rig.put(&changed).unwrap();
        assert_eq!(rig.queued_for_both(), ["1 to 1"]);
        rig.desk.remove(PadId(1));
        assert_eq!(rig.queued_for_both(), ["stop 1 in 30 ms"]);
        rig.desk.press(PadId(1), rig.at(0));
        assert!(rig.queued().is_empty());
    }

    #[test]
    fn a_pad_without_its_sound_stops_and_cant_be_pressed() {
        let mut rig = DeskRig::new();
        let pad = rig.add(1, |pad| pad.looped = true);
        let broken = Pad {
            file: "gone.wav".into(),
            ..pad.clone()
        };
        assert_eq!(rig.put(&broken), Err(ClipError::Missing));
        assert_eq!(rig.queued(), ["stop 1 in 30 ms"]);
        rig.desk.press(PadId(1), rig.at(0));
        rig.desk.preview(PadId(1), rig.at(0));
        assert!(rig.queued().is_empty());
        rig.put(&pad).unwrap();
        rig.desk.press(PadId(1), rig.at(0));
        assert_eq!(rig.queued(), ["start 1 at 1 looped"]);
    }

    #[test]
    fn without_a_stream_nothing_starts_but_what_stops_stays_stopped() {
        let mut rig = DeskRig::new();
        for id in 1..=4 {
            rig.add(id, |pad| pad.looped = id == 2);
            rig.show_playing(id);
        }
        rig.add(5, |_| {});
        rig.desk.headphones.away_since = Some(rig.at(0));
        rig.desk.cable.away_since = Some(rig.at(0));

        rig.desk.press(PadId(1), rig.at(100)); // would start over
        rig.desk.press(PadId(5), rig.at(100)); // would start
        rig.desk.preview(PadId(5), rig.at(100));
        assert_eq!(rig.desk.previewing(rig.at(100)), None);
        assert!(rig.queued_for_both().is_empty());
        assert_eq!(rig.playing(100), [1, 2, 3, 4]); // they wait for the next stream

        rig.desk.press(PadId(2), rig.at(100));
        assert_eq!(rig.queued_for_both(), ["stop 2 in 0 ms"]);
        assert_eq!(rig.playing(100), [1, 3, 4]);
        rig.desk.remove(PadId(3));
        assert_eq!(rig.queued_for_both(), ["stop 3 in 0 ms"]);
        assert_eq!(rig.playing(100), [1, 4]);

        assert_eq!(rig.playing(2_999), [1, 4]);
        assert!(rig.playing(3_000).is_empty()); // too long
        rig.desk.stop_all();
        assert_eq!(rig.queued_for_both(), ["stop all in 0 ms"]);
        assert!(rig.playing(100).is_empty());
    }

    // The same for outputs that nobody needed: they rest until something is pressed.

    #[test]
    fn a_press_waits_for_what_rests_and_starts_once() {
        let mut rig = DeskRig::new();
        rig.add(1, |pad| pad.looped = true);
        rig.add(2, |pad| pad.press_again = PressAgain::Overlap);
        rig.desk.press(PadId(1), rig.at(0));
        rig.queued_for_both();
        rig.let_rest(1_000);
        for (id, start) in [(1, "start 1 at 1 looped"), (2, "start 2 at 1")] {
            let ms = id * 10_000;
            rig.desk.press(PadId(id), rig.at(ms));
            assert_eq!(rig.queued_for_both(), [start]);
            // No board can show it yet, so whoever presses again only wonders where it is.
            for later in [29, 30, 500, 2_500] {
                rig.desk.press(PadId(id), rig.at(ms + later));
                assert!(rig.queued_for_both().is_empty(), "{later} ms later");
            }
        }
        assert!(rig.playing(20_000).is_empty());

        // The headphones are open, and nothing has come out of them so far.
        rig.desk.headphones.opens(false);
        rig.desk.press(PadId(1), rig.at(21_000));
        rig.desk.press(PadId(2), rig.at(21_000));
        assert!(rig.queued_for_both().is_empty());
        // Then their first callback takes both, and one of them is over with it.
        rig.show_playing(1);
        rig.desk.headphones.board.set_live(true);
        assert_eq!(rig.playing(21_010), [1]);
        rig.desk.press(PadId(1), rig.at(21_010));
        rig.desk.press(PadId(2), rig.at(21_010));
        assert_eq!(rig.queued(), ["stop 1 in 30 ms", "start 2 at 1"]);
        // Friends never hear the first one: it still waits there, and so does its end.
        let waiting = ["stop 1 in 0 ms", "start 2 at 1"];
        assert_eq!(rig.queued_for_friends(), waiting);
    }

    #[test]
    fn what_waits_can_be_taken_back_and_pressed_again() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.let_rest(0);
        rig.desk.press(PadId(1), rig.at(10_000));
        rig.desk.stop_all();
        assert_eq!(rig.queued_for_both(), ["start 1 at 1", "stop all in 0 ms"]);
        rig.desk.press(PadId(1), rig.at(10_100));
        assert_eq!(rig.queued_for_both(), ["start 1 at 1"]);
        rig.desk.press(PadId(1), rig.at(10_200));
        assert!(rig.queued_for_both().is_empty());
    }

    #[test]
    fn what_broke_takes_no_press_while_what_rests_does() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.add(2, |_| {});
        rig.let_rest(0);
        // These have been tried for too long.
        rig.desk.headphones.gives_up();
        rig.desk.press(PadId(1), rig.at(4_000));
        rig.desk.preview(PadId(1), rig.at(4_000));
        assert_eq!(rig.desk.previewing(rig.at(4_000)), None);
        assert!(rig.queued().is_empty());
        assert_eq!(rig.queued_for_friends(), ["start 1 at 1"]);
        rig.desk.press(PadId(1), rig.at(4_100)); // it waits for the cable
        assert!(rig.queued_for_friends().is_empty());

        // A stream that breaks before anything has come out of it was never there.
        rig.desk.cable.opens(false);
        rig.desk.cable.closes(rig.at(4_200));
        rig.desk.press(PadId(1), rig.at(4_300));
        rig.desk.press(PadId(2), rig.at(4_300));
        assert_eq!(rig.queued_for_friends(), ["start 2 at 1"]);
        // One that has begun is broken like any other.
        rig.desk.cable.opens(false);
        rig.desk.cable.board.set_live(true);
        rig.desk.cable.closes(rig.at(4_400));
        rig.desk.press(PadId(1), rig.at(4_500));
        rig.desk.press(PadId(2), rig.at(4_500));
        assert!(rig.queued_for_both().is_empty());
        // Nobody needs it for a while, and then it's worth another try.
        rig.let_rest(700_000);
        rig.desk.press(PadId(1), rig.at(800_000));
        assert_eq!(rig.queued_for_both(), ["start 1 at 1"]);
    }

    #[test]
    fn a_stream_that_comes_too_late_drops_what_waits_and_takes_the_next_press() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.let_rest(0);
        rig.desk.press(PadId(1), rig.at(10_000));
        for output in [&mut rig.desk.headphones, &mut rig.desk.cable] {
            output.opens(true);
        }
        assert_eq!(rig.queued_for_both(), ["start 1 at 1", "stop all in 0 ms"]);
        rig.desk.press(PadId(1), rig.at(13_100));
        assert_eq!(rig.queued_for_both(), ["start 1 at 1"]);
    }

    #[test]
    fn a_preview_waits_for_headphones_that_rest() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.let_rest(0);
        let preview = ["stop the preview in 0 ms", "start the preview at 1"];
        rig.desk.preview(PadId(1), rig.at(10_000));
        assert_eq!(rig.queued(), preview);
        assert!(rig.queued_for_friends().is_empty());
        assert_eq!(rig.desk.previewing(rig.at(12_000)), Some(PadId(1)));
        rig.desk.stop_preview(PadId(1));
        assert_eq!(rig.queued(), ["stop the preview in 0 ms"]);
        assert_eq!(rig.desk.previewing(rig.at(12_000)), None);

        // A press takes its place, and is heard by everyone.
        rig.desk.preview(PadId(1), rig.at(13_000));
        rig.queued();
        rig.desk.press(PadId(1), rig.at(13_500));
        assert_eq!(rig.queued(), ["stop the preview in 0 ms", "start 1 at 1"]);
        assert_eq!(rig.queued_for_friends(), ["start 1 at 1"]);
        assert_eq!(rig.desk.previewing(rig.at(13_500)), None);

        // Once the headphones work, their board knows.
        rig.desk.preview(PadId(1), rig.at(14_000));
        rig.desk.headphones.opens(false);
        assert_eq!(rig.desk.previewing(rig.at(14_500)), Some(PadId(1)));
        rig.show_preview();
        rig.desk.headphones.board.set_live(true);
        assert_eq!(rig.desk.previewing(rig.at(14_600)), Some(PadId(1)));
        rig.desk.headphones.board.clear_pad(Some(PREVIEW));
        assert_eq!(rig.desk.previewing(rig.at(14_600)), None);
    }

    /// The window says so with every frame, and the listeners after every look.
    #[test]
    fn the_supervisor_only_hears_of_what_was_not_needed_before() {
        let mut rig = DeskRig::new();
        rig.add(1, |_| {});
        rig.add(2, |_| {});
        rig.desk.needs = Needs::new(false);
        rig.let_rest(0);
        let (news, received) = mpsc::channel();
        let engine = Engine {
            inner: Arc::new(Inner {
                desk: Arc::new(Mutex::new(Some(rig.desk))),
                shared: Arc::default(),
                news,
                ended: Mutex::new(mpsc::channel().1),
            }),
        };
        let news = |count: usize| {
            let news: Vec<News> = received.try_iter().collect();
            let expected = news.iter().all(|news| matches!(news, News::Needed));
            assert!(expected && news.len() == count, "{} news", news.len());
        };
        engine.window_shows(false);
        engine.someone_listens(false);
        engine.press(PadId(9)); // there's no such pad
        engine.stop_all();
        news(0);
        engine.press(PadId(1));
        news(1);
        engine.press(PadId(1));
        engine.press(PadId(2));
        engine.preview(PadId(1));
        news(0);
        engine.someone_listens(true); // now the mic is needed as well
        news(1);
        for _ in 0..3 {
            engine.window_shows(true);
            engine.someone_listens(true);
        }
        engine.window_shows(false);
        engine.someone_listens(false);
        engine.window_shows(true);
        news(0);

        // A preview wakes them too.
        engine.window_shows(false);
        let nobody = |desk: &mut Desk| {
            desk.needs = Needs::new(false);
            desk.headphones.rest(Instant::now());
        };
        at_desk(&engine.inner.desk, nobody);
        engine.preview(PadId(1));
        news(1);
        at_desk(&engine.inner.desk, nobody);
        engine.window_shows(true);
        news(1);

        // And so do the notes at Mute mic.
        engine.window_shows(false);
        at_desk(&engine.inner.desk, nobody);
        engine.mute_sound(true);
        news(1);
    }

    #[test]
    fn it_says_what_it_has_in_memory() {
        let folder = tempdir().unwrap();
        let engine = engine_without_devices(folder.path());
        let second = RATE as usize;
        let [short, long] = [(1, 2 * second), (2, 31 * second)].map(|(id, length)| {
            let samples = noise(length);
            let pad = pad_with_wav(folder.path(), id, 1, &samples);
            engine.put_pad(&pad).unwrap();
            samples
        });
        let [muted, back_on] =
            at_desk(&engine.inner.desk, |desk| Some(desk.mute_sounds.clone())).unwrap();
        let has =
            |sounds: &[Arc<[i16]>], wanted: &[i16]| sounds.iter().any(|sound| **sound == *wanted);

        // All of the short one, and the first second of the long one.
        let sounds = engine.sounds();
        for wanted in [&short[..], &long[..second], &muted, &back_on] {
            assert!(has(&sounds, wanted), "{} samples", wanted.len());
        }
        assert_eq!(sounds.len(), 4);

        engine.remove_pad(PadId(1));
        let sounds = engine.sounds();
        assert!(!has(&sounds, &short));
        assert_eq!(sounds.len(), 3);
    }

    // The whole engine, on made-up devices.

    /// For the tests of what is built on the engine: one that finds no device at all.
    pub(crate) fn engine_without_devices(sounds_dir: &std::path::Path) -> Engine {
        let options = EngineOptions {
            sounds_dir: sounds_dir.into(),
            mic: None,
            headphones: None,
            last_real_mic: None,
            tone_instead_of_mic: false,
            no_headphones: false,
            window: true,
        };
        Engine::start_with(options, FakeHost::default())
    }

    /// And for them too: one that has started without its window, with headphones and a mic, and
    /// maybe with a cable that the real Windows doesn't know. The made-up one plays into it.
    pub(crate) fn engine_without_a_window(sounds_dir: &std::path::Path, cabled: bool) -> Engine {
        let options = EngineOptions {
            sounds_dir: sounds_dir.into(),
            mic: None,
            headphones: None,
            last_real_mic: None,
            tone_instead_of_mic: false,
            no_headphones: false,
            window: false,
        };
        let host = FakeHost::default();
        *host.0.devices.lock().unwrap() = DeviceList {
            mics: vec![device("m")],
            headphones: vec![device("a")],
            cable: cabled.then(cable),
            windows_output: cabled.then(|| cable().playback),
            ..DeviceList::default()
        };
        let engine = Engine::start_with(options, host.clone());
        host.keep_alive(&engine);
        engine
    }

    /// For those that have to hear what comes out: what the headphones and the friends get.
    pub(crate) struct Ears(FakeHost);

    impl Ears {
        pub(crate) fn headphones(&self, frames: usize) -> Vec<Frame> {
            self.0.render(frames)
        }

        pub(crate) fn friends(&self, frames: usize) -> Vec<Frame> {
            self.0.render_cable(frames).expect("the cable isn't open")
        }
    }

    /// One with its window, headphones, a mic and a cable, and with all of them open.
    pub(crate) fn engine_with_ears(sounds_dir: &std::path::Path) -> (Engine, Ears) {
        let options = EngineOptions {
            sounds_dir: sounds_dir.into(),
            mic: None,
            headphones: None,
            last_real_mic: None,
            tone_instead_of_mic: false,
            no_headphones: false,
            window: true,
        };
        let host = FakeHost::default();
        *host.0.devices.lock().unwrap() = DeviceList {
            mics: vec![device("m")],
            windows_mic: Some("m".into()),
            headphones: vec![device("a")],
            cable: Some(cable()),
            windows_output: Some("a".into()),
            ..DeviceList::default()
        };
        let engine = Engine::start_with(options, host.clone());
        host.keep_alive(&engine);
        wait_until("all open", || {
            let plays = host.stream().as_ref().is_some_and(|stream| stream.playing);
            plays && host.cable_plays() && engine.status().headphones.is_some()
        });
        (engine, Ears(host))
    }

    #[derive(Clone, Default)]
    struct FakeHost(Arc<Fake>);

    #[derive(Default)]
    struct Fake {
        devices: Mutex<DeviceList>,
        /// How often they were asked for.
        lists: AtomicU32,
        on_change: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
        /// The device of every try to open one.
        tries: Mutex<Vec<String>>,
        /// While a test holds one of these, opening headphones or a mic hangs.
        door: Mutex<()>,
        mic_door: Mutex<()>,
        /// No headphones can be opened.
        refuses: AtomicBool,
        /// The mics that can't be opened, and why.
        refused: Mutex<HashMap<String, ErrorKind>>,
        /// The mics' own format, if it isn't the usual one.
        format: Mutex<Option<Format>>,
        /// The headphones, the cable or the mic count no further.
        stands_still: AtomicBool,
        cable_stands_still: AtomicBool,
        mic_stands_still: AtomicBool,
        /// The streams that are open: for the headphones, the cable and the mic.
        stream: Mutex<Option<FakeStream>>,
        cable: Mutex<Option<FakeStream>>,
        mic: Mutex<Option<FakeMic>>,
        /// How often headphones have started.
        played: AtomicU32,
        notes: Mutex<Vec<String>>,
    }

    type Fill = Box<dyn FnMut(&mut [f32]) + Send>;
    type OnError = Box<dyn FnMut(cpal::Error) + Send>;

    struct FakeStream {
        fill: Fill,
        on_error: OnError,
        playing: bool,
    }

    struct FakeMic {
        id: String,
        hear: Box<dyn FnMut(Samples<'_>) + Send>,
        on_error: OnError,
        playing: bool,
    }

    /// An open device, by its id.
    struct Open(Arc<Fake>, String);
    struct Watching(Arc<Fake>);

    impl Drop for Open {
        fn drop(&mut self) {
            match self.1.as_str() {
                "a" | "b" => *self.0.stream.lock().unwrap() = None,
                "in" => *self.0.cable.lock().unwrap() = None,
                _ => *self.0.mic.lock().unwrap() = None,
            }
        }
    }

    impl Drop for Watching {
        fn drop(&mut self) {
            *self.0.on_change.lock().unwrap() = None;
        }
    }

    impl Host for FakeHost {
        type Stream = Open;
        type Watcher = Watching;

        fn list(&self) -> DeviceList {
            self.0.lists.fetch_add(1, Relaxed);
            self.0.devices.lock().unwrap().clone()
        }

        fn watch(&self, on_change: impl Fn() + Send + Sync + 'static) -> Watching {
            *self.0.on_change.lock().unwrap() = Some(Box::new(on_change));
            Watching(self.0.clone())
        }

        fn describe(&self, id: &str) -> Result<(String, Format), cpal::Error> {
            let format = Format {
                rate: 48_000,
                channels: 2,
                sample: SampleFormat::F32,
            };
            let mics = self.0.format.lock().unwrap().filter(|_| id != "in");
            Ok((format!("Device {id}"), mics.unwrap_or(format)))
        }

        fn open(
            &self,
            id: &str,
            fill: impl FnMut(&mut [f32]) + Send + 'static,
            on_error: impl FnMut(cpal::Error) + Send + 'static,
        ) -> Result<Open, cpal::Error> {
            self.0.tries.lock().unwrap().push(id.into());
            let stream = FakeStream {
                fill: Box::new(fill),
                on_error: Box::new(on_error),
                playing: false,
            };
            let place = if id == "in" {
                &self.0.cable
            } else {
                drop(self.0.door.lock().unwrap());
                if self.0.refuses.load(Relaxed) {
                    return Err(ErrorKind::DeviceBusy.into());
                }
                &self.0.stream
            };
            assert!(
                place.lock().unwrap().replace(stream).is_none(),
                "two at once"
            );
            Ok(Open(self.0.clone(), id.into()))
        }

        fn open_mic(
            &self,
            id: &str,
            _: &Format,
            hear: impl FnMut(Samples<'_>) + Send + 'static,
            on_error: impl FnMut(cpal::Error) + Send + 'static,
        ) -> Result<Open, cpal::Error> {
            self.0.tries.lock().unwrap().push(id.into());
            drop(self.0.mic_door.lock().unwrap());
            if let Some(why) = self.0.refused.lock().unwrap().get(id) {
                return Err((*why).into());
            }
            let mic = FakeMic {
                id: id.into(),
                hear: Box::new(hear),
                on_error: Box::new(on_error),
                playing: false,
            };
            assert!(
                self.0.mic.lock().unwrap().replace(mic).is_none(),
                "two at once"
            );
            Ok(Open(self.0.clone(), id.into()))
        }

        fn play(&self, open: &Open) -> Result<(), cpal::Error> {
            match open.1.as_str() {
                "a" | "b" => {
                    self.stream().as_mut().unwrap().playing = true;
                    self.0.played.fetch_add(1, Relaxed);
                }
                "in" => self.0.cable.lock().unwrap().as_mut().unwrap().playing = true,
                _ => self.0.mic.lock().unwrap().as_mut().unwrap().playing = true,
            }
            Ok(())
        }

        fn note(&self, text: impl Display) {
            self.0.notes.lock().unwrap().push(text.to_string());
        }
    }

    impl FakeHost {
        fn stream(&self) -> MutexGuard<'_, Option<FakeStream>> {
            self.0.stream.lock().unwrap()
        }

        /// The next frames for the headphones. Nothing asks for them by itself.
        fn render(&self, frames: usize) -> Vec<Frame> {
            self.next_from(&self.0.stream, frames)
                .expect("no stream is open")
        }

        /// The next frames for the friends, if the cable is open.
        fn render_cable(&self, frames: usize) -> Option<Vec<Frame>> {
            self.next_from(&self.0.cable, frames)
        }

        fn next_from(
            &self,
            stream: &Mutex<Option<FakeStream>>,
            frames: usize,
        ) -> Option<Vec<Frame>> {
            let mut out = vec![[0.0; 2]; frames];
            let mut stream = stream.lock().unwrap();
            let stream = stream.as_mut()?;
            assert!(stream.playing);
            (stream.fill)(out.as_flattened_mut());
            Some(out)
        }

        /// The open mic hears 10 ms of a steady sound: 0.1, or 0.2 if it's the mic "n".
        fn talk(&self) {
            if let Some(mic) = &mut *self.0.mic.lock().unwrap()
                && mic.playing
            {
                let level = if mic.id == "n" { 0.2 } else { 0.1 };
                (mic.hear)(Samples::F32(&[level; 960]));
            }
        }

        /// The mic that is listening, or nothing.
        fn mic(&self) -> String {
            let mic = self.0.mic.lock().unwrap();
            let mic = mic.as_ref().filter(|mic| mic.playing);
            mic.map(|mic| mic.id.clone()).unwrap_or_default()
        }

        fn cable_plays(&self) -> bool {
            let cable = self.0.cable.lock().unwrap();
            cable.as_ref().is_some_and(|cable| cable.playing)
        }

        fn break_stream(&self, kind: ErrorKind) {
            let mut stream = self.stream();
            (stream.as_mut().expect("no stream is open").on_error)(kind.into());
        }

        fn break_cable(&self, kind: ErrorKind) {
            let mut cable = self.0.cable.lock().unwrap();
            (cable.as_mut().expect("the cable isn't open").on_error)(kind.into());
        }

        fn break_mic(&self, kind: ErrorKind) {
            let mut mic = self.0.mic.lock().unwrap();
            (mic.as_mut().expect("no mic is open").on_error)(kind.into());
        }

        fn change(&self, change: impl FnOnce(&mut DeviceList)) {
            change(&mut self.0.devices.lock().unwrap());
            if let Some(on_change) = &*self.0.on_change.lock().unwrap() {
                on_change();
            }
        }

        /// What is open right now.
        fn open_now(&self) -> Vec<&'static str> {
            let devices = [
                ("headphones", self.stream().is_some()),
                ("cable", self.0.cable.lock().unwrap().is_some()),
                ("mic", self.0.mic.lock().unwrap().is_some()),
            ];
            let open = devices.into_iter().filter(|(_, is_open)| *is_open);
            open.map(|(what, _)| what).collect()
        }

        /// Every try to open headphones.
        fn tries(&self) -> Vec<String> {
            self.tries_of(&["a", "b"])
        }

        fn tries_of(&self, ids: &[&str]) -> Vec<String> {
            let mut tries = self.0.tries.lock().unwrap().clone();
            tries.retain(|id| ids.contains(&id.as_str()));
            tries
        }

        /// What the log says about the headphones.
        fn notes(&self) -> Vec<String> {
            let mut notes = self.0.notes.lock().unwrap().clone();
            notes.retain(|note| !is_about_others(note));
            notes
        }

        /// What it says about the mics and the cable.
        fn other_notes(&self) -> Vec<String> {
            let mut notes = self.0.notes.lock().unwrap().clone();
            notes.retain(|note| is_about_others(note));
            notes
        }

        /// Counts like the callbacks of streams that work, for as long as the engine is there.
        /// What they play and hear is up to the test, with `render` and the like.
        fn keep_alive(&self, engine: &Engine) {
            let (host, engine) = (self.clone(), Arc::downgrade(&engine.inner));
            let shared = engine.upgrade().unwrap().shared.clone();
            thread::spawn(move || {
                play_an_audio_thread();
                while engine.strong_count() > 0 {
                    let works = !host.0.stands_still.load(Relaxed);
                    if works && host.stream().as_ref().is_some_and(|stream| stream.playing) {
                        shared.headphones_ticks.fetch_add(1, Relaxed);
                    }
                    if !host.0.cable_stands_still.load(Relaxed) && host.cable_plays() {
                        shared.cable_ticks.fetch_add(1, Relaxed);
                    }
                    if !host.0.mic_stands_still.load(Relaxed) && !host.mic().is_empty() {
                        shared.mic_ticks.fetch_add(1, Relaxed);
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            });
        }
    }

    fn is_about_others(note: &str) -> bool {
        let words = [
            "cable",
            "friends",
            "mic",
            "Listening",
            "Device m",
            "Device n",
        ];
        words.iter().any(|word| note.contains(word))
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(10), "never: {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn is_silent(frames: &[Frame]) -> bool {
        frames.iter().flatten().all(|sample| *sample == 0.0)
    }

    /// The pad that counts was heard from its first sample on, and every sample once.
    #[track_caller]
    fn assert_counts(heard: &[Frame]) {
        let numbers = heard
            .iter()
            .map(|frame| (frame[0] * 32_768.0).round() as i16);
        let numbers: Vec<i16> = numbers.skip_while(|number| *number == 0).collect();
        assert!(!numbers.is_empty(), "nothing was heard");
        let expected: Vec<i16> = (1..).take(numbers.len()).collect();
        assert_eq!(numbers, expected);
    }

    fn device(id: &str) -> DeviceInfo {
        DeviceInfo {
            id: id.into(),
            name: format!("Device {id}"),
            is_speakers: id == "a",
        }
    }

    fn cable() -> Cable {
        Cable {
            playback: "in".into(),
            recording: "out".into(),
            all: vec!["in".into(), "out".into()],
        }
    }

    struct Rig {
        engine: Engine,
        host: FakeHost,
        folder: TempDir,
    }

    impl Rig {
        /// An engine with the speakers "a", which Windows uses, the headphones "b" and the
        /// cable, after these changes. It is still opening the first one.
        fn start(host: FakeHost, change: impl FnOnce(&mut DeviceList, &mut EngineOptions)) -> Rig {
            play_an_audio_thread();
            let folder = tempdir().unwrap();
            let mut options = EngineOptions {
                sounds_dir: folder.path().into(),
                mic: None,
                headphones: None,
                last_real_mic: None,
                tone_instead_of_mic: false,
                no_headphones: false,
                window: true,
            };
            let mut devices = DeviceList {
                headphones: vec![device("a"), device("b")],
                cable: Some(cable()),
                windows_output: Some("a".into()),
                ..DeviceList::default()
            };
            change(&mut devices, &mut options);
            *host.0.devices.lock().unwrap() = devices;
            let engine = Engine::start_with(options, host.clone());
            engine.shared().cleanup.store(false, Relaxed);
            host.keep_alive(&engine);
            Rig {
                engine,
                host,
                folder,
            }
        }

        /// The same with these headphones picked.
        fn starting(host: FakeHost, headphones: Option<&str>) -> Rig {
            Rig::start(host, |_, options| {
                options.headphones = headphones.map(Into::into)
            })
        }

        fn new() -> Rig {
            let rig = Rig::starting(FakeHost::default(), None);
            rig.wait_for("a");
            rig.wait_for_the_cable();
            rig
        }

        /// One where nobody hears anything while the headphones are away.
        fn without_a_cable() -> Rig {
            let rig = Rig::start(FakeHost::default(), |list, _| list.cable = None);
            rig.wait_for("a");
            rig
        }

        /// One with the mics "m", which Windows uses, and "n". Friends hear the voice already, and
        /// all is open.
        fn with_a_voice(change: impl FnOnce(&mut DeviceList, &mut EngineOptions)) -> Rig {
            let rig = Rig::start(FakeHost::default(), |list, options| {
                list.mics = vec![device("m"), device("n")];
                list.windows_mic = Some("m".into());
                change(list, options);
            });
            rig.wait_for_the_cable();
            rig.live_until("the voice", |heard| {
                heard.last().is_some_and(|x| x[0] > 0.09)
            });
            wait_until("the headphones", || !rig.device().is_empty());
            rig
        }

        /// One that has started without its window, with the same mics. It knows the devices by
        /// now, and nobody has needed any of them yet.
        fn hidden(change: impl FnOnce(&mut DeviceList)) -> Rig {
            let rig = Rig::start(FakeHost::default(), |list, options| {
                list.mics = vec![device("m"), device("n")];
                list.windows_mic = Some("m".into());
                change(list);
                options.window = false;
            });
            wait_until("the devices", || rig.engine.devices().mics.len() == 2);
            rig
        }

        /// From now on the ten minutes take no longer than `SOON`.
        fn in_a_hurry(&self) {
            at_desk(&self.engine.inner.desk, |desk| {
                desk.needs.stays_open = SOON;
            });
        }

        /// Waits until this is open and nothing else.
        fn wait_until_open(&self, what: &[&str]) {
            wait_until(&format!("only {what:?} open"), || {
                self.host.open_now() == what
            });
        }

        fn wait_for_the_cable(&self) {
            wait_until("the cable", || self.host.cable_plays());
        }

        /// The mic hears its steady sound, and the cable plays, as if live, until this is so.
        /// Returns all that the friends got.
        fn live_until(&self, what: &str, done: impl Fn(&[Frame]) -> bool) -> Vec<Frame> {
            let started = Instant::now();
            let mut next = started;
            let mut heard = Vec::new();
            loop {
                self.host.talk();
                heard.extend(self.host.render_cable(480).unwrap_or_default());
                if done(&heard) {
                    return heard;
                }
                assert!(started.elapsed() < Duration::from_secs(10), "never: {what}");
                next += Duration::from_millis(10);
                thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        }

        fn live_for(&self, ms: usize) -> Vec<Frame> {
            self.live_until("so much time", |heard| heard.len() >= ms * 48)
        }

        /// The mic goes on hearing its steady sound until friends get this level.
        fn friends_hear(&self, level: f32) {
            self.live_until(&format!("{level} for the friends"), |heard| {
                heard.last().is_some_and(|x| (x[0] - level).abs() < 0.001)
            });
        }

        /// The mic in use, and whether it stands in for another one.
        fn mic(&self) -> Option<(String, bool)> {
            let mic = self.engine.status().mic;
            mic.map(|mic| (mic.id, mic.fallback))
        }

        /// Waits until this device is in use.
        fn wait_for(&self, id: &str) {
            wait_until(&format!("{id} in use"), || self.device() == id);
        }

        /// The device in use, or nothing.
        fn device(&self) -> String {
            let headphones = self.engine.status().headphones;
            headphones.map(|device| device.id).unwrap_or_default()
        }

        /// Adds a pad that loops a steady sound of 0.25.
        fn add_loop(&self, id: u64) -> Pad {
            let pad = Pad {
                looped: true,
                volume: 100,
                ..pad_with_wav(self.folder.path(), id, 1, &[8_192; 1_000])
            };
            self.engine.put_pad(&pad).unwrap();
            pad
        }

        /// Adds a pad whose samples count up from 1, so that each of them says where it belongs.
        fn add_counting(&self, id: u64) {
            let samples: Vec<i16> = (1..=9_600).collect();
            let pad = Pad {
                volume: 100,
                ..pad_with_wav(self.folder.path(), id, 1, &samples)
            };
            self.engine.put_pad(&pad).unwrap();
        }

        /// Presses the loop, and lets it play for 10 ms.
        fn play_loop(&self, id: u64) {
            self.add_loop(id);
            self.engine.press(PadId(id));
            assert_eq!(self.host.render(480)[479], [0.25; 2]);
            assert_eq!(self.playing(), [id]);
        }

        /// Only friends hear this loop. The window shows it all the same, and so nobody is
        /// surprised that the next press stops it.
        fn only_friends_hear(&self, id: u64) {
            assert_eq!(self.host.render_cable(480).unwrap()[479], [0.25; 2]);
            assert!(is_silent(&self.host.render(480)));
            assert_eq!(self.playing(), [id]);
            self.engine.press(PadId(id));
            self.host.render_cable(4_800);
            assert!(is_silent(&self.host.render_cable(480).unwrap()));
            assert!(is_silent(&self.host.render(480)));
            assert!(self.playing().is_empty());
        }

        fn playing(&self) -> Vec<u64> {
            let playing = self.engine.playing();
            playing.iter().map(|playing| playing.pad.0).collect()
        }

        /// The pad's samples in memory. The pad has them too, and each sound of it that plays.
        fn samples(&self, id: u64) -> Arc<[i16]> {
            let samples = at_desk(&self.engine.inner.desk, |desk| {
                match desk.clips.get(PadId(id)).unwrap().source(&desk.disk) {
                    Source::Memory { samples, .. } => Some(samples),
                    Source::Disk { .. } => None,
                }
            });
            samples.unwrap()
        }
    }

    #[test]
    fn a_press_is_heard_until_it_is_stopped() {
        let rig = Rig::new();
        assert!(is_silent(&rig.host.render(480)));
        rig.play_loop(1);
        assert_eq!(rig.engine.shared().soundboard_peak.take(), 0.25);
        rig.engine.stop_all();
        let out = rig.host.render(7_200 + 96);
        assert!(!is_silent(&out[..7_200])); // it fades for 150 ms
        assert!(is_silent(&rig.host.render(480)));
        assert!(rig.playing().is_empty());
    }

    #[test]
    fn the_mute_sound_is_heard_beside_a_pad_and_never_by_friends() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.host.render_cable(480);
        rig.engine.mute_sound(true);
        // The limiter holds every frame back by 95.
        let mut notes = vec![0.0; 95];
        notes.extend(mute_sound(true));
        let heard = rig.host.render(notes.len() + 480);
        for (at, frame) in heard.iter().enumerate() {
            let wanted = 0.25 + notes.get(at).copied().unwrap_or_default();
            assert!(is_about(*frame, wanted), "{at}: {frame:?}");
        }
        assert_eq!(rig.playing(), [1]);
        // The friends go on hearing the pad, and nothing else.
        let friends = rig.host.render_cable(notes.len()).unwrap();
        assert!(friends.iter().all(|frame| *frame == [0.25; 2]));
    }

    #[test]
    fn the_status_says_what_is_in_use() {
        let rig = Rig::new();
        let speakers = InUse {
            id: "a".into(),
            name: "Device a".into(),
            fallback: false,
            is_windows_default: true,
            is_speakers: true,
        };
        let expected = AudioStatus {
            headphones: Some(speakers.clone()),
            cable: true,
            ..AudioStatus::default()
        };
        assert_eq!(rig.engine.status(), expected);

        rig.engine.set_devices(None, Some("unplugged".into()));
        wait_until("a fallback", || {
            let expected = InUse {
                fallback: true,
                ..speakers.clone()
            };
            rig.engine.status().headphones == Some(expected)
        });
        rig.engine.set_devices(None, Some("b".into()));
        rig.wait_for("b");
        let headphones = rig.engine.status().headphones.unwrap();
        assert!(!headphones.fallback && !headphones.is_windows_default && !headphones.is_speakers);

        rig.host.change(|list| list.cable = None);
        wait_until("no cable", || !rig.engine.status().cable);
        rig.host.change(|list| list.headphones.clear());
        wait_until("no output", || rig.engine.status().headphones.is_none());
        assert_eq!(rig.engine.status(), AudioStatus::default());
    }

    #[test]
    fn a_cable_that_takes_no_sound_for_three_seconds_is_stuck() {
        let before = Instant::now();
        let rig = Rig::new();
        let there = Instant::now();
        let ms = Duration::from_millis;
        let is_stuck = |at: Instant| rig.engine.status_at(at).cable_stuck;
        // It has never asked for sound, but it's new.
        assert!(!is_stuck(before + ms(2_998)));
        assert!(is_stuck(there + ms(3_001)));

        let before = Instant::now();
        rig.host.render_cable(480);
        let played = Instant::now();
        assert!(!is_stuck(before + ms(2_998)));
        assert!(is_stuck(played + ms(3_001)));

        rig.host.change(|list| list.cable = None);
        wait_until("no cable", || !rig.engine.status().cable);
        assert!(!is_stuck(played + ms(60_000)));
        // One that comes back gets as long as a new one.
        let before = Instant::now();
        rig.host.change(|list| {
            list.cable = Some(Cable {
                playback: "in".into(),
                recording: "out".into(),
                all: Vec::new(),
            });
        });
        wait_until("the cable", || rig.engine.status().cable);
        assert!(!is_stuck(before + ms(2_998)));
        assert!(is_stuck(Instant::now() + ms(3_001)));
    }

    #[test]
    fn a_device_picked_by_hand_is_opened_first() {
        let rig = Rig::starting(FakeHost::default(), Some("b"));
        rig.wait_for("b");
        assert_eq!(rig.host.tries(), ["b"]);
    }

    #[test]
    fn a_device_is_only_opened_again_if_it_has_to_be() {
        let rig = Rig::new();
        rig.engine.set_devices(None, Some("a".into()));
        // Windows moves on to "b", but the user has picked "a".
        rig.host
            .change(|list| list.windows_output = Some("b".into()));
        wait_until("another default", || {
            let headphones = rig.engine.status().headphones;
            headphones.is_some_and(|device| !device.is_windows_default)
        });
        assert_eq!(rig.host.tries(), ["a"]);
        rig.engine.set_devices(None, None);
        rig.wait_for("b");
        assert_eq!(rig.host.tries(), ["a", "b"]);
    }

    #[test]
    fn sounds_carry_on_with_the_next_device() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.host
            .change(|list| list.windows_output = Some("b".into()));
        rig.wait_for("b");
        assert_eq!(rig.playing(), [1]);
        assert_eq!(rig.host.render(480)[479], [0.25; 2]);
    }

    #[test]
    fn nothing_waits_while_a_device_opens() {
        let host = FakeHost::default();
        let door = host.0.door.lock().unwrap();
        let rig = Rig::starting(host.clone(), None);
        wait_until("a try", || !host.tries().is_empty());
        // If one of these waited for the device, this test would never end.
        rig.add_loop(1);
        rig.add_loop(2);
        rig.engine.preview(PadId(1));
        rig.engine.stop_all();
        rig.engine.remove_pad(PadId(1));
        rig.engine.set_devices(None, None);
        rig.engine.press(PadId(2));
        assert!(rig.engine.playing().is_empty());
        assert_eq!(rig.engine.status().headphones, None);

        // And no press from before plays now.
        drop(door);
        rig.wait_for("a");
        assert!(is_silent(&host.render(4_800)));
        thread::sleep(BOUNCE);
        rig.engine.press(PadId(2));
        assert!(!is_silent(&host.render(480)));
    }

    #[test]
    fn a_press_that_a_dead_stream_never_took_doesnt_play_later() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.add_loop(2);
        rig.engine.press(PadId(2)); // nobody renders any more
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        assert_eq!(rig.host.render(480)[479], [0.25; 2]); // only the first one
        assert_eq!(rig.playing(), [1]);
    }

    #[test]
    fn earlier_notes_dont_come_back_after_a_press_between_two_streams() {
        let rig = Rig::new();
        rig.engine.mute_sound(true);
        assert!(!is_silent(&rig.host.render(2_400)));
        let door = rig.host.0.door.lock().unwrap();
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("a second try", || rig.host.tries().len() == 2);
        rig.engine.mute_sound(false);
        drop(door);
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        assert!(is_silent(&rig.host.render(22_000)));
    }

    #[test]
    fn what_is_stopped_between_two_streams_stays_silent() {
        let rig = Rig::without_a_cable();
        rig.play_loop(1);
        let door = rig.host.0.door.lock().unwrap();
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("a second try", || rig.host.tries().len() == 2);
        assert_eq!(rig.playing(), [1]);
        rig.engine.stop_all();
        assert!(rig.playing().is_empty());
        drop(door);
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        assert!(is_silent(&rig.host.render(4_800)));
    }

    #[test]
    fn sounds_that_waited_for_3_seconds_dont_come_back() {
        let rig = Rig::without_a_cable();
        rig.play_loop(1);
        let samples = rig.samples(1);
        rig.host.0.refuses.store(true, Relaxed);
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("no output", || rig.engine.status().headphones.is_none());
        assert_eq!(rig.playing(), [1]);
        assert_eq!(Arc::strong_count(&samples), 3);
        wait_until("nothing playing", || rig.playing().is_empty());
        wait_until("freed", || Arc::strong_count(&samples) == 2);
        rig.host.0.refuses.store(false, Relaxed);
        rig.host.change(|_| {});
        rig.wait_for("a");
        assert!(rig.playing().is_empty());
        assert!(is_silent(&rig.host.render(4_800)));
    }

    #[test]
    fn a_device_that_takes_too_long_to_open_gets_no_old_sounds() {
        let rig = Rig::without_a_cable();
        rig.play_loop(1);
        let door = rig.host.0.door.lock().unwrap();
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("nothing playing", || rig.playing().is_empty());
        assert_eq!(rig.engine.status().headphones, None);
        drop(door);
        rig.wait_for("a");
        assert!(rig.playing().is_empty());
        assert!(is_silent(&rig.host.render(4_800)));
    }

    #[test]
    fn being_refused_real_time_is_no_reason_to_open_it_again() {
        let rig = Rig::new();
        rig.host.break_stream(ErrorKind::RealtimeDenied);
        rig.host.break_stream(ErrorKind::RealtimeDenied);
        rig.engine.set_devices(None, Some("b".into()));
        rig.wait_for("b");
        assert_eq!(rig.host.tries(), ["a", "b"]);
        let denied = cpal::Error::from(ErrorKind::RealtimeDenied);
        let notes = [
            "Playing through Device a",
            &format!("Sounds may crackle on a busy PC: {denied}"),
            "Playing through Device b",
        ];
        assert_eq!(rig.host.notes(), notes);
    }

    #[test]
    fn a_lost_packet_is_no_reason_to_open_anything_again() {
        let rig = Rig::with_a_voice(|_, _| {});
        // cpal says so with every first packet of a mic, and so this would never end.
        rig.host.break_stream(ErrorKind::Xrun);
        rig.host.break_cable(ErrorKind::Xrun);
        rig.host.break_mic(ErrorKind::Xrun);
        thread::sleep(2 * FIRST_DELAY); // by then it would be tried again
        assert_eq!(rig.host.tries_of(&["a", "in", "m"]), ["in", "m", "a"]);
    }

    #[test]
    fn errors_that_come_late_dont_break_the_next_stream() {
        let rig = Rig::new();
        thread::sleep(SECOND + 2 * ROUND); // now it's good for another try at once
        let mut stream = rig.host.stream();
        for _ in 0..3 {
            (stream.as_mut().unwrap().on_error)(ErrorKind::DeviceNotAvailable.into());
        }
        drop(stream);
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        thread::sleep(2 * FIRST_DELAY); // by then it would be tried again
        assert_eq!(rig.host.tries(), ["a", "a"]);
    }

    #[test]
    fn the_log_has_the_first_failure_and_the_end_of_them() {
        let rig = Rig::new();
        thread::sleep(SECOND + 2 * ROUND);
        rig.host.0.refuses.store(true, Relaxed);
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("three more tries", || rig.host.tries().len() == 4);
        rig.host.0.refuses.store(false, Relaxed);
        wait_until("the end of it", || rig.host.notes().len() == 4);
        let lost = cpal::Error::from(ErrorKind::DeviceNotAvailable);
        let refused = cpal::Error::from(ErrorKind::DeviceBusy);
        let notes = [
            "Playing through Device a",
            &format!("Lost Device a: {lost}"),
            &format!("Can't open Device a: {refused}"),
            "Playing through Device a",
        ];
        assert_eq!(rig.host.notes(), notes);
    }

    #[test]
    fn the_log_never_says_that_a_closed_device_plays() {
        let rig = Rig::new();
        thread::sleep(SECOND + 2 * ROUND); // it has worked for long enough to count as good
        rig.host.0.refuses.store(true, Relaxed);
        rig.engine.set_devices(None, Some("b".into()));
        wait_until("three tries", || rig.host.tries().len() >= 4);
        let refused = cpal::Error::from(ErrorKind::DeviceBusy);
        let refused = format!("Can't open Device b: {refused}");
        assert_eq!(rig.host.notes(), ["Playing through Device a", &refused]);
        assert_eq!(rig.engine.status().headphones, None);

        // It works after all, and then there's suddenly no device at all.
        rig.host.0.refuses.store(false, Relaxed);
        rig.engine.set_devices(None, Some("b".into())); // so that it's tried at once
        wait_until("a second of work", || rig.host.notes().len() == 3);
        rig.host.change(|list| list.headphones.clear());
        wait_until("no output", || rig.engine.status().headphones.is_none());
        thread::sleep(2 * ROUND);
        let notes = [
            "Playing through Device a",
            &refused,
            "Playing through Device b",
            "There are no headphones or speakers",
        ];
        assert_eq!(rig.host.notes(), notes);
    }

    #[test]
    fn a_stream_that_stands_still_is_replaced() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.host.0.stands_still.store(true, Relaxed); // and Windows says nothing
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        assert_eq!(rig.host.render(480)[479], [0.25; 2]);
    }

    #[test]
    fn finished_sounds_are_freed() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.host.render_cable(480);
        let samples = rig.samples(1);
        rig.engine.remove_pad(PadId(1));
        assert_eq!(Arc::strong_count(&samples), 3); // it still fades, for you and the friends
        rig.host.render(4_800);
        wait_until("one freed", || Arc::strong_count(&samples) == 2);
        rig.host.render_cable(4_800);
        wait_until("the other freed", || Arc::strong_count(&samples) == 1);
    }

    #[test]
    fn shutdown_fades_out_and_then_nothing_happens() {
        let rig = Rig::new();
        rig.play_loop(1);
        let host = rig.host.clone();
        let (listens, begun) = mpsc::channel();
        let listening = thread::spawn(move || {
            play_an_audio_thread();
            listens.send(()).unwrap();
            let mut heard = Vec::new();
            loop {
                // Like a real device, but in big steps, so that one of them has the whole fade.
                let mut out = vec![0.0; 9_600];
                let next = host.stream().as_mut().map(|stream| (stream.fill)(&mut out));
                if next.is_none() {
                    break heard;
                }
                heard.extend(out);
                thread::sleep(Duration::from_millis(5));
            }
        });
        begun.recv().unwrap();
        let started = Instant::now();
        rig.engine.shutdown();
        assert!(started.elapsed() < Duration::from_millis(700)); // nothing hangs here
        assert!(rig.host.stream().is_none());
        assert!(rig.host.0.on_change.lock().unwrap().is_none());
        let heard = listening.join().unwrap();
        assert!(
            heard
                .windows(3)
                .all(|step| (step[2] - step[0]).abs() < 0.001)
        );
        assert_eq!(heard.last(), Some(&0.0));

        assert!(rig.playing().is_empty());
        assert_eq!(rig.engine.status(), AudioStatus::default());
        let missing = Pad {
            file: "gone.wav".into(),
            ..Pad::default()
        };
        assert_eq!(rig.engine.put_pad(&missing), Ok(()));
        rig.engine.press(PadId(1));
        rig.engine.preview(PadId(1));
        rig.engine.stop_all();
        rig.engine.remove_pad(PadId(1));
        rig.engine.stop_preview(PadId(1));
        rig.engine.set_devices(None, None);
        assert_eq!(rig.engine.previewing(), None);
        assert_eq!(rig.engine.devices(), DeviceList::default());
        rig.engine.shutdown();
        assert_eq!(rig.host.tries(), ["a"]);
    }

    #[test]
    fn a_press_reaches_you_and_your_friends() {
        let rig = Rig::new();
        rig.play_loop(1);
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
        // Their slider is only for them, and the Soundboard slider for everyone.
        rig.engine.shared().friends.set(0.5);
        rig.engine.shared().soundboard.set(0.5);
        rig.host.render(480);
        rig.host.render_cable(480);
        assert_eq!(rig.host.render(480)[479], [0.125; 2]);
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.0625; 2]);
        assert_eq!(rig.playing(), [1]);
        rig.engine.stop_all();
        rig.host.render(9_600);
        rig.host.render_cable(9_600);
        assert!(is_silent(&rig.host.render(480)));
        assert!(is_silent(&rig.host.render_cable(480).unwrap()));
    }

    #[test]
    fn a_preview_never_reaches_friends() {
        let rig = Rig::new();
        rig.add_loop(1);
        rig.engine.preview(PadId(1));
        assert_eq!(rig.engine.previewing(), Some(PadId(1)));
        assert_eq!(rig.host.render(480)[479], [0.25; 2]);
        assert!(is_silent(&rig.host.render_cable(9_600).unwrap()));
        assert_eq!(rig.engine.previewing(), Some(PadId(1)));
        assert_eq!(rig.playing(), [1]); // its pad shows it
        rig.engine.stop_preview(PadId(1));
        assert_eq!(rig.engine.previewing(), None);
        rig.host.render(4_800);
        assert!(is_silent(&rig.host.render(480)));
        assert!(rig.playing().is_empty());
        assert!(is_silent(&rig.host.render_cable(480).unwrap()));
    }

    #[test]
    fn a_press_during_its_preview_plays_for_everyone() {
        let rig = Rig::new();
        rig.add_loop(1); // another press would stop it
        for id in [2, 3, 4] {
            let mut pad = pad_with_wav(rig.folder.path(), id, 1, &[8_192; 48_000]);
            pad.volume = 100;
            pad.press_again = match id {
                2 => PressAgain::StartOver,
                3 => PressAgain::Stop,
                _ => PressAgain::Overlap,
            };
            rig.engine.put_pad(&pad).unwrap();
        }
        for id in [1, 2, 3, 4] {
            rig.engine.preview(PadId(id));
            assert_eq!(rig.host.render(960)[959], [0.25; 2]);
            assert!(is_silent(&rig.host.render_cable(960).unwrap()));
            rig.engine.press(PadId(id));
            assert_eq!(rig.engine.previewing(), None);
            // Once and not twice.
            assert_eq!(rig.host.render(960)[959], [0.25; 2]);
            assert_eq!(rig.host.render_cable(960).unwrap()[959], [0.25; 2]);
            assert_eq!(rig.playing(), [id]);
            rig.engine.stop_all();
            rig.host.render(9_600);
            rig.host.render_cable(9_600);
        }
    }

    #[test]
    fn ending_a_preview_leaves_a_press_alone() {
        let rig = Rig::new();
        rig.play_loop(1);
        rig.engine.preview(PadId(1));
        assert_eq!(rig.host.render(480)[479], [0.5; 2]);
        assert_eq!(rig.playing(), [1]);
        rig.engine.stop_preview(PadId(1));
        rig.host.render(4_800);
        assert_eq!(rig.host.render(480)[479], [0.25; 2]);
        assert_eq!(rig.host.render_cable(4_800).unwrap()[4_799], [0.25; 2]);
        assert_eq!(rig.playing(), [1]);
        // Nor does it matter that there's no preview.
        rig.engine.stop_preview(PadId(1));
        assert_eq!(rig.host.render(4_800)[4_799], [0.25; 2]);
    }

    #[test]
    fn friends_hear_sounds_without_a_mic() {
        let rig = Rig::new();
        assert_eq!(rig.host.mic(), "");
        rig.play_loop(1);
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
        assert_eq!(rig.engine.status().mic, None);
        assert!(!rig.engine.status().voice_flowing);
    }

    #[test]
    fn friends_hear_sounds_without_headphones() {
        // There are none, or the long test keeps them closed.
        for closed in [false, true] {
            let rig = Rig::start(FakeHost::default(), |list, options| {
                options.no_headphones = closed;
                if !closed {
                    list.headphones.clear();
                }
            });
            rig.wait_for_the_cable();
            rig.add_loop(1);
            rig.engine.press(PadId(1));
            assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
            // The window shows what plays there instead.
            assert_eq!(rig.playing(), [1]);
            assert_eq!(rig.engine.shared().soundboard_peak.take(), 0.25);
            assert_eq!(rig.engine.status().headphones, None);
            thread::sleep(BOUNCE);
            rig.engine.press(PadId(1));
            rig.host.render_cable(4_800);
            assert!(is_silent(&rig.host.render_cable(480).unwrap()));
            assert!(rig.host.tries().is_empty());
            let nothing: &[&str] = &[];
            let missing: &[&str] = &["There are no headphones or speakers"];
            assert_eq!(rig.host.notes(), if closed { nothing } else { missing });
        }
    }

    #[test]
    fn a_loop_that_outlasts_the_headphones_shows_and_can_be_stopped() {
        let rig = Rig::new();
        rig.play_loop(1);
        let samples = rig.samples(1);
        let all = rig.engine.devices().headphones;
        rig.host.change(|list| list.headphones.clear());
        // After 3 seconds only the friends' mixer has it, besides the pad and this test.
        wait_until("given up", || Arc::strong_count(&samples) == 3);
        rig.host.change(|list| list.headphones = all);
        rig.wait_for("a");
        rig.only_friends_hear(1);
    }

    #[test]
    fn a_loop_from_a_time_without_headphones_shows_and_can_be_stopped() {
        let rig = Rig::new();
        rig.add_loop(1);
        let all = rig.engine.devices().headphones;
        rig.host.change(|list| list.headphones.clear());
        wait_until("no output", || rig.engine.status().headphones.is_none());
        rig.engine.press(PadId(1));
        rig.host.change(|list| list.headphones = all);
        rig.wait_for("a");
        rig.only_friends_hear(1);
    }

    #[test]
    fn the_meter_follows_the_headphones_while_there_are_any() {
        let rig = Rig::new();
        let measured = || rig.engine.shared().soundboard_peak.take();
        rig.engine.shared().friends.set(2.0);
        rig.play_loop(1);
        rig.host.render_cable(960);
        assert_eq!(measured(), 0.25); // not what the friends get
        rig.host.change(|list| list.headphones.clear());
        wait_until("no output", || rig.engine.status().headphones.is_none());
        rig.host.render_cable(480);
        assert_eq!(measured(), 0.5);
    }

    #[test]
    fn voice_and_sounds_carry_on_when_the_cable_is_opened_again() {
        let rig = Rig::with_a_voice(|_, _| {});
        rig.play_loop(1);
        let friends_hear_both = || {
            rig.wait_for_the_cable();
            rig.live_until("voice and sound", |heard| {
                heard.last().is_some_and(|x| (x[0] - 0.35).abs() < 0.001)
            });
        };
        friends_hear_both();
        rig.host.break_cable(ErrorKind::StreamInvalidated);
        wait_until("a second try", || rig.host.tries_of(&["in"]).len() == 2);
        friends_hear_both();

        // Now it's gone for a while.
        let cable = rig.engine.devices().cable;
        rig.host.change(|list| list.cable = None);
        wait_until("no cable", || !rig.host.cable_plays());
        rig.host.change(|list| list.cable = cable);
        friends_hear_both();
        // Nothing else was opened again.
        assert_eq!(rig.host.tries_of(&["a", "m"]), ["m", "a"]);
    }

    #[test]
    fn another_mic_takes_over() {
        let rig = Rig::with_a_voice(|_, options| options.mic = Some("n".into()));
        assert_eq!(rig.mic(), Some(("n".into(), false)));
        assert!((rig.live_for(200).last().unwrap()[0] - 0.2).abs() < 0.001);

        // It is pulled out, so the one that Windows uses comes in.
        rig.host
            .change(|list| list.mics.retain(|mic| mic.id != "n"));
        rig.host.break_mic(ErrorKind::DeviceNotAvailable);
        let mut heard = rig.live_until("the other mic", |heard| {
            rig.mic() == Some(("m".into(), true))
                && heard.last().is_some_and(|x| (x[0] - 0.1).abs() < 0.001)
        });
        // And back again.
        rig.host.change(|list| list.mics.push(device("n")));
        heard.extend(rig.live_until("the first mic", |heard| {
            rig.mic() == Some(("n".into(), false))
                && heard.last().is_some_and(|x| (x[0] - 0.2).abs() < 0.001)
        }));
        assert!(is_smooth(&heard, 0.003));
        assert_eq!(rig.host.tries_of(&["in"]), ["in"]); // the cable was open all along
        assert_eq!(rig.host.tries_of(&["m", "n"]), ["n", "m", "n"]);
        assert_eq!(rig.host.tries(), ["a"]);
    }

    #[test]
    fn with_the_cable_as_windows_mic_the_last_real_one_is_used() {
        let real = |rig: &Rig| rig.engine.devices().last_real_mic;
        // "m" comes first in the list, and Windows uses "n".
        let rig = Rig::with_a_voice(|list, _| list.windows_mic = Some("n".into()));
        assert_eq!(rig.host.mic(), "n");
        assert_eq!(real(&rig).as_deref(), Some("n"));
        rig.host.change(|list| {
            list.windows_mic = Some("out".into());
            list.mics.push(device("k"));
        });
        wait_until("the new list", || rig.engine.devices().mics.len() == 3);
        assert_eq!(rig.host.mic(), "n");
        assert_eq!(real(&rig).as_deref(), Some("n"));

        // Known from an earlier run only.
        let rig = Rig::with_a_voice(|list, options| {
            list.windows_mic = Some("out".into());
            options.last_real_mic = Some("n".into());
        });
        assert_eq!(rig.host.mic(), "n");
        assert_eq!(real(&rig).as_deref(), Some("n"));
        assert_eq!(rig.mic(), Some(("n".into(), false)));

        // It's gone, so the first one does, and it isn't forgotten.
        let rig = Rig::with_a_voice(|list, options| {
            list.windows_mic = Some("out".into());
            options.last_real_mic = Some("gone".into());
        });
        assert_eq!(rig.host.mic(), "m");
        assert_eq!(real(&rig).as_deref(), Some("gone"));
    }

    #[test]
    fn a_mic_that_was_picked_before_the_cable_came_is_heard() {
        let mut cable = None;
        let rig = Rig::start(FakeHost::default(), |list, _| {
            list.mics = vec![device("m"), device("n")];
            list.windows_mic = Some("m".into());
            cable = list.cable.take();
        });
        wait_until("the first mic", || rig.host.mic() == "m");
        rig.engine.set_devices(Some("n".into()), None);
        wait_until("the other mic", || rig.host.mic() == "n");
        // Its voice had to wait behind the first one, which nobody has taken yet.
        rig.host.change(|list| list.cable = cable);
        rig.wait_for_the_cable();
        rig.live_until("the other voice", |heard| {
            heard.last().is_some_and(|x| (x[0] - 0.2).abs() < 0.001)
        });
    }

    #[test]
    fn muting_silences_only_the_voice() {
        let rig = Rig::with_a_voice(|_, _| {});
        let ends_at = |level: f32| {
            let heard = rig.live_for(200);
            let last = heard.last().unwrap()[0];
            assert!((last - level).abs() < 0.001, "{last} instead of {level}");
            heard
        };
        rig.add_loop(1);
        rig.engine.press(PadId(1));
        ends_at(0.35);
        let shared = rig.engine.shared();
        shared.mic_peak.take();
        shared.muted.store(true, Relaxed);
        let mut heard = ends_at(0.25);
        shared.mic_peak.take();
        heard.extend(ends_at(0.25));
        assert_eq!(shared.mic_peak.take(), 0.0);
        assert!(rig.engine.status().voice_flowing); // the friends still hear sounds
        shared.muted.store(false, Relaxed);
        heard.extend(ends_at(0.35));
        assert!((shared.mic_peak.take() - 0.1).abs() < 0.001);
        assert!(is_smooth(&heard, 0.003));

        shared.mic.set(2.0);
        ends_at(0.45);
    }

    #[test]
    fn the_status_knows_whether_the_voice_flows() {
        let rig = Rig::with_a_voice(|_, _| {});
        assert!(rig.engine.status().voice_flowing);
        // The mic is there but brings nothing more, not even silence.
        thread::sleep(Duration::from_millis(400));
        assert!(!rig.engine.status().voice_flowing);
        assert!(rig.engine.without_mic() >= Duration::from_millis(400));
        rig.live_for(100);
        assert!(rig.engine.status().voice_flowing);
        assert!(rig.engine.without_mic() < Duration::from_millis(400));

        // Nor does it flow when nobody takes it out at the other end.
        rig.host.change(|list| list.cable = None);
        wait_until("no cable", || !rig.host.cable_plays());
        rig.live_until("the end of it", |_| !rig.engine.status().voice_flowing);
        assert!(rig.engine.shared().mic_peak.take() > 0.09); // the window shows the level
        assert_eq!(rig.mic(), Some(("m".into(), false)));
    }

    #[test]
    fn a_mic_that_windows_blocks_is_told_from_one_that_is_missing() {
        let host = FakeHost::default();
        let refuse = |why: Option<ErrorKind>| {
            let mut refused = host.0.refused.lock().unwrap();
            *refused = why.map(|why| ("m".into(), why)).into_iter().collect();
        };
        refuse(Some(ErrorKind::PermissionDenied));
        let rig = Rig::start(host.clone(), |list, _| list.mics = vec![device("m")]);
        wait_until("a blocked mic", || rig.engine.status().mic_blocked);
        assert_eq!(rig.mic(), None);
        refuse(Some(ErrorKind::DeviceBusy));
        wait_until("another reason", || !rig.engine.status().mic_blocked);
        assert_eq!(rig.mic(), None);
        refuse(Some(ErrorKind::PermissionDenied));
        wait_until("a blocked mic", || rig.engine.status().mic_blocked);
        refuse(None); // the user allows it
        wait_until("the mic", || rig.mic().is_some());
        assert!(!rig.engine.status().mic_blocked);
    }

    #[test]
    fn a_headset_that_is_pulled_out_takes_both_ends_with_it() {
        let rig = Rig::with_a_voice(|_, options| {
            options.mic = Some("n".into());
            options.headphones = Some("b".into());
        });
        rig.wait_for("b");
        rig.play_loop(1);
        // Its streams break before Windows says that it's gone, so both are tried once more.
        rig.host
            .0
            .refused
            .lock()
            .unwrap()
            .insert("n".into(), ErrorKind::DeviceNotAvailable);
        rig.host.0.refuses.store(true, Relaxed);
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        rig.host.break_mic(ErrorKind::DeviceNotAvailable);
        rig.live_for(100);
        rig.host.0.refuses.store(false, Relaxed);
        rig.host.change(|list| {
            list.mics.retain(|mic| mic.id != "n");
            list.headphones.retain(|output| output.id != "b");
        });
        rig.live_until("the others", |_| {
            rig.mic() == Some(("m".into(), true)) && rig.device() == "a"
        });
        assert!((rig.live_for(200).last().unwrap()[0] - 0.35).abs() < 0.001);
        assert_eq!(rig.host.render(480)[479], [0.25; 2]); // it still plays
        assert_eq!(rig.playing(), [1]);
        assert_eq!(rig.host.tries_of(&["in"]), ["in"]);
    }

    #[test]
    fn a_mic_that_needs_4_seconds_to_begin_is_left_alone() {
        let host = FakeHost::default();
        host.0.mic_stands_still.store(true, Relaxed);
        host.0.stands_still.store(true, Relaxed);
        let rig = Rig::start(host, |list, _| list.mics = vec![device("m")]);
        rig.wait_for_the_cable();
        wait_until("the mic", || rig.host.mic() == "m");
        thread::sleep(Duration::from_secs(4));
        assert!(rig.host.tries().len() > 2); // headphones don't get as much time
        rig.host.0.mic_stands_still.store(false, Relaxed);
        rig.live_until("the voice", |heard| {
            heard.last().is_some_and(|x| x[0] > 0.09)
        });
        assert_eq!(rig.host.tries_of(&["m"]), ["m"]);
    }

    #[test]
    fn a_dead_mic_is_opened_again() {
        let rig = Rig::with_a_voice(|_, _| {});
        let started = Instant::now();
        rig.host.0.mic_stands_still.store(true, Relaxed); // and Windows says nothing
        wait_until("another try", || rig.host.tries_of(&["m"]).len() == 2);
        assert!(started.elapsed() < Duration::from_secs(3)); // it has only a second once it works
        rig.host.0.mic_stands_still.store(false, Relaxed);
        rig.live_until("the voice", |heard| {
            heard.last().is_some_and(|x| x[0] > 0.09)
        });
        assert_eq!(rig.host.tries_of(&["a", "in"]), ["in", "a"]);
    }

    #[test]
    fn a_dead_cable_is_opened_again() {
        let rig = Rig::with_a_voice(|_, _| {});
        rig.host.0.cable_stands_still.store(true, Relaxed); // and Windows says nothing
        wait_until("another try", || rig.host.tries_of(&["in"]).len() == 2);
        rig.host.0.cable_stands_still.store(false, Relaxed);
        rig.wait_for_the_cable();
        rig.live_until("the voice", |heard| {
            heard.last().is_some_and(|x| x[0] > 0.09)
        });
        assert_eq!(rig.host.tries_of(&["a", "m"]), ["m", "a"]);
    }

    #[test]
    fn a_mic_only_counts_while_it_is_open() {
        let rig = Rig::with_a_voice(|_, _| {});
        let door = rig.host.0.mic_door.lock().unwrap();
        rig.host.break_mic(ErrorKind::DeviceNotAvailable);
        wait_until("no mic", || rig.mic().is_none());
        drop(door);
        wait_until("the mic", || rig.mic() == Some(("m".into(), false)));
    }

    #[test]
    fn the_mic_comes_in_its_own_format() {
        for (rate, channels) in [(44_100, 1), (16_000, 4)] {
            let host = FakeHost::default();
            let sample = SampleFormat::I16;
            *host.0.format.lock().unwrap() = Some(Format {
                rate,
                channels,
                sample,
            });
            let rig = Rig::start(host, |list, _| list.mics = vec![device("m")]);
            rig.wait_for_the_cable();
            wait_until("the mic", || rig.host.mic() == "m");
            let packet = vec![8_192; rate as usize / 100 * usize::from(channels)];
            let hear = |rig: &Rig| {
                let mut mic = rig.host.0.mic.lock().unwrap();
                (mic.as_mut().unwrap().hear)(Samples::I16(&packet));
            };
            let mut next = Instant::now();
            let mut heard = Vec::new();
            for _ in 0..50 {
                hear(&rig);
                heard.extend(rig.host.render_cable(480).unwrap());
                next += Duration::from_millis(10);
                thread::sleep(next.saturating_duration_since(Instant::now()));
            }
            assert!((heard.last().unwrap()[0] - 0.25).abs() < 0.001, "{rate}");
        }
    }

    #[test]
    fn the_log_names_the_mic_and_the_cable() {
        let rig = Rig::with_a_voice(|list, _| list.mics.truncate(1));
        rig.live_for(1_500); // by then they count as good
        rig.host.break_mic(ErrorKind::DeviceNotAvailable);
        rig.live_until("the mic again", |_| rig.host.tries_of(&["m"]).len() == 2);
        rig.host.change(|list| {
            list.mics.clear();
            list.cable = None;
        });
        rig.live_until("nothing", |_| rig.host.other_notes().len() == 6);
        let lost = cpal::Error::from(ErrorKind::DeviceNotAvailable);
        let notes = [
            "Playing to friends through Device in: 48000 Hz, 2 channels, f32",
            "Listening to Device m: 48000 Hz, 2 channels, f32",
            &format!("Lost Device m: {lost}"),
            "Listening to Device m: 48000 Hz, 2 channels, f32",
            "The cable isn't there",
            "There is no mic",
        ];
        assert_eq!(rig.host.other_notes(), notes);
    }

    #[test]
    fn the_log_says_which_device_has_gone() {
        let rig = Rig::with_a_voice(|_, options| {
            options.mic = Some("n".into());
            options.headphones = Some("b".into());
        });
        rig.wait_for("b");
        // No stream breaks. Only Windows says that both are gone.
        rig.host.change(|list| {
            list.mics.retain(|mic| mic.id != "n");
            list.headphones.retain(|output| output.id != "b");
        });
        rig.live_until("the others", |_| {
            rig.mic() == Some(("m".into(), true)) && rig.device() == "a"
        });
        let notes = [
            "Playing through Device b",
            "Lost Device b: it isn't there any more",
            "Playing through Device a",
        ];
        assert_eq!(rig.host.notes(), notes);
        let notes = [
            "Playing to friends through Device in: 48000 Hz, 2 channels, f32",
            "Listening to Device n: 48000 Hz, 2 channels, f32",
            "Lost Device n: it isn't there any more",
            "Listening to Device m: 48000 Hz, 2 channels, f32",
        ];
        assert_eq!(rig.host.other_notes(), notes);
    }

    #[test]
    fn the_devices_are_those_that_were_there_last() {
        let rig = Rig::with_a_voice(|_, _| {});
        let known = || rig.engine.devices();
        // As Windows has them, and with the mic that it uses as the last real one.
        let mut there = rig.host.0.devices.lock().unwrap().clone();
        there.last_real_mic = Some("m".into());
        assert_eq!(known(), there);
        rig.host.change(|list| list.mics.truncate(1));
        wait_until("the news", || known().mics == [device("m")]);
        // Picking them by hand works for both at once.
        rig.host.change(|list| list.mics.push(device("n")));
        rig.engine.set_devices(Some("n".into()), Some("b".into()));
        rig.wait_for("b");
        wait_until("the mic", || rig.mic() == Some(("n".into(), false)));
        rig.engine.set_devices(None, None);
        rig.wait_for("a");
        wait_until("the mic", || rig.mic() == Some(("m".into(), false)));
    }

    #[test]
    fn the_app_closes_without_a_click_for_friends() {
        let rig = Rig::with_a_voice(|_, _| {});
        rig.add_loop(1);
        rig.engine.press(PadId(1));
        let mut heard = rig.live_for(200);
        let engine = rig.engine.clone();
        let started = Instant::now();
        let closing = thread::spawn(move || engine.shutdown());
        let mut next = Instant::now();
        while let Some(more) = {
            rig.host.talk();
            rig.host.render_cable(480)
        } {
            heard.extend(more);
            next += Duration::from_millis(10);
            thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        closing.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(700));
        assert!(is_about(heard[200 * 48 - 1], 0.35));
        assert_eq!(heard.last(), Some(&[0.0; 2]));
        assert!(is_smooth(&heard[100 * 48..], 0.003));
        assert_eq!(rig.host.mic(), ""); // it's closed too
        assert!(rig.host.stream().is_none());
    }

    /// As when Windows ends the app while it's closing anyway.
    #[test]
    fn a_second_shutdown_comes_back_only_when_all_is_closed() {
        let rig = Rig::with_a_voice(|_, _| {});
        let engine = rig.engine.clone();
        let first = thread::spawn(move || engine.shutdown());
        wait_until("the first one", || {
            rig.engine.status() == AudioStatus::default()
        });
        rig.engine.shutdown();
        assert_eq!(rig.host.mic(), "");
        assert!(rig.host.stream().is_none());
        first.join().unwrap();
    }

    #[test]
    fn shutdown_doesnt_wait_for_a_device_that_hangs() {
        let host = FakeHost::default();
        let door = host.0.door.lock().unwrap();
        let rig = Rig::starting(host.clone(), None);
        wait_until("a try", || !host.tries().is_empty());
        let started = Instant::now();
        rig.engine.shutdown();
        assert!(started.elapsed() < Duration::from_secs(1));

        // When it answers after all, it is closed again without a sound.
        drop(door);
        wait_until("the end of the threads", || {
            let ended = rig.engine.inner.ended.lock().unwrap();
            ended.try_recv() == Err(mpsc::TryRecvError::Disconnected)
        });
        assert!(host.stream().is_none());
        assert_eq!(host.0.played.load(Relaxed), 0);
    }

    #[test]
    fn the_last_clone_shuts_down() {
        fn can_be_shared<T: Clone + Send + Sync + 'static>(_: &T) {}
        let rig = Rig::new();
        can_be_shared(&rig.engine);
        let host = rig.host.clone();
        let clone = rig.engine.clone();
        drop(rig);
        assert!(host.stream().is_some());
        drop(clone);
        assert!(host.stream().is_none());
    }

    // The same without a window: the devices are only open while somebody needs them.

    /// How long the ten minutes take in the tests in which they have to pass.
    const SOON: Duration = Duration::from_millis(300);
    /// `open_now` while everything is needed.
    const ALL: [&str; 3] = ["headphones", "cable", "mic"];
    /// The devices that `hidden` opens for an app, in this order.
    const FOR_AN_APP: [&str; 3] = ["in", "m", "a"];

    #[test]
    fn without_a_window_nothing_opens_until_an_app_listens() {
        let rig = Rig::hidden(|_| {});
        for _ in 0..3 {
            rig.engine.someone_listens(false); // as after every look
            thread::sleep(ROUND);
        }
        assert!(rig.host.0.tries.lock().unwrap().is_empty());
        assert!(rig.host.0.notes.lock().unwrap().is_empty());
        // The listeners look at the cable, so it has to be known.
        assert!(rig.engine.status().cable);
        assert_eq!(rig.engine.devices().cable, Some(cable()));

        rig.engine.someone_listens(true);
        rig.friends_hear(0.1);
        rig.wait_for("a");
        assert_eq!(rig.mic(), Some(("m".into(), false)));
        assert_eq!(*rig.host.0.tries.lock().unwrap(), FOR_AN_APP);
    }

    #[test]
    fn headphones_that_hang_dont_keep_the_voice_waiting() {
        // Neither at a start with the window nor when an app begins to listen without it.
        for window in [true, false] {
            let host = FakeHost::default();
            let door = host.0.door.lock().unwrap();
            let rig = Rig::start(host.clone(), |list, options| {
                list.mics = vec![device("m")];
                options.window = window;
            });
            wait_until("the devices", || !rig.engine.devices().mics.is_empty());
            rig.engine.someone_listens(!window);
            rig.friends_hear(0.1);
            // Nor does what is pressed then keep the friends waiting.
            rig.add_loop(1);
            rig.engine.press(PadId(1));
            rig.friends_hear(0.35);
            assert!(host.stream().is_none());
            drop(door);
            rig.wait_for("a");
        }
    }

    #[test]
    fn a_cable_that_comes_back_doesnt_wait_for_headphones_that_hang() {
        let rig = Rig::with_a_voice(|_, _| {});
        let before = rig.host.0.devices.lock().unwrap().clone();
        rig.host.change(|list| {
            list.headphones.clear();
            list.cable = None;
        });
        rig.wait_until_open(&["mic"]);
        // Windows says nothing when they are back, so only these two are due. The mic has worked
        // all along.
        let door = rig.host.0.door.lock().unwrap();
        *rig.host.0.devices.lock().unwrap() = before;
        rig.friends_hear(0.1);
        assert!(rig.host.stream().is_none());
        drop(door);
        rig.wait_for("a");
    }

    #[test]
    fn the_mic_stays_on_for_a_while_after_the_last_app() {
        let rig = Rig::hidden(|_| {});
        rig.engine.someone_listens(true);
        rig.friends_hear(0.1);
        rig.in_a_hurry();
        // It listens for longer than that.
        for _ in 0..3 {
            thread::sleep(ROUND);
            rig.engine.someone_listens(true);
        }
        assert_eq!(rig.host.open_now(), ALL);
        let before = Instant::now();
        wait_until("everything closed", || {
            rig.engine.someone_listens(false);
            rig.host.open_now().is_empty()
        });
        let took = before.elapsed();
        assert!(took >= SOON, "{took:?}");
        let notes = [
            "Playing through Device a",
            "Device a is closed until it's needed",
        ];
        assert_eq!(rig.host.notes(), notes);
        wait_until("the last line", || rig.host.other_notes().len() == 4);
        let notes = [
            "Playing to friends through Device in: 48000 Hz, 2 channels, f32",
            "Listening to Device m: 48000 Hz, 2 channels, f32",
            "the cable is closed until it's needed",
            "Device m is closed until it's needed",
        ];
        assert_eq!(rig.host.other_notes(), notes);

        // The next app gets the voice again.
        rig.engine.someone_listens(true);
        rig.friends_hear(0.1);
        rig.wait_for("a");
        assert_eq!(rig.mic(), Some(("m".into(), false)));
        assert_eq!(rig.host.tries_of(&FOR_AN_APP), [FOR_AN_APP; 2].concat());
    }

    #[test]
    fn the_window_needs_everything_only_while_it_shows() {
        let rig = Rig::with_a_voice(|_, _| {});
        for _ in 0..3 {
            rig.engine.window_shows(true); // as in every frame
            thread::sleep(ROUND);
        }
        assert_eq!(rig.host.open_now(), ALL);
        // Nobody has listened and nothing has played, so this doesn't take ten minutes.
        rig.engine.window_shows(false);
        rig.wait_until_open(&[]);
        rig.engine.window_shows(true);
        rig.friends_hear(0.1);
        rig.wait_for("a");

        // An app has listened meanwhile, and so it does.
        rig.engine.someone_listens(true);
        rig.engine.window_shows(false);
        rig.engine.someone_listens(false);
        thread::sleep(3 * ROUND);
        assert_eq!(rig.host.open_now(), ALL);
        assert_eq!(rig.host.tries_of(&FOR_AN_APP), [FOR_AN_APP; 2].concat());
    }

    #[test]
    fn the_first_press_opens_the_headphones_and_is_heard_from_its_start() {
        let rig = Rig::hidden(|_| {});
        rig.add_counting(1);
        rig.engine.press(PadId(1));
        rig.wait_for("a");
        rig.wait_for_the_cable();
        assert!(rig.playing().is_empty()); // nothing has come out of them yet
        assert_counts(&rig.host.render(960));
        assert_eq!(rig.playing(), [1]);
        assert_counts(&rig.host.render_cable(960).unwrap());
        assert_eq!(rig.playing(), [1]);
        // Nobody needs the mic for that.
        assert_eq!(*rig.host.0.tries.lock().unwrap(), ["a", "in"]);
    }

    #[test]
    fn a_preview_opens_the_headphones_and_friends_hear_nothing() {
        let rig = Rig::hidden(|_| {});
        rig.add_counting(1);
        rig.engine.preview(PadId(1));
        rig.wait_for("a");
        rig.wait_for_the_cable();
        thread::sleep(BOUNCE);
        assert_eq!(rig.engine.previewing(), Some(PadId(1)));
        assert_counts(&rig.host.render(960));
        assert!(is_silent(&rig.host.render_cable(960).unwrap()));
        assert_eq!(rig.engine.previewing(), Some(PadId(1)));
        assert_eq!(rig.playing(), [1]);
    }

    #[test]
    fn a_press_waits_for_headphones_only_so_long() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        rig.add_loop(2);
        let samples = rig.samples(1);
        rig.host.0.refuses.store(true, Relaxed);
        let pressed = Instant::now();
        rig.engine.press(PadId(1));
        // The friends get it all the same.
        rig.wait_for_the_cable();
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
        assert_eq!(rig.playing(), [1]);
        // After 3 seconds only their mixer has it, besides the pad and this test.
        assert_eq!(Arc::strong_count(&samples), 4);
        wait_until("given up", || Arc::strong_count(&samples) == 3);
        assert!(pressed.elapsed() >= TOO_LATE);
        // The headphones are broken now, and then a press does nothing there. Nor does a preview.
        rig.engine.preview(PadId(2));
        assert_eq!(rig.engine.previewing(), None);
        rig.engine.press(PadId(2));
        rig.host.0.refuses.store(false, Relaxed);
        rig.wait_for("a");
        assert!(is_silent(&rig.host.render(4_800)));
        assert_eq!(rig.host.render_cable(4_800).unwrap()[4_799], [0.5; 2]);
    }

    #[test]
    fn a_device_that_hangs_drops_what_has_waited_too_long_and_takes_the_next_press() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        let door = rig.host.0.door.lock().unwrap();
        rig.engine.press(PadId(1));
        wait_until("a try", || !rig.host.tries().is_empty());
        thread::sleep(TOO_LATE);
        drop(door);
        rig.wait_for("a");
        rig.wait_for_the_cable();
        rig.engine.press(PadId(1));
        assert_eq!(rig.host.render(480)[479], [0.25; 2]); // one of them
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
    }

    #[test]
    fn another_press_while_they_open_is_a_bounce() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        let door = rig.host.0.door.lock().unwrap();
        rig.engine.press(PadId(1));
        wait_until("a try", || !rig.host.tries().is_empty());
        for _ in 0..3 {
            thread::sleep(2 * BOUNCE);
            rig.engine.press(PadId(1));
        }
        drop(door);
        rig.wait_for("a");
        rig.wait_for_the_cable();
        // They are open, but nothing has come out of them yet, and so nothing shows.
        thread::sleep(2 * BOUNCE);
        rig.engine.press(PadId(1));
        assert_eq!(rig.host.render(480)[479], [0.25; 2]); // once
        assert_eq!(rig.host.render_cable(480).unwrap()[479], [0.25; 2]);
        assert_eq!(rig.playing(), [1]);
        // Now it does, and the next press stops it.
        rig.engine.press(PadId(1));
        for _ in 0..2 {
            rig.host.render(4_800);
            rig.host.render_cable(4_800);
        }
        assert!(is_silent(&rig.host.render(480)));
        assert!(is_silent(&rig.host.render_cable(480).unwrap()));
        assert!(rig.playing().is_empty());
    }

    #[test]
    fn a_press_while_they_close_is_neither_lost_nor_heard_twice() {
        // The old stream may still take it.
        for takes_it in [true, false] {
            let rig = Rig::new();
            rig.add_counting(1);
            let mut old = rig.host.stream(); // it can't go while this is held
            rig.engine.window_shows(false);
            wait_until("the decision", || {
                at_desk(&rig.engine.inner.desk, |desk| desk.headphones.rests())
            });
            rig.engine.press(PadId(1));
            let mut heard = Vec::new();
            if takes_it {
                heard.resize(480, [0.0; 2]);
                (old.as_mut().unwrap().fill)(heard.as_flattened_mut());
            }
            drop(old);
            wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
            heard.extend(rig.host.render(960));
            assert_counts(&heard);
            assert_counts(&rig.host.render_cable(960).unwrap());
            assert_eq!(rig.playing(), [1]);
        }
    }

    #[test]
    fn a_press_outlives_tries_that_fail() {
        let rig = Rig::hidden(|_| {});
        rig.add_counting(1);
        rig.host.0.refuses.store(true, Relaxed);
        rig.engine.press(PadId(1));
        wait_until("two tries", || rig.host.tries().len() == 2);
        rig.host.0.refuses.store(false, Relaxed);
        rig.wait_for("a");
        assert_counts(&rig.host.render(960));
    }

    #[test]
    fn a_press_outlives_a_stream_that_breaks_before_its_first_sound() {
        let rig = Rig::hidden(|_| {});
        rig.add_counting(1);
        rig.engine.press(PadId(1));
        rig.wait_for("a");
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        wait_until("a new stream", || rig.host.0.played.load(Relaxed) == 2);
        assert_counts(&rig.host.render(960));
    }

    /// The PC sleeps while a sound plays on the headphones: the supervisor stands still for
    /// longer than sounds wait and than the devices stay open. What it hears first after that is
    /// that their stream is gone.
    fn sleep(rig: &Rig) {
        let door = rig.host.0.mic_door.lock().unwrap();
        rig.engine.someone_listens(true);
        wait_until("a mic that hangs", || !rig.host.tries_of(&["m"]).is_empty());
        rig.engine.someone_listens(false);
        rig.in_a_hurry();
        thread::sleep(TOO_LATE + ROUND);
        rig.host.break_stream(ErrorKind::DeviceNotAvailable);
        drop(door);
        rig.wait_until_open(&[]);
    }

    #[test]
    fn a_loop_from_before_a_sleep_doesnt_come_back() {
        let rig = Rig::hidden(|list| list.cable = None);
        rig.add_loop(1);
        rig.engine.press(PadId(1));
        rig.wait_for("a");
        rig.host.render(480);
        assert_eq!(rig.playing(), [1]);
        sleep(&rig);
        assert!(rig.playing().is_empty());

        rig.add_counting(2);
        rig.engine.press(PadId(2));
        rig.wait_for("a");
        let heard = rig.host.render(960);
        assert_eq!(rig.playing(), [2]);
        assert_counts(&heard);
    }

    #[test]
    fn a_preview_from_before_a_sleep_doesnt_come_back() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        rig.engine.preview(PadId(1));
        rig.wait_for("a");
        rig.wait_for_the_cable();
        rig.host.render(480);
        rig.host.render_cable(480);
        assert_eq!(rig.playing(), [1]);
        sleep(&rig);
        assert!(rig.playing().is_empty());

        rig.engine.window_shows(true);
        rig.wait_for("a");
        assert!(is_silent(&rig.host.render(960)), "the old preview is back");
    }

    #[test]
    fn a_loop_keeps_them_open() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        rig.engine.press(PadId(1));
        rig.wait_for("a");
        rig.wait_for_the_cable();
        rig.host.render(480);
        rig.host.render_cable(480);
        rig.in_a_hurry();
        thread::sleep(SOON + 3 * ROUND);
        assert_eq!(rig.host.open_now(), ["headphones", "cable"]);
        // An app that begins to listen now hears it from the middle, together with the voice.
        rig.engine.someone_listens(true);
        rig.friends_hear(0.35);
        rig.engine.someone_listens(false);
        rig.wait_until_open(&["headphones", "cable"]);
        assert_eq!(rig.playing(), [1]);

        let before = Instant::now();
        rig.engine.press(PadId(1)); // that stops it
        rig.host.render(4_800);
        rig.host.render_cable(4_800);
        assert!(rig.playing().is_empty());
        rig.wait_until_open(&[]);
        let took = before.elapsed();
        assert!(took >= SOON, "{took:?}");
        // The press was alone, and the app came later.
        assert_eq!(*rig.host.0.tries.lock().unwrap(), ["a", "in", "m"]);
    }

    #[test]
    fn devices_that_come_and_go_are_seen_while_all_is_closed() {
        let rig = Rig::hidden(|_| {});
        rig.host.change(|list| {
            list.mics.push(device("k"));
            list.cable = None;
        });
        wait_until("the new list", || rig.engine.devices().mics.len() == 3);
        assert!(!rig.engine.status().cable);
        rig.host.change(|list| {
            list.headphones.remove(0);
            list.cable = Some(cable());
        });
        wait_until("the cable", || rig.engine.status().cable);
        assert_eq!(rig.engine.devices().headphones, [device("b")]);
        rig.engine.set_devices(Some("k".into()), None);
        thread::sleep(3 * ROUND);
        assert!(rig.host.0.tries.lock().unwrap().is_empty());
        assert!(rig.host.0.notes.lock().unwrap().is_empty());

        // What is right by then is what opens.
        rig.engine.someone_listens(true);
        rig.wait_for("b");
        wait_until("the mic", || rig.mic() == Some(("k".into(), false)));
        assert_eq!(*rig.host.0.tries.lock().unwrap(), ["in", "k", "b"]);
    }

    #[test]
    fn a_cable_that_comes_late_is_found_without_news() {
        let rig = Rig::hidden(|list| list.cable = None);
        assert!(!rig.engine.status().cable);
        rig.host.0.devices.lock().unwrap().cable = Some(cable()); // and Windows says nothing
        wait_until("the cable", || rig.engine.status().cable);
        assert_eq!(rig.engine.devices().cable, Some(cable()));
        // Now there is nothing left to look for.
        let looks = rig.host.0.lists.load(Relaxed);
        thread::sleep(3 * FIRST_DELAY + ROUND);
        assert_eq!(rig.host.0.lists.load(Relaxed), looks);
        assert!(rig.host.0.tries.lock().unwrap().is_empty());
        assert!(rig.host.0.notes.lock().unwrap().is_empty());
    }

    #[test]
    fn closed_on_purpose_is_no_trouble() {
        let rig = Rig::with_a_voice(|_, _| {});
        rig.engine.window_shows(false);
        rig.wait_until_open(&[]);
        let ms = Duration::from_millis;
        let later = Instant::now() + ms(60_000);
        let expected = AudioStatus {
            cable: true,
            ..AudioStatus::default()
        };
        assert_eq!(rig.engine.status_at(later), expected);
        assert_eq!(rig.engine.without_mic_at(later), Duration::ZERO);
        thread::sleep(3 * ROUND);
        assert_eq!(rig.host.tries_of(&FOR_AN_APP), FOR_AN_APP);

        // Needed again, the mic brings nothing and the cable takes nothing.
        let before = Instant::now();
        rig.engine.window_shows(true);
        let after = Instant::now();
        rig.wait_until_open(&ALL);
        assert!(!rig.engine.status_at(before + ms(2_998)).cable_stuck);
        assert!(rig.engine.status_at(after + ms(3_001)).cable_stuck);
        assert!(rig.engine.without_mic_at(before + ms(2_998)) < ms(3_000));
        assert!(rig.engine.without_mic_at(after + ms(3_001)) >= ms(3_000));
    }

    #[test]
    fn what_doesnt_open_is_left_alone_while_nobody_needs_it() {
        let rig = Rig::hidden(|list| list.headphones.clear());
        let blocked = ErrorKind::PermissionDenied;
        let refused = &rig.host.0.refused;
        refused.lock().unwrap().insert("m".into(), blocked);
        rig.engine.window_shows(true);
        wait_until("a blocked mic", || rig.engine.status().mic_blocked);
        rig.engine.window_shows(false);
        wait_until("no trouble", || !rig.engine.status().mic_blocked);
        assert!(rig.host.open_now().is_empty());
        let tries = rig.host.tries_of(&["m"]);
        thread::sleep(3 * FIRST_DELAY + ROUND);
        assert_eq!(rig.host.tries_of(&["m"]), tries);
        // The log only tells of what was open.
        assert_eq!(rig.host.notes(), ["There are no headphones or speakers"]);
        let notes = [
            "Playing to friends through Device in: 48000 Hz, 2 channels, f32",
            &format!("Can't open Device m: {}", cpal::Error::from(blocked)),
            "the cable is closed until it's needed",
        ];
        assert_eq!(rig.host.other_notes(), notes);

        // By then that trouble is over, so the log has it at once that the mic works.
        refused.lock().unwrap().clear();
        rig.engine.window_shows(true);
        rig.friends_hear(0.1);
        let notes = rig.host.other_notes();
        let works = "Listening to Device m: 48000 Hz, 2 channels, f32";
        assert_eq!(notes.last().map(String::as_str), Some(works));
    }

    #[test]
    fn it_shuts_down_with_everything_closed() {
        let rig = Rig::hidden(|_| {});
        rig.add_loop(1);
        let started = Instant::now();
        rig.engine.shutdown();
        assert!(started.elapsed() < Duration::from_millis(700)); // nothing hangs here
        assert!(rig.host.0.on_change.lock().unwrap().is_none());
        // Nothing wakes it up any more.
        rig.engine.window_shows(true);
        rig.engine.someone_listens(true);
        rig.engine.press(PadId(1));
        rig.engine.preview(PadId(1));
        assert_eq!(rig.engine.without_mic(), Duration::ZERO);
        assert_eq!(rig.engine.status(), AudioStatus::default());
        assert!(rig.host.0.tries.lock().unwrap().is_empty());
        assert!(rig.host.0.notes.lock().unwrap().is_empty());
    }

    /// Silent, but it opens the real devices, and that includes the mic:
    /// `cargo test -- --ignored the_real_output`.
    #[test]
    #[ignore = "opens the mic and other sound devices"]
    fn the_real_output_opens_plays_silence_and_closes() {
        let folder = tempdir().unwrap();
        let engine = Engine::start(EngineOptions {
            sounds_dir: folder.path().into(),
            mic: None,
            headphones: None,
            last_real_mic: None,
            tone_instead_of_mic: false,
            no_headphones: false,
            window: true,
        });
        engine.shared().soundboard.set(0.0);
        engine.shared().muted.store(true, Relaxed);
        let pad = Pad {
            looped: true,
            volume: 0,
            ..pad_with_wav(folder.path(), 1, 1, &[0; 48_000])
        };
        engine.put_pad(&pad).unwrap();
        wait_until("an output", || engine.status().headphones.is_some());
        engine.press(pad.id);
        wait_until("playing", || !engine.playing().is_empty());
        fs::remove_file(folder.path().join(&pad.file)).unwrap(); // it's in memory
        let ticks = || engine.shared().headphones_ticks.load(Relaxed);
        let before = ticks();
        thread::sleep(Duration::from_secs(2));
        assert!(ticks() > before + 100);
        let started = Instant::now();
        engine.shutdown();
        assert!(started.elapsed() < Duration::from_secs(1));
        let after = ticks();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(ticks(), after);
    }
}
