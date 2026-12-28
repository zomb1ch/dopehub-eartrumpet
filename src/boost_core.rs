//! Pure DSP part of the per-app sound boost. No Windows dependencies, so it is
//! fully unit-testable on any host.

use std::sync::atomic::{AtomicU32, Ordering};

pub const SAMPLE_RATE: i32 = 48_000;
pub const CHANNELS: usize = 2;
/// Original sessions are attenuated to -48 dB so the processed copy replaces
/// them audibly; the pipeline restores the gain in software.
pub const SESSION_ATTENUATION: f32 = 1.0 / 256.0;
pub const RECOVERY_GAIN: f32 = 256.0;
pub const LIMITER_CEILING: f64 = 0.891;
pub const GUARD_THRESHOLD: f32 = 2.0 / RECOVERY_GAIN;
pub const GUARD_HOLD_MILLISECONDS: i32 = 300;
pub const MAX_QUEUE_MILLISECONDS: i32 = 120;
pub const RENDER_BUFFER_MILLISECONDS: i64 = 30;

pub fn max_queue_frames() -> usize {
    (SAMPLE_RATE * MAX_QUEUE_MILLISECONDS / 1000) as usize
}

/// Values shared between the UI/manager thread and a running pipeline thread.
#[derive(Default)]
pub struct SharedControl {
    target_gain: AtomicU32,
    output_peak: AtomicU32,
}

impl SharedControl {
    pub fn set_target_gain(&self, gain: f32) {
        self.target_gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    pub fn target_gain(&self) -> f32 {
        f32::from_bits(self.target_gain.load(Ordering::Relaxed))
    }

    pub fn set_output_peak(&self, peak: f32) {
        self.output_peak.store(peak.to_bits(), Ordering::Relaxed);
    }

    pub fn output_peak(&self) -> f32 {
        f32::from_bits(self.output_peak.load(Ordering::Relaxed))
    }
}

/// Gain smoothing + look-ahead-free limiter + overload guard, ported from the
/// original EarTrumpet+ C# `BoostProcessor`.
pub struct BoostProcessor {
    release_coefficient: f64,
    gain_smoothing_coefficient: f64,
    guard_hold_frames: i64,
    gain: f64,
    limiter_gain: f64,
    guard_frames: i64,
}

impl BoostProcessor {
    pub fn new(sample_rate: i32) -> Self {
        let sr = sample_rate as f64;
        Self {
            release_coefficient: 1.0 - (-1.0 / (0.08 * sr)).exp(),
            gain_smoothing_coefficient: 1.0 - (-1.0 / (0.01 * sr)).exp(),
            guard_hold_frames: (sample_rate as i64 * GUARD_HOLD_MILLISECONDS as i64) / 1000,
            gain: 0.0,
            limiter_gain: 1.0,
            guard_frames: 0,
        }
    }

