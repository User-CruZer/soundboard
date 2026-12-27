//! Playing up to 32 sounds at once inside an audio callback. Nothing here allocates,
//! frees, locks or waits.

use super::{Frame, Limiter, MAX_VOICES, PlayBoard, Playing, RATE};
use crate::library::{Pad, PadId, PressAgain};
use rtrb::{Consumer, Producer};
use std::sync::Arc;

/// Nothing from the sounds gets louder than this: -6 dBFS.
const CEILING: f32 = 0.501_187_2;
/// The fade in of a sound that starts in the middle of its file: 2 ms.
const SOFT_START: u32 = RATE / 500;
/// The fade out at the end of a sound: 5 ms.
const END_FADE: u32 = RATE / 200;
/// How long a changed pad volume takes to arrive: 10 ms.
const GLIDE: u32 = RATE / 100;

/// Where a sound's frames come from.
pub enum Source {
    /// A sound in memory, played from frame `start` up to but not including `end`.
    Memory {
        samples: Arc<[i16]>,
        stereo: bool,
        start: u32,
        end: u32,
    },
    /// A sound read from disk while it plays. `head` is its first part and `rest` goes on
    /// from there, always in stereo. `frames` is the length of one round. For a loop the
    /// other end keeps filling `rest` from the start again.
    Disk {
        head: Arc<[i16]>,
        stereo: bool,
        rest: Consumer<[i16; 2]>,
        frames: u32,
    },
}

