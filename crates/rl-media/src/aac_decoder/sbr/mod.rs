//! SBR (Spectral Band Replication, HE-AAC v1) decoder — ISO/IEC 14496-3 §4.6.18. Our own code;
//! only the standard tables come from libxaac (Apache-2.0; see `sbr_tables.rs`).
//!
//! Flow (per AAC frame, 1024 → 2048 samples per channel):
//! payload parsing (`parse`) → frequency tables (`table`, when the header changes) →
//! dequantization → 32-band QMF analysis (`qmf`) → high band generation from the low band / LPC /
//! patches and envelope adjustment (`hf`) → 64-band QMF synthesis.
//!
//! Scale: the SBR computations are defined on the 16-bit integer scale (envelope dequantization,
//! the `1 + E` denominators). The core output (±1) is multiplied by 32768 before analysis and
//! divided after synthesis. The floating point details (the ε's, limiter, noise/sine order) were
//! chosen to give the same output as ffmpeg's floating point decoder (comparison with reference
//! PCM: `examples/aac_compare.rs`).
//!
//! PS (HE-AAC v2) is not decoded: the PS data is skipped, the single-channel output is duplicated
//! to two channels.

mod hf;
mod parse;
mod qmf;
mod table;

use super::lc::SbrPayload;

/// Envelope adjustment offset (in QMF slots): X_high row `i + 2` ↔ output row `i`.
const ENV_OFFSET: usize = 2;
/// QMF slots in a frame (2 × 16 time slots; 960-sample frames are not supported).
const SLOTS: usize = 32;
/// Slots taken from the previous frame for high band generation (t_HFGen).
const T_HFGEN: usize = 8;

/// Time/frequency grid classes.
const FIXFIX: u8 = 0;
const VARFIX: u8 = 2;

/// Spectrum parameters in the header; if they change, the frequency tables are rebuilt.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct SpectrumParams {
    start: i8,
    stop: i8,
    xover: i8,
    scale: i8,
    alter_scale: i8,
    noise_bands: i8,
}

const EMPTY_SPECTRUM: SpectrumParams = SpectrumParams {
    start: -1,
    stop: -1,
    xover: -1,
    scale: -1,
    alter_scale: -1,
    noise_bands: -1,
};

/// Per-channel SBR data and ongoing state.
#[derive(Clone)]
struct Channel {
    // --- grid ---
    num_env: usize,
    /// `[0]`: frequency resolution of the last envelope of the previous frame; `[1..=num_env]`:
    /// this frame.
    freq_res: [u8; 7],
    num_noise: usize,
    frame_class: u8,
    amp_res: u8,
    t_env: [i32; 8],
    t_env_prev: i32,
    t_q: [i32; 3],
    /// Transient envelope: `[0]` from the previous frame (0 or −1), `[1]` this frame (−1 none).
    e_a: [i32; 2],
    // --- data ---
    df_env: [bool; 5],
    df_noise: [bool; 2],
    /// `[0]` this frame, `[1]` previous frame.
    invf: [[u8; 5]; 2],
    env_q: [[i32; 48]; 6],
    noise_q: [[i32; 5]; 3],
    env: [[f32; 48]; 6],
    noise: [[f32; 5]; 3],
    has_harmonic: bool,
    harmonic: [u8; 48],
    s_index: [[u8; 48]; 8],
    bw: [f32; 5],
    // --- signal state ---
    /// Analysis input buffer: 288 old + 1024 new samples (on the 32768 scale).
    analysis: Vec<f32>,
    /// QMF analysis output W[buffer][slot][band] (real, imaginary); two frames alternating.
    w: Vec<[[[f32; 2]; 32]; SLOTS]>,
    ypos: usize,
    /// Adjusted high band Y[buffer][row][band]; two frames alternating.
    y: Vec<[[[f32; 2]; 64]; 38]>,
    g_temp: [[f32; 48]; 42],
    q_temp: [[f32; 48]; 42],
    noise_index: usize,
    sine_index: usize,
    /// Synthesis buffer v (1280).
    synthesis: Vec<f32>,
}

