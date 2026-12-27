//! The audio callbacks must never allocate or free memory. Here the mixer, the callbacks of the
//! headphones, the cable and the mic, and the reader of the voice work while any such call ends
//! the test program.

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use cpal::SampleFormat;
use rtrb::RingBuffer;
use soundboard::audio::{
    CableCallback, Format, HeadphonesCallback, MixCommand, Mixer, PlayBoard, Samples, Shared,
    Source, VoiceParams, start_voice, voice_pair, voice_socket,
};
use soundboard::library::PadId;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

fn start(pad: u64, source: Source, looped: bool) -> MixCommand {
    MixCommand::Start {
        pad: PadId(pad),
        source,
        gain: 1.0,
        looped,
        soft_start: pad.is_multiple_of(2),
    }
}

fn memory(frames: u32) -> Source {
    Source::Memory {
        samples: vec![8_000; frames as usize].into(),
        stereo: false,
        start: 0,
        end: frames,
    }
}

#[test]
fn mixing_never_allocates() {
    let (mut commands, command_end) = RingBuffer::new(64);
    // Too small for everything that finishes, so that the mixer has to hold some back.
    let (used_end, mut used) = RingBuffer::new(4);
    let board = Arc::<PlayBoard>::default();
    let mut mixer = Mixer::new(command_end, used_end, board.clone());

    // 32 sounds: ten that end, some too short to outlast a block, looping ones and one from disk.
    for pad in 1..=10 {
        commands.push(start(pad, memory(700), false)).unwrap();
    }
    for pad in 11..=31 {
        commands.push(start(pad, memory(1_000), true)).unwrap();
    }
    let (mut disk, rest) = RingBuffer::new(2_048);
    for _ in 0..2_048 {
        disk.push([4_000, 4_000]).unwrap();
    }
    let long = Source::Disk {
        head: vec![4_000; 500].into(),
        stereo: false,
        rest,
        frames: 100_000,
    };
    commands.push(start(32, long, false)).unwrap();
    let mut out = vec![[0.0; 2]; 480];
    assert_no_alloc(|| mixer.render(&mut out, 0.8));

    // Waiting in the ring: more sounds than there is room for, a broken one and changes.
    for pad in 33..=40 {
        commands.push(start(pad, memory(300), false)).unwrap();
    }
    commands.push(start(41, memory(0), false)).unwrap();
    let pad = PadId(12);
    commands
        .push(MixCommand::SetGain { pad, gain: 0.5 })
        .unwrap();
    let pad = PadId(13);
    commands
        .push(MixCommand::Stop { pad, fade_ms: 20 })
        .unwrap();
    assert_no_alloc(|| {
        for n in 0..100 {
            mixer.render(&mut out, if n < 50 { 0.8 } else { 0.4 });
        }
    });
    assert!(board.is_playing(PadId(14)));

    commands.push(MixCommand::StopAll { fade_ms: 150 }).unwrap();
    let mut handed_back = Vec::with_capacity(64);
    for _ in 0..40 {
        assert_no_alloc(|| mixer.render(&mut out, 0.4));
        while let Ok(source) = used.pop() {
            handed_back.push(source);
        }
    }
    assert_eq!(handed_back.len(), 41);
}

#[test]
fn the_headphones_callback_never_allocates() {
    let (mut commands, command_end) = RingBuffer::new(4);
    let (used_end, _used) = RingBuffer::new(4);
    let mixer = Mixer::new(command_end, used_end, Arc::default());
    let shared = Arc::<Shared>::default();
    let (back, _handed_back) = mpsc::channel();
    let mut callback = HeadphonesCallback::new(mixer, back, shared.clone());

    commands.push(start(1, memory(1_000), true)).unwrap();
    let mut out = vec![0.0; 960];
    assert_no_alloc(|| {
        for _ in 0..10 {
            callback.fill(&mut out);
        }
    });
    assert!(shared.soundboard_peak.take() > 0.2);
    assert_eq!(shared.headphones_ticks.load(Ordering::Relaxed), 10);
}

