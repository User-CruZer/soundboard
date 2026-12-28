//! The pads' sounds, ready to play. Short ones are in memory as a whole. Of the others only the
//! first second is, and the disk has that long to deliver the rest.

use super::disk::{Disk, Part};
use super::{RATE, Source, pad_gain};
use crate::library::{Pad, PadId};
use hound::{SampleFormat, WavReader, WavSpec};
use std::collections::HashMap;
use std::io::{ErrorKind, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Files with more frames than this are read from disk: 30 seconds.
const LONGEST: u32 = 30 * RATE;
/// The frames that are in memory of a sound that is read from disk: 1 second.
const HEAD: u32 = RATE;

/// Why a pad can't be played.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipError {
    /// Its file isn't there.
    Missing,
    /// Its file isn't a sound as the import makes them, or is shorter than the pad says.
    Damaged,
}

/// What is in memory of a file.
struct Sound {
    path: PathBuf,
    stereo: bool,
    /// The frames in the whole file.
    frames: u32,
    /// The frame that `samples` begin with.
    from: u32,
    samples: Arc<[i16]>,
}

impl Sound {
    /// The frames in memory.
    fn loaded(&self) -> u32 {
        (self.samples.len() / if self.stereo { 2 } else { 1 }) as u32
    }

    fn is_whole(&self) -> bool {
        self.loaded() == self.frames
    }

    /// Whether the pad can be played with what is known and loaded already.
    fn is_enough_for(&self, pad: &Pad, path: &Path) -> bool {
        self.path == path && pad.end <= self.frames && (self.is_whole() || self.from == pad.start)
    }
}

/// A pad and its sound.
pub(super) struct Clip {
    pub pad: Pad,
    sound: Sound,
}

impl Clip {
    pub(super) fn gain(&self) -> f32 {
        pad_gain(&self.pad)
    }

    /// The part of the sound that the pad plays, for one output.
    pub(super) fn source(&self, disk: &Disk) -> Source {
        let Clip { pad, sound } = self;
        let samples = sound.samples.clone();
        let stereo = sound.stereo;
        let start = pad.start.saturating_sub(sound.from);
        let end = pad.end.saturating_sub(sound.from);
        if end <= sound.loaded() {
            return Source::Memory {
                samples,
                stereo,
                start,
                end,
            };
        }
        // Here the samples begin with `pad.start`, or they would be the whole file.
        let rest = disk.read(Part {
            path: sound.path.clone(),
            at: sound.from + sound.loaded(),
            start: pad.start,
            end: pad.end,
            looped: pad.looped,
        });
        Source::Disk {
            head: samples,
            stereo,
            rest,
            frames: end,
        }
    }
}

pub(super) struct Clips {
    folder: PathBuf,
    /// The bytes that whole sounds may take in all.
    budget: usize,
    clips: HashMap<PadId, Clip>,
    /// The number of the newest read for each pad, while it's going on.
    reading: HashMap<PadId, u64>,
    reads: u64,
}

/// A pad whose file has to be read first.
pub(super) struct Loading {
    number: u64,
    pad: Pad,
    path: PathBuf,
    /// The bytes that its sound may take.
    room: usize,
}

/// The same after reading it.
pub(super) struct Loaded {
    number: u64,
    pub pad: Pad,
    sound: Result<Sound, ClipError>,
}

impl Clips {
    /// For the sounds in `folder`. It keeps whole ones in memory up to `budget` bytes. Two that
    /// are read at the same time can pass that by one sound.
    pub(super) fn new(folder: PathBuf, budget: usize) -> Clips {
        Clips {
            folder,
            budget,
            clips: HashMap::new(),
            reading: HashMap::new(),
            reads: 0,
        }
    }

    pub(super) fn get(&self, id: PadId) -> Option<&Clip> {
        self.clips.get(&id)
    }

    /// What is in memory of each pad's sound.
    pub(super) fn samples(&self) -> impl Iterator<Item = &Arc<[i16]>> {
        self.clips.values().map(|clip| &clip.sound.samples)
    }