impl Channel {
    fn new() -> Self {
        Channel {
            num_env: 0,
            freq_res: [0; 7],
            num_noise: 0,
            frame_class: 0,
            amp_res: 0,
            t_env: [0; 8],
            t_env_prev: 0,
            t_q: [0; 3],
            e_a: [0, -1],
            df_env: [false; 5],
            df_noise: [false; 2],
            invf: [[0; 5]; 2],
            env_q: [[0; 48]; 6],
            noise_q: [[0; 5]; 3],
            env: [[0.0; 48]; 6],
            noise: [[0.0; 5]; 3],
            has_harmonic: false,
            harmonic: [0; 48],
            s_index: [[0; 48]; 8],
            bw: [0.0; 5],
            analysis: vec![0.0; 288 + 1024],
            w: vec![[[[0.0; 2]; 32]; SLOTS]; 2],
            ypos: 0,
            y: vec![[[[0.0; 2]; 64]; 38]; 2],
            g_temp: [[0.0; 48]; 42],
            q_temp: [[0.0; 48]; 42],
            noise_index: 0,
            sine_index: 0,
            synthesis: vec![0.0; 1280],
        }
    }

    /// Clears the signal buffers (seeking); the parametric state is kept.
    fn clear_buffers(&mut self) {
        self.analysis.fill(0.0);
        self.w.fill([[[0.0; 2]; 32]; SLOTS]);
        self.y.fill([[[0.0; 2]; 64]; 38]);
        self.g_temp = [[0.0; 48]; 42];
        self.q_temp = [[0.0; 48]; 42];
        self.synthesis.fill(0.0);
    }
}

/// SBR state of the last frame (diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SbrDiag {
    pub started: bool,
    /// amp_res, start, stop, xover, freq_scale, alter_scale, noise_bands, limiter_bands,
    /// limiter_gains, interpol_freq, smoothing_mode.
    pub header: [i8; 11],
    pub kx: usize,
    pub m: usize,
    pub n: [usize; 2],
    pub n_q: usize,
    pub n_lim: usize,
    pub num_patches: usize,
    pub coupled: bool,
    /// Grid class and envelope count of the 1st channel.
    pub frame_class: u8,
    pub num_env: usize,
    pub harmonic: bool,
    pub transient: bool,
}

/// SBR decoder of a single channel element (SCE or CPE).
pub struct SbrDecoder {
    /// SBR (output) sample rate = 2 × core.
    sample_rate: u32,
    started: bool,
    reset_flag: bool,
    ready_for_dequant: bool,
    kx_m_pushed: bool,
    /// Whether the element of the last payload was a CPE.
    paired: bool,
    spectrum: SpectrumParams,
    header_amp_res: u8,
    limiter_bands: u8,
    limiter_gains: u8,
    interpol_freq: bool,
    smoothing_mode: bool,
    coupled: bool,
    // --- frequency tables ---
    k: [usize; 3],
    /// `[0]` previous frame, `[1]` this frame.
    kx: [usize; 2],
    m: [usize; 2],
    n_master: usize,
    f_master: [usize; 49],
    /// `n[0]` low, `n[1]` high resolution band count.
    n: [usize; 2],
    n_q: usize,
    n_lim: usize,
    f_low: [usize; 25],
    f_high: [usize; 49],
    f_noise: [usize; 6],
    f_lim: [usize; 30],
    num_patches: usize,
    patch_bands: [usize; 6],
    patch_start: [usize; 6],
    // --- work area ---
    x_low: Vec<[[f32; 2]; 40]>,
    x_high: Vec<[[f32; 2]; 40]>,
    /// Synthesis input X[channel][row][band] (real, imaginary).
    x: Vec<[[[f32; 2]; 64]; 38]>,
    alpha0: [[f32; 2]; 64],
    alpha1: [[f32; 2]; 64],
    e_orig: [[f32; 48]; 7],
    q_mapped: [[f32; 48]; 7],
    s_mapped: [[u8; 48]; 7],
    e_curr: [[f32; 48]; 7],
    q_m: [[f32; 48]; 7],
    s_m: [[f32; 48]; 7],
    gain: [[f32; 48]; 7],
    channels: [Channel; 2],
}

