//! One continuous audio source fed by a playlist.
//!
//! iroh-live listeners lose the audio when a broadcast swaps one file source
//! for the next, so the room never swaps: it publishes one push source and
//! decodes the tracks into it back to back, at one fixed format. Listeners see
//! a single unbroken stream.

use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use iroh_live::{
    media::{AudioFormat, AudioSource, FrameSender, audio},
    moq_net::Timestamp,
};
use rubato::{
    Async, FixedAsync, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction, audioadapter_buffers::direct::SequentialSliceOfVecs,
};
use symphonia::core::{
    codecs::{
        CodecParameters,
        audio::{AudioCodecParameters, AudioDecoderOptions},
    },
    formats::{FormatOptions, Track, probe::Hint},
    io::MediaSourceStream,
    meta::MetadataOptions,
};

/// Every track is converted to this rate, in stereo.
pub const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// 20 ms frames, the size Opus encodes.
const FRAME: usize = RATE as usize / 50;
/// Input frames per resampler call.
const CHUNK: usize = 1024;

/// Starts playing `tracks` forever on its own thread and returns the source to publish.
///
/// `on_track` runs as each track starts, with its index.
pub fn start(
    tracks: Vec<PathBuf>,
    on_track: impl Fn(usize, &Path) + Send + 'static,
) -> AudioSource {
    let format = AudioFormat {
        sample_rate: RATE,
        layout: audio::Layout::Stereo,
    };
    let (sender, source) = AudioSource::push(format);
    thread::Builder::new()
        .name("playlist".into())
        .spawn(move || {
            let mut out = Output::new(sender);
            'forever: loop {
                for (i, track) in tracks.iter().enumerate() {
                    on_track(i, track);
                    match play_track(track, &mut out) {
                        Ok(true) => {}
                        Ok(false) => break 'forever,
                        Err(err) => eprintln!("skipping {}: {err:#}", track.display()),
                    }
                }
            }
        })
        .expect("the playlist thread starts");
    source
}

/// Paces 48 kHz stereo samples out to the source in 20 ms frames.
struct Output {
    sender: FrameSender<audio::Frame>,
    pending: Vec<f32>,
    started: Instant,
    /// Frames sent so far, which is also the timestamp of the next frame.
    sent: u64,
}

impl Output {
    fn new(sender: FrameSender<audio::Frame>) -> Self {
        Self {
            sender,
            pending: Vec::with_capacity(FRAME * CHANNELS * 4),
            started: Instant::now(),
            sent: 0,
        }
    }

}

/// Where converted 48 kHz stereo goes. `Output` in the app; a plain buffer in tests.
trait Sink {
    /// Takes interleaved stereo samples. Returns false once nobody wants more.
    fn write(&mut self, samples: &[f32]) -> bool;
}

impl Sink for Output {
    /// Queues interleaved stereo samples. Returns false once nobody publishes the source.
    fn write(&mut self, samples: &[f32]) -> bool {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= FRAME * CHANNELS {
            let data: Vec<u8> = self
                .pending
                .drain(..FRAME * CHANNELS)
                .flat_map(f32::to_le_bytes)
                .collect();
            let at = Timestamp::from_micros(self.sent * 1_000_000 / u64::from(RATE))
                .expect("within the timestamp range");
            if self.sender.push(audio::Frame::new(at, data.into())).is_err() {
                return false;
            }
            self.sent += FRAME as u64;
            // Real time: the publisher drops audio that runs seconds ahead.
            let due = self.started + Duration::from_micros(self.sent * 1_000_000 / u64::from(RATE));
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                thread::sleep(wait);
            }
        }
        true
    }
}

