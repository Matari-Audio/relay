//! Audio-thread playout and per-source adaptive playout. Jitter can only be
//! absorbed where audio is played -- the receiver's clock decides when each
//! sample is due -- so the adaptive buffer lives here.
//!
//! `Playout` runs on the audio thread (allocation- and lock-free), using
//! Rubato's `Slip` steered by a PI controller so clock drift between machines
//! costs zero steady-state latency and zero filtering. Silence is a free resync
//! and an intentional sender silence-gate drain does not trigger a false
//! underrun or inflate latency. Real underruns fade smoothly over 3 ms.
//!
//! `StreamPlayout` brings the same PI-controlled `Slip` drift compensation and
//! adaptive jitter sizing to each incoming source on the Host network thread
//! (WebRTC peers and LAN peers), replacing fixed 40 ms / 200 ms hard-cut FIFOs.

use std::collections::VecDeque;
use std::time::Instant;

use rtrb::Consumer;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, FixedAsync, Resampler, Slip};

use crate::CHANNELS;

/// Frames `Slip` makes per call.
const CHUNK: usize = 64;
/// Largest host block we plan scratch for.
const MAX_BLOCK: usize = 8_192;
/// Proportional gain from fill error (frames) to ratio.
const GAIN: f64 = 2e-6;
/// Integral gain for zero steady-state clock-drift offset.
const I_GAIN: f64 = 2e-8;
/// Integral clamp (±250 ppm covers all consumer crystal skew).
const I_CLAMP: f64 = 2.5e-4;
/// Frames played between shrink decisions: about two seconds at 48 kHz.
const WINDOW: usize = 96_000;
/// Largest target: a third of the ring, so a trim never outruns it.
const MAX_TARGET: usize = crate::RING / CHANNELS / 3;
/// Frames of silence before a resync: about 200 ms at 48 kHz.
const QUIET: usize = 9_600;
/// Below this a sample counts as silent: -80 dBFS.
const SILENT: f32 = 1e-4;
/// Smooth fade length on underrun/re-prime: ~3 ms at 48 kHz.
const FADE: usize = 144;
/// Nominal sample rate for `StreamPlayout` RFC 3550 interarrival jitter math.
const RATE_48K: f64 = 48_000.0;
/// Ignore packet gaps longer than 100 ms so silence gating does not inflate jitter.
const JITTER_GAP_MAX_SECS: f64 = 0.100;

/// Half-cosine ramp from 0.0 to 1.0 as `step` goes `1..=len`.
#[inline]
fn cosine_ramp(step: usize, len: usize) -> f32 {
    let t = (step.min(len) as f32) / (len.max(1) as f32);
    0.5 - 0.5 * (t * std::f32::consts::PI).cos()
}

pub struct Playout {
    rx: Consumer<f32>,
    slip: Slip<f32>,
    input: Vec<f32>,
    /// Resampled frames not yet played, interleaved.
    fifo: Vec<f32>,
    fifo_len: usize,
    priming: bool,
    error: f64,
    integral: f64,
    /// Fill to hold, in frames. 0 until the first block sets it.
    target: usize,
    /// Lowest fill seen at the start of a block this window.
    low: usize,
    played: usize,
    /// Windows since the last underrun.
    calm: u32,
    /// Silent frames played since the last sound or resync.
    quiet: usize,
    /// Last output frame for click-free fade-out on real underrun.
    last_frame: [f32; CHANNELS],
    /// Remaining fade-in frames after priming completes.
    fade_in: usize,
    /// Remaining fade-out frames after a real non-silent underrun.
    fade_out: usize,
    pub underruns: u64,
}

impl Playout {
    pub fn new(rx: Consumer<f32>) -> Self {
        let slip = Slip::new(CHUNK, CHANNELS, FixedAsync::Output)
            .expect("64 frames is a valid Slip chunk");
        let input = vec![0.0; slip.input_frames_max() * CHANNELS];
        Self {
            rx,
            slip,
            input,
            fifo: vec![0.0; (MAX_BLOCK + CHUNK) * CHANNELS],
            fifo_len: 0,
            priming: true,
            error: 0.0,
            integral: 0.0,
            target: 0,
            low: usize::MAX,
            played: 0,
            calm: 0,
            quiet: 0,
            last_frame: [0.0; CHANNELS],
            fade_in: 0,
            fade_out: 0,
            underruns: 0,
        }
    }

    /// Frames buffered, in the ring and in the fifo.
    pub fn fill(&self) -> usize {
        (self.rx.slots() + self.fifo_len) / CHANNELS
    }

    /// The fill it holds, in frames: the latency the buffer adds.
    pub fn target(&self) -> usize {
        self.target
    }

    /// Add `left.len()` frames of remote audio into `left`/`right`.
    /// Returns whether anything played. Allocation- and lock-free.
    pub fn render(&mut self, left: &mut [f32], right: &mut [f32]) -> bool {
        self.render_with_mode(left, right, false)
    }

