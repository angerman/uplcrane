//! Non-blocking `cpal` audio output seam.
//!
//! The JIT worker thread pushes guest s16 stereo frames into a
//! bounded ring (`AudioShared`); a `cpal` callback thread pulls
//! them through a linear resampler from the guest sample rate
//! to the host output rate. When no output device exists (or
//! the guest exposes no `sound_ptr`), audio silently disables:
//! playback never fails the player and never feeds back into
//! guest execution.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Maximum queued stereo frames in the ring (oldest dropped).
pub const MAX_RING_FRAMES: usize = 1 << 16;

/// State shared between the JIT thread (producer) and the
/// `cpal` callback (consumer): the sample ring, the guest
/// sample rate in Hz, and the mute toggle.
#[derive(Debug, Clone)]
pub struct AudioShared {
    ring: Arc<Mutex<VecDeque<f32>>>,
    guest_rate: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
}

impl Default for AudioShared {
    fn default() -> Self {
        Self {
            ring: Arc::new(Mutex::new(VecDeque::new())),
            guest_rate: Arc::new(AtomicU32::new(0)),
            muted: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl AudioShared {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Guest sample rate in Hz (0 = unknown yet).
    pub fn guest_rate(&self) -> u32 {
        self.guest_rate.load(Ordering::Relaxed)
    }

    /// Queued stereo frames not yet played.
    pub fn queued_frames(&self) -> usize {
        self.ring
            .lock()
            .map(|r| r.len() / 2)
            .unwrap_or(0)
    }

    /// Push one tic of guest audio (interleaved stereo s16)
    /// sampled at `guest_rate` Hz. Oldest frames are dropped
    /// when the ring is full so the JIT thread never blocks.
    pub fn push_s16_stereo(&self, samples: &[i16], guest_rate: u32) {
        if guest_rate > 0 {
            self.guest_rate.store(guest_rate, Ordering::Relaxed);
        }
        let Ok(mut ring) = self.ring.lock() else {
            return;
        };
        for s in samples {
            ring.push_back(*s as f32 / 32768.0);
        }
        let excess = ring.len().saturating_sub(MAX_RING_FRAMES * 2);
        if excess > 0 {
            ring.drain(..excess);
        }
    }

    fn pop_frame(&self) -> Option<[f32; 2]> {
        let mut ring = self.ring.lock().ok()?;
        let l = ring.pop_front()?;
        let r = ring.pop_front().unwrap_or(0.0);
        Some([l, r])
    }

    fn clear(&self) {
        if let Ok(mut ring) = self.ring.lock() {
            ring.clear();
        }
    }
}

/// Linear-interpolation frame resampler pulling stereo frames
/// from a producer closure. `ratio` is guest frames per host
/// frame (`guest_rate / host_rate`).
#[derive(Debug)]
pub struct FrameResampler {
    ratio: f64,
    phase: f64,
    cur: Option<[f32; 2]>,
    next: Option<[f32; 2]>,
}

impl FrameResampler {
    pub fn new(ratio: f64) -> Self {
        Self {
            ratio: ratio.max(0.01),
            phase: 0.0,
            cur: None,
            next: None,
        }
    }

    /// Next resampled stereo frame; silence when the producer
    /// has no frame available.
    pub fn next_frame(&mut self, pull: &mut dyn FnMut() -> Option<[f32; 2]>) -> [f32; 2] {
        if self.cur.is_none() {
            self.cur = pull();
            self.phase = 0.0;
            if self.cur.is_none() {
                return [0.0, 0.0];
            }
        }
        if self.next.is_none() {
            self.next = pull();
        }
        let cur = self.cur.unwrap();
        let next = self.next.unwrap_or(cur);
        let out = [
            cur[0] + (next[0] - cur[0]) * self.phase as f32,
            cur[1] + (next[1] - cur[1]) * self.phase as f32,
        ];
        self.phase += self.ratio;
        while self.phase >= 1.0 {
            self.phase -= 1.0;
            self.cur = self.next.take();
            if self.cur.is_none() {
                self.phase = 0.0;
                break;
            }
            if self.next.is_none() {
                self.next = pull();
            }
        }
        out
    }
}

/// Live `cpal` output stream plus its shared ring. Dropping
/// the sink stops playback.
pub struct AudioSink {
    stream: Option<cpal::Stream>,
    host_rate: u32,
    /// Cloneable producer handle handed to the runtime.
    pub shared: AudioShared,
}

impl AudioSink {
    /// Start playback on the default output device if one is
    /// available; otherwise return a silent disabled sink.
    pub fn new() -> Self {
        let shared = AudioShared::new();
        let (stream, host_rate) = start_stream(&shared);
        Self {
            stream,
            host_rate,
            shared,
        }
    }

    /// Whether an output stream is actually playing.
    pub fn is_active(&self) -> bool {
        self.stream.is_some()
    }

    /// Host output sample rate in Hz (0 when disabled).
    pub fn host_rate(&self) -> u32 {
        self.host_rate
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.set_muted(muted);
    }

    pub fn muted(&self) -> bool {
        self.shared.muted()
    }

    /// Cloneable producer handle for the JIT worker thread.
    pub fn shared(&self) -> AudioShared {
        self.shared.clone()
    }
}

fn start_stream(shared: &AudioShared) -> (Option<cpal::Stream>, u32) {
    let host = cpal::default_host();
    let Some(device) = host.default_output_device() else {
        return (None, 0);
    };
    let supported = match device.supported_output_configs() {
        Ok(mut configs) => configs.find(|c| {
            c.sample_format() == cpal::SampleFormat::F32 && c.channels() == 2
        }),
        Err(_) => None,
    };
    let (config, host_rate): (cpal::StreamConfig, u32) = match supported {
        Some(c) => {
            let rate = cpal::SampleRate(48000.min(c.max_sample_rate().0));
            match c.try_with_sample_rate(rate) {
                Some(cfg) => (cfg.into(), rate.0),
                None => return (None, 0),
            }
        }
        None => match device.default_output_config() {
            Ok(cfg) if cfg.sample_format() == cpal::SampleFormat::F32 => {
                let rate = cfg.sample_rate().0;
                (cfg.into(), rate)
            }
            _ => return (None, 0),
        },
    };
    let channels = config.channels as usize;
    let shared_cb = shared.clone();
    let callback = move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
        if shared_cb.muted() {
            shared_cb.clear();
            for s in data.iter_mut() {
                *s = 0.0;
            }
            return;
        }
        let guest_rate = shared_cb.guest_rate().max(1) as f64;
        let ratio = (guest_rate / host_rate.max(1) as f64).max(0.01);
        // Resampler state must persist across callbacks; keep
        // it in thread-local storage keyed to this stream.
        thread_local! {
            static RESAMPLER: std::cell::RefCell<FrameResampler> =
                std::cell::RefCell::new(FrameResampler::new(1.0));
        }
        RESAMPLER.with(|cell| {
            let mut rs = cell.borrow_mut();
            rs.ratio = ratio;
            let mut pull = || shared_cb.pop_frame();
            for frame in data.chunks_exact_mut(channels) {
                let out = rs.next_frame(&mut pull);
                for (i, s) in frame.iter_mut().enumerate() {
                    *s = out[i % 2];
                }
            }
            let tail_start = data.len() / channels.max(1) * channels;
            for s in data.iter_mut().skip(tail_start) {
                *s = 0.0;
            }
        });
    };
    let err_callback = |err: cpal::StreamError| {
        eprintln!("uplcrane-player: audio stream error: {err}");
    };
    match device.build_output_stream(&config, callback, err_callback, None) {
        Ok(stream) => {
            if stream.play().is_err() {
                return (None, 0);
            }
            (Some(stream), host_rate)
        }
        Err(_) => (None, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_push_and_pop_frames() {
        let shared = AudioShared::new();
        shared.push_s16_stereo(&[16384, -16384, 32767, 0], 11025);
        assert_eq!(shared.guest_rate(), 11025);
        assert_eq!(shared.queued_frames(), 2);
        assert_eq!(shared.pop_frame(), Some([0.5, -0.5]));
        assert_eq!(shared.pop_frame(), Some([32767.0 / 32768.0, 0.0]));
        assert_eq!(shared.pop_frame(), None);
    }

    #[test]
    fn ring_is_bounded() {
        let shared = AudioShared::new();
        let samples = vec![100i16; (MAX_RING_FRAMES + 10) * 2];
        shared.push_s16_stereo(&samples, 48000);
        assert_eq!(shared.queued_frames(), MAX_RING_FRAMES);
    }

    #[test]
    fn resampler_interpolates_at_half_rate() {
        // Guest at 2x host rate: host outputs guest frames
        // 0, 2, 4 (interim frames are skipped).
        let mut rs = FrameResampler::new(2.0);
        let frames = [[0.0f32, 0.0], [1.0, 1.0], [2.0, 2.0], [3.0, 3.0], [4.0, 4.0]];
        let mut iter = frames.iter().copied();
        let mut pull = || iter.next();
        assert_eq!(rs.next_frame(&mut pull), [0.0, 0.0]);
        assert_eq!(rs.next_frame(&mut pull), [2.0, 2.0]);
        assert_eq!(rs.next_frame(&mut pull), [4.0, 4.0]);
        // Producer exhausted: silence.
        assert_eq!(rs.next_frame(&mut pull), [0.0, 0.0]);
    }

    #[test]
    fn resampler_upsamples_smoothly() {
        // Guest at 0.5x host rate: midpoint is interpolated.
        let mut rs = FrameResampler::new(0.5);
        let frames = [[0.0f32, 0.0], [1.0, 1.0]];
        let mut iter = frames.iter().copied();
        let mut pull = || iter.next();
        let a = rs.next_frame(&mut pull);
        let b = rs.next_frame(&mut pull);
        let c = rs.next_frame(&mut pull);
        assert_eq!(a, [0.0, 0.0]);
        assert_eq!(b, [0.5, 0.5]);
        assert_eq!(c, [1.0, 1.0]);
    }
}
