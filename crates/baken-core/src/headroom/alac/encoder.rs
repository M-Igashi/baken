//! An Apple Lossless encoder for [`super`]: one packet per call, mono or
//! stereo, 16, 20, 24, or 32 bits.
//!
//! The bitstream is fixed by the decoders. A packet holds one element: the
//! channels (a stereo pair optionally mixed into a weighted sum and a
//! difference), an adaptive FIR predictor whose coefficients move with the
//! sign of every residual, and the residuals in an adaptive Golomb code
//! with a zero-run mode. The predictor and the code below are those rules
//! run forwards.
//!
//! The choices are the encoder's own, and follow what Apple's reference
//! encoder does: the predictor state is carried from packet to packet and
//! trained on the head of each, order 4 or 8 is whichever codes that head
//! smaller, and so is the stereo weight. 24-bit samples have their low byte
//! and 32-bit samples their low two bytes stored apart, unpredicted.
//!
//! Decoders differ where the predictor's sum leaves 32 bits, a coefficient
//! leaves 16, or a code of exactly 65535 follows a zero run. A packet that
//! would get there is stored uncompressed instead, as is one that would
//! come out larger than that.

const DEN_SHIFT: u32 = 9;
const INITIAL_COEFS: [i16; 3] = [1216, -928, -64];
const ORDERS: [usize; 2] = [4, 8];

/// The Golomb parameters every ALAC file names in its cookie.
pub(super) const PB: u32 = 40;
pub(super) const MB: u32 = 10;
pub(super) const KB: u32 = 14;

const MIX_BITS: u32 = 2;
const MAX_MIX: i32 = 4;

const SINGLE: u32 = 0;
const PAIR: u32 = 1;
const END: u32 = 7;

trait Sink {
    fn put(&mut self, value: u32, bits: u32);
}

/// Counts the bits a search candidate would take.
struct Count(usize);

impl Sink for Count {
    fn put(&mut self, _: u32, bits: u32) {
        self.0 += bits as usize;
    }
}

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    held: u32,
}

impl Bits<'_> {
    fn finish(mut self) {
        if self.held > 0 {
            self.put(0, 8 - self.held);
        }
    }
}

impl Sink for Bits<'_> {
    fn put(&mut self, value: u32, bits: u32) {
        if bits == 0 {
            return;
        }
        let mask = (1u64 << bits) - 1;
        self.acc = (self.acc << bits) | (u64::from(value) & mask);
        self.held += bits;
        while self.held >= 8 {
            self.held -= 8;
            self.out.push((self.acc >> self.held) as u8);
        }
    }
}

/// A Golomb code with the divisor `2^k - 1`: the quotient in ones, a zero,
/// then the remainder plus one in `k` bits, or `k - 1` zero bits for a
/// remainder of zero. A quotient past 8 is nine ones and the value itself
/// in `escape` bits.
fn code(out: &mut impl Sink, k: u32, n: u32, escape: u32) {
    let m = (1u32 << k) - 1;
    let (div, rem) = (n / m, n % m);
    if div >= 9 {
        out.put(0x1FF, 9);
        out.put(n, escape);
    } else if rem == 0 {
        out.put(((1 << div) - 1) << 1, div + 1);
        out.put(0, k - 1);
    } else {
        out.put(((1 << div) - 1) << 1, div + 1);
        out.put(rem + 1, k);
    }
}