    /// Like [`Self::render`], but when `host_clocked` is true (Host mixing return
    /// sources already smoothed by per-source `StreamPlayout`), holds a
    /// minimal 1-block target so Host return audio is not double-buffered.
    pub fn render_with_mode(
        &mut self,
        left: &mut [f32],
        right: &mut [f32],
        host_clocked: bool,
    ) -> bool {
        let n = left.len().min(right.len()).min(MAX_BLOCK);
        // Host-clocked return audio is already smoothed per-source by StreamPlayout,
        // so it only needs one Slip-aligned block + 1 CHUNK of slip margin (handling
        // non-64-multiple AU/CoreAudio blocks like 200 or 441 without underrun).
        let floor = if host_clocked {
            n.next_multiple_of(CHUNK).max(CHUNK)
        } else {
            n.max(CHUNK)
        };
        let min_target = if host_clocked { floor + CHUNK } else { floor };
        let init_target = if host_clocked {
            floor + CHUNK
        } else {
            2 * floor
        };
        let ceiling = if host_clocked {
            (floor * 2 + CHUNK).min(MAX_TARGET)
        } else {
            MAX_TARGET
        };
        if self.target < min_target {
            self.target = init_target.min(ceiling);
        }
        if host_clocked && self.target > ceiling {
            self.target = ceiling;
        }
        let target = self.target;
        // A stall or a burst left far too much queued: jump back to live.
        let excess = self.fill().saturating_sub(target * 2 + CHUNK);
        if excess > 0 {
            let drop = (excess * CHANNELS).min(self.rx.slots());
            if let Ok(chunk) = self.rx.read_chunk(drop) {
                chunk.commit_all();
            }
        }
        if self.priming {
            if self.fill() < target {
                self.render_fade_out(left, right, 0, n);
                return false;
            }
            self.priming = false;
            self.error = 0.0;
            self.fade_out = 0;
            // Only fade in if we are not already seamlessly coming out of silence.
            if self.quiet < CHUNK {
                self.fade_in = FADE;
            }
        }
        self.low = self.low.min(self.fill());
        let mut underran = false;
        while self.fifo_len < n * CHANNELS {
            let need = self.slip.input_frames_next() * CHANNELS;
            let Ok(chunk) = self.rx.read_chunk(need) else {
                self.priming = true;
                // If we were already playing silence (sender's silence gate closed),
                // draining the ring is expected and must NOT inflate latency or
                // count as a network underrun.
                if self.quiet < CHUNK {
                    self.underruns += 1;
                    self.target = (self.target + floor).min(ceiling);
                    self.low = usize::MAX;
                    self.played = 0;
                    self.calm = 0;
                    self.fade_out = FADE;
                    underran = true;
                }
                break;
            };
            let (a, b) = chunk.as_slices();
            self.input[..a.len()].copy_from_slice(a);
            self.input[a.len()..need].copy_from_slice(b);
            chunk.commit_all();
            let out = &mut self.fifo[self.fifo_len..self.fifo_len + CHUNK * CHANNELS];
            let (Ok(input), Ok(mut output)) = (
                InterleavedSlice::new(&self.input[..need], CHANNELS, need / CHANNELS),
                InterleavedSlice::new_mut(out, CHANNELS, CHUNK),
            ) else {
                break;
            };
            match self.slip.process_into_buffer(&input, &mut output, None) {
                Ok((_, written)) => self.fifo_len += written * CHANNELS,
                Err(_) => break,
            }
        }
        let frames = n.min(self.fifo_len / CHANNELS);
        let played = &self.fifo[..frames * CHANNELS];
        if played.iter().all(|x| x.abs() < SILENT) {
            self.quiet = self.quiet.saturating_add(frames);
        } else {
            self.quiet = 0;
        }
        for (i, frame) in played.as_chunks::<CHANNELS>().0.iter().enumerate() {
            let gain = if self.fade_in > 0 {
                let step = FADE - self.fade_in + 1;
                self.fade_in -= 1;
                cosine_ramp(step, FADE)
            } else {
                1.0
            };
            let l = frame[0] * gain;
            let r = frame[1] * gain;
            left[i] += l;
            right[i] += r;
            self.last_frame = [l, r];
        }
        if underran && frames < n {
            self.render_fade_out(left, right, frames, n);
        }
        self.fifo.copy_within(frames * CHANNELS..self.fifo_len, 0);
        self.fifo_len -= frames * CHANNELS;

        // RT-safe proactive headroom protection (zero clocks, locks, or allocs):
        // nudge target upward before an audible underrun hits when remaining
        // non-silent fill dips into the safety margin. Subtracting negative PI
        // error avoids double-bumping while Slip is already building buffer up.
        let fill_after = self.fill();
        let proactive_margin = (floor / 2).clamp(CHUNK, 2 * CHUNK);
        if !self.priming
            && !underran
            && self.quiet < CHUNK
            && (fill_after as f64 - self.error.min(0.0)) < proactive_margin as f64
        {
            let next = (self.target + CHUNK).min(ceiling);
            if next > self.target {
                let delta = next - self.target;
                self.target = next;
                self.error -= delta as f64;
                self.calm = 0;
            }
        }

        // PI controller: fill above target -> take more input per output frame (ratio < 1).
        let raw_err = fill_after as f64 - self.target as f64;
        self.error += 0.05 * (raw_err - self.error);
        if !self.priming {
            self.integral = (self.integral + I_GAIN * self.error).clamp(-I_CLAMP, I_CLAMP);
        }
        let _ = self
            .slip
            .set_resample_ratio(1.0 - GAIN * self.error - self.integral, false);

        if self.quiet >= QUIET {
            self.resync(n, min_target);
        }

        // A block needs `n` frames plus what Slip reads ahead. Anything the
        // fill never dipped into over a window is latency we can give back,
        // an eighth at most per window so Slip drains it smoothly, and only
        // after ten calm seconds so a steady jitter does not sawtooth.
        self.played += frames;
        if self.played >= WINDOW {
            self.calm += 1;
            let hold_margin = min_target.max(proactive_margin) + 2 * CHUNK;
            let spare = self.low.saturating_sub(n + hold_margin);
            if self.calm >= 5 {
                self.target = self
                    .target
                    .saturating_sub((spare / 2).min(self.target / 8))
                    .max(min_target);
            }
            self.low = usize::MAX;
            self.played = 0;
        }
        frames > 0
    }

    /// Smoothly decays `last_frame` to zero across remaining output samples so
    /// an unexpected network drop never produces a broadband click.
    fn render_fade_out(&mut self, left: &mut [f32], right: &mut [f32], start: usize, end: usize) {
        if self.fade_out == 0 {
            return;
        }
        for i in start..end {
            if self.fade_out == 0 {
                self.last_frame = [0.0; CHANNELS];
                break;
            }
            let gain = cosine_ramp(self.fade_out - 1, FADE);
            self.fade_out -= 1;
            left[i] += self.last_frame[0] * gain;
            right[i] += self.last_frame[1] * gain;
        }
        if self.fade_out == 0 {
            self.last_frame = [0.0; CHANNELS];
        }
    }

    /// Give back all the slack this window found, then cut the queue to
    /// the new target, but only through samples that are silent too, so
    /// the next note starts whole.
    fn resync(&mut self, n: usize, floor: usize) {
        self.quiet = 0;
        if self.low != usize::MAX {
            let spare = self.low.saturating_sub(n + floor + 2 * CHUNK);
            self.target = self.target.saturating_sub(spare).max(floor);
        }
        let excess = (self.fill().saturating_sub(self.target) * CHANNELS).min(self.rx.slots());
        if let Ok(chunk) = self.rx.read_chunk(excess) {
            let (a, b) = chunk.as_slices();
            let silent = a.iter().chain(b).take_while(|x| x.abs() < SILENT).count();
            chunk.commit(silent / CHANNELS * CHANNELS);
        }
        self.low = usize::MAX;
        self.played = 0;
    }
}

