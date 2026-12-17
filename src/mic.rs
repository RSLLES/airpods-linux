//! The AirPods' mic as PipeWire sources, with and without noise reduction, fed with the AAC-ELD
//! frames they send over AAP.

use std::f64::consts::TAU;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::Context;
use fdk_aac::dec::{Decoder, Transport};
use log::{info, warn};
use rubato::audioadapter_buffers::direct::SequentialSlice;
use rubato::{Fft, FixedSync, Resampler};
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};

use crate::denoiser::{self, Denoiser};

/// The sources' node names, by which WirePlumber remembers the default input.
pub const DENOISED_NODE_NAME: &str = "airpods_mic";
pub const RAW_NODE_NAME: &str = "airpods_mic_raw";
const RATE: u32 = denoiser::RATE;
const AIRPODS_RATE: usize = 64_000;
const FRAME_SAMPLES: usize = 480;
/// The AirPods send this stream muffled: against the average speech spectrum (ANSI S3.5), it has too
/// much bass for its presence, by about 11 dB. This shelf lifts the treble halfway between evening
/// that out and Apple's call processing, which keeps more bass.
const SHELF_HZ: f64 = 620.0;
const SHELF_DB: f64 = 7.0;
/// The de-esser of Apple's call processing: above the threshold, the band of "s" sounds is lowered
/// 7 dB for every 8 dB it rises, by up to 21 dB.
const DEESSER_HZ: f64 = 5_400.0;
const DEESSER_Q: f64 = 1.0;
const DEESSER_RATIO: f64 = 8.0;
const DEESSER_MAX_CUT_DB: f64 = 21.0;
/// Apple's −36 dBFS, less the 7 dB by which Apple's chain is louder at this point.
const DEESSER_THRESHOLD_DB: f64 = -43.0;
const DEESSER_ATTACK: f64 = 1.0 / (0.005 * RATE as f64);
const DEESSER_RELEASE: f64 = 1.0 / (0.05 * RATE as f64);
/// +12 dB, so that speech comes out about 12 dB louder than sent: the AirPods send this stream about
/// 9 dB quieter than their headset-profile mic.
const GAIN: f64 = 4.0;
/// The limiter's ceiling: a 1 dB margin for the peaks between samples that resampling can reveal,
/// as EBU R 128's −1 dBTP.
const CEILING_DB: f64 = -1.0;
/// 5 ms, FFmpeg alimiter's default attack.
const LOOKAHEAD: usize = RATE as usize / 200;
/// x42 dpl's attack: within e^-10 of its target by the time the peak leaves the look-ahead.
const ATTACK: f64 = 10.0 / LOOKAHEAD as f64;
/// A 50 ms time constant, FFmpeg alimiter's default release.
const RELEASE: f64 = 1.0 / (0.05 * RATE as f64);
/// AAC-ELD, mono, 480-sample frames, coded with the 48 kHz tables although the AirPods send
/// 64,000 samples per second.
const AUDIO_SPECIFIC_CONFIG: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];

/// Two PipeWire sources that play the AirPods' mic while apps record them.
pub struct Mic {
    denoised: Source,
    raw: Source,
    stream: Option<Stream>,
}

/// Which of the sources apps record.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Recorded {
    pub denoised: bool,
    pub raw: bool,
}

/// The AirPods' mic, decoded and resampled to `RATE`.
struct Stream {
    decoder: Decoder,
    resampler: Fft<f32>,
    undecodable_frames: usize,
}

struct Source {
    /// `pw-cli` holding PipeWire's pipe-tunnel module, which reads the FIFO into the source.
    _pw_cli: Child,
    fifo: PathBuf,
    denoise: bool,
    /// Present while an app records the source.
    playback: Option<Playback>,
}

struct Playback {
    /// Opened at the first frame, by when the source's FIFO exists.
    fifo: Option<pipe::Sender>,
    denoiser: Option<Denoiser>,
    shelf: Biquad,
    deesser: Deesser,
    limiter: Limiter,
}