/// Decodes one track into `out`. Returns false once nobody publishes the source.
fn play_track(path: &Path, out: &mut Output) -> Result<bool> {
    let file = std::fs::File::open(path).context("opening")?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .probe(&hint, stream, FormatOptions::default(), MetadataOptions::default())
        .context("reading the container")?;
    let track: Track = format
        .tracks()
        .iter()
        .find(|t| audio_params(t).is_some())
        .cloned()
        .ok_or_else(|| anyhow!("no audio track"))?;
    let params = audio_params(&track).expect("found by audio_params");
    let input_rate = params.sample_rate.unwrap_or(RATE);
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .context("no decoder for this codec")?;

    let mut stereo = Stereo::new(input_rate)?;
    let mut interleaved = Vec::new();
    while let Some(packet) = format.next_packet().context("reading")? {
        if packet.track_id != track.id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // Skip a corrupt packet and keep playing.
            Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
            Err(err) => return Err(err).context("decoding"),
        };
        let channels = decoded.spec().channels().count().max(1);
        decoded.copy_to_vec_interleaved(&mut interleaved);
        if !stereo.push(&interleaved, channels, out)? {
            return Ok(false);
        }
    }
    stereo.finish(out)
}

fn audio_params(track: &Track) -> Option<&AudioCodecParameters> {
    match track.codec_params.as_ref()? {
        CodecParameters::Audio(params) => Some(params),
        _ => None,
    }
}

/// Converts decoded audio to 48 kHz stereo.
struct Stereo {
    resampler: Option<Async<f32>>,
    /// Input waiting for a full resampler chunk, one buffer per channel.
    input: [Vec<f32>; CHANNELS],
    output: [Vec<f32>; CHANNELS],
    interleaved: Vec<f32>,
}