/// Adaptive, PI-`Slip` clock-drift-compensated playout for a single remote
/// source on the Host network thread (WebRTC peer or LAN peer). Replaces
/// fixed 40 ms prime / 200 ms hard-cut queues so return paths stay low-latency
/// and never drift or click over multi-hour 1:1 lessons.
pub(crate) struct StreamPlayout {
    queue: VecDeque<f32>,
    slip: Slip<f32>,
    input: Vec<f32>,
    fifo: Vec<f32>,
    fifo_len: usize,
    priming: bool,
    min_target: usize,
    max_target: usize,
    block_floor: usize,
    /// Sample rate (Hz) of frames pushed to this `StreamPlayout` (48 kHz for
    /// WebRTC peers; host DAW sample rate for lossless LAN peers).
    sample_rate: f64,
    target: usize,
    error: f64,
    integral: f64,
    /// Previous packet arrival `(timestamp, frames)` for RFC 3550 jitter.
    last_arrival: Option<(Instant, usize)>,
    /// RFC 3550 §6.4.1 EWMA interarrival jitter estimate, in `sample_rate` frames.
    jitter_frames: f64,
    low: usize,
    played: usize,
    calm: u32,
    quiet: usize,
    last_frame: [f32; CHANNELS],
    fade_in: usize,
    fade_out: usize,
    pub(crate) underruns: u64,
}

impl StreamPlayout {
    /// `min_target_frames`: initial floor (e.g., 480 frames = 10 ms at 48 kHz
    /// for low-latency plugins, or 960 frames = 20 ms for 20 ms browser mics).
    pub(crate) fn new(min_target_frames: usize, max_target_frames: usize) -> Self {
        let min_target = min_target_frames.max(2 * CHUNK);
        let max_target = max_target_frames.max(min_target * 2);
        let slip = Slip::new(CHUNK, CHANNELS, FixedAsync::Output)
            .expect("64 frames is a valid Slip chunk");
        let input = vec![0.0; slip.input_frames_max() * CHANNELS];
        Self {
            queue: VecDeque::with_capacity(max_target * CHANNELS),
            slip,
            input,
            fifo: vec![0.0; (MAX_BLOCK + CHUNK) * CHANNELS],
            fifo_len: 0,
            priming: true,
            min_target,
            max_target,
            block_floor: 0,
            sample_rate: RATE_48K,
            target: min_target,
            error: 0.0,
            integral: 0.0,
            last_arrival: None,
            jitter_frames: 0.0,
            low: usize::MAX,
            played: 0,
            calm: 0,
            quiet: 0,
            last_frame: [0.0; CHANNELS],
            fade_in: 0,
            fade_out: 0,
            underruns: 0,
        }
    }

    pub(crate) fn fill(&self) -> usize {
        (self.queue.len() + self.fifo_len) / CHANNELS
    }

    #[cfg(test)]
    pub(crate) fn target(&self) -> usize {
        self.target
    }

    pub(crate) fn active(&self) -> bool {
        !self.priming
    }

    fn jitter_need(&self) -> usize {
        // Ignore sub-half-frame clock/timer quantization noise (< 10 us @ 48 kHz).
        if self.jitter_frames < 0.5 {
            0
        } else {
            (self.jitter_frames * 3.0).ceil() as usize
        }
    }

    fn required_floor(&self, chunked_block: usize) -> usize {
        let block_need = if chunked_block > 0 {
            chunked_block.next_multiple_of(CHUNK).saturating_add(CHUNK)
        } else {
            0
        };
        self.min_target.max(block_need).min(self.max_target)
    }

    fn min_hold_target(&self, chunked_block: usize) -> usize {
        self.required_floor(chunked_block)
            .saturating_add(self.jitter_need())
            .min(self.max_target)
    }

    /// Record the sample rate (Hz) of frames pushed into this `StreamPlayout`
    /// so RFC 3550 interarrival jitter uses the real frame cadence (e.g. host
    /// sample rate on lossless LAN peers instead of assuming 48 kHz).
    pub(crate) fn set_sample_rate(&mut self, rate_hz: u32) {
        let rate = f64::from(rate_hz.clamp(8_000, 384_000));
        if (rate - self.sample_rate).abs() > f64::EPSILON {
            self.sample_rate = rate;
            self.last_arrival = None;
        }
    }

    /// Record the host DAW's real block size (scaled to `sample_rate` frames) so
    /// chunked `<= 180`-frame `mix_into` calls never under-prime on 512/1024
    /// sample hosts.
    pub(crate) fn set_block_frames(&mut self, block_frames: usize) {
        self.block_floor = block_frames.min(MAX_BLOCK);
        let floor = self.min_hold_target(self.block_floor);
        if self.priming && self.target < floor {
            self.target = floor;
        }
    }

    /// Push interleaved stereo samples decoded from the network.
    #[cfg(test)]
    pub(crate) fn push(&mut self, samples: &[f32]) {
        self.push_at(samples, Instant::now());
    }

    /// Push interleaved stereo samples with an explicit arrival timestamp,
    /// updating the RFC 3550 interarrival jitter estimator and proactively
    /// raising `target` before an underrun occurs.
    pub(crate) fn push_at(&mut self, samples: &[f32], now: Instant) {
        let frames = samples.len() / CHANNELS;
        if frames == 0 {
            return;
        }
        if let Some((last_at, last_frames)) = self.last_arrival {
            let actual_s = now.saturating_duration_since(last_at).as_secs_f64();
            if actual_s <= JITTER_GAP_MAX_SECS {
                let expected_s = last_frames as f64 / self.sample_rate;
                let transit_diff_frames = (actual_s - expected_s).abs() * self.sample_rate;
                self.jitter_frames += (transit_diff_frames - self.jitter_frames) / 16.0;
                let desired = self.min_hold_target(self.block_floor);
                if desired > self.target {
                    let delta = desired - self.target;
                    self.target = desired;
                    if !self.priming {
                        self.error -= delta as f64;
                    }
                    self.calm = 0;
                }
            }
        }
        self.last_arrival = Some((now, frames));

        self.queue.extend(samples.iter().copied());
        // Hard safety cap against severe bursts/stalls: jump back to target.
        let cap = (self.target * 2 + self.min_target).max(self.max_target);
        let fill = self.fill();
        if fill > cap {
            let excess_samples = (fill - self.target) * CHANNELS;
            let drop = excess_samples.min(self.queue.len());
            self.queue.drain(..drop);
        }
    }

