//! A FLAC encoder for headroom's gain (issue #412), modelled on libFLAC's
//! compression level 5, which is also ffmpeg's default: 4096-sample blocks,
//! fixed predictors of order 0 to 4 and LPC up to order 8 over a Tukey(0.5)
//! window, the stereo decorrelation that promises the smallest residual, and Rice
//! partitions up to order 6. Every block is encoded and written as it fills,
//! so a track is never held whole.

use super::md5::Md5;
use std::io::{self, Write};

const BLOCK: usize = 4096;
const MAX_LPC_ORDER: usize = 8;
const MAX_FIXED_ORDER: usize = 4;
const MAX_PARTITION_ORDER: u32 = 6;
/// The largest Rice parameter of each coding method (the next is the escape).
const MAX_RICE: u32 = 14;
const MAX_RICE2: u32 = 30;

/// Bits are collected most significant first, as FLAC stores them.
struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn put(&mut self, value: u64, bits: u32) {
        debug_assert!(bits <= 32);
        if bits == 0 {
            return;
        }
        self.acc = (self.acc << bits) | (value & ((1u64 << bits) - 1));
        self.n += bits;
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
    }

    fn signed(&mut self, value: i64, bits: u32) {
        self.put(value as u64, bits);
    }

    fn zeros(&mut self, mut count: u64) {
        while count >= 32 {
            self.put(0, 32);
            count -= 32;
        }
        self.put(0, count as u32);
    }

    fn rice(&mut self, value: i64, k: u32) {
        let u = zigzag(value);
        let q = u >> k;
        let low = u & ((1u64 << k) - 1);
        if q + 1 + u64::from(k) <= 32 {
            self.put((1 << k) | low, q as u32 + 1 + k);
        } else {
            self.zeros(q);
            self.put(1, 1);
            self.put(low, k);
        }
    }

    fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 8 - self.n);
        }
    }
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

