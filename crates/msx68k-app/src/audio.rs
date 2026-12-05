//! Real-time host audio output for the YM2151 OPM sound chip.
//!
//! Uses a fixed rational resampling ratio (`62,500 Hz -> 48,000 Hz`, i.e. `125 / 96`)
//! so the pitch is strictly constant and never stretched or compressed.

use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use fmpack::opm::Opm as CoreOpm;
use fmpack::util::{
    BiquadLpf, EventPlayer, RationalResampler, RegEvent, SampleEvent, SampleEventPlayer,
    StereoMixer, GAIN_UNITY,
};
use msx68k_bus::adpcm::CrtWhineSynth;
use msx68k_bus::opm::{OpmSynthMode, OPM_SAMPLE_RATE};

/// Host audio output sample rate (Hz).
pub const HOST_SAMPLE_RATE: u32 = 48_000;

/// Target OPM sample backlog in the ring buffer (~32 ms at 62,500 Hz).
pub const TARGET_OPM_SAMPLES: usize = 2_000;

/// Maximum OPM sample backlog before dropping stale samples (~128 ms at 62,500 Hz).
const MAX_OPM_SAMPLES: usize = 8_000;

/// Output chunk size written to the audio backend (~10 ms at 48,000 Hz).
const CHUNK_FRAMES: usize = 480;

struct SharedAudio {
    mode: OpmSynthMode,
    queue: Mutex<VecDeque<(i16, i16)>>,
    events: Mutex<VecDeque<RegEvent>>,
    adpcm_events: Mutex<VecDeque<SampleEvent>>,
    produced_clock: AtomicU64,
    queued_samples: AtomicUsize,
    adpcm_lpf_enabled: AtomicBool,
    crt_whine_enabled: AtomicBool,
    crt_scanline_cycles: AtomicU32,
    stop: AtomicBool,
}

/// Non-blocking handle to the host audio playback thread.
pub struct AudioOutput {
    shared: Arc<SharedAudio>,
    thread: Option<JoinHandle<()>>,
    active: bool,
}

impl AudioOutput {
    /// Attempts to open a host audio stream (PulseAudio / PipeWire via `libpulse-simple.so.0`).
    /// Returns an inactive `AudioOutput` if no audio backend is available.
    pub fn open(mode: OpmSynthMode) -> Self {
        let shared = Arc::new(SharedAudio {
            mode,
            queue: Mutex::new(VecDeque::with_capacity(if mode == OpmSynthMode::Inline {
                MAX_OPM_SAMPLES
            } else {
                0
            })),
            events: Mutex::new(VecDeque::with_capacity(if mode == OpmSynthMode::Offload {
                1024
            } else {
                0
            })),
            adpcm_events: Mutex::new(VecDeque::with_capacity(if mode == OpmSynthMode::Offload {
                1024
            } else {
                0
            })),
            produced_clock: AtomicU64::new(0),
            queued_samples: AtomicUsize::new(0),
            adpcm_lpf_enabled: AtomicBool::new(true),
            crt_whine_enabled: AtomicBool::new(false),
            crt_scanline_cycles: AtomicU32::new(317),
            stop: AtomicBool::new(false),
        });

        #[cfg(target_os = "linux")]
        {
            match PulseSimpleStream::open(HOST_SAMPLE_RATE) {
                Some(stream) => {
                    let worker_shared = Arc::clone(&shared);
                    let handle = thread::Builder::new()
                        .name("msx68k-audio".into())
                        .spawn(move || audio_worker(stream, worker_shared))
                        .ok();
                    if handle.is_some() {
                        return Self {
                            shared,
                            thread: handle,
                            active: true,
                        };
                    }
                }
                None => {
                    eprintln!("msx68k: audio backend unavailable; running muted");
                }
            }
        }

        Self {
            shared,
            thread: None,
            active: false,
        }
    }

    /// Returns the configured OPM synthesis mode.
    #[inline]
    pub fn mode(&self) -> OpmSynthMode {
        self.shared.mode
    }