    /// Mix `out.len() / CHANNELS` frames into `out` scaled by `gain`, updating
    /// unamplified L/R peaks and stereo flag.
    pub(crate) fn mix_into(
        &mut self,
        out: &mut [f32],
        gain: f32,
        peak: &mut [f32; CHANNELS],
        stereo: &mut bool,
    ) {
        let frames_req = (out.len() / CHANNELS).min(MAX_BLOCK);
        if frames_req == 0 {
            return;
        }
        let effective_block = frames_req.max(self.block_floor);
        let hold_floor = self.min_hold_target(effective_block);
        if self.target < hold_floor {
            let delta = hold_floor - self.target;
            self.target = hold_floor;
            if !self.priming {
                self.error -= delta as f64;
            }
            self.calm = 0;
        }
        // When the host block is at least `min_target` (e.g. 480/512/1024-sample
        // DAWs), draining the first block from `fill == target` would start well
        // below `target`; prime to `target + effective_block` and trim any
        // startup burst overshoot while still muted so the first block lands
        // right on `target` with zero PI error. Smaller blocks keep the tight
        // `target` prime threshold so low-latency hosts pay zero extra delay.
        let prime_target = if effective_block >= self.min_target {
            self.target.saturating_add(effective_block)
        } else {
            self.target
        }
        .min(self.max_target);
        if self.priming {
            if self.fill() < prime_target {
                self.mix_fade_out(out, 0, frames_req, gain);
                return;
            }
            if effective_block >= self.min_target {
                let excess = self.fill().saturating_sub(prime_target);
                if excess > 0 {
                    let drop = (excess * CHANNELS).min(self.queue.len());
                    self.queue.drain(..drop);
                }
            }
            self.priming = false;
            self.error = 0.0;
            self.fade_out = 0;
            if self.quiet < CHUNK {
                self.fade_in = FADE;
            }
        }
        self.low = self.low.min(self.fill());
        let mut underran = false;
        while self.fifo_len < frames_req * CHANNELS {
            let need = self.slip.input_frames_next() * CHANNELS;
            if self.queue.len() < need {
                self.priming = true;
                if self.quiet < CHUNK {
                    self.underruns += 1;
                    let step = self.min_target.min(480);
                    self.target = (self.target + step).min(self.max_target);
                    self.low = usize::MAX;
                    self.played = 0;
                    self.calm = 0;
                    self.fade_out = FADE;
                    underran = true;
                }
                break;
            }
            for dst in &mut self.input[..need] {
                *dst = self.queue.pop_front().unwrap_or(0.0);
            }
            let dst_slice = &mut self.fifo[self.fifo_len..self.fifo_len + CHUNK * CHANNELS];
            let (Ok(input), Ok(mut output)) = (
                InterleavedSlice::new(&self.input[..need], CHANNELS, need / CHANNELS),
                InterleavedSlice::new_mut(dst_slice, CHANNELS, CHUNK),
            ) else {
                break;
            };
            match self.slip.process_into_buffer(&input, &mut output, None) {
                Ok((_, written)) => self.fifo_len += written * CHANNELS,
                Err(_) => break,
            }
        }
        let frames = frames_req.min(self.fifo_len / CHANNELS);
        let played = &self.fifo[..frames * CHANNELS];
        if played.iter().all(|x| x.abs() < SILENT) {
            self.quiet = self.quiet.saturating_add(frames);
        } else {
            self.quiet = 0;
        }
        for (i, pair) in played.as_chunks::<CHANNELS>().0.iter().enumerate() {
            let fade = if self.fade_in > 0 {
                let step = FADE - self.fade_in + 1;
                self.fade_in -= 1;
                cosine_ramp(step, FADE)
            } else {
                1.0
            };
            let l = pair[0] * fade;
            let r = pair[1] * fade;
            *stereo |= (r - l).abs() > 1e-4;
            peak[0] = peak[0].max(l.abs());
            peak[1] = peak[1].max(r.abs());
            out[i * CHANNELS] += l * gain;
            out[i * CHANNELS + 1] += r * gain;
            self.last_frame = [l, r];
        }
        if underran && frames < frames_req {
            self.mix_fade_out(out, frames, frames_req, gain);
        }
        self.fifo.copy_within(frames * CHANNELS..self.fifo_len, 0);
        self.fifo_len -= frames * CHANNELS;

        // Proactively nudge target upward if non-silent fill dips below CHUNK
        // without underrunning.
        let fill_after = self.fill();
        if !self.priming
            && !underran
            && self.quiet < CHUNK
            && (fill_after as f64 - self.error.min(0.0)) < CHUNK as f64
        {
            let next = (self.target + CHUNK).min(self.max_target);
            if next > self.target {
                let delta = next - self.target;
                self.target = next;
                self.error -= delta as f64;
                self.calm = 0;
            }
        }

        // PI clock-drift controller.
        let raw_err = fill_after as f64 - self.target as f64;
        self.error += 0.05 * (raw_err - self.error);
        if !self.priming {
            self.integral = (self.integral + I_GAIN * self.error).clamp(-I_CLAMP, I_CLAMP);
        }
        let _ = self
            .slip
            .set_resample_ratio(1.0 - GAIN * self.error - self.integral, false);

        if self.quiet >= QUIET {
            self.resync(frames_req, effective_block);
        }
        self.played += frames;
        let window = (self.sample_rate * 2.0) as usize;
        if self.played >= window {
            self.calm += 1;
            let hold_floor = self.min_hold_target(effective_block);
            // `self.low` is sampled before each `frames_req` chunk (<= 180 on
            // chunked hosts), so compare against the single-chunk drain + jitter
            // margin while clamping the shrunk target at `hold_floor`.
            let spare = self
                .low
                .saturating_sub(frames_req + self.jitter_need() + 2 * CHUNK);
            if self.calm >= 4 {
                self.target = self
                    .target
                    .saturating_sub((spare / 2).min(self.target / 8))
                    .max(hold_floor);
            }
            self.low = usize::MAX;
            self.played = 0;
        }
    }