/// The residuals of one channel in the adaptive code. `false` when the
/// packet holds the one value decoders read in two ways.
fn code_residuals(out: &mut impl Sink, residuals: &[i32], bits: u32) -> bool {
    let mut mb = MB;
    let mut after_run = 0u32;
    let mut i = 0;
    while i < residuals.len() {
        let k = (31 - ((mb >> 9) + 3).leading_zeros()).min(KB);
        let r = residuals[i];
        i += 1;
        // Twice the magnitude, less one for a negative value; and less one
        // more right after a run of zeros, which a zero cannot follow.
        let n = (r.unsigned_abs() << 1) - u32::from(r < 0) - after_run;
        code(out, k, n, bits);
        if after_run == 1 && n == 0xFFFF {
            return false;
        }
        mb = if n > 0xFFFF {
            0xFFFF
        } else {
            PB * (n + after_run) + mb - ((PB * mb) >> 9)
        };
        after_run = 0;
        if mb < 128 && i < residuals.len() {
            let mut zeros = 0u32;
            after_run = 1;
            while i < residuals.len() && residuals[i] == 0 {
                i += 1;
                zeros += 1;
                if zeros == 0xFFFF {
                    after_run = 0;
                    break;
                }
            }
            let k = mb.leading_zeros() - 24 + ((mb + 16) >> 6);
            code(out, k.min(KB), zeros, 16);
            mb = 0;
        }
    }
    true
}

/// The predictor's residuals for `input`, whose samples fit in `bits`, with
/// the coefficients adapting as a decoder's will. `false` when a sum or a
/// coefficient would leave the width every decoder computes in.
fn predict(input: &[i32], out: &mut [i32], coefs: &mut [i16], bits: u32) -> bool {
    let order = coefs.len();
    let clip = 32 - bits;
    let wrap = |v: i32| (v << clip) >> clip;
    let Some(&first) = input.first() else {
        return true;
    };
    out[0] = first;
    for i in 1..input.len().min(order + 1) {
        out[i] = wrap(input[i].wrapping_sub(input[i - 1]));
    }
    for i in order + 1..input.len() {
        let top = input[i - order - 1];
        let past = &input[i - order..i];
        let (mut sum, mut size) = (0i64, 0i64);
        for (&c, &s) in coefs.iter().zip(past.iter().rev()) {
            let product = i64::from(c) * i64::from(s - top);
            sum += product;
            size += product.abs();
        }
        if size + (1 << (DEN_SHIFT - 1)) > i64::from(i32::MAX) {
            return false;
        }
        let predicted = top.wrapping_add(((sum + (1 << (DEN_SHIFT - 1))) >> DEN_SHIFT) as i32);
        let mut rest = wrap(input[i].wrapping_sub(predicted));
        out[i] = rest;
        let direction = rest.signum();
        if direction == 0 {
            continue;
        }
        // From the oldest sample to the newest, until the residual is used up.
        for (j, (c, &s)) in coefs.iter_mut().rev().zip(past).enumerate() {
            let diff = top - s;
            let sign = diff.signum() * direction;
            let Some(moved) = c.checked_sub(sign as i16) else {
                return false;
            };
            *c = moved;
            rest -= (j as i32 + 1) * ((sign * diff) >> DEN_SHIFT);
            if rest * direction <= 0 {
                break;
            }
        }
    }
    true
}

fn initial(order: usize) -> Vec<i16> {
    let mut coefs = vec![0; order];
    coefs[..3].copy_from_slice(&INITIAL_COEFS);
    coefs
}

/// One channel's predictors, an order 4 and an order 8, each carrying its
/// coefficients from one packet to the next.
struct Channel {
    coefs: [Vec<i16>; 2],
}

impl Channel {
    fn new() -> Self {
        Self {
            coefs: ORDERS.map(initial),
        }
    }

    /// Train both orders on the head of `input` and return the index of the
    /// one that codes it smaller; `None` when neither can be used.
    fn choose(&mut self, input: &[i32], scratch: &mut [i32], bits: u32) -> Option<usize> {
        let n = input.len();
        let mut best = None;
        for (index, coefs) in self.coefs.iter_mut().enumerate() {
            let train = |coefs: &mut Vec<i16>, scratch: &mut [i32]| {
                (0..7).all(|_| predict(&input[..n / 32], scratch, coefs, bits))
                    && predict(&input[..n / 8], scratch, coefs, bits)
            };
            if !train(coefs, scratch) {
                *coefs = initial(coefs.len());
                continue;
            }
            let mut count = Count(0);
            if !code_residuals(&mut count, &scratch[..n / 8], bits) {
                continue;
            }
            let cost = count.0 * 8 + 16 * coefs.len();
            if best.is_none_or(|(_, least)| cost < least) {
                best = Some((index, cost));
            }
        }
        best.map(|(index, _)| index)
    }

