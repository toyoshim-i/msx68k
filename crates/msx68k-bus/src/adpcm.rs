//! X68000 Oki MSM6258V ADPCM voice synthesizer (`$E92000`–`$E93FFF`, DMAC Channel 3).
//!
//! Wraps [`fmpack::adpcm::Msm6258v`] and [`fmpack::adpcm::BiquadLpf`] with X68000's PPI Port C
//! pan/rate/clock decoding, odd-byte bus fault semantics, and 62.5 kHz stereo mixing.

use std::f32::consts::TAU;

use fmpack::adpcm::{BiquadLpf, Msm6258v};
use msx68k_cpu::BusFault;

use crate::opm::{OpmSynthMode, CYCLES_PER_SAMPLE_10MHZ, OPM_SAMPLE_RATE};

/// Timestamped ADPCM output level change for offloaded audio-thread mixing.
pub type AdpcmSampleEvent = fmpack::util::SampleEvent;

/// X68000 2nd-order Butterworth biquad low-pass filter (`fc = 6,800 Hz`, `fs = 62,500 Hz`).
///
/// Thin wrapper over [`fmpack::adpcm::BiquadLpf::x68000_adpcm_62500hz`].
#[derive(Debug, Clone, Copy)]
pub struct AdpcmLpf(BiquadLpf);

impl Default for AdpcmLpf {
    fn default() -> Self {
        Self::new()
    }
}

impl AdpcmLpf {
    pub const fn new() -> Self {
        Self(BiquadLpf::x68000_adpcm_62500hz())
    }

    #[inline]
    pub fn reset(&mut self) {
        self.0.reset();
    }

    #[inline]
    pub const fn is_settled(&self) -> bool {
        self.0.is_settled()
    }

    #[inline]
    pub fn process(&mut self, input: i16) -> i16 {
        self.0.process(input)
    }
}

/// Optional CRT flyback horizontal-deflection whine synthesizer.
///
/// Reproduces the ~15.98 kHz high-pitched whine heard from 15 kHz CRT monitors while staying
/// silent in 31.5 kHz / 24.8 kHz modes (above the human hearing threshold and Nyquist limit).
/// Can run either inline inside `X68kBus::take_audio_samples()` at 62,500 Hz or on a host audio
/// worker thread at any host output sample rate (e.g. 48,000 Hz) in `Offload` mode.
#[derive(Debug, Clone, Copy)]
pub struct CrtWhineSynth {
    sample_rate_hz: f32,
    phase_h: f32,
    phase_v: f32,
    env: f32,
}

impl Default for CrtWhineSynth {
    fn default() -> Self {
        Self::new(OPM_SAMPLE_RATE)
    }
}

impl CrtWhineSynth {
    /// Peak amplitude in `i16` units (~-38 dB full scale) so the whine is subtle and nostalgic.
    pub const TARGET_AMP: f32 = 420.0;
    /// Maximum horizontal frequency (Hz) synthesized before muting to avoid Nyquist aliasing.
    pub const MAX_AUDIBLE_HZ: f32 = 20_000.0;

    /// Creates a new CRT whine synthesizer targeting `sample_rate_hz` (e.g. `62_500` or `48_000`).
    pub const fn new(sample_rate_hz: u32) -> Self {
        Self {
            sample_rate_hz: sample_rate_hz as f32,
            phase_h: 0.0,
            phase_v: 0.0,
            env: 0.0,
        }
    }

    /// Resets oscillator phases and fade envelope.
    #[inline]
    pub fn reset(&mut self) {
        self.phase_h = 0.0;
        self.phase_v = 0.0;
        self.env = 0.0;
    }

    #[inline]
    fn step_params(&mut self, enabled: bool, scanline_cycles_10mhz: u32) -> Option<(f32, f32, f32)> {
        let h_freq_hz = if scanline_cycles_10mhz > 0 {
            10_000_000.0 / (scanline_cycles_10mhz as f32)
        } else {
            0.0
        };
        let nyquist_cap = (self.sample_rate_hz * 0.45).min(Self::MAX_AUDIBLE_HZ);
        let audible = enabled && h_freq_hz >= 4_000.0 && h_freq_hz <= nyquist_cap;
        let target = if audible { Self::TARGET_AMP } else { 0.0 };

        if target == 0.0 && self.env < 0.5 {
            self.env = 0.0;
            return None;
        }
        let inc_h = TAU * h_freq_hz.min(nyquist_cap) / self.sample_rate_hz;
        let inc_v = TAU * 60.0 / self.sample_rate_hz;
        Some((target, inc_h, inc_v))
    }

