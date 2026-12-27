//! Reading long sounds from disk while they play. One thread does it for all of them.

use super::RATE;
use crate::log::note;
use hound::WavReader;
use rtrb::{Consumer, Producer, RingBuffer};
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

/// How far a ring reaches ahead, in frames: 2 seconds.
const AHEAD: usize = 2 * RATE as usize;
/// How often the rings are filled up again while something plays.
const ROUND: Duration = Duration::from_millis(250);

/// The part of a file that goes into a ring.
pub(super) struct Part {
    pub path: PathBuf,
    /// The first frame to read.
    pub at: u32,
    /// Where a loop goes back to at `end`.
    pub start: u32,
    pub end: u32,
    pub looped: bool,
}

/// The way to the disk thread. Dropping it ends the thread.
pub(super) struct Disk {
    wanted: mpsc::Sender<(Part, Producer<[i16; 2]>)>,
}

impl Disk {
    /// The thread drops `running` when it ends.
    pub(super) fn start(running: mpsc::Sender<()>) -> Disk {
        let (wanted, parts) = mpsc::channel();
        thread::Builder::new()
            .name("disk".into())
            .spawn(move || {
                let _running = running;
                read_all(&parts);
            })
            .expect("can't start the disk thread");
        Disk { wanted }
    }

    /// Reads this part into the ring whose other end it returns. It never waits for the disk.
    /// The ring is let go at the end of the part, or if the file can't be read.
    pub(super) fn read(&self, part: Part) -> Consumer<[i16; 2]> {
        let (ring, rest) = RingBuffer::new(AHEAD);
        // If the thread is gone, so is the ring's other end, and the sound ends.
        let _ = self.wanted.send((part, ring));
        rest
    }
}