/// A biquad filter from Robert Bristow-Johnson's Audio EQ Cookbook.
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    /// The last two inputs and outputs, latest first.
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    /// A high shelf with slope 1.
    fn high_shelf(hz: f64, db: f64) -> Self {
        let a = 10f64.powf(db / 40.0);
        let (sin, cos) = (TAU * hz / f64::from(RATE)).sin_cos();
        let k = (2.0 * a).sqrt() * sin;
        let a0 = (a + 1.0) - (a - 1.0) * cos + k;
        Self {
            b: [
                a * ((a + 1.0) + (a - 1.0) * cos + k) / a0,
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos) / a0,
                a * ((a + 1.0) + (a - 1.0) * cos - k) / a0,
            ],
            a: [
                2.0 * ((a - 1.0) - (a + 1.0) * cos) / a0,
                ((a + 1.0) - (a - 1.0) * cos - k) / a0,
            ],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    /// A band-pass with a peak gain of 0 dB.
    fn band_pass(hz: f64, q: f64) -> Self {
        let (sin, cos) = (TAU * hz / f64::from(RATE)).sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b: [alpha / a0, 0.0, -alpha / a0],
            a: [-2.0 * cos / a0, (1.0 - alpha) / a0],
            x: [0.0; 2],
            y: [0.0; 2],
        }
    }

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// Lowers the band of "s" sounds while it is loud.
struct Deesser {
    band: Biquad,
    band_power: f64,
    cut_db: f64,
}

impl Deesser {
    fn new() -> Self {
        Self {
            band: Biquad::band_pass(DEESSER_HZ, DEESSER_Q),
            band_power: 0.0,
            cut_db: 0.0,
        }
    }

    fn process(&mut self, sample: f64) -> f64 {
        let band = self.band.process(sample);
        self.band_power += DEESSER_ATTACK * (band * band - self.band_power);
        let sine_amplitude = (2.0 * self.band_power).sqrt();
        let level_db = 20.0 * (sine_amplitude / f64::from(i16::MAX)).log10();
        let target_db = ((level_db - DEESSER_THRESHOLD_DB).max(0.0) * (1.0 - 1.0 / DEESSER_RATIO))
            .min(DEESSER_MAX_CUT_DB);
        self.cut_db = target_db.max(self.cut_db + DEESSER_RELEASE * (target_db - self.cut_db));
        sample + (10f64.powf(-self.cut_db / 20.0) - 1.0) * band
    }
}

/// A look-ahead peak limiter after x42's dpl, Fons Adriaensen's design: the gain falls to what the
/// loudest sample ahead allows before it comes out, and rises back once it has passed.
struct Limiter {
    ceiling: f64,
    /// The samples ahead of the output, oldest at `next`.
    delay_line: [f64; LOOKAHEAD],
    next: usize,
    /// The largest magnitude in the delay line, and for how many more samples it stays there.
    peak: f64,
    peak_lifetime: usize,
    gain: f64,
}

impl Limiter {
    fn new() -> Self {
        Self {
            ceiling: f64::from(i16::MAX) * 10f64.powf(CEILING_DB / 20.0),
            delay_line: [0.0; LOOKAHEAD],
            next: 0,
            peak: 0.0,
            peak_lifetime: LOOKAHEAD,
            gain: 1.0,
        }
    }

    /// Takes a sample and returns the one from `LOOKAHEAD - 1` samples before, limited.
    fn process(&mut self, sample: f64) -> f64 {
        let newest = self.next;
        self.delay_line[newest] = sample;
        self.next = (newest + 1) % LOOKAHEAD;
        if sample.abs() >= self.peak {
            self.peak = sample.abs();
            self.peak_lifetime = LOOKAHEAD;
        } else {
            self.peak_lifetime -= 1;
            if self.peak_lifetime == 0 {
                self.peak = sample.abs();
                self.peak_lifetime = LOOKAHEAD;
                for age in 1..LOOKAHEAD {
                    let magnitude = self.delay_line[(newest + LOOKAHEAD - age) % LOOKAHEAD].abs();
                    if magnitude > self.peak {
                        self.peak = magnitude;
                        self.peak_lifetime = LOOKAHEAD - age;
                    }
                }
            }
        }
        let target = (self.ceiling / self.peak).min(1.0);
        let rate = if target < self.gain { ATTACK } else { RELEASE };
        self.gain += rate * (target - self.gain);
        self.delay_line[self.next] * self.gain
    }
}