    /// Adds a pad or changes it. If that takes a look at its file, this returns what to read, and
    /// `finish` does the rest. Until then the pad stays as it was.
    pub(super) fn begin(&mut self, pad: &Pad) -> Option<Loading> {
        // From now on, whatever is still being read for this pad is out of date.
        self.reading.remove(&pad.id);
        let path = self.folder.join(&pad.file);
        if let Some(clip) = self.clips.get_mut(&pad.id)
            && clip.sound.is_enough_for(pad, &path)
        {
            clip.pad = pad.clone();
            return None;
        }
        self.reads += 1;
        self.reading.insert(pad.id, self.reads);
        let others = self.clips.values().filter(|clip| clip.pad.id != pad.id);
        let whole = others.filter(|clip| clip.sound.is_whole());
        let used: usize = whole.map(|clip| size_of_val(&*clip.sound.samples)).sum();
        Some(Loading {
            number: self.reads,
            pad: pad.clone(),
            path,
            room: self.budget.saturating_sub(used),
        })
    }

    /// Without its sound, the pad is gone.
    pub(super) fn finish(&mut self, loaded: Loaded) -> Result<(), ClipError> {
        let Loaded { number, pad, sound } = loaded;
        let is_newest = self.reading.get(&pad.id) == Some(&number);
        if is_newest {
            self.remove(pad.id);
        }
        let sound = sound?;
        if is_newest {
            self.clips.insert(pad.id, Clip { pad, sound });
        }
        Ok(())
    }

    pub(super) fn remove(&mut self, id: PadId) {
        self.reading.remove(&id);
        self.clips.remove(&id);
    }
}

impl Loading {
    /// Reads the file. That can take a while, so no lock may be held meanwhile.
    pub(super) fn read(self) -> Loaded {
        let sound = self.sound();
        Loaded {
            number: self.number,
            pad: self.pad,
            sound,
        }
    }

    fn sound(&self) -> Result<Sound, ClipError> {
        let mut file = WavReader::open(&self.path).map_err(|error| match error {
            hound::Error::IoError(error) if error.kind() == ErrorKind::NotFound => {
                ClipError::Missing
            }
            _ => ClipError::Damaged,
        })?;
        let WavSpec {
            channels,
            sample_rate,
            bits_per_sample,
            sample_format,
        } = file.spec();
        let frames = file.duration();
        let is_ours = sample_rate == RATE
            && bits_per_sample == 16
            && sample_format == SampleFormat::Int
            && matches!(channels, 1 | 2);
        if !is_ours || frames < self.pad.end {
            return Err(ClipError::Damaged);
        }

        let bytes = frames as usize * usize::from(channels) * size_of::<i16>();
        let (from, count) = if frames <= LONGEST && bytes <= self.room {
            (0, frames)
        } else {
            // The end has to be there too, whatever the file says about its length.
            if self.pad.end > 0 {
                samples(&mut file, self.pad.end - 1, 1)?;
            }
            let from = self.pad.start.min(frames);
            (from, HEAD.min(frames - from))
        };
        Ok(Sound {
            path: self.path.clone(),
            stereo: channels == 2,
            frames,
            from,
            samples: samples(&mut file, from, count)?,
        })
    }
}