    #[inline]
    fn next_sample(&mut self, target: f32, inc_h: f32, inc_v: f32) -> i32 {
        self.env += (target - self.env) * 0.002;
        let am = 1.0 + 0.06 * self.phase_v.sin();
        let s = (self.phase_h.sin() * self.env * am).round() as i32;
        self.phase_h += inc_h;
        if self.phase_h >= TAU {
            self.phase_h -= TAU;
        }
        self.phase_v += inc_v;
        if self.phase_v >= TAU {
            self.phase_v -= TAU;
        }
        s
    }

    /// Mixes CRT flyback whine into `(left, right)` stereo PCM pairs (e.g. 62.5 kHz inline output).
    pub fn mix_into_stereo_pairs(
        &mut self,
        enabled: bool,
        scanline_cycles_10mhz: u32,
        out: &mut [(i16, i16)],
    ) {
        let Some((target, inc_h, inc_v)) = self.step_params(enabled, scanline_cycles_10mhz) else {
            return;
        };
        for dst in out {
            let s = self.next_sample(target, inc_h, inc_v);
            dst.0 = (dst.0 as i32 + s).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            dst.1 = (dst.1 as i32 + s).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }

    /// Mixes CRT flyback whine into interleaved `[L, R, L, R, ...]` stereo PCM samples.
    pub fn mix_into_interleaved(
        &mut self,
        enabled: bool,
        scanline_cycles_10mhz: u32,
        out: &mut [i16],
    ) {
        let Some((target, inc_h, inc_v)) = self.step_params(enabled, scanline_cycles_10mhz) else {
            return;
        };
        for frame in out.chunks_exact_mut(2) {
            let s = self.next_sample(target, inc_h, inc_v);
            frame[0] = (frame[0] as i32 + s).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            frame[1] = (frame[1] as i32 + s).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        }
    }
}

/// X68000 Oki MSM6258V ADPCM peripheral state.
#[derive(Debug, Clone)]
pub struct Adpcm {
    core: Msm6258v,
    /// PPI Port C (`$E9A005`) pan/rate/clock bits.
    pan_left: bool,
    pan_right: bool,
    period_10mhz: u32,
    sample_sub: u32,
    /// 62.5 kHz sample-clock tracking for mixing into OPM's 62.5 kHz stream.
    mix_sub: u32,
    sample_clock: u64,
    current_mono: i16,
    current_lr: (i16, i16),
    lpf_enabled: bool,
    lpf: AdpcmLpf,
    audio_enabled: bool,
    synth_mode: OpmSynthMode,
    samples: Vec<(i16, i16)>,
    events: Vec<AdpcmSampleEvent>,
}

impl Default for Adpcm {
    fn default() -> Self {
        Self::new()
    }
}

impl Adpcm {
    pub const fn new() -> Self {
        Self {
            core: Msm6258v::new(),
            pan_left: false,  // PPI Port C default 0x0B -> bits 1..0 = 11 (muted)
            pan_right: false,
            period_10mhz: 640, // 8 MHz / 512 = 15,625 Hz default
            sample_sub: 0,
            mix_sub: 0,
            sample_clock: 0,
            current_mono: 0,
            current_lr: (0, 0),
            lpf_enabled: true,
            lpf: AdpcmLpf::new(),
            audio_enabled: false,
            synth_mode: OpmSynthMode::Inline,
            samples: Vec::new(),
            events: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        let audio_enabled = self.audio_enabled;
        let synth_mode = self.synth_mode;
        let lpf_enabled = self.lpf_enabled;
        *self = Self::new();
        self.audio_enabled = audio_enabled;
        self.synth_mode = synth_mode;
        self.lpf_enabled = lpf_enabled;
    }

    /// Dynamically enables or disables the 2nd-order Butterworth ADPCM low-pass filter.
    #[inline]
    pub fn set_lpf_enabled(&mut self, enabled: bool) {
        if self.lpf_enabled != enabled {
            self.lpf_enabled = enabled;
            self.lpf.reset();
        }
    }

    /// Returns whether the ADPCM low-pass filter is enabled.
    #[inline]
    pub const fn lpf_enabled(&self) -> bool {
        self.lpf_enabled
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        self.core.is_active()
    }

    /// Returns `true` when MSM6258V is asserting DMAC Channel 3 request (`DRQ`).
    #[inline]
    pub const fn dma_request(&self) -> bool {
        self.core.dma_request()
    }

    pub fn set_audio_enabled(&mut self, enabled: bool) {
        self.audio_enabled = enabled;
        if !enabled {
            self.samples.clear();
            self.events.clear();
        }
    }

    pub fn set_synth_mode(&mut self, mode: OpmSynthMode) {
        self.synth_mode = mode;
        self.samples.clear();
        self.events.clear();
    }

    /// Updates ADPCM panning, divider, and clock from PPI Port C (`$E9A005`).
    pub fn set_ppi_port_c(&mut self, port_c: u8) {
        // Bits 1..0 are active-low mute bits: 0 = unmuted, 1 = muted.
        self.pan_left = (port_c & 0x01) == 0;
        self.pan_right = (port_c & 0x02) == 0;

        // Bits 3..2: divider (0 -> 1024, 1 -> 768, 2/3 -> 512).
        // Bit 4: clock select (0 -> 8 MHz, 1 -> 4 MHz).
        let div = match (port_c >> 2) & 0x03 {
            0 => 1024,
            1 => 768,
            _ => 512,
        };
        let period_4mhz = div * 10 / 4; // in 10 MHz cycles: 2560, 1920, 1280
        self.period_10mhz = if (port_c & 0x10) == 0 {
            period_4mhz / 2 // 8 MHz: 1280, 960, 640
        } else {
            period_4mhz
        };
        self.refresh_lr();
    }

    #[inline]
    fn refresh_lr(&mut self) {
        let mono = self.core.signal_i16();
        self.current_mono = mono;
        self.current_lr = (
            if self.pan_left { mono } else { 0 },
            if self.pan_right { mono } else { 0 },
        );
    }

    #[inline]
    pub fn advance(&mut self, cycles_10mhz: u32) {
        if self.core.is_active() {
            self.sample_sub = self.sample_sub.saturating_add(cycles_10mhz);
            while self.sample_sub >= self.period_10mhz {
                self.sample_sub -= self.period_10mhz;
                if self.core.step_sample().is_some() {
                    self.refresh_lr();
                    if self.audio_enabled && self.synth_mode == OpmSynthMode::Offload {
                        self.events.push(AdpcmSampleEvent::new(
                            self.sample_clock,
                            self.current_lr.0,
                            self.current_lr.1,
                        ));
                    }
                }
            }
        }

        if !self.audio_enabled {
            return;
        }

        self.mix_sub = self.mix_sub.saturating_add(cycles_10mhz);
        if self.mix_sub < CYCLES_PER_SAMPLE_10MHZ {
            return;
        }
        let mix_count = if self.mix_sub < CYCLES_PER_SAMPLE_10MHZ * 2 {
            self.mix_sub -= CYCLES_PER_SAMPLE_10MHZ;
            1
        } else {
            let n = self.mix_sub / CYCLES_PER_SAMPLE_10MHZ;
            self.mix_sub %= CYCLES_PER_SAMPLE_10MHZ;
            n
        };
        self.sample_clock += mix_count as u64;

        if self.synth_mode == OpmSynthMode::Inline {
            if !self.lpf_enabled {
                self.samples
                    .resize(self.samples.len() + mix_count as usize, self.current_lr);
            } else if self.current_mono == 0 && self.lpf.is_settled() {
                self.samples
                    .resize(self.samples.len() + mix_count as usize, (0, 0));
            } else {
                self.samples.reserve(mix_count as usize);
                for _ in 0..mix_count {
                    let y = self.lpf.process(self.current_mono);
                    self.samples.push((
                        if self.pan_left { y } else { 0 },
                        if self.pan_right { y } else { 0 },
                    ));
                }
            }
        }
    }

    /// Mixes accumulated 62.5 kHz ADPCM samples into `opm_out` at a 0.50:0.50 full-scale ratio
    /// (OPM `>> 1` + ADPCM `signal << 3`), aligning to `opm_out`'s length.
    pub fn mix_into(&mut self, opm_out: &mut [(i16, i16)]) {
        let n = self.samples.len().min(opm_out.len());
        for (dst, &(al, ar)) in opm_out[..n].iter_mut().zip(&self.samples[..n]) {
            dst.0 = (dst.0 >> 1).saturating_add(al);
            dst.1 = (dst.1 >> 1).saturating_add(ar);
        }
        for dst in &mut opm_out[n..] {
            dst.0 >>= 1;
            dst.1 >>= 1;
        }
        self.samples.drain(..n);
    }

    /// Drains timestamped ADPCM level changes for `Offload` mode.
    pub fn take_events(&mut self, out: &mut Vec<AdpcmSampleEvent>) {
        out.append(&mut self.events);
    }

    pub fn read_u8(&self, addr: u32) -> Result<u8, BusFault> {
        let a = addr & 0x00FF_FFFF;
        if (a & 1) == 0 {
            return Err(BusFault::BusError {
                addr: a,
                is_write: false,
            });
        }
        if (a & 3) == 1 {
            Ok(self.core.read_status())
        } else {
            Ok(0xFF)
        }
    }

    pub fn write_u8(&mut self, addr: u32, val: u8) -> Result<(), BusFault> {
        let a = addr & 0x00FF_FFFF;
        if (a & 1) == 0 {
            return Err(BusFault::BusError {
                addr: a,
                is_write: true,
            });
        }
        if (a & 3) == 1 {
            self.core.write_command(val);
            if (val & 0x01) != 0 {
                self.sample_sub = 0;
                self.refresh_lr();
                if self.audio_enabled && self.synth_mode == OpmSynthMode::Offload {
                    self.events
                        .push(AdpcmSampleEvent::new(self.sample_clock, 0, 0));
                }
            } else if (val & 0x02) != 0 {
                self.sample_sub = 0;
                self.refresh_lr();
            }
        } else if (a & 3) == 3 {
            self.core.write_data(val);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_request_handshake_clears_on_write_and_reasserts_after_two_samples() {
        let mut adpcm = Adpcm::new();
        adpcm.set_ppi_port_c(0x08); // 8 MHz (bit4=0) / 512 (640 cycles), L+R unmuted
        assert!(!adpcm.dma_request());

        adpcm.write_u8(0xE92001, 0x02).unwrap();
        assert!(adpcm.dma_request());

        adpcm.write_u8(0xE92003, 0x73).unwrap();
        assert!(!adpcm.dma_request());

        adpcm.advance(640);
        assert!(!adpcm.dma_request());

        adpcm.advance(640);
        assert!(adpcm.dma_request());
    }

    #[test]
    fn ppi_port_c_controls_rate_and_stereo_panning() {
        let mut adpcm = Adpcm::new();
        adpcm.set_audio_enabled(true);
        adpcm.set_ppi_port_c(0x12);
        adpcm.write_u8(0xE92001, 0x02).unwrap();
        adpcm.write_u8(0xE92003, 0x55).unwrap();
        adpcm.advance(2560);

        let mut out = vec![(0i16, 0i16); 16];
        adpcm.mix_into(&mut out);
        assert!(out.iter().any(|&(l, _)| l > 0));
        assert!(out.iter().all(|&(_, r)| r == 0));
    }

    #[test]
    fn adpcm_lpf_can_be_toggled_dynamically_and_mixes_at_half_opm() {
        let mut adpcm = Adpcm::new();
        adpcm.set_audio_enabled(true);
        adpcm.set_ppi_port_c(0x08);
        adpcm.write_u8(0xE92001, 0x02).unwrap();
        adpcm.write_u8(0xE92003, 0x77).unwrap();

        assert!(adpcm.lpf_enabled());
        adpcm.advance(640);
        let raw_level = adpcm.current_mono;
        assert!(raw_level > 0);
        let mut out = vec![(2000i16, 2000i16); 4];
        adpcm.mix_into(&mut out);
        assert!(out[0].0 > 1000 && out[0].0 < 1000 + raw_level);

        adpcm.set_lpf_enabled(false);
        assert!(!adpcm.lpf_enabled());
        adpcm.advance(160);
        let mut out_off = vec![(2000i16, 2000i16); 1];
        adpcm.mix_into(&mut out_off);
        assert_eq!(out_off[0].0, 1000 + raw_level);
    }
}
