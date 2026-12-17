//! Speech denoising with DeepFilterNet 3: <https://github.com/Rikorose/DeepFilterNet>.

use df::tract::DfTract;
use ndarray::{Axis, aview_mut1, aview1};

pub const RATE: u32 = 48_000;
const BLOCK: usize = 480;
/// DeepFilterNet takes a full scale of ±1, and isolates the AirPods' quiet voice better 9 dB louder.
const INPUT_SCALE: f32 = 2.818_383 / 32_768.0;
/// Keeps the noise 24 dB down rather than removing it, so that pauses don't fall silent.
const NOISE_REDUCTION_DB: f32 = 24.0;

pub struct Denoiser {
    network: DfTract,
    pending: Vec<f32>,
}

impl Denoiser {
    /// Loads DeepFilterNet's built-in model.
    pub fn new() -> Self {
        let mut network = DfTract::default();
        network.set_atten_lim(NOISE_REDUCTION_DB);
        Self {
            network,
            pending: Vec::new(),
        }
    }

    /// Takes samples at `RATE` and the scale of `i16`, and returns the voice of every whole block.
    pub fn denoise(&mut self, samples: &[f32]) -> Vec<f32> {
        self.pending
            .extend(samples.iter().map(|sample| sample * INPUT_SCALE));
        let (blocks, _) = self.pending.as_chunks::<BLOCK>();
        let mut voice = vec![[0.0; BLOCK]; blocks.len()];
        for (noisy, denoised) in blocks.iter().zip(&mut voice) {
            self.network
                .process(
                    aview1(noisy).insert_axis(Axis(0)),
                    aview_mut1(denoised).insert_axis(Axis(0)),
                )
                .expect("DeepFilterNet takes any block");
        }
        self.pending.drain(..voice.len() * BLOCK);
        voice
            .as_flattened()
            .iter()
            .map(|sample| sample / INPUT_SCALE)
            .collect()
    }
}