/// These frames of the file.
fn samples<R: Read + Seek>(
    file: &mut WavReader<R>,
    from: u32,
    frames: u32,
) -> Result<Arc<[i16]>, ClipError> {
    file.seek(from).map_err(|_| ClipError::Damaged)?;
    let count = frames as usize * usize::from(file.spec().channels);
    let samples: Result<Vec<_>, _> = file.samples().take(count).collect();
    samples.map(Into::into).map_err(|_| ClipError::Damaged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::testing::{self, noise};
    use hound::WavWriter;
    use std::fs::{self, OpenOptions};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tempfile::{TempDir, tempdir};

    const MB: usize = 1024 * 1024;

    impl Clips {
        /// What the engine does, but without its lock.
        fn put(&mut self, pad: &Pad) -> Result<(), ClipError> {
            match self.begin(pad) {
                Some(loading) => self.finish(loading.read()),
                None => Ok(()),
            }
        }

        fn in_memory(&self, id: PadId) -> bool {
            self.get(id).unwrap().sound.is_whole()
        }
    }

    /// A pad with a stereo sound of this length.
    fn pad_with_wav(dir: &TempDir, id: u64, seconds: f64) -> Pad {
        let samples = noise(2 * (seconds * f64::from(RATE)) as usize);
        testing::pad_with_wav(dir.path(), id, 2, &samples)
    }

    fn frames(sound: &[i16]) -> &[[i16; 2]] {
        sound.as_chunks().0
    }

    #[test]
    fn long_sounds_and_big_libraries_are_read_from_disk() {
        let dir = tempdir().unwrap();
        let mut clips = Clips::new(dir.path().into(), 8 * 1024 * 1024); // the app uses 64 MB
        clips.put(&pad_with_wav(&dir, 1, 29.0)).unwrap(); // seconds, stereo: 5.6 MB
        clips.put(&pad_with_wav(&dir, 2, 31.0)).unwrap(); // over 30 seconds
        clips.put(&pad_with_wav(&dir, 3, 20.0)).unwrap(); // 3.8 MB more would pass the budget
        assert_eq!(
            [1, 2, 3].map(|id| clips.in_memory(PadId(id))),
            [true, false, false]
        );

        // A sound that goes makes room, and one that is put again doesn't count twice.
        clips.remove(PadId(1));
        clips.put(&pad_with_wav(&dir, 4, 29.0)).unwrap();
        let other = Pad {
            file: "1.wav".into(),
            ..pad_with_wav(&dir, 4, 29.0)
        };
        clips.put(&other).unwrap();
        assert!(clips.in_memory(PadId(4)));
    }

    #[test]
    fn only_sounds_like_our_copies_are_played() {
        let dir = tempdir().unwrap();
        let mut clips = Clips::new(dir.path().into(), MB);
        let good = testing::pad_with_wav(dir.path(), 1, 1, &noise(1_000));
        assert_eq!(clips.put(&good), Ok(()));
        let spec = WavReader::open(dir.path().join("1.wav")).unwrap().spec();
        let mut put = |spec: WavSpec| {
            let mut writer = WavWriter::create(dir.path().join("2.wav"), spec).unwrap();
            for _ in 0..1_000 * u32::from(spec.channels) {
                match spec.sample_format {
                    SampleFormat::Int => writer.write_sample(100).unwrap(),
                    SampleFormat::Float => writer.write_sample(0.1).unwrap(),
                }
            }
            writer.finalize().unwrap();
            let pad = Pad {
                id: PadId(2),
                file: "2.wav".into(),
                ..good.clone()
            };
            clips.remove(pad.id);
            clips.put(&pad)
        };
        assert_eq!(put(spec), Ok(()));
        let stereo = WavSpec {
            channels: 2,
            ..spec
        };
        assert_eq!(put(stereo), Ok(()));
        for (channels, sample_rate, bits_per_sample, sample_format) in [
            (3, 48_000, 16, SampleFormat::Int),
            (1, 44_100, 16, SampleFormat::Int),
            (1, 48_000, 8, SampleFormat::Int),
            (1, 48_000, 24, SampleFormat::Int),
            (1, 48_000, 32, SampleFormat::Float),
        ] {
            let other = WavSpec {
                channels,
                sample_rate,
                bits_per_sample,
                sample_format,
            };
            assert_eq!(put(other), Err(ClipError::Damaged), "{other:?}");
        }
    }

    #[test]
    fn a_sound_that_is_gone_cut_off_or_too_short_cant_play() {
        let dir = tempdir().unwrap();
        // With and without room for it in memory.
        for budget in [MB, 0] {
            let mut clips = Clips::new(dir.path().into(), budget);
            let pad = testing::pad_with_wav(dir.path(), 1, 1, &noise(100_000));
            let path = dir.path().join("1.wav");
            let too_short = Pad {
                end: 100_001,
                ..pad.clone()
            };
            clips.put(&pad).unwrap();
            assert_eq!(clips.put(&too_short), Err(ClipError::Damaged));
            assert!(clips.get(pad.id).is_none());

            // The header still promises all of it.
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(44 + 2 * 99_999).unwrap();
            assert_eq!(clips.put(&pad), Err(ClipError::Damaged));
            fs::write(&path, "not a sound").unwrap();
            assert_eq!(clips.put(&pad), Err(ClipError::Damaged));
            fs::remove_file(&path).unwrap();
            assert_eq!(clips.put(&pad), Err(ClipError::Missing));
            assert!(clips.get(pad.id).is_none());
        }
    }

    #[test]
    fn only_a_change_that_needs_the_file_reads_it() {
        let dir = tempdir().unwrap();
        let mut clips = Clips::new(dir.path().into(), MB);
        let short = pad_with_wav(&dir, 1, 2.0);
        let long = pad_with_wav(&dir, 2, 31.0);
        for pad in [&short, &long] {
            clips.put(pad).unwrap();
            fs::remove_file(dir.path().join(&pad.file)).unwrap();
        }
        let changed = |pad: &Pad, start, end| Pad {
            name: "New name".into(),
            volume: 10,
            start,
            end,
            looped: true,
            ..pad.clone()
        };
        let new = changed(&short, 1_000, 2_000);
        assert_eq!(clips.put(&new), Ok(()));
        assert_eq!(clips.get(short.id).unwrap().pad, new);
        // Of the long one only the first second is there, so its start can't move.
        assert_eq!(clips.put(&changed(&long, 0, 90_000)), Ok(()));
        assert_eq!(
            clips.put(&changed(&long, 1, 90_000)),
            Err(ClipError::Missing)
        );
    }

    #[test]
    fn an_older_read_never_undoes_a_newer_change() {
        let dir = tempdir().unwrap();
        let mut clips = Clips::new(dir.path().into(), MB);
        let old = pad_with_wav(&dir, 1, 0.1);
        let new = Pad {
            volume: 10,
            ..old.clone()
        };
        let [first, second, third] = [&old, &new, &old].map(|pad| clips.begin(pad).unwrap());
        assert_eq!(clips.finish(third.read()), Ok(()));
        assert_eq!(clips.put(&new), Ok(())); // needs no reading any more
        assert_eq!(clips.finish(second.read()), Ok(()));
        assert_eq!(clips.finish(first.read()), Ok(()));
        assert_eq!(clips.get(new.id).unwrap().pad, new);

        clips.remove(new.id);
        let late = clips.begin(&new).unwrap();
        clips.remove(new.id);
        assert_eq!(clips.finish(late.read()), Ok(()));
        assert!(clips.get(new.id).is_none());
    }

    #[test]
    fn a_source_has_exactly_the_trimmed_part() {
        let dir = tempdir().unwrap();
        let samples = noise(2 * 100_000);
        let pad = testing::pad_with_wav(dir.path(), 1, 2, &samples);
        let (running, _ended) = mpsc::channel();
        let disk = Disk::start(running);
        let source = |budget: usize, start: u32, end: u32| {
            let mut clips = Clips::new(dir.path().into(), budget);
            let trimmed = Pad {
                start,
                end,
                ..pad.clone()
            };
            clips.put(&trimmed).unwrap();
            clips.get(pad.id).unwrap().source(&disk)
        };
        let part = |samples: &[i16], start: u32, end: u32| {
            frames(samples)[start as usize..end as usize].to_vec()
        };

        // From memory. The second one is only in memory because it is so short.
        for (budget, from, to) in [(MB, 5_000, 95_000), (0, 40_000, 80_000)] {
            let Source::Memory {
                samples: held,
                stereo: true,
                start,
                end,
            } = source(budget, from, to)
            else {
                panic!("not in memory");
            };
            assert_eq!(part(&held, start, end), part(&samples, from, to));
        }

        // From disk: a second in memory, and the rest from the thread.
        let Source::Disk {
            head,
            stereo: true,
            mut rest,
            frames: 90_000,
        } = source(0, 5_000, 95_000)
        else {
            panic!("not from disk");
        };
        while !rest.is_abandoned() {
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(head.len(), 2 * 48_000);
        let mut whole = frames(&head).to_vec();
        whole.extend(std::iter::from_fn(|| rest.pop().ok()));
        assert_eq!(whole, part(&samples, 5_000, 95_000));
    }

    #[test]
    fn an_empty_part_does_no_harm() {
        let dir = tempdir().unwrap();
        let pad = testing::pad_with_wav(dir.path(), 1, 1, &noise(100_000));
        let (running, _ended) = mpsc::channel();
        let disk = Disk::start(running);
        for budget in [MB, 0] {
            for (start, end) in [(0, 0), (50, 50), (60_000, 50_000), (200_000, 100_000)] {
                let mut clips = Clips::new(dir.path().into(), budget);
                let trimmed = Pad {
                    start,
                    end,
                    ..pad.clone()
                };
                assert_eq!(clips.put(&trimmed), Ok(()));
                let source = clips.get(pad.id).unwrap().source(&disk);
                assert!(matches!(source, Source::Memory { start, end, .. } if start >= end));
            }
        }
    }

    #[test]
    fn no_file_name_is_no_sound() {
        let dir = tempdir().unwrap();
        let mut clips = Clips::new(dir.path().into(), MB);
        assert!(clips.put(&Pad::default()).is_err());
    }
}