impl Mic {
    /// Creates the sources, which disappear with the `Mic`.
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            denoised: Source::new(DENOISED_NODE_NAME, "AirPods mic", true)?,
            raw: Source::new(RAW_NODE_NAME, "AirPods mic (no noise reduction)", false)?,
            stream: None,
        })
    }

    pub fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Plays the stream on the sources that apps record, and keeps it only while one is.
    pub fn follow(&mut self, recorded: Recorded) {
        self.denoised.follow(recorded.denoised);
        self.raw.follow(recorded.raw);
        match (recorded.denoised || recorded.raw, self.streaming()) {
            (true, false) => self.start(),
            (false, true) => self.stop(),
            _ => {}
        }
    }

    /// Prepares a fresh decoder for the frames to come.
    fn start(&mut self) {
        let mut decoder = Decoder::new(Transport::Raw);
        decoder
            .config_raw(&AUDIO_SPECIFIC_CONFIG)
            .expect("the AirPods' AAC-ELD config is valid");
        self.stream = Some(Stream {
            decoder,
            resampler: Fft::new(
                AIRPODS_RATE,
                RATE as usize,
                FRAME_SAMPLES,
                1,
                FixedSync::Both,
            )
            .expect("a frame resamples to a whole number of samples"),
            undecodable_frames: 0,
        });
        info!("AirPods mic streaming");
    }

    /// Ends the stream; frames still in flight are dropped.
    fn stop(&mut self) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        match stream.undecodable_frames {
            0 => info!("AirPods mic stopped"),
            count => warn!("AirPods mic stopped; {count} frames could not be decoded"),
        }
    }

    /// Plays `frames` on the sources that apps record.
    pub fn feed(&mut self, frames: &[&[u8]]) -> io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        let mut pcm = [0i16; FRAME_SAMPLES];
        for frame in frames {
            let decoded = stream
                .decoder
                .fill(frame)
                .and_then(|_| stream.decoder.decode_frame(&mut pcm));
            if decoded.is_err() {
                stream.undecodable_frames += 1;
                continue;
            }
            let samples = pcm.map(f32::from);
            let frame = SequentialSlice::new(&samples, 1, FRAME_SAMPLES).expect("a mono frame");
            let resampled = stream
                .resampler
                .process(&frame, None)
                .expect("the resampler takes a frame at a time")
                .take_data();
            self.denoised.play(&resampled)?;
            self.raw.play(&resampled)?;
        }
        Ok(())
    }
}

impl Source {
    /// Creates the source, which disappears with the `Source`.
    fn new(node_name: &str, description: &str, denoise: bool) -> anyhow::Result<Self> {
        let runtime_dir =
            std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?;
        let fifo = PathBuf::from(runtime_dir).join(format!("{node_name}.fifo"));
        let module_args = format!(
            "{{ tunnel.mode = source pipe.filename = \"{}\" audio.format = S16LE \
             audio.rate = {RATE} audio.channels = 1 audio.position = [ MONO ] \
             stream.props = {{ node.name = {node_name} node.description = \"{description}\" \
             node.virtual = false }} }}",
            fifo.display()
        );
        let pw_cli = Command::new("pw-cli")
            .args([
                "-m",
                "load-module",
                "libpipewire-module-pipe-tunnel",
                &module_args,
            ])
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("running pw-cli for the AirPods mic")?;
        Ok(Self {
            _pw_cli: pw_cli,
            fifo,
            denoise,
            playback: None,
        })
    }

    /// Prepares a fresh playback when an app starts recording the source, and drops it after.
    fn follow(&mut self, recorded: bool) {
        if recorded != self.playback.is_some() {
            self.playback = recorded.then(|| Playback::new(self.denoise));
        }
    }

    /// Plays `samples` while an app records the source, dropping them while PipeWire isn't reading.
    fn play(&mut self, samples: &[f32]) -> io::Result<()> {
        let Some(playback) = &mut self.playback else {
            return Ok(());
        };
        let bytes = playback.process(samples);
        let fifo = match &mut playback.fifo {
            Some(fifo) => fifo,
            fifo @ None => fifo.insert(pipe::OpenOptions::new().open_sender(&self.fifo)?),
        };
        // At most 960 bytes, under PIPE_BUF: each write is whole or fails, never splits a sample.
        match fifo.try_write(&bytes) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            Err(error) => Err(error),
        }
    }
}

impl Playback {
    fn new(denoise: bool) -> Self {
        Self {
            fifo: None,
            denoiser: denoise.then(Denoiser::new),
            shelf: Biquad::high_shelf(SHELF_HZ, SHELF_DB),
            deesser: Deesser::new(),
            limiter: Limiter::new(),
        }
    }

