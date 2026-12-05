//! X68000 bus adapter for the Yamaha YM2151 (OPM) sound chip (`$E90001` addr, `$E90003` data/status).
//!
//! Wraps [`fmpack::opm::Opm`] with X68000's 10 MHz CPU bus timing (`4.000 MHz` OPM master clock,
//! `62,500 Hz` native sample rate = `160` 10 MHz cycles/sample), odd-byte bus fault semantics,
//! `CT2 -> FDC Ready` wiring, and `Inline` / `Offload` synthesis modes.

use fmpack::opm::{Opm as CoreOpm, OPM_SAMPLE_RATE_4MHZ};
use fmpack::util::ClockDivider;
use msx68k_cpu::BusFault;

/// 10 MHz CPU cycles per OPM native sample (`10_000_000 / 62_500 = 160`).
pub const CYCLES_PER_SAMPLE_10MHZ: u32 = 160;

/// OPM native sample rate at X68000's 4.000 MHz master clock (`4_000_000 / 64`).
pub const OPM_SAMPLE_RATE: u32 = OPM_SAMPLE_RATE_4MHZ;

/// Timestamped OPM register write event for offloaded synthesis.
pub type OpmRegEvent = fmpack::util::RegEvent;

/// Where YM2151 FM synthesis runs relative to the VM execution thread.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum OpmSynthMode {
    /// Synthesize 62.5 kHz FM samples inline on the VM thread during `advance()`.
    #[default]
    Inline,
    /// Only run timers, Busy, IRQ, and timestamped register event capture on the VM thread;
    /// FM synthesis runs on the audio thread.
    Offload,
}

/// X68000 Yamaha YM2151 FM Operator Type-M peripheral (`$E90001` addr, `$E90003` data/status).
#[derive(Debug, Clone)]
pub struct Opm {
    core: CoreOpm,
    clock_div: ClockDivider,
    sample_sub: u32,
    audio_enabled: bool,
    synth_mode: OpmSynthMode,
    sample_clock: u64,
    samples: Vec<(i16, i16)>,
    events: Vec<OpmRegEvent>,
}

impl Default for Opm {
    fn default() -> Self {
        Self::new()
    }
}

