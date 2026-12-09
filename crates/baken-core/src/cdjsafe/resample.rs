//! Sample rate conversion to 44.1 kHz for the transcode (issue #415): a
//! polyphase windowed-sinc filter over the exact ratio of the two rates, so
//! output sample `n` sits at input time `n * down / up` with no delay to
//! compensate. Output 0 is input 0; the filter's ringing before the first and
//! after the last source sample is not written, and no source sample is cut.

use anyhow::{bail, Result};

/// Where the passband ends, as a share of the lower Nyquist frequency: soxr's
/// default, which the transcode used when ffmpeg had libsoxr. At 44.1 kHz
/// that is 20.1 kHz, the stopband starting at 22.05 kHz.
const PASSBAND: f64 = 0.913;

/// Stopband rejection in dB the Kaiser window is designed for. The samples
/// and coefficients are `f32`, as LAME's own input is, so more would be lost
/// in the arithmetic.
const REJECTION: f64 = 140.0;

/// Coefficients above this are a rate pair with next to no common divisor
/// (48,001 Hz, say), which no file seen has.
const MAX_TABLE: usize = 4 << 20;

pub(super) struct Resampler {
    up: usize,
    down: usize,
    taps: usize,
    /// `up` rows of `taps` coefficients, row `p` for an output `p / up` of an
    /// input sample past the one it follows.
    table: Vec<f32>,
    /// Per channel, the input not yet behind every output still to come.
    history: Vec<Vec<f32>>,
    /// Input index of `history[..][0]`.
    start: i64,
    /// The next output sits `phase / up` past input sample `index`.
    index: i64,
    phase: usize,
    /// Input samples taken per channel.
    taken: i64,
}

fn gcd(a: usize, b: usize) -> usize {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// Modified Bessel function of the first kind, order zero.
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        k += 1.0;
    }
    sum
}

impl Resampler {
    pub(super) fn new(from: u32, to: u32, channels: usize) -> Result<Self> {
        if from == 0 || to == 0 || channels == 0 {
            bail!("cannot resample {from} Hz to {to} Hz");
        }
        let common = gcd(from as usize, to as usize);
        let (up, down) = (to as usize / common, from as usize / common);
        // In cycles per input sample: the lower of the two Nyquist
        // frequencies, the transition band below it, and the cutoff in its
        // middle.
        let nyquist = 0.5 * (up as f64 / down as f64).min(1.0);
        let transition = (1.0 - PASSBAND) * nyquist;
        let cutoff = nyquist - transition / 2.0;
        let beta = 0.1102 * (REJECTION - 8.7);
        let length = (REJECTION - 7.95) / (2.285 * std::f64::consts::TAU * transition);
        let taps = (length.ceil() as usize).next_multiple_of(8);
        if up.saturating_mul(taps) > MAX_TABLE {
            bail!("no filter for resampling {from} Hz to {to} Hz");
        }
        let half = (taps / 2) as f64;
        let i0_beta = bessel_i0(beta);
        let mut table = Vec::with_capacity(up * taps);
        for p in 0..up {
            let row: Vec<f64> = (0..taps)
                .map(|j| {
                    // the taps cover inputs index - taps/2 + 1 ..= index + taps/2
                    let t = j as f64 - (half - 1.0) - p as f64 / up as f64;
                    let x = std::f64::consts::TAU * cutoff * t;
                    let sinc = if x.abs() < 1e-12 { 1.0 } else { x.sin() / x };
                    let r = (1.0 - (t / half) * (t / half)).max(0.0);
                    2.0 * cutoff * sinc * bessel_i0(beta * r.sqrt()) / i0_beta
                })
                .collect();
            // Unity gain at DC for every phase, so a constant stays one.
            let sum: f64 = row.iter().sum();
            table.extend(row.iter().map(|c| (c / sum) as f32));
        }
        let lead = taps / 2 - 1;
        Ok(Self {
            up,
            down,
            taps,
            table,
            history: vec![vec![0.0; lead]; channels],
            start: -(lead as i64),
            index: 0,
            phase: 0,
            taken: 0,
        })
    }