const fn crc8_table() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut b = 0;
        while b < 8 {
            c = if c & 0x80 != 0 {
                (c << 1) ^ 0x07
            } else {
                c << 1
            };
            b += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const fn crc16_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut b = 0;
        while b < 8 {
            c = if c & 0x8000 != 0 {
                (c << 1) ^ 0x8005
            } else {
                c << 1
            };
            b += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC8: [u8; 256] = crc8_table();
static CRC16: [u16; 256] = crc16_table();

fn crc8(data: &[u8]) -> u8 {
    data.iter().fold(0, |c, &b| CRC8[(c ^ b) as usize])
}

fn crc16(data: &[u8]) -> u16 {
    data.iter()
        .fold(0, |c, &b| (c << 8) ^ CRC16[((c >> 8) as u8 ^ b) as usize])
}

/// How a residual is split into Rice partitions.
struct Rice {
    order: u32,
    params: Vec<u32>,
    bits: u64,
}

impl Rice {
    fn wide(&self) -> bool {
        self.params.iter().any(|&k| k > MAX_RICE)
    }
}

/// Bits of `count` values summing to `sum` under parameter `k`, as libFLAC
/// estimates them, and the best `k`.
fn best_param(count: u64, sum: u64) -> (u32, u64) {
    if count == 0 {
        return (0, 0);
    }
    let mean = sum / count;
    let guess = if mean == 0 {
        0
    } else {
        63 - mean.leading_zeros()
    };
    let guess = guess.min(MAX_RICE2);
    (guess.saturating_sub(1)..=(guess + 1).min(MAX_RICE2))
        .map(|k| (k, count * u64::from(k + 1) + (sum >> k)))
        .min_by_key(|&(_, bits)| bits)
        .expect("at least one parameter")
}

/// The cheapest partitioning of the residual of a block of `n` samples
/// predicted from `order` warm-up samples.
fn partition(residual: &[i64], n: usize, order: usize) -> Rice {
    let mut max = 0;
    while max < MAX_PARTITION_ORDER && n.is_multiple_of(2 << max) && (n >> (max + 1)) > order {
        max += 1;
    }
    let size = n >> max;
    let mut sums: Vec<(u64, u64)> = (0..1usize << max)
        .map(|p| {
            let start = (p * size).saturating_sub(order);
            let end = (p + 1) * size - order;
            let sum = residual[start..end].iter().map(|&r| zigzag(r)).sum();
            ((end - start) as u64, sum)
        })
        .collect();
    let mut best: Option<Rice> = None;
    for order in (0..=max).rev() {
        let chosen: Vec<(u32, u64)> = sums.iter().map(|&(c, s)| best_param(c, s)).collect();
        let wide = chosen.iter().any(|&(k, _)| k > MAX_RICE);
        let param_bits = if wide { 5 } else { 4 };
        let bits = 6 + chosen.iter().map(|&(_, b)| b + param_bits).sum::<u64>();
        if best.as_ref().is_none_or(|b| bits < b.bits) {
            best = Some(Rice {
                order,
                params: chosen.iter().map(|&(k, _)| k).collect(),
                bits,
            });
        }
        sums = sums
            .chunks(2)
            .map(|p| p.iter().fold((0, 0), |(c, s), &(pc, ps)| (c + pc, s + ps)))
            .collect();
    }
    best.expect("partition order 0 always fits")
}

enum Kind {
    Constant,
    Verbatim,
    Fixed,
    Lpc {
        precision: u32,
        shift: u32,
        coefs: Vec<i64>,
    },
}

/// One channel's subframe for a block, with what it costs.
struct Subframe {
    kind: Kind,
    order: usize,
    residual: Vec<i64>,
    rice: Option<Rice>,
    bits: u64,
}

/// A residual every decoder can hold: they keep residuals in 32 bits.
fn fits(residual: &[i64]) -> bool {
    residual
        .iter()
        .all(|&r| r > i64::from(i32::MIN) && r <= i64::from(i32::MAX))
}

fn fixed_residual(x: &[i64], order: usize) -> Vec<i64> {
    (order..x.len())
        .map(|i| match order {
            0 => x[i],
            1 => x[i] - x[i - 1],
            2 => x[i] - 2 * x[i - 1] + x[i - 2],
            3 => x[i] - 3 * x[i - 1] + 3 * x[i - 2] - x[i - 3],
            _ => x[i] - 4 * x[i - 1] + 6 * x[i - 2] - 4 * x[i - 3] + x[i - 4],
        })
        .collect()
}

/// Sums of absolute residuals of the fixed predictors of order 0 to 4,
/// over the samples from `MAX_FIXED_ORDER` on so that every order counts
/// the same span, in one pass as libFLAC does it.
fn fixed_sums(x: &[i64]) -> [u64; MAX_FIXED_ORDER + 1] {
    let mut sums = [0u64; MAX_FIXED_ORDER + 1];
    for w in x.windows(MAX_FIXED_ORDER + 1) {
        let e0 = w[4];
        let e1 = e0 - w[3];
        let e2 = e1 - (w[3] - w[2]);
        let e3 = e2 - (w[3] - 2 * w[2] + w[1]);
        let e4 = e3 - (w[3] - 3 * w[2] + 3 * w[1] - w[0]);
        for (s, e) in sums.iter_mut().zip([e0, e1, e2, e3, e4]) {
            *s += e.unsigned_abs();
        }
    }
    sums
}

fn fixed(x: &[i64], bps: u32) -> Option<Subframe> {
    let max = MAX_FIXED_ORDER.min(x.len() - 1);
    // libFLAC picks the order by the sum of absolute residuals.
    let order = if x.len() > MAX_FIXED_ORDER {
        let sums = fixed_sums(x);
        (0..=max).min_by_key(|&o| sums[o])?
    } else {
        0
    };
    let residual = fixed_residual(x, order);
    if !fits(&residual) {
        return None;
    }
    let rice = partition(&residual, x.len(), order);
    Some(Subframe {
        kind: Kind::Fixed,
        order,
        bits: 8 + order as u64 * u64::from(bps) + rice.bits,
        residual,
        rice: Some(rice),
    })
}

/// libFLAC's coefficient precision for a 4096-sample block.
fn qlp_precision(bits_per_sample: u32) -> u32 {
    match bits_per_sample {
        b if b < 16 => (2 + b / 2).max(5),
        16 => 12,
        _ => 15,
    }
}

/// Prediction coefficients for orders 1 to `max` (`x̂[n] = Σ a[j] x[n-1-j]`)
/// and the prediction error of each, by Levinson-Durbin.
fn levinson(autoc: &[f64], max: usize) -> Vec<(Vec<f64>, f64)> {
    let mut err = autoc[0];
    let mut a: Vec<f64> = Vec::new();
    let mut out = Vec::new();
    for m in 1..=max {
        let acc = autoc[m] - (1..m).map(|j| a[j - 1] * autoc[m - j]).sum::<f64>();
        let k = acc / err;
        let mut next: Vec<f64> = (0..m - 1).map(|j| a[j] - k * a[m - 2 - j]).collect();
        next.push(k);
        a = next;
        err *= 1.0 - k * k;
        if !err.is_finite() || err <= 0.0 {
            out.push((a.clone(), 0.0));
            break;
        }
        out.push((a.clone(), err));
    }
    out
}

/// Quantise as libFLAC does, carrying the rounding error along; None when
/// the coefficients are too large for a non-negative shift.
fn quantize(coefs: &[f64], precision: u32) -> Option<(Vec<i64>, u32)> {
    let cmax = coefs.iter().fold(0.0f64, |m, c| m.max(c.abs()));
    if cmax <= 0.0 || !cmax.is_finite() {
        return None;
    }
    // cmax lies in [2^log2, 2^(log2 + 1)).
    let log2 = cmax.log2().floor() as i32;
    let shift = (precision as i32 - 2 - log2).min(15);
    if shift < 0 {
        return None;
    }
    let qmax = (1i64 << (precision - 1)) - 1;
    let qmin = -(1i64 << (precision - 1));
    let scale = f64::from(1u32 << shift);
    let mut error = 0.0;
    let q = coefs
        .iter()
        .map(|&c| {
            error += c * scale;
            let q = (error.round() as i64).clamp(qmin, qmax);
            error -= q as f64;
            q
        })
        .collect();
    Some((q, shift as u32))
}

/// Tukey(0.5): a raised cosine over a quarter of the block at each end.
fn tukey(n: usize) -> Vec<f64> {
    let taper = (n / 4).max(1) as f64;
    (0..n)
        .map(|i| {
            let edge = i.min(n - 1 - i) as f64;
            if edge < taper {
                0.5 - 0.5 * (std::f64::consts::PI * edge / taper).cos()
            } else {
                1.0
            }
        })
        .collect()
}

/// `Σ a[i] b[i]` in four lanes, which the compiler can vectorise.
fn dot(a: &[f64], b: &[f64]) -> f64 {
    let mut lanes = [0.0f64; 4];
    let ((a4, a_rest), (b4, b_rest)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
    let tail: f64 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    for (x, y) in a4.iter().zip(b4) {
        for l in 0..4 {
            lanes[l] += x[l] * y[l];
        }
    }
    lanes.iter().sum::<f64>() + tail
}

fn lpc(x: &[i64], window: &[f64], bps: u32, sample_bits: u32) -> Option<Subframe> {
    let n = x.len();
    let max = MAX_LPC_ORDER.min(n / 2);
    if max == 0 {
        return None;
    }
    let windowed: Vec<f64> = x.iter().zip(window).map(|(&v, w)| v as f64 * w).collect();
    let autoc: Vec<f64> = (0..=max)
        .map(|lag| dot(&windowed[lag..], &windowed[..n - lag]))
        .collect();
    if autoc[0] <= 0.0 {
        return None;
    }
    let base_precision = qlp_precision(sample_bits);
    // The order libFLAC would pick: fewest expected bits, counting the
    // warm-up samples and coefficients.
    let (coefs, order) = levinson(&autoc, max)
        .into_iter()
        .enumerate()
        .map(|(i, (coefs, err))| {
            let order = i + 1;
            let per_sample = if err > 0.0 {
                (0.5 * (0.5 / n as f64 * err).log2()).max(0.0)
            } else {
                0.0
            };
            let bits =
                per_sample * (n - order) as f64 + (order as u32 * (bps + base_precision)) as f64;
            (coefs, order, bits)
        })
        .min_by(|a, b| a.2.total_cmp(&b.2))
        .map(|(coefs, order, _)| (coefs, order))?;
    // Keep 32-bit decoders exact for narrow samples, as libFLAC does.
    let precision = if bps <= 17 {
        base_precision.min(32 - bps - (usize::BITS - 1 - order.leading_zeros()))
    } else {
        base_precision
    };
    let (q, shift) = quantize(&coefs, precision)?;
    let residual: Vec<i64> = (order..n)
        .map(|i| {
            let sum: i64 = q
                .iter()
                .zip(x[i - order..i].iter().rev())
                .map(|(c, v)| c * v)
                .sum();
            x[i] - (sum >> shift)
        })
        .collect();
    if !fits(&residual) {
        return None;
    }
    let rice = partition(&residual, n, order);
    Some(Subframe {
        bits: 8
            + order as u64 * u64::from(bps)
            + 4
            + 5
            + order as u64 * u64::from(precision)
            + rice.bits,
        kind: Kind::Lpc {
            precision,
            shift,
            coefs: q,
        },
        order,
        residual,
        rice: Some(rice),
    })
}

/// The cheapest subframe for `x`, whose samples need `bps` bits
/// (`sample_bits` is the stream's depth; a side channel has one more).
fn best_subframe(x: &[i64], window: &[f64], bps: u32, sample_bits: u32) -> Subframe {
    if x.iter().all(|&v| v == x[0]) {
        return Subframe {
            kind: Kind::Constant,
            order: 0,
            residual: Vec::new(),
            rice: None,
            bits: 8 + u64::from(bps),
        };
    }
    let verbatim = Subframe {
        kind: Kind::Verbatim,
        order: 0,
        residual: Vec::new(),
        rice: None,
        bits: 8 + x.len() as u64 * u64::from(bps),
    };
    [fixed(x, bps), lpc(x, window, bps, sample_bits)]
        .into_iter()
        .flatten()
        .chain(std::iter::once(verbatim))
        .min_by_key(|s| s.bits)
        .expect("verbatim is always there")
}

fn write_subframe(bits: &mut Bits, x: &[i64], bps: u32, sub: &Subframe) {
    let order = sub.order as u64;
    let kind = match &sub.kind {
        Kind::Constant => 0,
        Kind::Verbatim => 1,
        Kind::Fixed => 8 | order,
        Kind::Lpc { .. } => 32 | (order - 1),
    };
    bits.put(kind << 1, 8);
    match &sub.kind {
        Kind::Constant => bits.signed(x[0], bps),
        Kind::Verbatim => x.iter().for_each(|&v| bits.signed(v, bps)),
        Kind::Fixed | Kind::Lpc { .. } => {
            x[..sub.order].iter().for_each(|&v| bits.signed(v, bps));
            if let Kind::Lpc {
                precision,
                shift,
                coefs,
            } = &sub.kind
            {
                bits.put(u64::from(precision - 1), 4);
                bits.put(u64::from(*shift), 5);
                coefs.iter().for_each(|&c| bits.signed(c, *precision));
            }
            let rice = sub
                .rice
                .as_ref()
                .expect("a predicted subframe has a residual");
            let wide = rice.wide();
            bits.put(u64::from(wide), 2);
            bits.put(u64::from(rice.order), 4);
            let size = x.len() >> rice.order;
            let mut at = 0;
            for (p, &k) in rice.params.iter().enumerate() {
                bits.put(u64::from(k), if wide { 5 } else { 4 });
                let count = if p == 0 { size - sub.order } else { size };
                for &r in &sub.residual[at..at + count] {
                    bits.rice(r, k);
                }
                at += count;
            }
        }
    }
}

/// FLAC's UTF-8-like coding of the frame number.
fn coded_number(bits: &mut Bits, n: u32) {
    if n < 0x80 {
        bits.put(u64::from(n), 8);
        return;
    }
    let bytes = match n {
        0..0x800 => 2,
        0x800..0x1_0000 => 3,
        0x1_0000..0x20_0000 => 4,
        0x20_0000..0x400_0000 => 5,
        _ => 6,
    };
    let lead = (0xFF00u32 >> bytes) as u8;
    bits.put(u64::from(lead | (n >> (6 * (bytes - 1))) as u8), 8);
    for i in (0..bytes - 1).rev() {
        bits.put(u64::from(0x80 | ((n >> (6 * i)) & 0x3F)), 8);
    }
}

fn rate_code(rate: u32) -> (u64, Option<(u64, u32)>) {
    match rate {
        88200 => (1, None),
        176400 => (2, None),
        192000 => (3, None),
        8000 => (4, None),
        16000 => (5, None),
        22050 => (6, None),
        24000 => (7, None),
        32000 => (8, None),
        44100 => (9, None),
        48000 => (10, None),
        96000 => (11, None),
        r if r % 1000 == 0 && r / 1000 < 256 => (12, Some((u64::from(r / 1000), 8))),
        r if r < 65536 => (13, Some((u64::from(r), 16))),
        r if r % 10 == 0 && r / 10 < 65536 => (14, Some((u64::from(r / 10), 16))),
        _ => (0, None),
    }
}

fn depth_code(bits: u32) -> u64 {
    match bits {
        8 => 1,
        12 => 2,
        16 => 4,
        20 => 5,
        24 => 6,
        32 => 7,
        _ => 0,
    }
}

/// Streams interleaved samples into FLAC frames on `out`.
pub(super) struct Encoder<W: Write> {
    out: W,
    rate: u32,
    bits: u32,
    pending: Vec<Vec<i64>>,
    window: Vec<f64>,
    frame: u32,
    total: u64,
    md5: Md5,
    frame_sizes: Option<(u32, u32)>,
    md5_bytes: Vec<u8>,
}

impl<W: Write> Encoder<W> {
    /// `bits` from 4 to 32, `channels` from 1 to 8.
    pub(super) fn new(out: W, rate: u32, channels: usize, bits: u32) -> Self {
        Encoder {
            out,
            rate,
            bits,
            pending: vec![Vec::with_capacity(BLOCK); channels],
            window: tukey(BLOCK),
            frame: 0,
            total: 0,
            md5: Md5::new(),
            frame_sizes: None,
            md5_bytes: Vec::new(),
        }
    }

    /// Interleaved samples, each within the stream's depth.
    pub(super) fn push(&mut self, samples: &[i64]) -> io::Result<()> {
        let bytes = self.bits.div_ceil(8) as usize;
        self.md5_bytes.clear();
        for &s in samples {
            self.md5_bytes.extend_from_slice(&s.to_le_bytes()[..bytes]);
        }
        self.md5.update(&self.md5_bytes);
        let channels = self.pending.len();
        for frame in samples.chunks_exact(channels) {
            for (c, &s) in frame.iter().enumerate() {
                self.pending[c].push(s);
            }
            if self.pending[0].len() == BLOCK {
                self.write_frame()?;
            }
        }
        Ok(())
    }

    /// Writes the last frame and returns `out` with the STREAMINFO payload.
    pub(super) fn finish(mut self) -> io::Result<(W, [u8; 34])> {
        if !self.pending[0].is_empty() {
            self.write_frame()?;
        }
        let (min_frame, max_frame) = self.frame_sizes.unwrap_or((0, 0));
        let mut info = Bits {
            out: Vec::with_capacity(34),
            acc: 0,
            n: 0,
        };
        info.put(BLOCK as u64, 16);
        info.put(BLOCK as u64, 16);
        info.put(u64::from(min_frame), 24);
        info.put(u64::from(max_frame), 24);
        info.put(u64::from(self.rate), 20);
        info.put(self.pending.len() as u64 - 1, 3);
        info.put(u64::from(self.bits - 1), 5);
        info.put(self.total >> 32, 4);
        info.put(self.total & 0xFFFF_FFFF, 32);
        info.out.extend_from_slice(&self.md5.finish());
        let streaminfo = info.out.try_into().expect("34 bytes");
        Ok((self.out, streaminfo))
    }

    fn write_frame(&mut self) -> io::Result<()> {
        let n = self.pending[0].len();
        let bits = self.bits;
        let mut out = Bits {
            out: Vec::with_capacity(n * self.pending.len() * bits as usize / 8),
            acc: 0,
            n: 0,
        };

        // The stereo decorrelation whose channels promise the smallest
        // second-order residual, as ffmpeg's encoder estimates it; a side
        // channel needs one more bit, which 32-bit streams lack.
        let (assignment, channels): (u64, Vec<(Vec<i64>, u32)>) =
            if self.pending.len() == 2 && bits < 32 && n > MAX_FIXED_ORDER {
                let (l, r) = (&self.pending[0], &self.pending[1]);
                let mid: Vec<i64> = l.iter().zip(r).map(|(a, b)| (a + b) >> 1).collect();
                let side: Vec<i64> = l.iter().zip(r).map(|(a, b)| a - b).collect();
                let [sl, sr, sm, ss] = [l, r, &mid, &side].map(|x| fixed_sums(x)[2]);
                let costs = [sl + sr, sl + ss, ss + sr, sm + ss];
                match (0..4).min_by_key(|&i| costs[i]).expect("four choices") {
                    0 => (1, vec![(l.clone(), bits), (r.clone(), bits)]),
                    1 => (8, vec![(l.clone(), bits), (side, bits + 1)]),
                    2 => (9, vec![(side, bits + 1), (r.clone(), bits)]),
                    _ => (10, vec![(mid, bits), (side, bits + 1)]),
                }
            } else {
                let channels = self.pending.iter().map(|x| (x.clone(), bits)).collect();
                (self.pending.len() as u64 - 1, channels)
            };
        let short;
        let window = if n == BLOCK {
            &self.window
        } else {
            short = tukey(n);
            &short
        };
        let channels: Vec<(Vec<i64>, u32, Subframe)> = channels
            .into_iter()
            .map(|(x, bps)| {
                let sub = best_subframe(&x, window, bps, bits);
                (x, bps, sub)
            })
            .collect();

        out.put(0xFFF8, 16);
        let block_code = match n {
            BLOCK => (12, None),
            n if n <= 256 => (6, Some((n as u64 - 1, 8))),
            n => (7, Some((n as u64 - 1, 16))),
        };
        let (rate, rate_extra) = rate_code(self.rate);
        out.put(block_code.0, 4);
        out.put(rate, 4);
        out.put(assignment, 4);
        out.put(depth_code(bits), 3);
        out.put(0, 1);
        coded_number(&mut out, self.frame);
        for (value, len) in block_code.1.into_iter().chain(rate_extra) {
            out.put(value, len);
        }
        let crc = crc8(&out.out);
        out.put(u64::from(crc), 8);

        for (x, bps, sub) in &channels {
            write_subframe(&mut out, x, *bps, sub);
        }
        out.align();
        let crc = crc16(&out.out);
        out.put(u64::from(crc), 16);

        self.out.write_all(&out.out)?;
        let size = out.out.len() as u32;
        self.frame_sizes = Some(match self.frame_sizes {
            Some((lo, hi)) => (lo.min(size), hi.max(size)),
            None => (size, size),
        });
        self.frame += 1;
        self.total += n as u64;
        self.pending.iter_mut().for_each(Vec::clear);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crcs_match_the_reference_values() {
        // CRC-8/SMBUS and CRC-16/UMTS (FLAC's polynomials, init 0) of "123456789".
        assert_eq!(crc8(b"123456789"), 0xF4);
        assert_eq!(crc16(b"123456789"), 0xFEE8);
    }

    #[test]
    fn frame_numbers_use_the_utf8_coding() {
        for (n, bytes) in [
            (0u32, vec![0x00]),
            (0x7F, vec![0x7F]),
            (0x80, vec![0xC2, 0x80]),
            (0x7FF, vec![0xDF, 0xBF]),
            (0x800, vec![0xE0, 0xA0, 0x80]),
            (0xFFFF, vec![0xEF, 0xBF, 0xBF]),
            (0x10000, vec![0xF0, 0x90, 0x80, 0x80]),
        ] {
            let mut bits = Bits {
                out: Vec::new(),
                acc: 0,
                n: 0,
            };
            coded_number(&mut bits, n);
            assert_eq!(bits.out, bytes, "{n:#x}");
        }
    }

    #[test]
    fn rice_partitions_cover_the_residual() {
        let residual: Vec<i64> = (0..4096 - 2).map(|i| (i % 50) - 25).collect();
        let rice = partition(&residual, 4096, 2);
        let size = 4096 >> rice.order;
        assert_eq!(rice.params.len(), 1 << rice.order);
        assert_eq!(size * rice.params.len() - 2, residual.len());
    }
}