    /// Turns samples at `RATE` into the bytes the source plays.
    fn process(&mut self, samples: &[f32]) -> Vec<u8> {
        let samples = match &mut self.denoiser {
            Some(denoiser) => denoiser.denoise(samples),
            None => samples.to_vec(),
        };
        samples
            .into_iter()
            // `as` saturates at the i16 range.
            .flat_map(|sample| {
                let shelved = self.shelf.process(f64::from(sample));
                let amplified = self.deesser.process(shelved) * GAIN;
                (self.limiter.process(amplified) as i16).to_le_bytes()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shelf's gain on a sine, in dB, once the filter has settled.
    fn shelf_gain_db(hz: f64) -> f64 {
        let mut shelf = Biquad::high_shelf(SHELF_HZ, SHELF_DB);
        let peak = (0..RATE)
            .map(|n| shelf.process((TAU * hz * f64::from(n) / f64::from(RATE)).sin()))
            .skip(RATE as usize / 2)
            .fold(0.0, |peak: f64, y| peak.max(y.abs()));
        20.0 * peak.log10()
    }

    #[test]
    fn shelf_lifts_treble_by_7_db() {
        assert!(shelf_gain_db(50.0).abs() < 0.2);
        assert!((shelf_gain_db(620.0) - 3.5).abs() < 0.2);
        assert!((shelf_gain_db(10_000.0) - 7.0).abs() < 0.2);
    }

    fn sine(hz: f64, dbfs: f64, seconds: f64) -> impl Iterator<Item = f64> {
        let amplitude = f64::from(i16::MAX) * 10f64.powf(dbfs / 20.0);
        let samples = (seconds * f64::from(RATE)) as u32;
        (0..samples).map(move |n| amplitude * (TAU * hz * f64::from(n) / f64::from(RATE)).sin())
    }

    fn peak_dbfs(samples: &[f64]) -> f64 {
        let peak = samples.iter().fold(0.0, |peak: f64, y| peak.max(y.abs()));
        20.0 * (peak / f64::from(i16::MAX)).log10()
    }

    /// How far the de-esser lowers a sine, in dB, once it has settled.
    fn deesser_cut_db(hz: f64, dbfs: f64) -> f64 {
        let mut deesser = Deesser::new();
        let output: Vec<f64> = sine(hz, dbfs, 1.0)
            .map(|sample| deesser.process(sample))
            .collect();
        dbfs - peak_dbfs(&output[output.len() / 2..])
    }

    #[test]
    fn deesser_lowers_only_a_loud_band() {
        assert!(deesser_cut_db(DEESSER_HZ, DEESSER_THRESHOLD_DB - 6.0).abs() < 0.1);
        assert!((deesser_cut_db(DEESSER_HZ, DEESSER_THRESHOLD_DB + 16.0) - 14.0).abs() < 0.1);
        assert!((deesser_cut_db(DEESSER_HZ, -3.0) - DEESSER_MAX_CUT_DB).abs() < 0.1);
        assert!(deesser_cut_db(200.0, -20.0).abs() < 0.1);
    }

    #[test]
    fn limiter_holds_a_burst_under_the_ceiling_then_recovers() {
        let mut limiter = Limiter::new();
        let output: Vec<f64> = sine(1000.0, 12.0, 0.1)
            .chain(sine(1000.0, -6.0, 0.5))
            .map(|sample| limiter.process(sample))
            .collect();
        assert!(peak_dbfs(&output) < CEILING_DB + 0.01);
        let last_10_ms = &output[output.len() - RATE as usize / 100..];
        assert!((peak_dbfs(last_10_ms) + 6.0).abs() < 0.1);
    }

    #[test]
    fn limiter_holds_the_next_peak_when_the_loudest_leaves() {
        let mut limiter = Limiter::new();
        let loudest = 2.0 * f64::from(i16::MAX);
        let mut input = vec![0.0; 2 * LOOKAHEAD];
        input[0] = loudest;
        input[LOOKAHEAD / 2] = 0.99 * loudest;
        let output: Vec<f64> = input
            .iter()
            .map(|&sample| limiter.process(sample))
            .collect();
        assert!(peak_dbfs(&output) < CEILING_DB + 0.01);
    }

    #[test]
    fn limiter_only_delays_sound_under_the_ceiling() {
        let mut limiter = Limiter::new();
        let input: Vec<f64> = sine(1000.0, -2.0, 0.1).collect();
        let output: Vec<f64> = input
            .iter()
            .map(|&sample| limiter.process(sample))
            .collect();
        assert_eq!(
            output[LOOKAHEAD - 1..],
            input[..input.len() + 1 - LOOKAHEAD]
        );
    }
}