    /// Processes interleaved stereo f32 samples in place.
    pub fn process(&mut self, samples: &mut [f32], control: &SharedControl) {
        let sample_count = samples.len() - samples.len() % CHANNELS;
        let frames = sample_count / CHANNELS;
        if frames == 0 {
            control.set_output_peak(0.0);
            return;
        }

        let mut raw_peak = 0f32;
        for &value in &samples[..sample_count] {
            let value = if value.is_nan() { f32::INFINITY } else { value.abs() };
            if value > raw_peak {
                raw_peak = value;
            }
        }

        if raw_peak > GUARD_THRESHOLD {
            self.guard_frames = self.guard_hold_frames;
            self.gain = 0.0;
            self.limiter_gain = 1.0;
        }

        if self.guard_frames > 0 {
            self.guard_frames = (self.guard_frames - frames as i64).max(0);
            samples[..sample_count].fill(0.0);
            control.set_output_peak(0.0);
            return;
        }

        let target_gain = control.target_gain() as f64;
        let mut peak = 0f64;
        for frame in 0..frames {
            let index = frame * CHANNELS;
            self.gain += (target_gain - self.gain) * self.gain_smoothing_coefficient;
            let mut left = samples[index] as f64 * self.gain;
            let mut right = samples[index + CHANNELS - 1] as f64 * self.gain;

            let sample_peak = left.abs().max(right.abs());
            let wanted = if sample_peak > LIMITER_CEILING {
                LIMITER_CEILING / sample_peak
            } else {
                1.0
            };
            if wanted < self.limiter_gain {
                self.limiter_gain = wanted;
            } else {
                self.limiter_gain += (wanted - self.limiter_gain) * self.release_coefficient;
            }

            left *= self.limiter_gain;
            right *= self.limiter_gain;
            if !left.is_finite() || !right.is_finite() {
                left = 0.0;
                right = 0.0;
                self.gain = 0.0;
                self.limiter_gain = 1.0;
            }

            left = left.clamp(-1.0, 1.0);
            right = right.clamp(-1.0, 1.0);
            samples[index] = left as f32;
            samples[index + 1] = right as f32;

            let output = left.abs().max(right.abs());
            if output > peak {
                peak = output;
            }
        }

        control.set_output_peak(peak as f32);
    }
}

/// Fixed-capacity stereo ring buffer (interleaved samples). Overflow drops the
/// oldest whole frames so audio always stays aligned.
pub struct FloatQueue {
    buffer: Vec<f32>,
    read: usize,
    write: usize,
    count: usize,
}

impl FloatQueue {
    pub fn new(capacity_samples: usize) -> Self {
        let capacity = (capacity_samples / CHANNELS) * CHANNELS;
        Self {
            buffer: vec![0.0; capacity],
            read: 0,
            write: 0,
            count: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.buffer.len()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.count
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn write(&mut self, source: &[f32]) {
        let capacity = self.capacity();
        let mut source_offset = 0usize;
        let mut sample_count = source.len();
        if sample_count <= 0 || capacity == 0 {
            return;
        }
        if sample_count > capacity {
            source_offset = sample_count - capacity;
            source_offset -= source_offset % CHANNELS;
            sample_count = capacity;
        }

        let total = self.count + sample_count;
        if total > capacity {
            let mut overflow = total - capacity;
            overflow -= overflow % CHANNELS;
            let available = overflow.min(self.count);
            self.read = (self.read + available) % capacity;
            self.count -= available;
        }

        for &value in &source[source_offset..source_offset + sample_count] {
            self.buffer[self.write] = value;
            self.write += 1;
            if self.write == capacity {
                self.write = 0;
            }
        }
        self.count += sample_count;
    }

    /// Copies up to `destination.len()` samples and returns how many were read.
    pub fn read(&mut self, destination: &mut [f32]) -> usize {
        let capacity = self.capacity();
        let count = destination.len().min(self.count);
        for slot in destination.iter_mut().take(count) {
            *slot = self.buffer[self.read];
            self.read += 1;
            if self.read == capacity {
                self.read = 0;
            }
        }
        self.count -= count;
        count
    }

    pub fn trim_to_frames(&mut self, max_frames: usize) {
        let max_samples = max_frames * CHANNELS;
        if self.count <= max_samples {
            return;
        }
        let mut excess = self.count - max_samples;
        excess -= excess % CHANNELS;
        self.read = (self.read + excess) % self.capacity();
        self.count -= excess;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn control(gain: f32) -> SharedControl {
        let c = SharedControl::default();
        c.set_target_gain(gain);
        c
    }

    fn stereo_constant(samples: &mut [f32], value: f32) {
        for (i, s) in samples.iter_mut().enumerate() {
            *s = if i % 2 == 0 { value } else { -value };
        }
    }

    /// Process loopback captures the signal *after* the original session was
    /// attenuated to 1/256, so tests feed source/256 like the real pipeline.
    const ATT: f32 = SESSION_ATTENUATION;

    #[test]
    fn unity_gain_reproduces_quiet_signal() {
        let c = control(RECOVERY_GAIN);
        let mut p = BoostProcessor::new(SAMPLE_RATE);
        let mut buf = vec![0.0f32; 2 * 480];
        for _ in 0..40 {
            stereo_constant(&mut buf, 0.1 * ATT);
            p.process(&mut buf, &c);
        }
        assert!((buf[0] - 0.1).abs() < 0.002, "got {}", buf[0]);
        assert!((c.output_peak() - 0.1).abs() < 0.002);
    }

    #[test]
    fn boost_multiplies_quiet_signal() {
        let c = control(RECOVERY_GAIN * 2.0);
        let mut p = BoostProcessor::new(SAMPLE_RATE);
        let mut buf = vec![0.0f32; 2 * 4800];
        for _ in 0..40 {
            stereo_constant(&mut buf, 0.01 * ATT);
            p.process(&mut buf, &c);
        }
        assert!((buf[0] - 0.02).abs() < 0.001, "got {}", buf[0]);
    }

    #[test]
    fn limiter_never_exceeds_ceiling() {
        let c = control(RECOVERY_GAIN * 5.0);
        let mut p = BoostProcessor::new(SAMPLE_RATE);
        let mut buf = vec![0.0f32; 2 * 4800];
        for _ in 0..20 {
            for frame in 0..4800 {
                let v = 0.6 * ATT * ((frame as f32) * 0.05).sin();
                buf[frame * 2] = v;
                buf[frame * 2 + 1] = -v;
            }
            p.process(&mut buf, &c);
            for s in &buf {
                assert!(s.abs() <= 1.0);
            }
        }
        assert!(c.output_peak() <= 1.0);
        // The limiter must have clamped a 5x boost of a 0.6 signal (3.0) down
        // to the 0.891 ceiling.
        assert!(c.output_peak() > 0.8, "peak {}", c.output_peak());
    }

    #[test]
    fn guard_mutes_loud_input_then_recovers() {
        let c = control(RECOVERY_GAIN);
        let mut p = BoostProcessor::new(SAMPLE_RATE);
        // Source amplitude > 2.0 before attenuation trips the guard.
        let mut loud = vec![2.5 * ATT; 2 * 480];
        p.process(&mut loud, &c);
        assert!(loud.iter().all(|&s| s == 0.0), "guard must silence output");
        assert_eq!(c.output_peak(), 0.0);

        // Guard hold is 300 ms = 14400 frames; 480-frame blocks stay silent.
        let mut buf = vec![0.0f32; 2 * 480];
        for _ in 0..29 {
            stereo_constant(&mut buf, 0.05 * ATT);
            p.process(&mut buf, &c);
            assert!(buf.iter().all(|&s| s == 0.0));
        }
        // After the hold expires the signal passes again (gain ramps up slowly).
        let mut passed = false;
        for _ in 0..80 {
            stereo_constant(&mut buf, 0.05 * ATT);
            p.process(&mut buf, &c);
            if buf[0].abs() > 0.001 {
                passed = true;
                break;
            }
        }
        assert!(passed, "processor must recover after the guard hold");
    }

    #[test]
    fn zero_gain_silences_output() {
        let c = control(0.0);
        let mut p = BoostProcessor::new(SAMPLE_RATE);
        let mut buf = vec![0.0f32; 2 * 480];
        for _ in 0..5 {
            stereo_constant(&mut buf, 0.1 * ATT);
            p.process(&mut buf, &c);
        }
        assert!(buf.iter().all(|&s| s == 0.0));
        assert_eq!(c.output_peak(), 0.0);
    }

    #[test]
    fn queue_is_fifo_and_drops_oldest_frames() {
        let mut q = FloatQueue::new(8); // 4 stereo frames
        q.write(&[1.0, -1.0, 2.0, -2.0, 3.0, -3.0]);
        assert_eq!(q.len(), 6);
        let mut out = [0.0f32; 4];
        assert_eq!(q.read(&mut out), 4);
        assert_eq!(out, [1.0, -1.0, 2.0, -2.0]);
        assert_eq!(q.len(), 2);

        // Writing more than capacity keeps the newest whole frames.
        q.write(&[4.0, -4.0, 5.0, -5.0, 6.0, -6.0, 7.0, -7.0, 8.0, -8.0]);
        assert_eq!(q.len(), 8);
        let mut all = [0.0f32; 8];
        assert_eq!(q.read(&mut all), 8);
        assert_eq!(all, [5.0, -5.0, 6.0, -6.0, 7.0, -7.0, 8.0, -8.0]);
    }

    #[test]
    fn queue_trims_to_max_frames() {
        let mut q = FloatQueue::new(20);
        q.write(&[1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0, 5.0, 5.0]);
        q.trim_to_frames(2);
        assert_eq!(q.len(), 4);
        let mut out = [0.0f32; 4];
        q.read(&mut out);
        assert_eq!(out, [4.0, 4.0, 5.0, 5.0]);
    }
}