#[test]
fn the_cable_callback_never_allocates() {
    let (mut commands, command_end) = RingBuffer::new(4);
    let (used_end, mut used) = RingBuffer::new(4);
    let mixer = Mixer::new(command_end, used_end, Arc::default());
    let shared = Arc::<Shared>::default();
    let (mixer_back, mixers) = mpsc::channel();
    let (socket_back, sockets) = mpsc::channel();
    let (mut plug, socket) = voice_socket();
    let mut callback = CableCallback::new(mixer, mixer_back, socket, socket_back, shared.clone());
    let params = VoiceParams {
        gain: 1.0,
        muted: false,
        cleanup: false,
    };

    commands.push(start(1, memory(1_000), true)).unwrap();
    commands.push(start(2, memory(700), false)).unwrap();
    let mut out = vec![0.0; 2 * 12_000];
    let mut loudest: f32 = 0.0;
    // Three mics, one after the other, and the end of the last one before anyone takes the old
    // readers out. At the end the app closes.
    for mic in 0..3 {
        let (mut chain, voice) = voice_pair(48_000);
        plug.plug_in(voice);
        for n in 0..100 {
            chain.push(&[0.4; 480], params, Instant::now());
            let frames = if n % 10 == 9 { 12_000 } else { 480 + n % 3 };
            let out = &mut out[..2 * frames];
            assert_no_alloc(|| callback.fill(out));
            loudest = out.iter().fold(loudest, |loudest, x| loudest.max(*x));
            assert!(used.pop().is_ok() == (mic == 0 && n == 1));
        }
        drop(chain);
        assert_no_alloc(|| (0..10).for_each(|_| callback.fill(&mut out[..960])));
        plug.tidy();
    }
    shared.closing.store(true, Ordering::Relaxed);
    commands.push(MixCommand::StopAll { fade_ms: 30 }).unwrap();
    assert_no_alloc(|| (0..10).for_each(|_| callback.fill(&mut out[..960])));
    assert!(loudest > 0.6, "sounds and voice: {loudest}");
    assert!(out[..960].iter().all(|sample| *sample == 0.0));
    assert_eq!(shared.cable_ticks.load(Ordering::Relaxed), 340);

    // What it holds goes back, and isn't freed there either.
    assert!(mixers.try_recv().is_err() && sockets.try_recv().is_err());
    drop(callback);
    assert!(mixers.try_recv().is_ok() && sockets.try_recv().is_ok());
}

#[test]
fn the_mic_callback_never_allocates() {
    let shared = Arc::<Shared>::default();
    for (sample, tone) in [
        (SampleFormat::F32, false),
        (SampleFormat::I16, false),
        (SampleFormat::I32, true),
    ] {
        let format = Format {
            rate: 44_100,
            channels: 2,
            sample,
        };
        let (running, ended) = mpsc::channel();
        let (mut callback, voice) = start_voice(&format, tone, shared.clone(), running).unwrap();
        let before = shared.voice_ticks.load(Ordering::Relaxed);
        assert_no_alloc(|| {
            // Much more at once than there is room for, whatever the voice thread does.
            for _ in 0..1_000 {
                match sample {
                    SampleFormat::F32 => callback.hear(Samples::F32(&[0.1; 882])),
                    SampleFormat::I16 => callback.hear(Samples::I16(&[3_000; 882])),
                    _ => callback.hear(Samples::I32(&[3_000; 882])),
                }
            }
            callback.hear(Samples::F32(&[]));
        });
        drop(callback);
        // The voice thread takes what it has got, and ends.
        assert!(ended.recv().is_err());
        assert!(shared.voice_ticks.load(Ordering::Relaxed) > before);
        assert!(voice.waiting() > 0);
    }
    assert_eq!(shared.mic_ticks.load(Ordering::Relaxed), 3 * 1_001);
}

#[test]
fn reading_voice_never_allocates() {
    let (mut chain, mut reader) = voice_pair(48_000);
    let params = VoiceParams {
        gain: 1.0,
        muted: false,
        cleanup: false,
    };
    let start = Instant::now();
    let mut out = vec![0.0; 1_000];
    let mut heard = 0;
    // Ten seconds. For a while there is no mic, so that the buffer runs dry. The cable goes away
    // twice, first until the buffer is too full, and then until it overflows.
    for n in 0..1_000 {
        let at = start + Duration::from_millis(10 * n);
        if !(200..220).contains(&n) {
            chain.push(&[0.1; 480], params, at);
        }
        if (400..420).contains(&n) || (500..650).contains(&n) {
            continue;
        }
        let frames = if n < 800 { 480 } else { 1 + n as usize % 960 };
        let out = &mut out[..frames];
        assert_no_alloc(|| reader.read(out, at));
        heard += out.iter().filter(|sample| **sample != 0.0).count();
    }
    assert!(heard > 300_000);
}