fn read_all(parts: &mpsc::Receiver<(Part, Producer<[i16; 2]>)>) {
    let mut readings: Vec<(Reading, String)> = Vec::new();
    loop {
        // With nothing to read it sleeps until something is wanted.
        let next = if readings.is_empty() {
            parts.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            parts.recv_timeout(ROUND)
        };
        match next {
            Ok((part, ring)) => {
                let file = part.path.file_name().unwrap_or_default();
                let file = file.to_string_lossy().into_owned();
                match Reading::open(part, ring) {
                    Ok(reading) => readings.push((reading, file)),
                    Err(error) => note(format_args!("Can't open \"{file}\": {error}")),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        readings.retain_mut(|(reading, file)| {
            reading.fill().unwrap_or_else(|error| {
                note(format_args!("Can't read on in \"{file}\": {error}"));
                false
            })
        });
    }
}

/// A sound that is being read.
struct Reading {
    file: WavReader<BufReader<File>>,
    part: Part,
    ring: Producer<[i16; 2]>,
}

impl Reading {
    fn open(part: Part, ring: Producer<[i16; 2]>) -> Result<Reading, hound::Error> {
        let mut file = WavReader::open(&part.path)?;
        file.seek(part.at)?;
        Ok(Reading { file, part, ring })
    }

    /// Fills up the ring. Returns false if that was all, or if nobody listens any more.
    fn fill(&mut self) -> Result<bool, hound::Error> {
        if self.ring.is_abandoned() {
            return Ok(false);
        }
        loop {
            let left = self.part.end.saturating_sub(self.part.at) as usize;
            if left == 0 {
                if !self.part.looped || self.part.start >= self.part.end {
                    return Ok(false);
                }
                self.file.seek(self.part.start)?;
                self.part.at = self.part.start;
                continue;
            }
            let count = left.min(self.ring.slots());
            if count == 0 {
                return Ok(true);
            }
            let copied = self.copy(count)?;
            if copied == 0 {
                // The file is shorter than the part.
                return Ok(false);
            }
            self.part.at += copied;
        }
    }

    /// Puts the next frames into the ring, which has room for them. Returns how many there were.
    fn copy(&mut self, count: usize) -> Result<u32, hound::Error> {
        let channels = usize::from(self.file.spec().channels);
        let mut samples = self.file.samples::<i16>().take(count * channels);
        let mut copied = 0;
        while let Some(left) = samples.next() {
            let left = left?;
            let right = if channels == 2 {
                samples.next().unwrap_or(Ok(left))?
            } else {
                left
            };
            let _ = self.ring.push([left, right]);
            copied += 1;
        }
        Ok(copied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::testing::{noise, pad_with_wav};
    use crate::audio::{Frame, MixCommand, Mixer, PlayBoard, Source};
    use crate::library::PadId;
    use std::fs::OpenOptions;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Instant;
    use tempfile::{TempDir, tempdir};

    /// A sound, and what fills its ring if it comes from disk.
    struct Sound {
        source: Source,
        reading: Option<(Reading, TempDir)>,
    }

    /// Frames in the file that the two sources below play a part of.
    const FRAMES: usize = 250_000;

    fn memory_source(start: u32, end: u32) -> Sound {
        let source = Source::Memory {
            samples: noise(2 * FRAMES).into(),
            stereo: true,
            start,
            end,
        };
        Sound {
            source,
            reading: None,
        }
    }

    fn disk_source(start: u32, end: u32) -> Sound {
        let folder = tempdir().unwrap();
        let samples = noise(2 * FRAMES);
        let at = start + RATE;
        let part = Part {
            path: wav(folder.path(), 2, &samples),
            at,
            start,
            end,
            looped: false,
        };
        let (reading, rest) = reading(part, AHEAD);
        let source = Source::Disk {
            head: samples[2 * start as usize..2 * at as usize].into(),
            stereo: true,
            rest,
            frames: end - start,
        };
        Sound {
            source,
            reading: Some((reading, folder)),
        }
    }

    fn wav(folder: &Path, channels: u16, samples: &[i16]) -> PathBuf {
        folder.join(pad_with_wav(folder, 1, channels, samples).file)
    }

    fn reading(part: Part, room: usize) -> (Reading, Consumer<[i16; 2]>) {
        let (ring, rest) = RingBuffer::new(room);
        (Reading::open(part, ring).unwrap(), rest)
    }

    /// All that a mixer makes of the sound.
    fn render_all(mut sound: Sound) -> Vec<Frame> {
        let (mut commands, command_end) = RingBuffer::new(1);
        let (used_end, _used) = RingBuffer::new(1);
        let board = Arc::<PlayBoard>::default();
        let mut mixer = Mixer::new(command_end, used_end, board.clone());
        let start = MixCommand::Start {
            pad: PadId(1),
            source: sound.source,
            gain: 1.0,
            looped: false,
            soft_start: true,
        };
        assert!(commands.push(start).is_ok());

        let mut all = Vec::new();
        loop {
            // The thread has a second for this. Here it is always in time.
            if let Some((reading, _)) = &mut sound.reading
                && !reading.fill().unwrap()
            {
                sound.reading = None;
            }
            let mut block = [[0.0; 2]; 480];
            mixer.render(&mut block, 1.0);
            all.extend(block);
            // The last block is empty, apart from what the limiter had held back.
            if !board.is_playing(PadId(1)) && block.ends_with(&[[0.0; 2]; 96]) {
                return all;
            }
        }
    }

    #[test]
    fn from_disk_sounds_exactly_like_from_memory() {
        let from_memory = render_all(memory_source(12_345, 200_000));
        assert!(from_memory.len() >= 200_000 - 12_345);
        assert!(render_all(disk_source(12_345, 200_000)) == from_memory); // too long to print
    }

    fn take(rest: &mut Consumer<[i16; 2]>, count: usize) -> Vec<[i16; 2]> {
        (0..count).map(|_| rest.pop().unwrap()).collect()
    }

    #[test]
    fn a_loop_goes_back_to_its_start() {
        let folder = tempdir().unwrap();
        let samples = noise(2_000);
        let part = Part {
            path: wav(folder.path(), 2, &samples),
            at: 250,
            start: 100,
            end: 400,
            looped: true,
        };
        let (mut reading, mut rest) = reading(part, 700);
        let frames = samples.as_chunks::<2>().0;
        let round = frames[100..400].iter().copied().cycle();
        let mut wanted = round.skip(150);

        for count in [700, 1, 699, 700] {
            assert!(reading.fill().unwrap());
            let next: Vec<_> = wanted.by_ref().take(count).collect();
            assert_eq!(take(&mut rest, count), next);
        }
        drop(rest);
        assert!(!reading.fill().unwrap()); // nobody listens any more
    }

    #[test]
    fn at_the_end_the_ring_is_let_go() {
        let folder = tempdir().unwrap();
        let samples = noise(1_000);
        let part = Part {
            path: wav(folder.path(), 1, &samples),
            at: 300,
            start: 100,
            end: 900,
            looped: false,
        };
        let (mut reading, mut rest) = reading(part, 400);
        assert!(reading.fill().unwrap());
        let first = take(&mut rest, 400);
        assert!(!reading.fill().unwrap());
        drop(reading);
        let both = [first, take(&mut rest, 200)].concat();
        let on_both_sides: Vec<_> = samples[300..900].iter().map(|&x| [x; 2]).collect();
        assert_eq!(both, on_both_sides);
        assert!(rest.is_empty() && rest.is_abandoned());
    }

    /// Everything until the thread lets the ring go.
    fn collect(mut rest: Consumer<[i16; 2]>) -> Vec<[i16; 2]> {
        let started = Instant::now();
        let mut all = Vec::new();
        loop {
            let gone = rest.is_abandoned();
            while let Ok(frame) = rest.pop() {
                all.push(frame);
            }
            if gone {
                return all;
            }
            assert!(started.elapsed() < Duration::from_secs(20));
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn one_thread_reads_all_sounds() {
        let folder = tempdir().unwrap();
        let samples = noise(150_000); // more than the ring holds
        let path = wav(folder.path(), 1, &samples);
        let (running, ended) = mpsc::channel();
        let disk = Disk::start(running);
        let part = |at, end| Part {
            path: path.clone(),
            at,
            start: 0,
            end,
            looped: false,
        };
        let rests = [(0, 150_000), (50_000, 60_000)].map(|(at, end)| disk.read(part(at, end)));
        let [first, second] = rests.map(collect);
        assert!(first.iter().map(|frame| frame[0]).eq(samples.clone()));
        assert!(
            second
                .iter()
                .map(|frame| frame[1])
                .eq(samples[50_000..60_000].to_vec())
        );

        // Without its handle it ends, also in the middle of a sound.
        let looped = Part {
            looped: true,
            ..part(0, 150_000)
        };
        let rest = disk.read(looped);
        drop(disk);
        let end = ended.recv_timeout(Duration::from_secs(10));
        assert_eq!(end, Err(RecvTimeoutError::Disconnected));
        assert!(rest.is_abandoned());
    }

    #[test]
    fn a_sound_that_cant_be_read_just_ends() {
        let folder = tempdir().unwrap();
        let samples = noise(10_000);
        let path = wav(folder.path(), 1, &samples);
        let (running, _ended) = mpsc::channel();
        let disk = Disk::start(running);
        let part = |path: &Path| Part {
            path: path.into(),
            at: 0,
            start: 0,
            end: 10_000,
            looped: true,
        };
        // Half of it is missing, although its header says otherwise.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(44 + 10_000).unwrap();
        let heard = collect(disk.read(part(&path)));
        assert_eq!(heard.len(), 5_000);
        assert!(collect(disk.read(part(&folder.path().join("gone.wav")))).is_empty());
    }

    /// As when a shorter file has taken its place.
    #[test]
    fn a_loop_in_what_the_file_doesnt_have_ends_and_the_others_go_on() {
        let folder = tempdir().unwrap();
        let path = wav(folder.path(), 1, &noise(1_000));
        let (running, _ended) = mpsc::channel();
        let disk = Disk::start(running);
        let part = |start, end, looped| Part {
            path: path.clone(),
            at: start,
            start,
            end,
            looped,
        };
        assert!(collect(disk.read(part(1_000, 2_000, true))).is_empty());
        assert_eq!(collect(disk.read(part(900, 2_000, true))).len(), 100);
        assert_eq!(collect(disk.read(part(0, 1_000, false))).len(), 1_000);
    }
}