pub enum MixCommand {
    Start {
        pad: PadId,
        source: Source,
        gain: f32,
        looped: bool,
        soft_start: bool,
    },
    Stop {
        pad: PadId,
        fade_ms: u16,
    },
    StopAll {
        fade_ms: u16,
    },
    SetGain {
        pad: PadId,
        gain: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressAction {
    Start,
    StartOver,
    Stop,
}

/// What pressing a pad does, given whether its sound is playing.
pub fn press_action(pad: &Pad, playing: bool) -> PressAction {
    if !playing {
        PressAction::Start
    } else if pad.looped {
        PressAction::Stop
    } else {
        match pad.press_again {
            PressAgain::StartOver => PressAction::StartOver,
            PressAgain::Stop => PressAction::Stop,
            PressAgain::Overlap => PressAction::Start,
        }
    }
}

pub struct Mixer {
    commands: Consumer<MixCommand>,
    /// Finished sources go back through this, to be freed elsewhere.
    used: Producer<Source>,
    board: Arc<PlayBoard>,
    voices: [Option<Voice>; MAX_VOICES],
    limiter: Limiter,
    /// The gain of the last block.
    gain: Option<f32>,
    /// How many sounds have started.
    started: u64,
}

impl Mixer {
    pub fn new(
        commands: Consumer<MixCommand>,
        used: Producer<Source>,
        board: Arc<PlayBoard>,
    ) -> Mixer {
        Mixer {
            commands,
            used,
            board,
            voices: [const { None }; MAX_VOICES],
            limiter: Limiter::new(CEILING),
            gain: None,
            started: 0,
        }
    }

    /// Fills `out` with the next frames of everything that plays, `gain` times as loud and
    /// then limited.
    pub fn render(&mut self, out: &mut [Frame], gain: f32) {
        if out.is_empty() {
            return;
        }
        self.hand_back_finished();
        self.obey();

        out.fill([0.0; 2]);
        for voice in self.voices.iter_mut().flatten() {
            voice.mix(out);
        }
        self.hand_back_finished();
        self.show();
        self.board.set_live(true);

        let gain = finite_or_silent(gain);
        let from = self.gain.replace(gain).unwrap_or(gain);
        let length = out.len() as f32;
        for (number, frame) in (1..).zip(out.iter_mut()) {
            // A moved slider glides over the block, so that it doesn't crackle.
            let now = if from == gain {
                gain
            } else {
                from + (gain - from) * (number as f32 / length)
            };
            *frame = frame.map(|x| x * now);
        }
        self.limiter.process(out);
    }

    /// Carries out the commands that are waiting.
    fn obey(&mut self) {
        for _ in 0..self.commands.slots() {
            let playable = match self.commands.peek() {
                Ok(MixCommand::Start { pad, source, .. }) => {
                    Some(*pad != PadId(0) && source.length().is_some())
                }
                Ok(_) => None,
                Err(_) => return,
            };
            // A start that there is no room for waits, and so does all that follows it.
            let place = match playable {
                Some(true) => match self.free_place() {
                    Some(place) => Some(place),
                    None => return,
                },
                Some(false) if self.used.is_full() => return,
                _ => None,
            };
            let Ok(command) = self.commands.pop() else {
                return;
            };
            match command {
                MixCommand::Start {
                    pad,
                    source,
                    gain,
                    looped,
                    soft_start,
                } => match (place, source.length()) {
                    (Some(place), Some(length)) => {
                        self.started += 1;
                        let gain = finite_or_silent(gain);
                        self.voices[place] = Some(Voice {
                            pad,
                            source,
                            length,
                            looped,
                            soft_start,
                            order: self.started,
                            at: 0,
                            played: 0,
                            head_done: false,
                            gain,
                            target: gain,
                            step: 0.0,
                            gliding: 0,
                            fade: None,
                            done: false,
                        });
                    }
                    _ => self.hand_back(source),
                },
                change => self.change(change),
            }
        }
    }

    /// Carries out a command for the sounds that are playing.
    fn change(&mut self, command: MixCommand) {
        match command {
            MixCommand::Start { .. } => {}
            MixCommand::Stop { pad, fade_ms } => {
                self.voices_of(pad).for_each(|voice| voice.stop(fade_ms));
            }
            MixCommand::StopAll { fade_ms } => {
                let voices = self.voices.iter_mut().flatten();
                voices.for_each(|voice| voice.stop(fade_ms));
            }
            MixCommand::SetGain { pad, gain } => {
                let gain = finite_or_silent(gain);
                self.voices_of(pad).for_each(|voice| voice.glide_to(gain));
            }
        }
    }

    /// For when the output has closed, so that only what was still playing carries on with the
    /// next one. Stopped sounds are over, without the rest of their fade. Sounds that it never
    /// got to start won't start any more. This frees memory, so it's not for a callback.
    pub(super) fn output_closed(&mut self) {
        while let Ok(command) = self.commands.pop() {
            self.change(command);
        }
        for voice in self.voices.iter_mut().flatten() {
            voice.done |= voice.fade.is_some();
        }
        self.limiter = Limiter::new(CEILING);
        self.hand_back_finished();
        self.show();
    }

    fn voices_of(&mut self, pad: PadId) -> impl Iterator<Item = &mut Voice> {
        let voices = self.voices.iter_mut().flatten();
        voices.filter(move |voice| voice.pad == pad)
    }

    /// A place for one more sound. If all are taken, a silent sound makes room, or else
    /// one that is fading out, or else the oldest one. `None` if it can't be handed back yet.
    fn free_place(&mut self) -> Option<usize> {
        if let Some(place) = self.voices.iter().position(Option::is_none) {
            return Some(place);
        }
        if self.used.is_full() {
            return None;
        }
        let voices = self.voices.iter().enumerate();
        let (.., place) = voices
            .filter_map(|(place, voice)| {
                let voice = voice.as_ref()?;
                Some((!voice.done, voice.fade.is_none(), voice.order, place))
            })
            .min()?;
        self.take_out(place);
        Some(place)
    }

    fn hand_back_finished(&mut self) {
        for place in 0..MAX_VOICES {
            if self.voices[place].as_ref().is_some_and(|voice| voice.done) {
                self.take_out(place);
            }
        }
    }

    /// Frees the place, unless there is no room to hand its source back.
    fn take_out(&mut self, place: usize) {
        if self.used.is_full() {
            return;
        }
        if let Some(voice) = self.voices[place].take() {
            self.hand_back(voice.source);
        }
    }

    /// Only for when `used` has room. Nobody else fills it, so the push can't fail.
    fn hand_back(&mut self, source: Source) {
        let pushed = self.used.push(source);
        debug_assert!(pushed.is_ok());
    }

    fn show(&self) {
        for (place, voice) in self.voices.iter().enumerate() {
            match voice {
                // A stopped sound leaves the board at once, not after its fade.
                Some(voice) if !voice.done && voice.fade.is_none() => {
                    self.board.show(place, voice.order, voice.playing());
                }
                _ => self.board.clear(place),
            }
        }
    }
}

fn finite_or_silent(gain: f32) -> f32 {
    if gain.is_finite() { gain } else { 0.0 }
}

fn sample(value: i16) -> f32 {
    f32::from(value) / 32_768.0
}

/// The frame at `index`, if the samples go that far.
fn frame_at(samples: &[i16], stereo: bool, index: usize) -> Option<Frame> {
    if stereo {
        let pair = samples.as_chunks::<2>().0.get(index)?;
        Some(pair.map(sample))
    } else {
        samples.get(index).map(|&value| [sample(value); 2])
    }
}

impl Source {
    /// The frames in one round, or `None` if there is nothing that could be played.
    fn length(&self) -> Option<u32> {
        match self {
            Source::Memory {
                samples,
                stereo,
                start,
                end,
            } => {
                let frames = samples.len() / if *stereo { 2 } else { 1 };
                (start < end && *end as usize <= frames).then(|| end - start)
            }
            Source::Disk { frames, .. } => (*frames > 0).then_some(*frames),
        }
    }
}

/// One sound that is playing.
struct Voice {
    pad: PadId,
    source: Source,
    length: u32,
    looped: bool,
    soft_start: bool,
    order: u64,
    /// Frames of this round that have been played.
    at: u32,
    /// Frames played in all, for the soft start.
    played: u32,
    /// A looped long sound has left its head behind.
    head_done: bool,
    gain: f32,
    target: f32,
    step: f32,
    gliding: u32,
    /// Set once the sound has been stopped.
    fade: Option<Fade>,
    /// Silent for good, and waiting to be handed back.
    done: bool,
}

#[derive(Clone, Copy)]
struct Fade {
    level: f32,
    step: f32,
    left: u32,
}

enum Read {
    Frame(Frame),
    /// The disk has not delivered yet.
    Late,
    Over,
}

impl Voice {
    fn stop(&mut self, fade_ms: u16) {
        let left = u32::from(fade_ms) * (RATE / 1_000);
        if left == 0 {
            self.done = true;
        } else if self.fade.is_none_or(|fade| left < fade.left) {
            // From wherever an earlier, slower fade has got to.
            let level = self.fade.map_or(1.0, |fade| fade.level);
            let step = level / (left + 1) as f32;
            self.fade = Some(Fade { level, step, left });
        }
    }

    fn glide_to(&mut self, gain: f32) {
        self.target = gain;
        self.step = (gain - self.gain) / GLIDE as f32;
        self.gliding = GLIDE;
    }

    /// Adds the sound's next frames to `out`.
    fn mix(&mut self, out: &mut [Frame]) {
        for slot in out {
            if self.done {
                return;
            }
            // A change of gain and a stop go on even while the disk is late.
            if self.gliding > 0 {
                self.gliding -= 1;
                self.gain = if self.gliding == 0 {
                    self.target
                } else {
                    self.gain + self.step
                };
            }
            let mut stopping = 1.0;
            if let Some(fade) = &mut self.fade {
                fade.level -= fade.step;
                fade.left -= 1;
                stopping = fade.level;
                self.done = fade.left == 0;
            }
            match self.read() {
                Read::Frame([left, right]) => {
                    let level = self.gain * stopping * self.ends_level();
                    slot[0] += left * level;
                    slot[1] += right * level;
                    self.advance();
                }
                Read::Late => {}
                Read::Over => self.done = true,
            }
        }
    }

    fn read(&mut self) -> Read {
        let at = self.at as usize;
        match &mut self.source {
            Source::Memory {
                samples,
                stereo,
                start,
                ..
            } => frame_at(samples, *stereo, *start as usize + at).map_or(Read::Over, Read::Frame),
            Source::Disk {
                head, stereo, rest, ..
            } => {
                if !self.head_done
                    && let Some(frame) = frame_at(head, *stereo, at)
                {
                    return Read::Frame(frame);
                }
                // Asked before looking, so that nothing sent just before it went is lost.
                let gone = rest.is_abandoned();
                match rest.pop() {
                    Ok(pair) => Read::Frame(pair.map(sample)),
                    Err(_) if gone => Read::Over,
                    Err(_) => Read::Late,
                }
            }
        }
    }

    /// The fade in of a soft start and the fade out of a sound that ends.
    fn ends_level(&self) -> f32 {
        let mut level = 1.0;
        if self.soft_start && self.played < SOFT_START {
            level *= (self.played + 1) as f32 / (SOFT_START + 1) as f32;
        }
        let left = self.length - self.at;
        if !self.looped && left <= END_FADE {
            level *= left as f32 / (END_FADE + 1) as f32;
        }
        level
    }

    fn advance(&mut self) {
        self.played = self.played.saturating_add(1);
        self.at += 1;
        if self.at >= self.length {
            if self.looped {
                self.at = 0;
                self.head_done = true;
            } else {
                self.done = true;
            }
        }
    }

    fn playing(&self) -> Playing {
        Playing {
            pad: self.pad,
            position: self.at as f32 / self.length as f32,
            seconds_left: (self.length - self.at) as f32 / RATE as f32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Frame, MAX_VOICES, PlayBoard, Playing};
    use crate::library::{Pad, PadId, PressAgain};
    use rtrb::{Consumer, Producer, RingBuffer};
    use std::sync::Arc;

    /// How much later the limiter lets everything out.
    const DELAY: usize = 95;

    struct Rig {
        mixer: Mixer,
        commands: Producer<MixCommand>,
        used: Consumer<Source>,
        board: Arc<PlayBoard>,
    }

    impl Rig {
        fn new() -> Rig {
            Rig::with_used_room(64)
        }

        fn with_used_room(room: usize) -> Rig {
            let (commands, command_end) = RingBuffer::new(64);
            let (used_end, used) = RingBuffer::new(room);
            let board = Arc::<PlayBoard>::default();
            Rig {
                mixer: Mixer::new(command_end, used_end, board.clone()),
                commands,
                used,
                board,
            }
        }

        fn send(&mut self, command: MixCommand) {
            self.commands.push(command).unwrap();
        }

        fn begin(&mut self, pad: PadId, source: Source, looped: bool, soft_start: bool) {
            self.send(MixCommand::Start {
                pad,
                source,
                gain: 1.0,
                looped,
                soft_start,
            });
        }

        fn start(&mut self, pad: PadId, source: Source) {
            self.begin(pad, source, false, false);
        }

        fn start_looped(&mut self, pad: PadId, source: Source) {
            self.begin(pad, source, true, false);
        }

        fn start_trimmed(&mut self, pad: PadId, mut source: Source, from: u32, to: u32) {
            if let Source::Memory { start, end, .. } = &mut source {
                (*start, *end) = (from, to);
            }
            self.start(pad, source);
        }

        fn render(&mut self, frames: usize, gain: f32) -> Vec<Frame> {
            let mut out = vec![[9.0, 9.0]; frames];
            self.mixer.render(&mut out, gain);
            out
        }

        fn handed_back(&mut self) -> Vec<Source> {
            std::iter::from_fn(|| self.used.pop().ok()).collect()
        }
    }

    fn pcm(value: f32) -> i16 {
        (value * 32768.0) as i16
    }

    fn samples(value: f32, count: usize) -> Arc<[i16]> {
        vec![pcm(value); count].into()
    }

    fn memory(samples: Arc<[i16]>) -> Source {
        Source::Memory {
            end: samples.len() as u32,
            samples,
            stereo: false,
            start: 0,
        }
    }

    fn steady(value: f32, count: usize) -> Source {
        memory(samples(value, count))
    }

    fn square_wave(value: f32, count: usize) -> Source {
        let wave = (0..count).map(|n| {
            if n / 24 % 2 == 0 {
                pcm(value)
            } else {
                pcm(-value)
            }
        });
        memory(wave.collect())
    }

    /// A sound of `frames` frames with a mono `head` and room for what the disk sends.
    fn disk(head: Arc<[i16]>, frames: u32) -> (Source, Producer<[i16; 2]>) {
        let (producer, rest) = RingBuffer::new(4_096);
        let source = Source::Disk {
            head,
            stereo: false,
            rest,
            frames,
        };
        (source, producer)
    }

    fn feed(producer: &mut Producer<[i16; 2]>, value: f32, count: usize) {
        for _ in 0..count {
            producer.push([pcm(value); 2]).unwrap();
        }
    }

    fn holds(source: &Source, wanted: &Arc<[i16]>) -> bool {
        matches!(source, Source::Memory { samples, .. } if Arc::ptr_eq(samples, wanted))
    }

    fn left(out: &[Frame]) -> Vec<f32> {
        out.iter().map(|frame| frame[0]).collect()
    }

    fn largest_step(values: &[f32]) -> f32 {
        let steps = values.windows(2).map(|pair| (pair[1] - pair[0]).abs());
        steps.fold(0.0, f32::max)
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn ten_full_scale_sounds_never_blast() {
        let mut rig = Rig::new();
        for id in 1..=10 {
            rig.start(PadId(id), square_wave(1.0, 48_000));
        }
        let out = rig.render(48_000, 1.0);
        assert!(out.iter().flatten().all(|s| s.abs() <= 0.502)); // -6 dBFS
        assert!(out.iter().flatten().any(|s| s.abs() > 0.49));
    }

    #[test]
    fn a_gain_of_four_stays_under_the_ceiling() {
        let mut rig = Rig::new();
        rig.start(PadId(1), square_wave(1.0, 48_000));
        let out = rig.render(48_000, 4.0);
        assert!(out.iter().flatten().all(|s| s.abs() <= 0.502));
    }

    #[test]
    fn trims_are_exact() {
        let mut rig = Rig::new();
        rig.start_trimmed(PadId(1), steady(0.25, 1_000), 100, 700);
        let out = rig.render(4_800, 1.0);
        assert_eq!(out.iter().filter(|f| f[0] != 0.0).count(), 600);
    }

    #[test]
    fn a_stereo_sound_keeps_its_sides() {
        let mut rig = Rig::new();
        let pairs: Vec<i16> = [pcm(0.25), pcm(-0.125)].repeat(1_000);
        let source = Source::Memory {
            samples: pairs.into(),
            stereo: true,
            start: 0,
            end: 1_000,
        };
        rig.start(PadId(1), source);
        assert_eq!(rig.render(500, 1.0)[200], [0.25, -0.125]);
    }

    #[test]
    fn a_loop_has_no_gap() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.25, 1_000));
        let out = rig.render(48_000, 1.0);
        assert!(out[96..].iter().all(|f| (f[0] - 0.25).abs() < 0.001));
    }

    #[test]
    fn stop_all_is_silent_after_its_fade() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.25, 1_000));
        rig.render(4_800, 1.0);
        rig.send(MixCommand::StopAll { fade_ms: 150 });
        let out = rig.render(9_600, 1.0);
        assert!(out[7_200 + 96..].iter().all(|f| *f == [0.0, 0.0]));
        assert!(!rig.board.is_playing(PadId(1)));
        assert_eq!(rig.handed_back().len(), 1);
    }

    #[test]
    fn a_soft_start_and_the_end_fade_but_never_to_zero() {
        let mut rig = Rig::new();
        rig.begin(PadId(1), steady(0.25, 1_000), false, true);
        let out = left(&rig.render(2_000, 1.0));
        let heard = &out[DELAY..DELAY + 1_000];
        assert!(close(heard[0], 0.25 / 97.0)); // 2 ms in
        assert!(close(heard[95], 0.25 * 96.0 / 97.0));
        assert_eq!((heard[96], heard[759]), (0.25, 0.25));
        assert!(close(heard[760], 0.25 * 240.0 / 241.0)); // 5 ms out
        assert!(close(heard[999], 0.25 / 241.0));
        assert_eq!(out[DELAY + 1_000], 0.0);
    }

    #[test]
    fn a_stopped_sound_fades_and_leaves_the_board_at_once() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.25, 1_000));
        rig.render(1_000, 1.0);
        rig.send(MixCommand::Stop {
            pad: PadId(1),
            fade_ms: 10,
        });
        let first = left(&rig.render(1, 1.0));
        assert!(!rig.board.is_playing(PadId(1)));
        assert!(rig.handed_back().is_empty()); // still fading
        let out = [first, left(&rig.render(999, 1.0))].concat();
        let faded = &out[DELAY..];
        assert!(close(faded[0], 0.25 * 480.0 / 481.0));
        assert!(close(faded[479], 0.25 / 481.0));
        assert_eq!(faded[480], 0.0);
        assert_eq!(rig.handed_back().len(), 1);
    }

    #[test]
    fn a_shorter_stop_hurries_a_fade_along_without_a_jump() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.25, 1_000));
        rig.render(1_000, 1.0);
        rig.send(MixCommand::StopAll { fade_ms: 1_000 });
        let slow = left(&rig.render(4_800, 1.0));
        rig.send(MixCommand::StopAll { fade_ms: 10 });
        let fast = left(&rig.render(960, 1.0));
        let out = [slow, fast].concat();
        assert!(largest_step(&out[DELAY..]) < 0.25 / 400.0);
        assert!(out[4_800 + DELAY + 480..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn stop_reaches_every_sound_of_the_pad() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.125, 1_000));
        rig.start_looped(PadId(1), steady(0.125, 1_000));
        rig.start_looped(PadId(2), steady(0.0625, 1_000));
        rig.render(1_000, 1.0);
        rig.send(MixCommand::Stop {
            pad: PadId(1),
            fade_ms: 0,
        });
        assert_eq!(rig.render(1_000, 1.0)[999], [0.0625, 0.0625]);
        assert_eq!(rig.handed_back().len(), 2);
        assert!(rig.board.is_playing(PadId(2)));
    }

    #[test]
    fn a_pads_gain_glides_over_10_ms_on_all_its_sounds() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.125, 1_000));
        rig.start_looped(PadId(1), steady(0.125, 1_000));
        let before = left(&rig.render(1_000, 1.0));
        rig.send(MixCommand::SetGain {
            pad: PadId(1),
            gain: 0.5,
        });
        let out = [before, left(&rig.render(1_000, 1.0))].concat();
        assert!(largest_step(&out[DELAY..]) < 0.125 / 480.0 * 1.01);
        assert!(out[1_000 + DELAY + 478] > 0.125);
        assert!(close(out[1_000 + DELAY + 479], 0.125));
        assert!(close(out[1_999], 0.125));
    }

    #[test]
    fn the_first_gain_counts_at_once_and_later_ones_glide_over_their_block() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.125, 1_000));
        let first = left(&rig.render(1_000, 0.5));
        assert_eq!(first[DELAY], 0.0625);
        let second = left(&rig.render(1_000, 0.25));
        let third = left(&rig.render(1_000, 0.25));
        let out = [first, second, third].concat();
        assert!(largest_step(&out[DELAY..]) < 0.125 * 0.25 / 1_000.0 * 1.01);
        assert!(close(out[2_999], 0.03125));
    }

    #[test]
    fn sound_number_33_takes_the_place_of_the_oldest() {
        let mut rig = Rig::new();
        let sounds: Vec<Arc<[i16]>> = (0..34).map(|_| samples(0.01, 1_000)).collect();
        for (id, sound) in (1..).zip(&sounds[..MAX_VOICES]) {
            rig.start_looped(PadId(id), memory(sound.clone()));
        }
        rig.render(100, 1.0);
        rig.start_looped(PadId(33), memory(sounds[32].clone()));
        rig.render(100, 1.0);
        assert!(!rig.board.is_playing(PadId(1)));
        assert!(rig.board.is_playing(PadId(33)));
        let back = rig.handed_back();
        assert!(back.len() == 1 && holds(&back[0], &sounds[0]));

        // A sound that is already fading out goes before an older one.
        rig.send(MixCommand::Stop {
            pad: PadId(5),
            fade_ms: 1_000,
        });
        rig.start_looped(PadId(34), memory(sounds[33].clone()));
        rig.render(100, 1.0);
        assert!(rig.board.is_playing(PadId(2)));
        assert!(rig.board.is_playing(PadId(34)));
        let back = rig.handed_back();
        assert!(back.len() == 1 && holds(&back[0], &sounds[4]));
        assert_eq!(rig.board.snapshot().len(), MAX_VOICES);
    }

    #[test]
    fn a_sound_stopped_without_a_fade_makes_room_before_a_playing_one() {
        let mut rig = Rig::new();
        let sounds: Vec<Arc<[i16]>> = (0..33).map(|_| samples(0.01, 1_000)).collect();
        for (id, sound) in (1..).zip(&sounds[..MAX_VOICES]) {
            rig.start_looped(PadId(id), memory(sound.clone()));
        }
        rig.render(100, 1.0);
        // Both arrive in the same block.
        rig.send(MixCommand::Stop {
            pad: PadId(5),
            fade_ms: 0,
        });
        rig.start_looped(PadId(33), memory(sounds[32].clone()));
        rig.render(100, 1.0);
        assert!(rig.board.is_playing(PadId(1)));
        assert!(rig.board.is_playing(PadId(33)));
        let back = rig.handed_back();
        assert!(back.len() == 1 && holds(&back[0], &sounds[4]));
    }

    #[test]
    fn a_full_used_ring_keeps_finished_sounds_for_later() {
        let mut rig = Rig::with_used_room(1);
        let sounds: Vec<Arc<[i16]>> = (0..3).map(|_| samples(0.1, 10)).collect();
        for (id, sound) in (1..).zip(&sounds) {
            rig.start(PadId(id), memory(sound.clone()));
        }
        rig.render(100, 1.0);
        for (n, sound) in sounds.iter().enumerate() {
            // Nothing is dropped: those not handed over yet are still in the mixer.
            assert!(sounds[n + 1..].iter().all(|s| Arc::strong_count(s) == 2));
            let back = rig.handed_back();
            assert!(back.len() == 1 && holds(&back[0], sound));
            drop(back);
            rig.render(100, 1.0);
        }
        assert!(rig.handed_back().is_empty());
    }

    #[test]
    fn a_start_with_no_free_place_waits_with_everything_behind_it() {
        let mut rig = Rig::with_used_room(1);
        rig.start(PadId(100), steady(0.01, 10));
        rig.render(100, 1.0); // fills the used ring
        for id in 1..=32 {
            rig.start_looped(PadId(id), steady(0.01, 1_000));
        }
        rig.start_looped(PadId(33), steady(0.01, 1_000));
        rig.send(MixCommand::StopAll { fade_ms: 0 });
        rig.render(100, 1.0);
        assert!(!rig.board.is_playing(PadId(33)));
        assert!(rig.board.is_playing(PadId(1))); // StopAll waits behind the start

        assert_eq!(rig.handed_back().len(), 1);
        rig.render(100, 1.0);
        assert!(rig.board.snapshot().is_empty());
        let mut back = 0;
        for _ in 0..40 {
            back += rig.handed_back().len();
            rig.render(1, 1.0);
        }
        assert_eq!(back, 33);
    }

    #[test]
    fn a_late_disk_is_waited_for() {
        let mut rig = Rig::new();
        let (source, mut producer) = disk(samples(0.25, 100), 10_000);
        rig.start(PadId(1), source);
        let first = left(&rig.render(500, 1.0));
        assert_eq!(first.iter().filter(|s| **s != 0.0).count(), 100);
        assert!(rig.board.is_playing(PadId(1)));

        feed(&mut producer, 0.125, 200);
        let second = left(&rig.render(500, 1.0));
        assert!(second[DELAY..DELAY + 200].iter().all(|s| *s == 0.125));
        assert_eq!(second.iter().filter(|s| **s != 0.0).count(), 200);
        let playing = rig.board.snapshot();
        assert!(close(playing[0].position, 0.03));
        assert!(rig.handed_back().is_empty());
    }

    #[test]
    fn only_playing_sounds_carry_on_after_the_output_has_closed() {
        let mut rig = Rig::new();
        for id in 1..=3 {
            rig.start_looped(PadId(id), steady(0.0625, 1_000));
        }
        rig.render(1_000, 1.0);
        rig.send(MixCommand::Stop {
            pad: PadId(2),
            fade_ms: 100,
        });
        rig.render(480, 1.0); // still fading
        rig.send(MixCommand::Stop {
            pad: PadId(3),
            fade_ms: 100,
        });
        rig.start_looped(PadId(4), steady(0.5, 1_000));
        rig.send(MixCommand::SetGain {
            pad: PadId(1),
            gain: 2.0,
        });

        rig.mixer.output_closed();
        assert_eq!(rig.handed_back().len(), 2);
        let playing = rig.board.snapshot();
        assert_eq!(playing.len(), 1);
        assert_eq!(playing[0].pad, PadId(1));

        let out = left(&rig.render(1_000, 1.0));
        assert!(out.iter().all(|&sample| sample < 0.1251)); // nothing of the others is left
        assert!(close(out[999], 0.125)); // the volume still arrives
    }

    #[test]
    fn a_waiting_sound_can_still_be_stopped() {
        let mut rig = Rig::new();
        let (source, _producer) = disk(samples(0.25, 100), 10_000);
        rig.start(PadId(1), source);
        rig.render(500, 1.0);
        rig.send(MixCommand::StopAll { fade_ms: 10 });
        rig.render(500, 1.0);
        assert_eq!(rig.handed_back().len(), 1);
    }

    #[test]
    fn a_sound_ends_when_the_disk_is_gone() {
        let mut rig = Rig::new();
        let (source, mut producer) = disk(samples(0.25, 100), 10_000);
        feed(&mut producer, 0.125, 50);
        drop(producer);
        rig.start_looped(PadId(1), source);
        let out = left(&rig.render(500, 1.0));
        assert_eq!(out.iter().filter(|s| **s != 0.0).count(), 150);
        assert!(!rig.board.is_playing(PadId(1)));
        assert_eq!(rig.handed_back().len(), 1);
    }

    #[test]
    fn a_looped_long_sound_plays_its_head_only_once() {
        let mut rig = Rig::new();
        let (source, mut producer) = disk(samples(0.25, 100), 300);
        feed(&mut producer, 0.125, 200);
        feed(&mut producer, 0.0625, 300);
        rig.start_looped(PadId(1), source);
        let out = left(&rig.render(800, 1.0));
        let heard = &out[DELAY..];
        assert!(heard[..100].iter().all(|s| *s == 0.25));
        assert!(heard[100..300].iter().all(|s| *s == 0.125));
        assert!(heard[300..600].iter().all(|s| *s == 0.0625));
        assert!(heard[600..].iter().all(|s| *s == 0.0)); // waiting for the third round
        assert!(rig.board.is_playing(PadId(1)));
    }

    #[test]
    fn a_long_sound_ends_after_its_length() {
        let mut rig = Rig::new();
        let (source, mut producer) = disk(samples(0.25, 100), 150);
        feed(&mut producer, 0.125, 500);
        rig.start(PadId(1), source);
        let out = left(&rig.render(1_000, 1.0));
        assert_eq!(out.iter().filter(|s| **s != 0.0).count(), 150);
        assert_eq!(rig.handed_back().len(), 1);
    }

    #[test]
    fn the_board_shows_each_pad_once_as_its_newest_sound() {
        let mut rig = Rig::new();
        rig.start_looped(PadId(1), steady(0.1, 1_000));
        rig.render(400, 1.0);
        rig.start_looped(PadId(1), steady(0.1, 2_000));
        rig.render(100, 1.0);
        let playing = rig.board.snapshot();
        assert_eq!(playing.len(), 1);
        let Playing {
            pad,
            position,
            seconds_left,
        } = playing[0];
        assert_eq!(pad, PadId(1));
        assert!(close(position, 0.05));
        assert!(close(seconds_left, 1_900.0 / 48_000.0));

        rig.render(2_000, 1.0); // in its second round now
        assert!(close(rig.board.snapshot()[0].position, 0.05));
    }

    #[test]
    fn broken_sounds_end_at_once() {
        let memory_of = |stereo, start, end, count| Source::Memory {
            samples: samples(0.5, count),
            stereo,
            start,
            end,
        };
        let mut rig = Rig::new();
        let (no_length, _a) = disk(samples(0.5, 100), 0);
        let broken = [
            memory_of(false, 50, 50, 100),
            memory_of(false, 60, 50, 100),
            memory_of(false, 0, 101, 100),
            memory_of(true, 0, 51, 100),
            memory_of(false, u32::MAX, u32::MAX, 100),
            memory_of(false, 0, 0, 0),
            no_length,
        ];
        let count = broken.len();
        for (id, source) in (1..).zip(broken) {
            rig.start_looped(PadId(id), source);
        }
        rig.start_looped(PadId(0), steady(0.5, 100)); // no pad
        rig.mixer.render(&mut [], 1.0);
        let out = rig.render(500, 1.0);
        assert!(out.iter().all(|f| *f == [0.0, 0.0]));
        assert!(rig.board.snapshot().is_empty());
        assert_eq!(rig.handed_back().len(), count + 1);
    }

    #[test]
    fn a_sound_with_nothing_on_disk_or_head_just_ends() {
        let mut rig = Rig::new();
        let (source, producer) = disk(samples(0.5, 0), 100);
        drop(producer);
        rig.start_looped(PadId(1), source);
        rig.render(500, 1.0);
        assert_eq!(rig.handed_back().len(), 1);
    }

    /// Several kinds of sounds and commands, rendered in blocks of the given sizes.
    fn scene(sizes: &[usize]) -> Vec<[u32; 2]> {
        let mut rig = Rig::new();
        let mut sizes = sizes.iter().copied().cycle();
        let mut out = Vec::new();
        let mut run = |rig: &mut Rig, mut frames: usize| {
            while frames > 0 {
                let size = sizes.next().unwrap().min(frames);
                out.extend(rig.render(size, 0.8).iter().map(|f| f.map(f32::to_bits)));
                frames -= size;
            }
        };
        let (long, mut producer) = disk(samples(0.3, 500), 3_000);
        feed(&mut producer, 0.2, 2_500);
        rig.start(PadId(1), square_wave(1.0, 7_000));
        rig.begin(PadId(2), square_wave(0.7, 333), true, true);
        rig.start(PadId(3), long);
        run(&mut rig, 4_000);
        rig.send(MixCommand::SetGain {
            pad: PadId(1),
            gain: 0.3,
        });
        rig.send(MixCommand::Stop {
            pad: PadId(2),
            fade_ms: 40,
        });
        run(&mut rig, 8_000);
        out
    }

    #[test]
    fn the_block_size_changes_nothing() {
        let whole = scene(&[20_000]);
        for sizes in [&[1][..], &[7], &[480], &[1, 1_000, 3, 96, 95]] {
            assert!(scene(sizes) == whole, "blocks of {sizes:?}");
        }
    }

    fn pad(press_again: PressAgain, looped: bool) -> Pad {
        Pad {
            press_again,
            looped,
            ..Pad::default()
        }
    }

    #[test]
    fn pressing_again_does_what_the_pad_says() {
        use PressAgain::{Overlap, StartOver, Stop};
        assert_eq!(
            press_action(&pad(StartOver, false), false),
            PressAction::Start
        );
        assert_eq!(
            press_action(&pad(StartOver, false), true),
            PressAction::StartOver
        );
        assert_eq!(press_action(&pad(Stop, false), true), PressAction::Stop);
        assert_eq!(press_action(&pad(Overlap, false), true), PressAction::Start);
        assert_eq!(press_action(&pad(StartOver, true), true), PressAction::Stop); // a loop always stops
    }
}