    fn mix_fade_out(&mut self, out: &mut [f32], start: usize, end: usize, gain: f32) {
        if self.fade_out == 0 {
            return;
        }
        for i in start..end {
            if self.fade_out == 0 {
                self.last_frame = [0.0; CHANNELS];
                break;
            }
            let fade = cosine_ramp(self.fade_out - 1, FADE);
            self.fade_out -= 1;
            out[i * CHANNELS] += self.last_frame[0] * fade * gain;
            out[i * CHANNELS + 1] += self.last_frame[1] * fade * gain;
        }
        if self.fade_out == 0 {
            self.last_frame = [0.0; CHANNELS];
        }
    }

    fn resync(&mut self, frames_req: usize, effective_block: usize) {
        self.quiet = 0;
        let hold_floor = self.min_hold_target(effective_block);
        if self.low != usize::MAX {
            let spare = self
                .low
                .saturating_sub(frames_req + self.jitter_need() + 2 * CHUNK);
            self.target = self.target.saturating_sub(spare).max(hold_floor);
        }
        let excess = (self.fill().saturating_sub(self.target) * CHANNELS).min(self.queue.len());
        let silent = self
            .queue
            .iter()
            .take(excess)
            .take_while(|x| x.abs() < SILENT)
            .count();
        self.queue.drain(..silent / CHANNELS * CHANNELS);
        self.low = usize::MAX;
        self.played = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `blocks` 256-frame callbacks. The sender makes 480-frame packets
    /// with its clock `ppm` fast, each arriving up to `jitter` frames late.
    fn run(
        playout: &mut Playout,
        tx: &mut rtrb::Producer<f32>,
        blocks: usize,
        ppm: f64,
        jitter: u64,
        seed: &mut u64,
        level: f32,
    ) {
        let block = 256;
        let (mut l, mut r) = (vec![0.0; block], vec![0.0; block]);
        let mut queue: std::collections::VecDeque<(f64, usize)> = Default::default();
        let (mut sent, mut clock) = (0.0f64, 0.0f64);
        for _ in 0..blocks {
            clock += block as f64;
            while sent < clock * (1.0 + ppm * 1e-6) {
                *seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let late = if jitter == 0 {
                    0
                } else {
                    (*seed >> 33) % jitter
                };
                queue.push_back((sent + late as f64, 480));
                sent += 480.0;
            }
            // In order, like the link writes them.
            while queue.front().is_some_and(|(t, _)| *t <= clock) {
                let (_, frames) = queue.pop_front().unwrap();
                for _ in 0..frames * CHANNELS {
                    let _ = tx.push(level);
                }
            }
            l.fill(0.0);
            r.fill(0.0);
            playout.render(&mut l, &mut r);
        }
    }

    /// Drift alone: the fill holds and nothing underruns once primed.
    #[test]
    fn holds_fill_under_drift() {
        let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
        let mut playout = Playout::new(rx);
        run(&mut playout, &mut tx, 20_000, 200.0, 0, &mut 1, 0.5);
        assert!(playout.underruns <= 2, "underruns {}", playout.underruns);
        let (fill, target) = (playout.fill(), playout.target());
        assert!(fill.abs_diff(target) < 300, "fill {fill} target {target}");
    }

    /// After jitter, calm sound keeps the grown target until the calm
    /// windows pass; calm silence gives it back within a second.
    #[test]
    fn silence_resyncs() {
        for (level, shrinks) in [(0.5, false), (0.0, true)] {
            let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
            let mut playout = Playout::new(rx);
            run(&mut playout, &mut tx, 4_000, 50.0, 960, &mut 7, 0.5);
            let rough = playout.target();
            run(&mut playout, &mut tx, 200, 50.0, 0, &mut 7, level);
            let calm = playout.target();
            assert_eq!(
                calm < rough * 3 / 4,
                shrinks,
                "level {level}: {rough} -> {calm}"
            );
        }
    }

    /// 20 ms of jitter: the target grows until underruns stop, then shrinks
    /// back once the network calms down.
    #[test]
    fn adapts_to_jitter() {
        let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
        let mut playout = Playout::new(rx);
        let seed = &mut 7;
        run(&mut playout, &mut tx, 4_000, 50.0, 960, seed, 0.5);
        let settled = playout.underruns;
        run(&mut playout, &mut tx, 8_000, 50.0, 960, seed, 0.5);
        let rough = playout.target();
        assert!(
            playout.underruns - settled <= 1,
            "still underrunning: {} -> {}",
            settled,
            playout.underruns
        );
        assert!((512..6_000).contains(&rough), "rough target {rough}");
        run(&mut playout, &mut tx, 20_000, 50.0, 0, seed, 0.5);
        let calm = playout.target();
        assert!(calm < rough * 3 / 4, "calm target {calm}, rough {rough}");
        assert!(calm < 1_300, "calm target {calm}");
    }

    /// A sender silence gate stopping RTP after quiet frames must not count
    /// as an underrun or inflate `target`.
    #[test]
    fn silence_gate_does_not_inflate_target_or_underruns() {
        let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
        let mut playout = Playout::new(rx);
        let mut seed = 11;
        run(&mut playout, &mut tx, 200, 0.0, 0, &mut seed, 0.4);
        // Transition to silence (like GATE_AFTER = 300 ms), then stop sending.
        run(&mut playout, &mut tx, 60, 0.0, 0, &mut seed, 0.0);
        let before_target = playout.target();
        let before_underruns = playout.underruns;
        let (mut l, mut r) = (vec![0.0; 256], vec![0.0; 256]);
        for _ in 0..40 {
            l.fill(0.0);
            r.fill(0.0);
            playout.render(&mut l, &mut r);
        }
        assert_eq!(playout.underruns, before_underruns);
        assert_eq!(playout.target(), before_target);
    }

    /// Unexpected underrun during loud audio fades smoothly to zero instead
    /// of stepping immediately from full amplitude to 0.0.
    #[test]
    fn underrun_fades_smoothly() {
        let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
        let mut playout = Playout::new(rx);
        // Prime with 512 frames of DC 0.8 (2 * 256 block).
        for _ in 0..512 * CHANNELS {
            tx.push(0.8).unwrap();
        }
        let (mut l, mut r) = (vec![0.0; 256], vec![0.0; 256]);
        assert!(playout.render(&mut l, &mut r));
        // Drain completely: next render hits underrun mid-block and fades out.
        l.fill(0.0);
        r.fill(0.0);
        playout.render(&mut l, &mut r);
        l.fill(0.0);
        r.fill(0.0);
        playout.render(&mut l, &mut r);
        assert!(playout.underruns >= 1);
        // Adjacent sample delta must never jump by 0.8 in one sample.
        let max_step = l
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.05, "hard click step {max_step}");
    }