impl Opm {
    pub const fn new() -> Self {
        Self {
            core: CoreOpm::new(),
            clock_div: ClockDivider::new(4_000_000, 10_000_000),
            sample_sub: 0,
            audio_enabled: false,
            synth_mode: OpmSynthMode::Inline,
            sample_clock: 0,
            samples: Vec::new(),
            events: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        let audio_enabled = self.audio_enabled;
        let synth_mode = self.synth_mode;
        *self = Self::new();
        self.audio_enabled = audio_enabled;
        self.synth_mode = synth_mode;
    }

    /// Returns a shared reference to the underlying `fmpack` YM2151 core.
    #[inline]
    pub const fn core(&self) -> &CoreOpm {
        &self.core
    }

    /// Returns a mutable reference to the underlying `fmpack` YM2151 core.
    #[inline]
    pub fn core_mut(&mut self) -> &mut CoreOpm {
        &mut self.core
    }

    /// Enables or disables 62.5 kHz sample buffering / event recording (disabled in headless/test runs).
    pub fn set_audio_enabled(&mut self, enabled: bool) {
        self.audio_enabled = enabled;
        if !enabled {
            self.samples.clear();
            self.events.clear();
        }
    }

    /// Sets whether FM synthesis runs inline on the VM thread or is offloaded via register events.
    pub fn set_synth_mode(&mut self, mode: OpmSynthMode) {
        self.synth_mode = mode;
        self.samples.clear();
        self.events.clear();
    }

    /// Returns the configured synthesis mode.
    #[inline]
    pub const fn synth_mode(&self) -> OpmSynthMode {
        self.synth_mode
    }

    /// Drains accumulated 62.5 kHz stereo samples into `out` (used in `Inline` mode).
    pub fn take_samples(&mut self, out: &mut Vec<(i16, i16)>) {
        out.append(&mut self.samples);
    }

    /// Drains timestamped register write events into `out` and returns the current 62.5 kHz
    /// sample clock (used in `Offload` mode).
    pub fn take_events(&mut self, out: &mut Vec<OpmRegEvent>) -> u64 {
        out.append(&mut self.events);
        self.sample_clock
    }

    /// Writes an OPM register directly (used by an offloaded synthesis instance).
    #[inline]
    pub fn write_reg(&mut self, reg: u8, val: u8) {
        self.core.write_reg(reg, val);
    }

    /// Advances the chip by exactly one 62.5 kHz sample (including CSM Timer A if active) and
    /// returns the stereo PCM sample.
    #[inline]
    pub fn next_sample(&mut self) -> (i16, i16) {
        self.core.next_sample()
    }

    /// Returns `true` if OPM `CT2` (register `$1B` bit 6) is high, which forces FDC Ready.
    #[inline]
    pub const fn ct2_fdc_enforced_ready(&self) -> bool {
        self.core.ct2()
    }

    /// Returns `true` if OPM is asserting its interrupt line (`GPIP3`).
    #[inline]
    pub const fn irq_active(&self) -> bool {
        self.core.irq_active()
    }

    /// Advances OPM timers, Busy flag, and (when audio is enabled) 62.5 kHz FM synthesis.
    #[inline]
    pub fn advance(&mut self, cycles_10mhz: u32) {
        let timers_active = (self.core.regs()[0x14] & 0x03) != 0;
        let busy = (self.core.read_status() & 0x80) != 0;
        if !timers_active && !busy && !self.audio_enabled {
            return;
        }

        let csm_trigger = if timers_active || busy {
            let opm_clocks = self.clock_div.advance(cycles_10mhz as u64) as u32;
            self.core.advance_timers(opm_clocks)
        } else {
            false
        };

        if !self.audio_enabled {
            return;
        }

        self.sample_sub = self.sample_sub.saturating_add(cycles_10mhz);
        if self.sample_sub < CYCLES_PER_SAMPLE_10MHZ {
            if csm_trigger && self.synth_mode == OpmSynthMode::Inline {
                self.core.trigger_csm();
            }
            return;
        }
        let sample_count = if self.sample_sub < CYCLES_PER_SAMPLE_10MHZ * 2 {
            self.sample_sub -= CYCLES_PER_SAMPLE_10MHZ;
            1
        } else {
            let n = self.sample_sub / CYCLES_PER_SAMPLE_10MHZ;
            self.sample_sub %= CYCLES_PER_SAMPLE_10MHZ;
            n
        };

        if self.synth_mode == OpmSynthMode::Offload {
            self.sample_clock += sample_count as u64;
            return;
        }

        if csm_trigger {
            self.core.trigger_csm();
        }

        self.sample_clock += sample_count as u64;
        if !self.core.is_active() {
            self.core.advance_idle_samples(sample_count as u64);
            self.samples
                .resize(self.samples.len() + sample_count as usize, (0, 0));
            return;
        }

        for i in 0..sample_count as usize {
            let sample = self.core.render_sample();
            self.samples.push(sample);
            if !self.core.is_active() {
                let remaining = (sample_count as usize) - 1 - i;
                if remaining > 0 {
                    self.core.advance_idle_samples(remaining as u64);
                    self.samples.resize(self.samples.len() + remaining, (0, 0));
                }
                break;
            }
        }
    }

    pub fn read_u8(&self, addr: u32) -> Result<u8, BusFault> {
        let a = addr & 0x00FF_FFFF;
        if (a & 1) == 0 {
            return Err(BusFault::BusError {
                addr: a,
                is_write: false,
            });
        }
        if (a & 3) == 3 {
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
            self.core.write_addr(val);
        } else if (a & 3) == 3 {
            if self.synth_mode == OpmSynthMode::Offload {
                if self.audio_enabled {
                    self.events.push(OpmRegEvent::port0(
                        self.sample_clock,
                        self.core.addr_latch(),
                        val,
                    ));
                }
                self.core.write_data_timers_only(val);
            } else {
                self.core.write_data(val);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use fmpack::opm::Opm as CoreOpm;
    use fmpack::util::EventPlayer;

    use super::*;

    fn write_reg(opm: &mut Opm, reg: u8, val: u8) {
        opm.write_u8(0xE90001, reg).unwrap();
        opm.write_u8(0xE90003, val).unwrap();
    }

    #[test]
    fn timer_a_irq_busy_and_bus_errors_match_x68000() {
        let mut opm = Opm::new();
        assert!(opm.read_u8(0xE90000).is_err());
        assert!(opm.write_u8(0xE90002, 0).is_err());

        write_reg(&mut opm, 0x10, 0xFF);
        write_reg(&mut opm, 0x11, 0x03); // TA = 1023 -> 1 sample = 160 cycles
        assert_ne!(opm.read_u8(0xE90003).unwrap() & 0x80, 0, "busy after write");
        opm.advance(80);
        assert_eq!(opm.read_u8(0xE90003).unwrap() & 0x80, 0, "busy clears after 80 cycles");

        write_reg(&mut opm, 0x14, 0x05); // Run TA + IRQ enable
        opm.advance(160);
        assert!(opm.irq_active());
        assert_eq!(opm.read_u8(0xE90003).unwrap() & 0x03, 0x01);

        write_reg(&mut opm, 0x14, 0x10); // Reset TA flag
        assert!(!opm.irq_active());
    }

    #[test]
    fn offload_events_match_inline_samples_bit_for_bit() {
        let mut inline = Opm::new();
        inline.set_audio_enabled(true);
        inline.set_synth_mode(OpmSynthMode::Inline);

        let mut offload = Opm::new();
        offload.set_audio_enabled(true);
        offload.set_synth_mode(OpmSynthMode::Offload);

        for opm in [&mut inline, &mut offload] {
            write_reg(opm, 0x20, 0xC4); // L+R, CON=4
            write_reg(opm, 0x28, 0x4A);
            write_reg(opm, 0x40, 0x01);
            write_reg(opm, 0x50, 0x01);
            write_reg(opm, 0x60, 0x18);
            write_reg(opm, 0x70, 0x00);
            write_reg(opm, 0x80, 0x1F);
            write_reg(opm, 0x90, 0x1F);
            write_reg(opm, 0x08, 0x78); // Key-on
        }

        inline.advance(160 * 100);
        offload.advance(160 * 100);

        write_reg(&mut inline, 0x28, 0x4E); // Pitch change mid-stream
        write_reg(&mut offload, 0x28, 0x4E);

        inline.advance(160 * 100);
        offload.advance(160 * 100);

        let mut inline_samples = Vec::new();
        inline.take_samples(&mut inline_samples);

        let mut events = Vec::new();
        let total_samples = offload.take_events(&mut events);
        assert_eq!(total_samples as usize, inline_samples.len());

        let mut player = EventPlayer::new(CoreOpm::new());
        player.extend(events);
        let mut offload_samples = Vec::with_capacity(total_samples as usize);
        player.render_until(total_samples, &mut offload_samples);
        assert_eq!(inline_samples, offload_samples);
    }
}