    fn reset(&mut self) {
        *self = Self::new();
    }
}

/// The weighted sum and the difference of a pair, which a decoder turns
/// back into left and right; left and right themselves for a weight of 0.
fn mix(left: &[i32], right: &[i32], weight: i32, u: &mut [i32], v: &mut [i32]) {
    for (((&l, &r), u), v) in left.iter().zip(right).zip(u).zip(v) {
        if weight == 0 {
            (*u, *v) = (l, r);
        } else {
            *u = (weight * l + ((1 << MIX_BITS) - weight) * r) >> MIX_BITS;
            *v = l - r;
        }
    }
}

fn header(out: &mut impl Sink, channels: usize, partial: bool, n: usize, tail: Option<u32>) {
    out.put(if channels == 2 { PAIR } else { SINGLE }, 3);
    // The element's number, then twelve unused bits.
    out.put(0, 4 + 12);
    out.put(u32::from(partial), 1);
    out.put(tail.unwrap_or(0), 2);
    out.put(u32::from(tail.is_none()), 1);
    if partial {
        out.put(n as u32, 32);
    }
}

pub(super) struct Encoder {
    bits: u32,
    channels: usize,
    frame_length: usize,
    /// Low bits of every sample that are stored as they are.
    tail: u32,
    state: [Channel; 2],
    planes: [Vec<i32>; 2],
    mixed: [Vec<i32>; 2],
    residuals: [Vec<i32>; 2],
}

impl Encoder {
    /// `bits` is 16, 20, 24, or 32 and `channels` 1 or 2; a packet holds
    /// `frame_length` samples per channel, or says how many fewer.
    pub(super) fn new(bits: u32, channels: usize, frame_length: usize) -> Self {
        let buffer = || vec![0; frame_length];
        Self {
            bits,
            channels,
            frame_length,
            tail: match bits {
                32 => 16,
                24 => 8,
                _ => 0,
            },
            state: [Channel::new(), Channel::new()],
            planes: [buffer(), buffer()],
            mixed: [buffer(), buffer()],
            residuals: [buffer(), buffer()],
        }
    }

    /// Append the packet for `samples` (interleaved, right-justified, at
    /// most `frame_length` per channel) to `out`.
    pub(super) fn encode(&mut self, samples: &[i32], out: &mut Vec<u8>) {
        let start = out.len();
        if !self.compressed(samples, out) {
            out.truncate(start);
            self.state.iter_mut().for_each(Channel::reset);
            self.uncompressed(samples, out);
        }
    }

    /// The element's header; `tail` is the bytes stored apart, or `None`
    /// for an uncompressed packet.
    fn header(&self, out: &mut impl Sink, n: usize, tail: Option<u32>) {
        header(out, self.channels, n != self.frame_length, n, tail);
    }

    fn uncompressed(&self, samples: &[i32], out: &mut Vec<u8>) {
        let mut bits = Bits {
            out,
            acc: 0,
            held: 0,
        };
        self.header(&mut bits, samples.len() / self.channels, None);
        for &s in samples {
            bits.put(s as u32, self.bits);
        }
        bits.put(END, 3);
        bits.finish();
    }