    /// Take interleaved input and append what it completes to `out`, one
    /// vector per channel.
    pub(super) fn push(&mut self, interleaved: &[f32], out: &mut [Vec<f32>]) {
        let channels = self.history.len();
        for (c, lane) in self.history.iter_mut().enumerate() {
            lane.extend(interleaved.iter().skip(c).step_by(channels));
        }
        self.taken += (interleaved.len() / channels) as i64;
        self.run(i64::MAX, out);
    }

    /// Append the outputs that only waited for input after the last sample.
    pub(super) fn finish(&mut self, out: &mut [Vec<f32>]) {
        let tail = self.taps / 2;
        for lane in &mut self.history {
            lane.extend(std::iter::repeat_n(0.0, tail));
        }
        self.run(self.taken, out);
    }

    /// Write every output whose taps are all in `history` and that follows an
    /// input sample before `end`.
    fn run(&mut self, end: i64, out: &mut [Vec<f32>]) {
        let (taps, half) = (self.taps, (self.taps / 2) as i64);
        let have = self.start + self.history[0].len() as i64;
        let (mut index, mut phase) = (self.index, self.phase);
        for (lane, out) in self.history.iter().zip(out.iter_mut()) {
            (index, phase) = (self.index, self.phase);
            while index + half < have && index < end {
                let first = (index - half + 1 - self.start) as usize;
                let row = &self.table[phase * taps..(phase + 1) * taps];
                out.push(dot(&lane[first..first + taps], row));
                phase += self.down;
                index += (phase / self.up) as i64;
                phase %= self.up;
            }
        }
        (self.index, self.phase) = (index, phase);
        let spent = (self.index - half + 1 - self.start).max(0) as usize;
        if spent >= 1 << 16 {
            for lane in &mut self.history {
                lane.drain(..spent.min(lane.len()));
            }
            self.start += spent as i64;
        }
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    let (a, _) = a.as_chunks::<8>();
    let (b, _) = b.as_chunks::<8>();
    let mut acc = [0.0f32; 8];
    for (x, y) in a.iter().zip(b) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    acc.iter().sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resample(from: u32, to: u32, input: &[f32], chunk: usize) -> Vec<f32> {
        let mut r = Resampler::new(from, to, 1).unwrap();
        let mut out = vec![Vec::new()];
        for piece in input.chunks(chunk) {
            r.push(piece, &mut out);
        }
        r.finish(&mut out);
        out.remove(0)
    }

    fn sine(rate: u32, hz: f64, seconds: f64) -> Vec<f32> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|i| (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    /// Amplitude of `hz` in the middle of `x`, by projection under a Blackman-Harris
    /// window, in dB.
    fn level(x: &[f32], rate: u32, hz: f64) -> f64 {
        let x = &x[x.len() / 4..x.len() * 3 / 4];
        let n = x.len() as f64;
        let (mut re, mut im, mut norm) = (0.0, 0.0, 0.0);
        for (i, &s) in x.iter().enumerate() {
            let a = std::f64::consts::TAU * i as f64 / n;
            let w =
                0.35875 - 0.48829 * a.cos() + 0.14128 * (2.0 * a).cos() - 0.01168 * (3.0 * a).cos();
            let ph = std::f64::consts::TAU * hz * i as f64 / f64::from(rate);
            re += w * f64::from(s) * ph.cos();
            im += w * f64::from(s) * ph.sin();
            norm += w;
        }
        20.0 * (2.0 * re.hypot(im) / norm).log10()
    }

    #[test]
    fn the_output_is_as_long_as_the_source_and_starts_with_it() {
        for (from, n) in [
            (48000, 48000),
            (96000, 12345),
            (8000, 801),
            (22050, 7),
            (88200, 3),
        ] {
            let input: Vec<f32> = vec![0.25; n];
            let out = resample(from, 44100, &input, 1000);
            let expected = (n as u64 * 44100).div_ceil(u64::from(from)) as usize;
            assert_eq!(out.len(), expected, "{from} Hz, {n} samples");
        }
        // A click keeps its place: sample 4800 at 48 kHz is sample 4410.
        let mut input = vec![0.0f32; 9600];
        input[4800] = 1.0;
        let out = resample(48000, 44100, &input, 777);
        let peak = out.iter().cloned().fold(0.0, f32::max);
        assert_eq!(out.iter().position(|&x| x == peak), Some(4410));
        // And one at 8 kHz: sample 400 is sample 2205.
        let mut input = vec![0.0f32; 800];
        input[400] = 1.0;
        let out = resample(8000, 44100, &input, 50);
        let peak = out.iter().cloned().fold(0.0, f32::max);
        assert_eq!(out.iter().position(|&x| x == peak), Some(2205));
    }

    #[test]
    fn chunking_does_not_change_the_output() {
        let input = sine(48000, 997.0, 0.5);
        let whole = resample(48000, 44100, &input, input.len());
        for chunk in [1, 7, 4096] {
            assert_eq!(
                resample(48000, 44100, &input, chunk),
                whole,
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn channels_are_filtered_apart() {
        let left = sine(48000, 440.0, 0.1);
        let right = sine(48000, 3000.0, 0.1);
        let interleaved: Vec<f32> = left
            .iter()
            .zip(&right)
            .flat_map(|(l, r)| [*l, *r])
            .collect();
        let mut r = Resampler::new(48000, 44100, 2).unwrap();
        let mut out = vec![Vec::new(), Vec::new()];
        for piece in interleaved.chunks(2 * 333) {
            r.push(piece, &mut out);
        }
        r.finish(&mut out);
        assert_eq!(out[0], resample(48000, 44100, &left, 4096));
        assert_eq!(out[1], resample(48000, 44100, &right, 4096));
    }

    /// The filter is flat where soxr's is and lets nothing fold back: tones
    /// up to 20 kHz come out within 0.001 dB, and tones between the new
    /// Nyquist frequency and the old one, which would alias, are gone.
    #[test]
    fn the_passband_is_flat_and_the_stopband_empty() {
        for from in [48000u32, 96000, 88200] {
            for hz in [20.0, 1000.0, 10000.0, 18000.0, 20000.0] {
                let out = resample(from, 44100, &sine(from, hz, 0.5), 4096);
                let db = level(&out, 44100, hz);
                assert!(
                    db.abs() < 0.001,
                    "{from} Hz: {hz} Hz came out at {db:.4} dB"
                );
            }
            for hz in [
                22100.0f64,
                23000.0,
                24100.0 - 200.0,
                f64::from(from) / 2.0 - 500.0,
            ] {
                let out = resample(from, 44100, &sine(from, hz, 0.5), 4096);
                let folded = (hz - 44100.0 * (hz / 44100.0).round()).abs();
                let db = level(&out, 44100, folded);
                assert!(
                    db < -130.0,
                    "{from} Hz: {hz} Hz folded to {folded} Hz at {db:.1} dB"
                );
            }
        }
        // Up: the images above the source's Nyquist frequency are gone too.
        let out = resample(8000, 44100, &sine(8000, 1000.0, 0.5), 4096);
        assert!(level(&out, 44100, 1000.0).abs() < 0.01);
        for image in [7000.0, 9000.0, 15000.0] {
            let db = level(&out, 44100, image);
            assert!(db < -110.0, "image at {image} Hz: {db:.1} dB");
        }
    }

    #[test]
    fn a_rate_with_no_usable_ratio_is_refused() {
        assert!(Resampler::new(48001, 44100, 2).is_err());
        assert!(Resampler::new(44056, 44100, 2).is_ok());
    }
}
