//! The AirPods' mic as a PipeWire source, fed with the AAC-ELD frames they send over AAP.

use std::f64::consts::TAU;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use anyhow::Context;
use fdk_aac::dec::{Decoder, Transport};
use log::{info, warn};
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};

/// The source's node name, by which WirePlumber remembers it as the default input.
pub const NODE_NAME: &str = "airpods_mic";
const RATE: u32 = 64_000;
const FRAME_SAMPLES: usize = 480;
/// The AirPods send this stream muffled: against the average speech spectrum (ANSI S3.5), it has too
/// much bass for its presence, by about 11 dB. A high shelf of +11 dB above 500 Hz evens it out.
const SHELF_HZ: f64 = 500.0;
const SHELF_DB: f64 = 11.0;
/// +9.5 dB, so that speech, which the shelf raises by about 3 dB, comes out 12 dB louder than sent:
/// the AirPods send this stream about 9 dB quieter than their headset-profile mic.
const GAIN: f64 = 3.0;
/// AAC-ELD, mono, 480-sample frames, coded with the 48 kHz tables although the AirPods send
/// 64,000 samples per second.
const AUDIO_SPECIFIC_CONFIG: [u8; 4] = [0xF8, 0xE6, 0x30, 0x00];

/// A PipeWire source that plays the AirPods' mic while they stream it.
pub struct Mic {
    /// `pw-cli` holding PipeWire's pipe-tunnel module, which reads the FIFO into the source.
    _source: Child,
    fifo: PathBuf,
    stream: Option<Stream>,
}

struct Stream {
    decoder: Decoder,
    /// Opened at the first frame, by when the source's FIFO exists.
    fifo: Option<pipe::Sender>,
    shelf: Shelf,
    undecodable_frames: usize,
}

/// The high shelf, as a biquad from Robert Bristow-Johnson's Audio EQ Cookbook, with slope 1.
struct Shelf {
    b: [f64; 3],
    a: [f64; 2],
    /// The last two inputs and outputs, latest first.
    x: [f64; 2],
    y: [f64; 2],
}

impl Shelf {
    fn new() -> Self {
        let a = 10f64.powf(SHELF_DB / 40.0);
        let (sin, cos) = (TAU * SHELF_HZ / f64::from(RATE)).sin_cos();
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

    fn process(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

impl Mic {
    /// Creates the source, which disappears with the `Mic`.
    pub fn new() -> anyhow::Result<Self> {
        let runtime_dir =
            std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is unset")?;
        let fifo = PathBuf::from(runtime_dir).join("airpods-mic.fifo");
        let module_args = format!(
            "{{ tunnel.mode = source pipe.filename = \"{}\" audio.format = S16LE \
             audio.rate = {RATE} audio.channels = 1 audio.position = [ MONO ] \
             stream.props = {{ node.name = {NODE_NAME} node.description = \"AirPods mic\" \
             node.virtual = false }} }}",
            fifo.display()
        );
        let source = Command::new("pw-cli")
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
            _source: source,
            fifo,
            stream: None,
        })
    }

    pub fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Prepares a fresh decoder for the frames to come.
    pub fn start(&mut self) {
        let mut decoder = Decoder::new(Transport::Raw);
        decoder
            .config_raw(&AUDIO_SPECIFIC_CONFIG)
            .expect("the AirPods' AAC-ELD config is valid");
        self.stream = Some(Stream {
            decoder,
            fifo: None,
            shelf: Shelf::new(),
            undecodable_frames: 0,
        });
        info!("AirPods mic streaming");
    }

    /// Ends the stream; frames still in flight are dropped.
    pub fn stop(&mut self) {
        let Some(stream) = self.stream.take() else {
            return;
        };
        match stream.undecodable_frames {
            0 => info!("AirPods mic stopped"),
            count => warn!("AirPods mic stopped; {count} frames could not be decoded"),
        }
    }

    /// Plays `frames` on the source, dropping those that come while PipeWire isn't reading.
    pub fn feed(&mut self, frames: &[&[u8]]) -> io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        let fifo = match &mut stream.fifo {
            Some(fifo) => fifo,
            fifo @ None => fifo.insert(pipe::OpenOptions::new().open_sender(&self.fifo)?),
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
            let bytes: Vec<u8> = pcm
                .iter()
                // `as` saturates at the i16 range.
                .flat_map(|&sample| {
                    ((stream.shelf.process(f64::from(sample)) * GAIN) as i16).to_le_bytes()
                })
                .collect();
            // 960 bytes is under PIPE_BUF: each write is whole or fails, never splits a sample.
            match fifo.try_write(&bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shelf's gain on a sine, in dB, once the filter has settled.
    fn shelf_gain_db(hz: f64) -> f64 {
        let mut shelf = Shelf::new();
        let peak = (0..RATE)
            .map(|n| shelf.process((TAU * hz * f64::from(n) / f64::from(RATE)).sin()))
            .skip(RATE as usize / 2)
            .fold(0.0, |peak: f64, y| peak.max(y.abs()));
        20.0 * peak.log10()
    }

    #[test]
    fn shelf_lifts_treble_by_11_db() {
        assert!(shelf_gain_db(50.0).abs() < 0.2);
        assert!((shelf_gain_db(500.0) - 5.5).abs() < 0.2);
        assert!((shelf_gain_db(10_000.0) - 11.0).abs() < 0.2);
    }
}