impl SbrDecoder {
    /// `core_rate`: sample rate of the AAC-LC core; the output is twice this.
    pub fn new(core_rate: u32) -> Box<Self> {
        let mut s = Box::new(SbrDecoder {
            sample_rate: core_rate * 2,
            started: false,
            reset_flag: false,
            ready_for_dequant: false,
            kx_m_pushed: false,
            paired: false,
            spectrum: EMPTY_SPECTRUM,
            header_amp_res: 0,
            limiter_bands: 0,
            limiter_gains: 0,
            interpol_freq: false,
            smoothing_mode: false,
            coupled: false,
            k: [0; 3],
            kx: [32; 2],
            m: [0; 2],
            n_master: 0,
            f_master: [0; 49],
            n: [0; 2],
            n_q: 0,
            n_lim: 0,
            f_low: [0; 25],
            f_high: [0; 49],
            f_noise: [0; 6],
            f_lim: [0; 30],
            num_patches: 0,
            patch_bands: [0; 6],
            patch_start: [0; 6],
            x_low: vec![[[0.0; 2]; 40]; 32],
            x_high: vec![[[0.0; 2]; 40]; 64],
            x: vec![[[[0.0; 2]; 64]; 38]; 2],
            alpha0: [[0.0; 2]; 64],
            alpha1: [[0.0; 2]; 64],
            e_orig: [[0.0; 48]; 7],
            q_mapped: [[0.0; 48]; 7],
            s_mapped: [[0; 48]; 7],
            e_curr: [[0.0; 48]; 7],
            q_m: [[0.0; 48]; 7],
            s_m: [[0.0; 48]; 7],
            gain: [[0.0; 48]; 7],
            channels: [Channel::new(), Channel::new()],
        });
        s.turn_off();
        s
    }

    /// Output sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Seeking: drop the signal history (the header and tables are kept; ffmpeg does not clear
    /// the SBR header on seek either — the header may not come in every frame).
    pub fn reset(&mut self) {
        for k in &mut self.channels {
            k.clear_buffers();
        }
        self.x_high.fill([[0.0; 2]; 40]);
    }

    /// Diagnostics: SBR state of the last frame (for the comparison tool and tests).
    pub fn diag(&self) -> SbrDiag {
        let k = &self.channels[0];
        SbrDiag {
            started: self.started,
            header: [
                self.header_amp_res as i8,
                self.spectrum.start,
                self.spectrum.stop,
                self.spectrum.xover,
                self.spectrum.scale,
                self.spectrum.alter_scale,
                self.spectrum.noise_bands,
                self.limiter_bands as i8,
                self.limiter_gains as i8,
                i8::from(self.interpol_freq),
                i8::from(self.smoothing_mode),
            ],
            kx: self.kx[1],
            m: self.m[1],
            n: self.n,
            n_q: self.n_q,
            n_lim: self.n_lim,
            num_patches: self.num_patches,
            coupled: self.coupled,
            frame_class: k.frame_class,
            num_env: k.num_env,
            harmonic: self.channels.iter().any(|k| k.has_harmonic),
            transient: k.e_a[1] >= 0,
        }
    }

    /// Puts SBR into pure upsampling mode (until the next header).
    fn turn_off(&mut self) {
        self.started = false;
        self.ready_for_dequant = false;
        self.kx[1] = 32;
        self.m[1] = 0;
        self.channels[0].e_a[1] = -1;
        self.channels[1].e_a[1] = -1;
        self.spectrum = EMPTY_SPECTRUM;
    }

    /// Applies SBR to an AAC frame. `payload`: the SBR payload of this frame (`None` if there is
    /// none); `input`: 1024 core samples per channel (±1); `output`: 2048 samples per channel.
    pub fn apply(
        &mut self,
        payload: Option<&SbrPayload>,
        input: &[Vec<f32>],
        output: &mut [Vec<f32>],
    ) {
        let nch = input.len().min(2);
        let paired = nch == 2;
        if let Some(y) = payload {
            self.read_payload(y);
        }
        // Element type mismatch (e.g. single-channel SBR data in a CPE): SBR is turned off.
        if self.paired != paired {
            self.paired = paired;
            self.turn_off();
        }
        if self.started && !self.ready_for_dequant {
            // No SBR data in this frame.
            self.turn_off();
        }
        if !self.kx_m_pushed {
            self.kx[0] = self.kx[1];
            self.m[0] = self.m[1];
        } else {
            self.kx_m_pushed = false;
        }
        if self.started {
            self.dequantize(paired);
            self.ready_for_dequant = false;
        }
        for (ch, input) in input.iter().enumerate().take(nch) {
            let ypos = self.channels[ch].ypos;
            qmf::analysis(&mut self.channels[ch], input, ypos);
            self.low_band(ch);
            self.channels[ch].ypos ^= 1;
            if self.started {
                self.inverse_filter();
                self.chirp(ch);
                if self.hf_generate(ch).is_ok() && self.map_bands(ch).is_ok() {
                    self.estimate_envelope(ch);
                    self.compute_gains(ch);
                    self.hf_assemble(ch);
                }
            }
            self.build_x(ch);
        }
        for ch in 0..nch {
            let output = &mut output[ch];
            output.resize(2048, 0.0);
            qmf::synthesis(&mut self.channels[ch].synthesis, &self.x[ch], output);
        }
    }
}

#[cfg(test)]
mod tests;