    /// StreamPlayout tracks both +150 ppm and -150 ppm clock drift over a long
    /// session without growing to 200 ms or hard-cutting audio.
    #[test]
    fn stream_playout_tracks_clock_drift_both_directions() {
        for ppm in [150.0, -150.0] {
            let mut sp = StreamPlayout::new(480, 4_800);
            let mut sent = 0.0f64;
            let mut clock = 0.0f64;
            let mut out = vec![0.0; 256 * CHANNELS];
            let mut peak = [0.0; CHANNELS];
            let mut stereo = false;
            let pkt = vec![0.3f32; 240 * CHANNELS];
            for _ in 0..10_000 {
                clock += 256.0;
                while sent < clock * (1.0 + ppm * 1e-6) {
                    sp.push(&pkt);
                    sent += 240.0;
                }
                out.fill(0.0);
                sp.mix_into(&mut out, 1.0, &mut peak, &mut stereo);
            }
            assert!(
                sp.underruns <= 2,
                "ppm {ppm}: too many underruns {}",
                sp.underruns
            );
            assert!(
                sp.fill().abs_diff(sp.target()) < 260,
                "ppm {ppm}: drifted fill {} vs target {}",
                sp.fill(),
                sp.target()
            );
            assert!(
                sp.target() < 1_500,
                "ppm {ppm}: inflated target {}",
                sp.target()
            );
        }
    }

    /// Host-clocked playout handles non-64-multiple DAW blocks (200, 441)
    /// without block-1 underruns or sawtooth snap clicks.
    #[test]
    fn host_clocked_handles_non_64_multiple_blocks_without_underrun() {
        for block in [128usize, 200, 256, 441] {
            let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
            let mut playout = Playout::new(rx);
            let (mut l, mut r) = (vec![0.0; block], vec![0.0; block]);
            // Feed one block per DAW callback, starting with 2 blocks primed.
            let push_block = |tx: &mut rtrb::Producer<f32>| {
                for _ in 0..block * CHANNELS {
                    let _ = tx.push(0.25);
                }
            };
            push_block(&mut tx);
            push_block(&mut tx);
            for _ in 0..400 {
                push_block(&mut tx);
                l.fill(0.0);
                r.fill(0.0);
                playout.render_with_mode(&mut l, &mut r, true);
            }
            assert_eq!(
                playout.underruns, 0,
                "host_clocked underran at block={block}"
            );
        }
    }

    /// Generate `frames` of continuous 440 Hz stereo quadrature sine audio
    /// (L = sin, R = cos) advancing `phase_frame` in place.
    fn sine_440_stereo(phase_frame: &mut u64, frames: usize, amp: f32) -> Vec<f32> {
        let mut buf = Vec::with_capacity(frames * CHANNELS);
        for _ in 0..frames {
            let angle = 2.0 * std::f64::consts::PI * 440.0 * (*phase_frame as f64) / RATE_48K;
            buf.push((angle.sin() as f32) * amp);
            buf.push((angle.cos() as f32) * amp);
            *phase_frame += 1;
        }
        buf
    }

    /// Simulate a real 512-sample and 1024-sample DAW draining `StreamPlayout`
    /// in 180-frame chunks (`net.rs` `wire::MAX_FRAMES` cadence) while 5 ms
    /// (240-frame) stereo 440 Hz packets arrive. Calling `set_block_frames`
    /// must produce 0 startup/steady underruns and clean continuous audio.
    #[test]
    fn stream_playout_512_and_1024_block_chunked_has_zero_startup_underruns() {
        use std::time::Duration;

        let t0 = Instant::now();
        for block in [512usize, 1024] {
            for phase_offset in [0usize, 80, 160] {
                let mut sp = StreamPlayout::new(480, 4_800);
                sp.set_block_frames(block);
                assert_eq!(
                    sp.target(),
                    block.next_multiple_of(CHUNK) + CHUNK,
                    "block={block}: unexpected initial floor target"
                );

                let mut sent_frames = 0usize;
                let mut phase_frame = 0u64;
                let mut clock_frames = phase_offset;
                let mut chunk_buf = vec![0.0f32; 180 * CHANNELS];
                let mut block_out = vec![0.0f32; block * CHANNELS];
                let mut peak = [0.0f32; CHANNELS];
                let mut stereo = false;
                let mut active_blocks = 0usize;
                let mut prev_l: Option<f32> = None;
                let mut max_step = 0.0f32;

                for _ in 0..500 {
                    clock_frames += block;
                    while sent_frames + 240 <= clock_frames {
                        sent_frames += 240;
                        let pkt = sine_440_stereo(&mut phase_frame, 240, 0.5);
                        let arrive_at = t0 + Duration::from_secs_f64(sent_frames as f64 / RATE_48K);
                        sp.push_at(&pkt, arrive_at);
                    }

                    // Drain the full DAW block in `<= 180`-frame chunks.
                    block_out.fill(0.0);
                    let mut done = 0usize;
                    while done < block {
                        let step = (block - done).min(180);
                        let slice = &mut chunk_buf[..step * CHANNELS];
                        slice.fill(0.0);
                        sp.mix_into(slice, 1.0, &mut peak, &mut stereo);
                        block_out[done * CHANNELS..(done + step) * CHANNELS].copy_from_slice(slice);
                        done += step;
                    }

                    if sp.active() {
                        active_blocks += 1;
                        // Skip the first active block while the 144-frame fade-in completes.
                        if active_blocks > 1 {
                            let rms_l = (block_out
                                .as_chunks::<CHANNELS>()
                                .0
                                .iter()
                                .map(|f| f[0] * f[0])
                                .sum::<f32>()
                                / block as f32)
                                .sqrt();
                            assert!(
                                rms_l > 0.25,
                                "block={block} phase={phase_offset} active_block={active_blocks}: dropout rms={rms_l}"
                            );
                            for frame in block_out.as_chunks::<CHANNELS>().0 {
                                if let Some(prev) = prev_l {
                                    max_step = max_step.max((frame[0] - prev).abs());
                                }
                                prev_l = Some(frame[0]);
                            }
                        }
                    }
                }

                assert_eq!(
                    sp.underruns, 0,
                    "block={block} phase={phase_offset}: startup/steady underruns"
                );
                assert!(active_blocks > 450, "block={block}: did not stay active");
                assert!(stereo, "block={block}: stereo signal not detected");
                assert!(
                    peak[0] > 0.45 && peak[1] > 0.45,
                    "block={block}: weak peaks {peak:?}"
                );
                assert!(
                    max_step < 0.08,
                    "block={block} phase={phase_offset}: discontinuity max_step={max_step}"
                );
            }
        }
    }