impl Stereo {
    fn new(input_rate: u32) -> Result<Self> {
        let resampler = if input_rate == RATE {
            None
        } else {
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: Some(0.95),
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: WindowFunction::BlackmanHarris2,
            };
            let ratio = f64::from(RATE) / f64::from(input_rate);
            Some(Async::new_sinc(ratio, 1.0, &params, CHUNK, CHANNELS, FixedAsync::Input)?)
        };
        let out_max = resampler.as_ref().map_or(CHUNK, |r| r.output_frames_max());
        Ok(Self {
            resampler,
            input: [Vec::new(), Vec::new()],
            output: [vec![0.0; out_max], vec![0.0; out_max]],
            interleaved: Vec::new(),
        })
    }

    /// Adds interleaved samples with `channels` channels.
    fn push(&mut self, samples: &[f32], channels: usize, out: &mut impl Sink) -> Result<bool> {
        for frame in samples.chunks_exact(channels) {
            // Mono plays on both sides. Past two channels, keep front left and right.
            let (left, right) = if channels == 1 { (frame[0], frame[0]) } else { (frame[0], frame[1]) };
            self.input[0].push(left);
            self.input[1].push(right);
        }
        self.drain(out, false)
    }

    /// Flushes the end of the track, padded with silence to a whole chunk.
    fn finish(mut self, out: &mut impl Sink) -> Result<bool> {
        if self.resampler.is_some() && !self.input[0].is_empty() {
            let pad = CHUNK - self.input[0].len() % CHUNK;
            for channel in &mut self.input {
                channel.resize(channel.len() + pad, 0.0);
            }
        }
        self.drain(out, true)
    }

    fn drain(&mut self, out: &mut impl Sink, all: bool) -> Result<bool> {
        let Some(resampler) = self.resampler.as_mut() else {
            // Already 48 kHz: interleave and send.
            let frames = self.input[0].len();
            if frames == 0 || (!all && frames < FRAME) {
                return Ok(true);
            }
            self.interleaved.clear();
            for i in 0..frames {
                self.interleaved.push(self.input[0][i]);
                self.interleaved.push(self.input[1][i]);
            }
            self.input.iter_mut().for_each(Vec::clear);
            return Ok(out.write(&self.interleaved));
        };
        while self.input[0].len() >= resampler.input_frames_next() {
            let needed = resampler.input_frames_next();
            let frames_out = self.output[0].len();
            let input = SequentialSliceOfVecs::new(&self.input[..], CHANNELS, needed)?;
            let mut output = SequentialSliceOfVecs::new_mut(&mut self.output[..], CHANNELS, frames_out)?;
            let (used, produced) = resampler.process_into_buffer(&input, &mut output, None)?;
            self.input.iter_mut().for_each(|c| drop(c.drain(..used)));
            self.interleaved.clear();
            for i in 0..produced {
                self.interleaved.push(self.output[0][i]);
                self.interleaved.push(self.output[1][i]);
            }
            if !out.write(&self.interleaved) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects everything written; refuses more once `limit` samples are in.
    struct Collect {
        samples: Vec<f32>,
        limit: usize,
    }

    impl Collect {
        fn new() -> Self {
            Self { samples: Vec::new(), limit: usize::MAX }
        }
    }

    impl Sink for Collect {
        fn write(&mut self, samples: &[f32]) -> bool {
            self.samples.extend_from_slice(samples);
            self.samples.len() < self.limit
        }
    }

    fn left(s: &[f32]) -> Vec<f32> {
        s.iter().step_by(2).copied().collect()
    }

    fn right(s: &[f32]) -> Vec<f32> {
        s.iter().skip(1).step_by(2).copied().collect()
    }

    #[test]
    fn mono_at_48k_plays_on_both_sides_unchanged() {
        let input: Vec<f32> = (0..FRAME + 40).map(|i| i as f32 / 1000.0).collect();
        let mut out = Collect::new();
        let mut stereo = Stereo::new(RATE).unwrap();
        assert!(stereo.push(&input, 1, &mut out).unwrap());
        assert!(stereo.finish(&mut out).unwrap());
        assert_eq!(left(&out.samples), input);
        assert_eq!(right(&out.samples), input);
    }

    #[test]
    fn more_than_two_channels_keeps_front_left_and_right() {
        // Three channels per frame: L, R, and a center that must be dropped.
        let input: Vec<f32> = (0..FRAME).flat_map(|i| [i as f32, -(i as f32), 99.0]).collect();
        let mut out = Collect::new();
        let mut stereo = Stereo::new(RATE).unwrap();
        stereo.push(&input, 3, &mut out).unwrap();
        stereo.finish(&mut out).unwrap();
        assert_eq!(out.samples.len(), FRAME * 2);
        assert!(left(&out.samples).iter().enumerate().all(|(i, &s)| s == i as f32));
        assert!(right(&out.samples).iter().enumerate().all(|(i, &s)| s == -(i as f32)));
    }

    #[test]
    fn a_short_tail_waits_for_finish() {
        let mut out = Collect::new();
        let mut stereo = Stereo::new(RATE).unwrap();
        stereo.push(&[0.5; 100], 1, &mut out).unwrap();
        assert!(out.samples.is_empty(), "less than one frame is held back");
        stereo.finish(&mut out).unwrap();
        assert_eq!(out.samples.len(), 200, "finish flushes the tail");
    }

    #[test]
    fn resampling_44_1k_keeps_length_and_pitch() {
        let input_rate = 44_100;
        let tone = 1_000.0_f32;
        let input: Vec<f32> = (0..input_rate)
            .map(|i| (2.0 * std::f32::consts::PI * tone * i as f32 / input_rate as f32).sin() * 0.5)
            .collect();
        let mut out = Collect::new();
        let mut stereo = Stereo::new(input_rate).unwrap();
        // Feed it in decoder-sized packets, like a real track.
        for packet in input.chunks(1152) {
            stereo.push(packet, 1, &mut out).unwrap();
        }
        stereo.finish(&mut out).unwrap();

        let l = left(&out.samples);
        // One second in, about one second out (plus at most a padded chunk).
        assert!((47_000..=49_200).contains(&l.len()), "got {} frames", l.len());
        // Pitch: count rising zero crossings over the steady middle half second.
        let mid = &l[12_000..36_000];
        let rising = mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((495..=505).contains(&rising), "expected ~500 cycles in 0.5 s, got {rising}");
        assert_eq!(l, right(&out.samples));
    }

    #[test]
    fn stops_when_the_sink_is_gone() {
        let mut out = Collect { samples: Vec::new(), limit: FRAME * 2 };
        let mut stereo = Stereo::new(RATE).unwrap();
        assert!(!stereo.push(&vec![0.0; FRAME * 3], 1, &mut out).unwrap());
    }
}