    fn compressed(&mut self, samples: &[i32], out: &mut Vec<u8>) -> bool {
        let channels = self.channels;
        let n = samples.len() / channels;
        let start = out.len();
        let coded = self.bits - self.tail + u32::from(channels == 2);
        for (c, plane) in self.planes.iter_mut().enumerate().take(channels) {
            for (p, frame) in plane.iter_mut().zip(samples.chunks_exact(channels)) {
                *p = frame[c] >> self.tail;
            }
        }
        let [left, right] = &self.planes;
        let [u, v] = &mut self.mixed;
        let [ru, rv] = &mut self.residuals;

        let mut weight = 0;
        if channels == 2 {
            // The weight whose sum and difference code the head smallest,
            // tried on copies so that no candidate trains the next one's
            // predictor.
            let head = n / 8;
            let mut least = usize::MAX;
            for candidate in 0..=MAX_MIX {
                mix(&left[..head], &right[..head], candidate, u, v);
                let mut cu = self.state[0].coefs[1].clone();
                let mut cv = self.state[1].coefs[1].clone();
                let mut count = Count(0);
                let usable = predict(&u[..head], ru, &mut cu, coded)
                    && predict(&v[..head], rv, &mut cv, coded)
                    && code_residuals(&mut count, &ru[..head], coded)
                    && code_residuals(&mut count, &rv[..head], coded);
                if usable && count.0 < least {
                    (least, weight) = (count.0, candidate);
                }
            }
            mix(&left[..n], &right[..n], weight, u, v);
        } else {
            u[..n].copy_from_slice(&left[..n]);
        }

        let mut orders = [0; 2];
        for (((state, input), scratch), order) in self
            .state
            .iter_mut()
            .zip([&*u, &*v])
            .zip([&mut *ru, &mut *rv])
            .zip(&mut orders)
            .take(channels)
        {
            match state.choose(&input[..n], scratch, coded) {
                Some(index) => *order = index,
                None => return false,
            }
        }

        let mut bits = Bits {
            out,
            acc: 0,
            held: 0,
        };
        header(
            &mut bits,
            channels,
            n != self.frame_length,
            n,
            Some(self.tail / 8),
        );
        // How the pair is mixed; a single channel has nothing to say here.
        bits.put(if channels == 2 { MIX_BITS } else { 0 }, 8);
        bits.put(weight as u32, 8);
        for (state, &order) in self.state.iter().zip(&orders).take(channels) {
            let coefs = &state.coefs[order];
            // Prediction mode 0 and the coefficients' scale, then the
            // Golomb modifier (4 leaves the cookie's value as it is) and
            // the order.
            bits.put(DEN_SHIFT, 8);
            bits.put((4 << 5) | coefs.len() as u32, 8);
            coefs.iter().for_each(|&c| bits.put(c as u16 as u32, 16));
        }
        if self.tail > 0 {
            for &s in samples {
                bits.put(s as u32, self.tail);
            }
        }
        for (((state, input), residuals), &order) in self
            .state
            .iter_mut()
            .zip([&*u, &*v])
            .zip([&mut *ru, &mut *rv])
            .zip(&orders)
            .take(channels)
        {
            if !predict(&input[..n], residuals, &mut state.coefs[order], coded)
                || !code_residuals(&mut bits, &residuals[..n], coded)
            {
                return false;
            }
        }
        bits.put(END, 3);
        bits.finish();
        out.len() - start < self.max_packet_bytes(n)
    }