    /// Deterministic synthetic `Instant` timestamps with ±6 ms jitter via
    /// `push_at` proactively grow `StreamPlayout::target()` above initial
    /// `min_target` while maintaining 0 underruns and clean 480-frame output.
    #[test]
    fn stream_playout_proactively_grows_on_arrival_jitter_without_underrun() {
        use std::time::Duration;

        let t0 = Instant::now();
        let mut sp = StreamPlayout::new(480, 4_800);
        let initial_min = sp.target();
        assert_eq!(initial_min, 480);

        // Deterministic ±6 ms jitter schedule (in frames: ±288 frames at 48 kHz)
        // on 5 ms (240-frame) stereo 440 Hz packets, monotonically ordered.
        let mut phase_frame = 0u64;
        let mut out = vec![0.0f32; 480 * CHANNELS];
        let mut peak = [0.0f32; CHANNELS];
        let mut stereo = false;
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut sent_frames = 0usize;
        let mut last_arrive_frames = 0.0f64;
        let mut pending: VecDeque<(f64, Vec<f32>)> = VecDeque::new();
        let mut clock_frames = 0.0f64;

        // First 40 blocks (400 ms) prime cleanly; next 1,000 blocks (10 s)
        // apply deterministic ±6 ms arrival jitter.
        for block_idx in 0..1_040usize {
            clock_frames += 480.0;
            while (sent_frames as f64) <= clock_frames + 480.0 {
                sent_frames += 240;
                let pkt = sine_440_stereo(&mut phase_frame, 240, 0.5);
                let jitter_frames = if block_idx < 40 {
                    0.0
                } else {
                    seed = seed
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    // Signed uniform in [-288, +288] frames (±6 ms at 48 kHz).
                    let unit = ((seed >> 33) as f64) / ((1u64 << 31) as f64);
                    (unit * 2.0 - 1.0) * 288.0
                };
                // Keep arrival order monotonic (matching ordered RTP/queue handoff).
                let arrive_frames =
                    (sent_frames as f64 + jitter_frames).max(last_arrive_frames + 1.0);
                last_arrive_frames = arrive_frames;
                pending.push_back((arrive_frames, pkt));
            }

            while pending
                .front()
                .is_some_and(|(t_frames, _)| *t_frames <= clock_frames)
            {
                let (t_frames, pkt) = pending.pop_front().unwrap();
                let arrive_at = t0 + Duration::from_secs_f64(t_frames / RATE_48K);
                sp.push_at(&pkt, arrive_at);
            }

            out.fill(0.0);
            sp.mix_into(&mut out, 1.0, &mut peak, &mut stereo);
        }

        assert_eq!(
            sp.underruns, 0,
            "underran under ±6 ms jitter despite RFC 3550 proactive sizing"
        );
        // Must grow well above both initial `min_target` (480) and 480-block floor (576).
        assert!(
            sp.target() > initial_min + 250,
            "target did not grow proactively: initial={initial_min}, final={}",
            sp.target()
        );
        assert!(sp.active(), "stream did not remain active");
        assert!(stereo && peak[0] > 0.45 && peak[1] > 0.45);
    }

    /// Real 440 Hz stereo audio through `rtrb` + `Playout::render` with
    /// gradually increasing bursty arrival jitter grows `target()` proactively
    /// before hitting starvation, keeping `underruns == 0` and clean audio.
    #[test]
    fn playout_rt_proactively_adapts_before_underrun_under_jitter() {
        let (mut tx, rx) = rtrb::RingBuffer::new(crate::RING);
        let mut playout = Playout::new(rx);
        let block = 256usize;
        let (mut l, mut r) = (vec![0.0f32; block], vec![0.0f32; block]);
        let mut phase_frame = 0u64;
        let mut sent_frames = 0usize;
        let mut clock_frames = 0usize;
        let mut pending: VecDeque<(usize, Vec<f32>)> = VecDeque::new();
        let mut baseline_target = 0usize;
        let mut played_blocks = 0usize;
        let mut prev_l: Option<f32> = None;
        let mut max_step = 0.0f32;

        // 2,500 blocks (~13.3 s at 48 kHz):
        // - blocks 0..100: clean 0-jitter prime and steady baseline at target=512
        // - blocks 100..2500: periodic bursty delays ramping slowly from 260
        //   frames (~5.4 ms) up to 440 frames (~9.2 ms), starting just shy of
        //   starvation so proactive growth lifts the buffer ahead of underrun.
        for block_idx in 0..2_500usize {
            clock_frames += block;
            while sent_frames <= clock_frames {
                sent_frames += 240;
                let pkt = sine_440_stereo(&mut phase_frame, 240, 0.5);
                let late = if block_idx < 100 {
                    0
                } else {
                    let progress = ((block_idx - 100) as f64 / 2_400.0).min(1.0);
                    let peak_late = (260.0 + progress * 180.0) as usize;
                    // Every 8th packet pauses in a burst so fill dips near margin.
                    if (sent_frames / 240) % 8 == 0 {
                        peak_late
                    } else {
                        0
                    }
                };
                pending.push_back((sent_frames + late, pkt));
            }

            while pending.front().is_some_and(|(due, _)| *due <= clock_frames) {
                let (_, pkt) = pending.pop_front().unwrap();
                for sample in pkt {
                    let _ = tx.push(sample);
                }
            }

            l.fill(0.0);
            r.fill(0.0);
            if playout.render(&mut l, &mut r) {
                played_blocks += 1;
                if played_blocks > 2 {
                    let rms = (l.iter().map(|s| s * s).sum::<f32>() / block as f32).sqrt();
                    assert!(
                        rms > 0.25,
                        "block={block_idx}: silent/dropout block rms={rms}"
                    );
                    for &s in &l {
                        if let Some(prev) = prev_l {
                            max_step = max_step.max((s - prev).abs());
                        }
                        prev_l = Some(s);
                    }
                }
            }
            if block_idx == 99 {
                baseline_target = playout.target();
            }
        }

        assert_eq!(baseline_target, 512, "unexpected initial target");
        assert_eq!(
            playout.underruns, 0,
            "RT Playout underran instead of proactively growing target"
        );
        assert!(
            playout.target() > baseline_target,
            "RT Playout target did not grow proactively: baseline={baseline_target}, final={}",
            playout.target()
        );
        assert!(
            max_step < 0.08,
            "audio discontinuity detected: max_step={max_step}"
        );
    }