    /// Dynamically enables or disables the ADPCM low-pass filter in `Offload` mode.
    #[allow(dead_code)]
    #[inline]
    pub fn set_adpcm_lpf_enabled(&self, enabled: bool) {
        self.shared
            .adpcm_lpf_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Returns whether the ADPCM low-pass filter is enabled in `Offload` mode.
    #[allow(dead_code)]
    #[inline]
    pub fn adpcm_lpf_enabled(&self) -> bool {
        self.shared.adpcm_lpf_enabled.load(Ordering::Relaxed)
    }

    /// Enables or disables the optional CRT horizontal-scanline flyback whine effect.
    #[inline]
    pub fn set_crt_whine_enabled(&self, enabled: bool) {
        self.shared
            .crt_whine_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Updates the current CRTC scanline period (in 10 MHz cycles) for the CRT whine synth.
    #[inline]
    pub fn set_crt_scanline_cycles(&self, cycles_10mhz: u32) {
        self.shared
            .crt_scanline_cycles
            .store(cycles_10mhz, Ordering::Relaxed);
    }

    /// Returns `true` if host audio output is active.
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns the number of OPM samples (at 62,500 Hz) currently buffered for playback.
    #[inline]
    pub fn queued_opm_samples(&self) -> usize {
        self.shared.queued_samples.load(Ordering::Relaxed)
    }

    /// Returns how long the VM should wait before running the next frame to stay locked
    /// to the audio output clock without stretching or compressing waveforms.
    pub fn suggested_wait(&self) -> Duration {
        if !self.active {
            return Duration::ZERO;
        }
        let queued = self.queued_opm_samples();
        if queued <= TARGET_OPM_SAMPLES {
            Duration::ZERO
        } else {
            let excess = (queued - TARGET_OPM_SAMPLES) as u64;
            Duration::from_micros(excess * 1_000_000 / OPM_SAMPLE_RATE as u64)
        }
    }

    /// Appends newly generated OPM stereo samples (at 62,500 Hz) in `Inline` mode.
    pub fn push_samples(&self, samples: &[(i16, i16)]) {
        if !self.active || samples.is_empty() {
            return;
        }
        let mut queue = self.shared.queue.lock().unwrap();
        queue.extend(samples.iter().copied());
        if queue.len() > MAX_OPM_SAMPLES {
            let drop_count = queue.len() - MAX_OPM_SAMPLES;
            queue.drain(..drop_count);
        }
        self.shared
            .queued_samples
            .store(queue.len(), Ordering::Relaxed);
    }

    /// Appends timestamped OPM/ADPCM events and advances the produced sample clock
    /// in `Offload` mode.
    pub fn push_events(
        &self,
        events: &[RegEvent],
        adpcm_events: &[SampleEvent],
        produced_clock: u64,
    ) {
        if !self.active {
            return;
        }
        if !events.is_empty() {
            let mut queue = self.shared.events.lock().unwrap();
            queue.extend(events.iter().copied());
        }
        if !adpcm_events.is_empty() {
            let mut queue = self.shared.adpcm_events.lock().unwrap();
            queue.extend(adpcm_events.iter().copied());
        }
        self.shared
            .produced_clock
            .store(produced_clock, Ordering::Release);
    }
}

impl Drop for AudioOutput {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(target_os = "linux")]
fn audio_worker(stream: PulseSimpleStream, shared: Arc<SharedAudio>) {
    let mut resampler = RationalResampler::new(OPM_SAMPLE_RATE, HOST_SAMPLE_RATE);
    let mut buf = vec![0i16; CHUNK_FRAMES * 2];
    let mut opm_player = EventPlayer::with_capacity(CoreOpm::new(), 1024);
    let mut adpcm_player = SampleEventPlayer::with_capacity(1024);
    let mut adpcm_lpf_l = BiquadLpf::x68000_adpcm_62500hz();
    let mut adpcm_lpf_r = BiquadLpf::x68000_adpcm_62500hz();
    let mut prev_lpf_enabled = shared.adpcm_lpf_enabled.load(Ordering::Relaxed);
    let mut crt_whine = CrtWhineSynth::new(HOST_SAMPLE_RATE);

    while !shared.stop.load(Ordering::Relaxed) {
        match shared.mode {
            OpmSynthMode::Inline => {
                let mut queue = shared.queue.lock().unwrap();
                resampler.fill_interleaved(|| queue.pop_front(), &mut buf);
                shared.queued_samples.store(queue.len(), Ordering::Relaxed);
            }
            OpmSynthMode::Offload => {
                let produced = shared.produced_clock.load(Ordering::Acquire);
                {
                    let mut events = shared.events.lock().unwrap();
                    opm_player.extend(events.drain(..));
                }
                {
                    let mut adpcm_events = shared.adpcm_events.lock().unwrap();
                    adpcm_player.extend(adpcm_events.drain(..));
                }
                // Drop excess backlog if VM ever ran far ahead (e.g. pause/debugger).
                if produced.saturating_sub(opm_player.clock()) > MAX_OPM_SAMPLES as u64 {
                    let skip_to = produced - MAX_OPM_SAMPLES as u64;
                    opm_player.skip_to(skip_to);
                    adpcm_player.advance_to(skip_to);
                }
                resampler.fill_interleaved(
                    || {
                        let clk = opm_player.clock();
                        if clk >= produced {
                            return None;
                        }
                        let (ol, or) = opm_player.next_sample();
                        let adpcm_lr = adpcm_player.advance_to(clk);
                        let lpf_on = shared.adpcm_lpf_enabled.load(Ordering::Relaxed);
                        if lpf_on != prev_lpf_enabled {
                            prev_lpf_enabled = lpf_on;
                            adpcm_lpf_l.reset();
                            adpcm_lpf_r.reset();
                        }
                        let adpcm_out = if lpf_on {
                            (
                                adpcm_lpf_l.process(adpcm_lr.0),
                                adpcm_lpf_r.process(adpcm_lr.1),
                            )
                        } else {
                            adpcm_lr
                        };
                        let mut mixer = StereoMixer::new();
                        mixer.add_stereo((ol, or), GAIN_UNITY / 2);
                        mixer.add_stereo(adpcm_out, GAIN_UNITY);
                        Some(mixer.finish())
                    },
                    &mut buf,
                );
                shared.queued_samples.store(
                    produced.saturating_sub(opm_player.clock()) as usize,
                    Ordering::Relaxed,
                );
            }
        }
        if shared.mode == OpmSynthMode::Offload {
            crt_whine.mix_into_interleaved(
                shared.crt_whine_enabled.load(Ordering::Relaxed),
                shared.crt_scanline_cycles.load(Ordering::Relaxed),
                &mut buf,
            );
        }
        if !stream.write(&buf) {
            break;
        }
    }
}

#[cfg(target_os = "linux")]
mod pulse_ffi {
    use super::*;

    const PA_STREAM_PLAYBACK: i32 = 1;
    const PA_SAMPLE_S16LE: i32 = 3;

    #[repr(C)]
    struct PaSampleSpec {
        format: i32,
        rate: u32,
        channels: u8,
    }

    #[repr(C)]
    struct PaBufferAttr {
        maxlength: u32,
        tlength: u32,
        prebuf: u32,
        minreq: u32,
        fragsize: u32,
    }

    type PaSimpleNewFn = unsafe extern "C" fn(
        server: *const c_char,
        name: *const c_char,
        dir: i32,
        dev: *const c_char,
        stream_name: *const c_char,
        ss: *const PaSampleSpec,
        map: *const c_void,
        attr: *const PaBufferAttr,
        error: *mut i32,
    ) -> *mut c_void;

    type PaSimpleWriteFn = unsafe extern "C" fn(
        s: *mut c_void,
        data: *const c_void,
        bytes: usize,
        error: *mut i32,
    ) -> i32;

    type PaSimpleFreeFn = unsafe extern "C" fn(s: *mut c_void);

    pub struct PulseSimpleStream {
        _lib: libloading::Library,
        handle: *mut c_void,
        write_fn: PaSimpleWriteFn,
        free_fn: PaSimpleFreeFn,
    }

    // SAFETY: `pa_simple*` is exclusively owned and accessed by the audio worker thread.
    unsafe impl Send for PulseSimpleStream {}

    impl PulseSimpleStream {
        pub fn open(sample_rate: u32) -> Option<Self> {
            let lib = unsafe { libloading::Library::new("libpulse-simple.so.0") }.ok()?;
            let new_fn: PaSimpleNewFn = unsafe { *lib.get::<PaSimpleNewFn>(b"pa_simple_new\0").ok()? };
            let write_fn: PaSimpleWriteFn =
                unsafe { *lib.get::<PaSimpleWriteFn>(b"pa_simple_write\0").ok()? };
            let free_fn: PaSimpleFreeFn =
                unsafe { *lib.get::<PaSimpleFreeFn>(b"pa_simple_free\0").ok()? };

            let app_name = CString::new("msx68k").ok()?;
            let stream_name = CString::new("YM2151 OPM").ok()?;
            let spec = PaSampleSpec {
                format: PA_SAMPLE_S16LE,
                rate: sample_rate,
                channels: 2,
            };
            // Target ~20 ms playback buffer in PulseAudio / PipeWire.
            let tlength = sample_rate * 4 * 20 / 1000;
            let attr = PaBufferAttr {
                maxlength: u32::MAX,
                tlength,
                prebuf: u32::MAX,
                minreq: u32::MAX,
                fragsize: u32::MAX,
            };
            let mut err = 0i32;
            let handle = unsafe {
                new_fn(
                    std::ptr::null(),
                    app_name.as_ptr(),
                    PA_STREAM_PLAYBACK,
                    std::ptr::null(),
                    stream_name.as_ptr(),
                    &spec,
                    std::ptr::null(),
                    &attr,
                    &mut err,
                )
            };
            if handle.is_null() {
                return None;
            }
            Some(Self {
                _lib: lib,
                handle,
                write_fn,
                free_fn,
            })
        }

        pub fn write(&self, samples: &[i16]) -> bool {
            let mut err = 0i32;
            let bytes = std::mem::size_of_val(samples);
            let rc = unsafe {
                (self.write_fn)(
                    self.handle,
                    samples.as_ptr() as *const c_void,
                    bytes,
                    &mut err,
                )
            };
            rc >= 0
        }
    }

    impl Drop for PulseSimpleStream {
        fn drop(&mut self) {
            unsafe {
                (self.free_fn)(self.handle);
            }
        }
    }
}

#[cfg(target_os = "linux")]
use pulse_ffi::PulseSimpleStream;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_maintains_exact_62500_to_48000_ratio() {
        let mut resampler = RationalResampler::new(OPM_SAMPLE_RATE, HOST_SAMPLE_RATE);
        // 1 second of 62,500 Hz input -> 48,000 output frames.
        let mut queue: VecDeque<(i16, i16)> = (0..OPM_SAMPLE_RATE as usize)
            .map(|i| {
                let phase = (i as f64) * 2.0 * std::f64::consts::PI * 1000.0 / OPM_SAMPLE_RATE as f64;
                let s = (phase.sin() * 16000.0) as i16;
                (s, -s)
            })
            .collect();

        let mut out = vec![0i16; HOST_SAMPLE_RATE as usize * 2];
        resampler.fill_interleaved(|| queue.pop_front(), &mut out);

        // Consumed almost the entire 1-second input buffer (within 2 samples for priming/rounding).
        assert!(queue.len() <= 2, "remaining input samples: {}", queue.len());

        // Count zero-crossings on left channel: 1 kHz * 1 s = ~2000 crossings.
        let mut crossings = 0usize;
        for w in out.chunks_exact(2).collect::<Vec<_>>().windows(2) {
            if (w[0][0] < 0 && w[1][0] >= 0) || (w[0][0] >= 0 && w[1][0] < 0) {
                crossings += 1;
            }
        }
        assert!(
            (1995..=2005).contains(&crossings),
            "expected ~2000 zero crossings for 1 kHz, got {crossings}"
        );
    }

    #[test]
    fn resampler_decays_cleanly_to_silence_on_underrun() {
        let mut resampler = RationalResampler::new(OPM_SAMPLE_RATE, HOST_SAMPLE_RATE);
        let mut queue: VecDeque<(i16, i16)> = [(10_000, -10_000), (10_000, -10_000)].into();
        let mut out = vec![0i16; 32 * 2];
        resampler.fill_interleaved(|| queue.pop_front(), &mut out);
        assert_eq!(out[out.len() - 2], 0);
        assert_eq!(out[out.len() - 1], 0);
    }

    #[test]
    fn crt_whine_emits_subtle_15khz_tone_and_mutes_in_31khz_or_disabled() {
        let mut synth = CrtWhineSynth::new(HOST_SAMPLE_RATE);
        let mut buf = vec![0i16; HOST_SAMPLE_RATE as usize / 10 * 2]; // 100 ms

        // Disabled -> completely untouched.
        synth.mix_into_interleaved(false, 625, &mut buf);
        assert!(buf.iter().all(|&s| s == 0));

        // 15.98 kHz mode (625 cycles @ 10 MHz = 16 kHz): subtle audible whine.
        synth.mix_into_interleaved(true, 625, &mut buf);
        let peak = buf.iter().map(|&s| s.unsigned_abs()).max().unwrap();
        assert!(
            (200..=500).contains(&peak),
            "expected subtle peak in 200..=500, got {peak}"
        );

        // 31.5 kHz mode (317 cycles @ 10 MHz = 31.5 kHz): fades cleanly to silence.
        for _ in 0..10 {
            buf.fill(0);
            synth.mix_into_interleaved(true, 317, &mut buf);
        }
        assert!(buf.iter().all(|&s| s == 0));
    }
}