    /// The size of an uncompressed packet of `n` samples per channel.
    fn max_packet_bytes(&self, n: usize) -> usize {
        let partial = if n == self.frame_length { 0 } else { 32 };
        (3 + 4 + 12 + 4 + partial + n * self.channels * self.bits as usize + 3).div_ceil(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a decoder makes of `predict`'s residuals: the same arithmetic
    /// in 32 bits, as symphonia, ffmpeg, and Apple's decoder run it.
    fn unpredict(residuals: &[i32], coefs: &mut [i16], bits: u32) -> Vec<i32> {
        let order = coefs.len();
        let clip = 32 - bits;
        let wrap = |v: i32| (v << clip) >> clip;
        let mut out = residuals.to_vec();
        for i in 1..out.len().min(order + 1) {
            out[i] = wrap(out[i].wrapping_add(out[i - 1]));
        }
        for i in order + 1..out.len() {
            let top = out[i - order - 1];
            let mut rest = out[i];
            let sum = (0..order).fold(0i32, |sum, k| {
                sum.wrapping_add(i32::from(coefs[k]).wrapping_mul(out[i - 1 - k] - top))
            });
            let predicted = sum.wrapping_add(1 << (DEN_SHIFT - 1)) >> DEN_SHIFT;
            out[i] = wrap(rest.wrapping_add(top).wrapping_add(predicted));
            let direction = rest.signum();
            for k in (0..order).rev() {
                if rest * direction <= 0 {
                    break;
                }
                let diff = top - out[i - 1 - k];
                let sign = diff.signum() * direction;
                coefs[k] -= sign as i16;
                rest -= (order - k) as i32 * ((sign * diff) >> DEN_SHIFT);
            }
        }
        out
    }

    #[test]
    fn the_predictor_runs_backwards_to_its_input() {
        let mut seed = 1u64;
        let mut next = |range: i64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as i64 % (2 * range + 1) - range) as i32
        };
        for bits in [16, 17, 21] {
            let full = (1i64 << (bits - 1)) - 1;
            for order in ORDERS {
                let input: Vec<i32> = (0..3000)
                    .map(|i| {
                        let wave = (f64::from(i) * 0.05).sin() * full as f64 * 0.7;
                        wave as i32 + next(full / 10)
                    })
                    .collect();
                let mut forwards = initial(order);
                let mut backwards = initial(order);
                let mut residuals = vec![0; input.len()];
                assert!(predict(&input, &mut residuals, &mut forwards, bits));
                assert_eq!(unpredict(&residuals, &mut backwards, bits), input);
                assert_eq!(forwards, backwards);
            }
        }
    }

    #[test]
    fn arithmetic_decoders_disagree_on_is_refused() {
        // A coefficient at the end of 16 bits that the next residual pushes on.
        let mut coefs = vec![0, 0, 0, i16::MIN];
        let input = [0, -100, 0, 0, 0, 10000, 0];
        assert!(!predict(&input, &mut [0; 7], &mut coefs, 16));
        // A sum past 32 bits.
        let mut coefs = vec![i16::MAX; 8];
        let input: Vec<i32> = (0..40)
            .map(|i| if i % 2 == 0 { 500_000 } else { -500_000 })
            .collect();
        assert!(!predict(&input, &mut [0; 40], &mut coefs, 21));
        // Exactly 65535 after a run of zeros.
        assert!(!code_residuals(&mut Count(0), &[0, 32768], 17));
        assert!(code_residuals(&mut Count(0), &[0, 32767], 17));
    }

    #[test]
    fn codes_are_as_long_as_the_decoder_reads() {
        let bits = |k: u32, n: u32| {
            let mut count = Count(0);
            code(&mut count, k, n, 16);
            count.0
        };
        // Divisor 1: the value in ones and a zero.
        assert_eq!(bits(1, 0), 1);
        assert_eq!(bits(1, 8), 9);
        // Divisor 7: a remainder of zero is one bit shorter.
        assert_eq!(bits(3, 0), 3);
        assert_eq!(bits(3, 7), 4);
        assert_eq!(bits(3, 5), 4);
        assert_eq!(bits(3, 62), 8 + 1 + 3);
        // A quotient of nine or more is the value itself.
        assert_eq!(bits(3, 63), 9 + 16);

        let mut out = Vec::new();
        let mut sink = Bits {
            out: &mut out,
            acc: 0,
            held: 0,
        };
        code(&mut sink, 3, 12, 16);
        sink.finish();
        // One 1 for the quotient, a 0, then 5 + 1 in three bits.
        assert_eq!(out, [0b1011_0000]);
    }
}