    /// After a 40 ms network stall spike on 512- and 1024-sample chunked hosts,
    /// `StreamPlayout::target()` must recover cleanly back down toward its
    /// pre-spike baseline over subsequent calm windows rather than staying
    /// permanently inflated.
    #[test]
    fn stream_playout_512_and_1024_recovers_latency_after_network_spike() {
        use std::time::Duration;

        const CHUNK_REQ: usize = 180;
        for block in [512usize, 1_024] {
            let t0 = Instant::now();
            let mut sp = StreamPlayout::new(480, 4_800);
            sp.set_block_frames(block);

            let mut phase_frame = 0u64;
            let mut peak = [0.0f32; CHANNELS];
            let mut stereo = false;
            let mut out = vec![0.0f32; CHUNK_REQ * CHANNELS];
            let mut sent_frames = 0usize;
            let mut pending: VecDeque<(usize, Vec<f32>)> = VecDeque::new();
            let mut clock_frames = 0usize;

            let blocks_per_sec = 48_000 / block;
            let calm_before = blocks_per_sec * 20; // 20 s baseline
            let spike_end = calm_before + blocks_per_sec * 5; // 5 s of 40 ms stalls
            let total_blocks = spike_end + blocks_per_sec * 180; // 180 s recovery

            let mut baseline_target = 0usize;
            let mut peak_target = 0usize;
            let mut underruns_at_recovery_start = 0u64;

            for block_idx in 0..total_blocks {
                clock_frames += block;
                while sent_frames <= clock_frames {
                    sent_frames += 240;
                    let pkt = sine_440_stereo(&mut phase_frame, 240, 0.5);
                    let stall = if (calm_before..spike_end).contains(&block_idx)
                        && (sent_frames / 240).is_multiple_of(8)
                    {
                        1_920 // 40 ms burst stall
                    } else {
                        0
                    };
                    pending.push_back((sent_frames + stall, pkt));
                }

                while pending.front().is_some_and(|(due, _)| *due <= clock_frames) {
                    let (due, pkt) = pending.pop_front().unwrap();
                    let arrive_at = t0 + Duration::from_secs_f64(due as f64 / RATE_48K);
                    sp.push_at(&pkt, arrive_at);
                }

                let mut done = 0usize;
                while done < block {
                    let step = (block - done).min(CHUNK_REQ);
                    let slice = &mut out[..step * CHANNELS];
                    slice.fill(0.0);
                    sp.mix_into(slice, 1.0, &mut peak, &mut stereo);
                    done += step;
                }

                if block_idx == calm_before - 1 {
                    baseline_target = sp.target();
                } else if block_idx == spike_end - 1 {
                    peak_target = sp.target();
                    underruns_at_recovery_start = sp.underruns;
                }
            }

            let recovered_target = sp.target();
            assert!(
                peak_target > baseline_target + 2 * CHUNK,
                "block={block}: expected spike to raise target above baseline={baseline_target}, got peak={peak_target}"
            );
            assert!(
                recovered_target <= baseline_target + CHUNK,
                "block={block}: latency stayed stuck after spike: baseline={baseline_target}, peak={peak_target}, recovered={recovered_target}"
            );
            assert_eq!(
                sp.underruns, underruns_at_recovery_start,
                "block={block}: shrinking target caused post-spike underruns"
            );
        }
    }

    /// Zero-jitter LAN streams running at non-48 kHz host sample rates must
    /// measure 0 false jitter and never spuriously grow `StreamPlayout::target()`.
    #[test]
    fn stream_playout_zero_jitter_non_48k_rates_has_no_false_growth() {
        use std::time::Duration;

        for rate_hz in [44_100u32, 96_000, 192_000] {
            let t0 = Instant::now();
            let rate = rate_hz as usize;
            let min_lan = (rate / 200).max(180);
            let max_lan = (rate / 10).max(min_lan * 2);
            let mut sp = StreamPlayout::new(min_lan, max_lan);
            sp.set_sample_rate(rate_hz);

            let pkt_frames = 180usize;
            let mut phase_frame = 0u64;
            let mut out = vec![0.0f32; pkt_frames * CHANNELS];
            let mut peak = [0.0f32; CHANNELS];
            let mut stereo = false;

            // Pump 5 s of perfectly paced packets at `rate_hz`.
            let total_pkts = (rate * 5) / pkt_frames;
            for i in 0..total_pkts {
                let pkt = sine_440_stereo(&mut phase_frame, pkt_frames, 0.5);
                let arrive_at =
                    t0 + Duration::from_secs_f64((i * pkt_frames) as f64 / f64::from(rate_hz));
                sp.push_at(&pkt, arrive_at);
                out.fill(0.0);
                sp.mix_into(&mut out, 1.0, &mut peak, &mut stereo);
            }

            let expected_floor = min_lan.max(pkt_frames.next_multiple_of(CHUNK) + CHUNK);
            // `Duration::from_secs_f64` rounds to integer nanoseconds (~0.00002 frames at 44.1 kHz).
            assert!(
                sp.jitter_frames < 0.01,
                "rate={rate_hz}: zero-jitter stream measured false jitter={}",
                sp.jitter_frames
            );
            assert_eq!(
                sp.target(),
                expected_floor,
                "rate={rate_hz}: target grew spuriously above initial floor {expected_floor} to {}",
                sp.target()
            );
            assert_eq!(sp.underruns, 0, "rate={rate_hz}: unexpected underruns");
        }
    }
}
