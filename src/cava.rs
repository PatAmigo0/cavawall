//! cava's analysis in process: a port of cava 1.0.0's cavacore (the two FFTs,
//! the bands, falloff, integral and automatic sensitivity) and of the output
//! stage in cava.c, down to the 16-bit raw frame cava writes. The same samples
//! give the same frame, up to FFT rounding. cava is MIT; its notice is in
//! LICENSE.cava
//!
//! Where it departs from cava, the frame does not change: the input is a ring
//! rather than an array shifted every frame, a window of silence skips the
//! FFTs, monstercat is one pass each way rather than a `pow` per pair of bars,
//! and the frame lands in memory rather than one `write` per bar. The one
//! change that moves a bar is opt-out: unless `precise`, the FFTs run in f32
//! and the bass one on the input filtered and kept at an eighth of the rate

use crate::math::{fma, fma64};
use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use std::sync::Arc;

/// cava's `[general]` and `[smoothing]` keys, resolved
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub rate: u32,
    pub framerate: u32,
    /// Bars in the frame; each channel gets half of them in stereo
    pub bars: usize,
    pub layout: Layout,
    pub autosens: bool,
    /// `sensitivity` / 100
    pub sens: f64,
    /// `noise_reduction` / 100
    pub noise_reduction: f64,
    pub monstercat: f64,
    pub waves: bool,
    /// Seconds of silence before the analysis sleeps; 0 never
    pub sleep_timer: u32,
    pub low_cut_off: u32,
    pub high_cut_off: u32,
    /// The FFTs as cava runs them, in f64 and the bass one on every frame.
    /// Off, they run in f32 at half size, unpacked per bar, and the bass one
    /// on an eighth of the frames, for about a quarter of the cost; a bar
    /// lands within 1/2000 of its height of cava's
    pub precise: bool,
}

impl Default for Settings {
    /// cava's own defaults
    fn default() -> Self {
        Self {
            rate: 48_000,
            framerate: 60,
            bars: 32,
            layout: Layout::Stereo,
            autosens: true,
            sens: 1.0,
            noise_reduction: 0.77,
            monstercat: 0.0,
            waves: false,
            sleep_timer: 0,
            low_cut_off: 50,
            high_cut_off: 8_000,
            precise: false,
        }
    }
}

/// How the two channels become one row: cava's `channels` and `mono_option`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Left half mirrored, lowest bands in the middle
    Stereo,
    Average,
    Left,
    Right,
}

/// cava's raw output at `bit_format = 16bit`
const HEIGHT: f64 = 65_535.0;
/// Samples cava's input thread holds before it discards them all
const PENDING_CAP: usize = 16_384;
/// State this small shows as 0 at any sensitivity: cleared, so a silent
/// analysis settles and stops working
const FLUSH: f64 = 1e-30;

/// What a band sum needs of an FFT: one channel's spectrum over the newest
/// frames of its ring, and a bar's summed magnitudes in it
trait Spectrum<S> {
    /// Working space a transform borrows: one buffer serves both FFTs,
    /// which run in turn, so it stays in cache between them
    type Scratch: ?Sized;
    /// `ring` is one channel, oldest frame at `head`
    fn run(&mut self, ring: &[S], head: usize, scratch: &mut Self::Scratch);
    fn band(&self, bins: std::ops::Range<usize>) -> f64;
}

/// cava's Hann window over `len` frames, at frame `n`
fn hann(n: f64, len: usize) -> f64 {
    0.5 * (1.0 - (2.0 * std::f64::consts::PI * n / (len - 1) as f64).cos())
}

/// One FFT as cava runs it, for the exact path: the whole window, a real
/// FFT, the whole spectrum
struct Fft {
    size: usize,
    window: Box<[f64]>,
    plan: Arc<dyn RealToComplex<f64>>,
    input: Box<[f64]>,
    /// One channel at a time: the other reuses the buffers while they are
    /// still in cache
    spectrum: Box<[Complex<f64>]>,
}

impl Fft {
    fn new(size: usize, planner: &mut RealFftPlanner<f64>) -> Self {
        let plan = planner.plan_fft_forward(size);
        Self {
            size,
            window: (0..size).map(|i| hann((size - 1 - i) as f64, size)).collect(),
            input: plan.make_input_vec().into_boxed_slice(),
            spectrum: plan.make_output_vec().into_boxed_slice(),
            plan,
        }
    }

    fn scratch_len(&self) -> usize {
        self.plan.get_scratch_len()
    }
}

impl<S: Copy> Spectrum<S> for Fft
where
    f64: From<S>,
{
    type Scratch = [Complex<f64>];

    fn run(&mut self, ring: &[S], head: usize, scratch: &mut [Complex<f64>]) {
        let start = (head + ring.len() - self.size) % ring.len();
        let first = &ring[start..(start + self.size).min(ring.len())];
        let second = &ring[..self.size - first.len()];
        let (a, b) = self.input.split_at_mut(first.len());
        let (wa, wb) = self.window.split_at(first.len());
        for ((x, s), w) in a.iter_mut().zip(first).zip(wa) {
            *x = *w * f64::from(*s);
        }
        for ((x, s), w) in b.iter_mut().zip(second).zip(wb) {
            *x = *w * f64::from(*s);
        }
        let len = self.plan.get_scratch_len();
        self.plan
            .process_with_scratch(&mut self.input, &mut self.spectrum, &mut scratch[..len])
            .expect("buffers come from the plan");
    }

    /// The square root of the square sum where cava calls hypot: the same
    /// to the last bit or two, at a fraction of the cost
    fn band(&self, bins: std::ops::Range<usize>) -> f64 {
        self.spectrum[bins].iter().map(|c| fma64(c.re, c.re, c.im * c.im).sqrt()).sum()
    }
}

/// The default path's FFT: a complex FFT of half the size over the windowed
/// frames taken in pairs, in place. Only the bins bars read are unpacked
/// from it, all in one pass, and a bar sums its run of them
struct FastFft {
    size: usize,
    /// The first half of the symmetric window, which the second half mirrors
    half_window: Box<[f32]>,
    /// The windowed frames as pairs, then their transform
    buf: Box<[Complex<f32>]>,
    plan: Arc<dyn rustfft::Fft<f32>>,
    /// e^(-2 pi i k / size) for every bin a bar reads
    twiddles: Box<[Complex<f32>]>,
    /// On decimated frames, per bin, what turns twice a magnitude into the
    /// full FFT's: the filter undone and the kept eighth made up. Empty
    /// otherwise, where it is a half for every bin
    weights: Box<[f32]>,
    /// Each bin a bar reads, unpacked and weighted by the last `run`
    mags: Box<[f32]>,
}

impl FastFft {
    /// `bins` is one past the highest bin a bar reads
    fn new(size: usize, bins: usize, planner: &mut rustfft::FftPlanner<f32>) -> Self {
        Self::build(size, |n| hann(n as f64, size), None, bins, planner)
    }

    /// The bass FFT of `full` frames, run on `Decimated` frames: the same
    /// span and bins with an eighth of the frames. Its window is the full
    /// one taken at each kept frame's centre
    fn decimated(full: usize, bins: usize, planner: &mut rustfft::FftPlanner<f32>) -> Self {
        let size = full / DECIMATE;
        let at = |j: usize| hann(fma64(j as f64, DECIMATE as f64, (DECIMATE - 1) as f64 / 2.0), full);
        let gain = f64::from(TAPS.iter().sum::<i32>());
        let scale = (0..full).map(|n| hann(n as f64, full)).sum::<f64>() / ((0..size).map(at).sum::<f64>() * gain);
        // The filter is a running sum of DECIMATE twice over
        let response = |k: usize| {
            let half = std::f64::consts::PI * k as f64 / full as f64;
            if k == 0 { 1.0 } else { ((DECIMATE as f64 * half).sin() / (DECIMATE as f64 * half.sin())).powi(2) }
        };
        Self::build(size, at, Some(&|k| 0.5 * scale / response(k)), bins, planner)
    }

    fn build(size: usize, window: impl Fn(usize) -> f64, weight: Option<&dyn Fn(usize) -> f64>, bins: usize, planner: &mut rustfft::FftPlanner<f32>) -> Self {
        assert!(size.is_multiple_of(2), "real frames pair up into the half-size transform");
        let plan = planner.plan_fft_forward(size / 2);
        let turn = |k: usize| {
            let a = -2.0 * std::f64::consts::PI * k as f64 / size as f64;
            Complex::new(a.cos() as f32, a.sin() as f32)
        };
        Self {
            size,
            half_window: (0..size / 2).map(|n| window(n) as f32).collect(),
            buf: vec![Complex::new(0.0, 0.0); size / 2].into_boxed_slice(),
            twiddles: (0..bins).map(turn).collect(),
            weights: weight.map_or_else(Box::default, |w| (0..bins).map(|k| w(k) as f32).collect()),
            mags: vec![0.0; bins].into_boxed_slice(),
            plan,
        }
    }

    /// Bins 1 up to the highest a bar reads, unpacked from the transform and
    /// weighted into `mags`. One flat pass fills SIMD lanes, where most bars
    /// alone span fewer bins than a vector holds
    fn unpack(&mut self) {
        let (z, m) = (&*self.buf, self.buf.len());
        let top = self.mags.len().min(m);
        if top < 2 {
            return;
        }
        // Bin k pairs with m - k: forwards through one, backwards through the other
        let len = top - 1;
        let (fwd, back, tw) = (&z[1..top], &z[m - len..m], &self.twiddles[1..top]);
        let out = &mut self.mags[1..top];
        let lanes = out.iter_mut().zip(fwd).zip(back.iter().rev()).zip(tw);
        if self.weights.is_empty() {
            for (((o, f), b), t) in lanes {
                *o = 0.5 * unpacked(*f, *b, *t);
            }
        } else {
            for ((((o, f), b), t), w) in lanes.zip(&self.weights[1..top]) {
                *o = unpacked(*f, *b, *t) * w;
            }
        }
    }
}

/// A sum in eight lanes, which the compiler keeps in one vector register:
/// a plain float sum must go in order, one add at a time
fn sum8(v: &[f32]) -> f32 {
    let (chunks, rest) = v.as_chunks::<8>();
    let mut acc = [0.0f32; 8];
    for c in chunks {
        for j in 0..8 {
            acc[j] += c[j];
        }
    }
    acc.iter().sum::<f32>() + rest.iter().sum::<f32>()
}

/// `src` windowed into `dst`, which sit at window position `from` on: the
/// first half of the window read forwards, the second half backwards
#[inline]
fn windowed<S: Copy>(dst: &mut [f32], src: &[S], from: usize, half: &[f32])
where
    f32: From<S>,
{
    let h = half.len();
    let split = h.saturating_sub(from).min(dst.len());
    let (d1, d2) = dst.split_at_mut(split);
    let (s1, s2) = src.split_at(split);
    for ((d, s), w) in d1.iter_mut().zip(s1).zip(&half[from.min(h)..from.min(h) + split]) {
        *d = *w * f32::from(*s);
    }
    if d2.is_empty() {
        return;
    }
    let p = from + split;
    let back = &half[2 * h - p - d2.len()..2 * h - p];
    for ((d, s), w) in d2.iter_mut().zip(s2).zip(back.iter().rev()) {
        *d = *w * f32::from(*s);
    }
}

/// Twice bin k's magnitude, from the half-size transform's bins k and
/// m - k: the even frames' spectrum plus the odd frames' turned by w
#[inline]
fn unpacked(a: Complex<f32>, mirror: Complex<f32>, w: Complex<f32>) -> f32 {
    let (sr, si) = (a.re + mirror.re, a.im - mirror.im);
    let (dr, di) = (a.re - mirror.re, a.im + mirror.im);
    let xr = fma(w.im, dr, fma(w.re, di, sr));
    let xi = fma(w.im, di, fma(-w.re, dr, si));
    fma(xr, xr, xi * xi).sqrt()
}

impl FastFft {
    fn scratch_len(&self) -> usize {
        self.plan.get_inplace_scratch_len()
    }
}

impl<S: Copy> Spectrum<S> for FastFft
where
    f32: From<S>,
{
    type Scratch = [Complex<f32>];

    fn run(&mut self, ring: &[S], head: usize, scratch: &mut [Complex<f32>]) {
        let n = self.size;
        let start = (head + ring.len() - n) % ring.len();
        let first = &ring[start..(start + n).min(ring.len())];
        let second = &ring[..n - first.len()];
        // SAFETY: Complex<f32> is repr(C) of two f32, so the buffer is its
        // length twice over in f32: the `n` real frames the transform pairs up
        let x = unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr().cast::<f32>(), self.buf.len() * 2) };
        let (x1, x2) = x.split_at_mut(first.len());
        windowed(x1, first, 0, &self.half_window);
        windowed(x2, second, first.len(), &self.half_window);
        let len = self.plan.get_inplace_scratch_len();
        self.plan.process_with_scratch(&mut self.buf, &mut scratch[..len]);
        self.unpack();
    }

    fn band(&self, bins: std::ops::Range<usize>) -> f64 {
        let (z, m) = (&*self.buf, self.buf.len());
        let weight = |k: usize| self.weights.get(k).copied().unwrap_or(0.5);
        let mut sum = 0.0f32;
        let (mut lo, hi) = (bins.start, bins.end.min(m + 1));
        if lo == 0 && hi > 0 {
            sum = fma(unpacked(z[0], z[0], self.twiddles[0]), weight(0), sum);
            lo = 1;
        }
        let top = hi.min(m);
        if lo < top {
            sum += sum8(&self.mags[lo..top]);
        }
        if hi > m {
            sum = fma(unpacked(z[0], z[0], Complex::new(-1.0, 0.0)), weight(m), sum);
        }
        f64::from(sum)
    }
}

/// One frame kept per this many, for the bass FFT
const DECIMATE: usize = 8;
/// Two eight-frame running sums in one: zero at every multiple of the kept
/// rate, so nothing folds onto the bass, and within 0.1% of flat below 100 Hz
const TAPS: [i32; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 7, 6, 5, 4, 3, 2, 1];

/// The input low-passed and kept at an eighth of the rate, as long as the
/// bass FFT's span: left then right, each oldest first from `head`
struct Decimated {
    ring: Box<[f32]>,
    head: usize,
    /// Input frames taken since the last one kept
    since: usize,
}

impl Decimated {
    fn new(len: usize) -> Self {
        Self { ring: vec![0.0; len * 2].into_boxed_slice(), head: 0, since: 0 }
    }

    /// Keep every eighth of the `count` newest frames of the planar `raw`,
    /// which end before `end`. Silent ones filter to silence
    fn push(&mut self, raw: &[i16], end: usize, count: usize, silent: bool) {
        let (len, kept) = (raw.len() / 2, self.ring.len() / 2);
        let (left, right) = raw.split_at(len);
        let (l, r) = self.ring.split_at_mut(kept);
        let mut i = DECIMATE - 1 - self.since;
        while i < count {
            let at = (end + len - count + i) % len;
            (l[self.head], r[self.head]) = if silent { (0.0, 0.0) } else { (lowpass(left, at), lowpass(right, at)) };
            self.head = (self.head + 1) % kept;
            i += DECIMATE;
        }
        self.since = (self.since + count) % DECIMATE;
    }
}

/// The filtered frame at `at` in one channel, from it and the ones before
fn lowpass(ch: &[i16], at: usize) -> f32 {
    let sum: i32 = if at + 1 >= TAPS.len() {
        ch[at + 1 - TAPS.len()..=at].iter().zip(TAPS).map(|(s, h)| h * i32::from(*s)).sum()
    } else {
        let start = at + ch.len() + 1 - TAPS.len();
        TAPS.iter().enumerate().map(|(m, &h)| h * i32::from(ch[(start + m) % ch.len()])).sum()
    };
    // Exact: at most 2^21 in size
    sum as f32
}

/// Both FFTs, the bass one first, and the scratch they share
enum Ffts {
    /// The default: f32, no spectrum kept, the bass FFT on decimated frames
    /// when its bars allow
    Fast(FastFft, FastFft, Box<[Complex<f32>]>),
    /// As cava runs them
    Exact(Fft, Fft, Box<[Complex<f64>]>),
}

/// Which FFT bins each bar sums, and its eq
struct Bands {
    /// In the bass spectrum below `bass`, in the treble one from there
    bins: Box<[std::ops::Range<usize>]>,
    eq: Box<[f64]>,
    bass: usize,
}

impl Bands {
    /// Each bar's eq'd sum of its bins in channel `ch`, from the spectra the
    /// FFTs hold now, into that channel's half of `out`
    fn sum<B, T, S>(&self, ch: usize, (bass, treble): (&B, &T), out: &mut [f64])
    where
        B: Spectrum<S> + ?Sized,
        T: Spectrum<i16> + ?Sized,
    {
        let bars = self.eq.len();
        for (n, v) in out[ch * bars..(ch + 1) * bars].iter_mut().enumerate() {
            let sum = if n < self.bass { bass.band(self.bins[n].clone()) } else { treble.band(self.bins[n].clone()) };
            *v = sum * self.eq[n];
        }
    }
}

/// Every row's band sums, both channels into each row's `out`, left first:
/// one channel's FFTs, every row's sums, then the other channel in the same
/// buffers. An FFT no row reads is not run: past 100 Hz the bass one's only
/// use is the bars below it
fn fill_rows<B, T, S, X>((bass, treble, scratch): (&mut B, &mut T, &mut X), raw: (&[i16], usize), low: (&[S], usize), used: [bool; 2], rows: &mut [Row])
where
    B: Spectrum<S, Scratch = X>,
    T: Spectrum<i16, Scratch = X>,
    S: Copy,
    X: ?Sized,
{
    let (rl, ll) = (raw.0.len() / 2, low.0.len() / 2);
    let bass_read = rows.iter().any(|r| r.bands.bass > 0);
    let treble_read = rows.iter().any(|r| r.bands.bass < r.bands.eq.len());
    for ch in (0..2).filter(|&ch| used[ch]) {
        if bass_read {
            bass.run(&low.0[ch * ll..(ch + 1) * ll], low.1, scratch);
        }
        if treble_read {
            treble.run(&raw.0[ch * rl..(ch + 1) * rl], raw.1, scratch);
        }
        for row in rows.iter_mut() {
            row.bands.sum::<B, T, S>(ch, (bass, treble), &mut row.out);
        }
    }
}

/// The input every bar count reads: the newest frames, the bass frames kept
/// at an eighth of the rate, and the two FFTs over them. Only which bins a
/// bar sums depends on the count, so one transform serves every count
struct Input {
    rate: u32,
    /// cavacore's estimate of the frame rate, from the batches it is handed
    framerate: f64,
    frame_skip: u32,
    /// The channels anything shows: a one-sided layout leaves the other
    /// channel's FFTs and smoothing undone, and its bars at zero
    used: [bool; 2],
    /// The newest frames, left then right, `len` each, as many as the bass
    /// FFT takes; `head` is the oldest and the next one written
    ring: Box<[i16]>,
    len: usize,
    head: usize,
    /// Frames since the last that was not silent, up to `len`: at `len`,
    /// every window is silent and its spectrum zero
    quiet: usize,
    ffts: Ffts,
    /// For the fast bass FFT, when it runs on decimated frames
    decimated: Option<Decimated>,
}

/// One bar count's share: which bins its bars sum, cavacore's smoothing and
/// sensitivity, and cava.c's output stage
struct Row {
    bands: Bands,
    sens: f64,
    sens_init: bool,
    /// `cava_out`, then the smoothing state, per bar of both channels, left first
    out: Box<[f64]>,
    fall: Box<[f64]>,
    mem: Box<[f64]>,
    peak: Box<[f64]>,
    prev: Box<[f64]>,
    /// `bars_left` and `bars_right`, and the scratch monstercat and waves
    /// sweep with
    left: Box<[f32]>,
    right: Box<[f32]>,
    envelope: Box<[f64]>,
    parabolas: Parabolas,
    /// The frame, a height a bar
    frame: Box<[u16]>,
}

/// The FFT size cavacore picks for a rate
const fn fft_size(rate: u32) -> usize {
    let k = match rate {
        0..=8_125 => 1,
        8_126..=16_250 => 2,
        16_251..=32_500 => 4,
        32_501..=75_000 => 8,
        75_001..=150_000 => 16,
        150_001..=300_000 => 32,
        _ => 64,
    };
    512 * k
}

/// Bins per bar, the bass bar count and the eq, exactly as `cava_init`
/// works them out: its float and integer steps decide which bins each bar
/// sums, so they are kept, casts and all
#[expect(clippy::suboptimal_flops, reason = "cava_init's own unfused steps pick the bins")]
fn bands(bars: usize, rate: u32, bass_size: usize, size: usize, low: u32, high: u32) -> (Vec<std::ops::Range<usize>>, Vec<f64>, usize) {
    const BASS_CUT_OFF: f32 = 100.0;
    let n_bars = bars as f32;
    let frequency_constant = f64::from(low as f32 / high as f32).log10() / f64::from(1.0 / (n_bars + 1.0) - 1.0);
    let min_bandwidth = (rate / bass_size as u32) as f32;
    let half = (rate / 2) as f32;
    let (bass_half, half_size) = (bass_size as i32 / 2, size as i32 / 2);
    let mut cut_off = vec![0.0f32; bars + 1];
    let mut relative = vec![0.0f32; bars + 1];
    let mut lower = vec![0i32; bars + 1];
    let mut upper = vec![0i32; bars + 1];
    let (mut bass_bars, mut first_bar) = (0usize, true);
    for n in 0..=bars {
        let coefficient = -frequency_constant + f64::from((n as f32 + 1.0) / (n_bars + 1.0)) * frequency_constant;
        cut_off[n] = (f64::from(high) * 10f64.powf(coefficient)) as f32;
        if n > 0 && cut_off[n - 1] >= cut_off[n] {
            cut_off[n] = cut_off[n - 1] + min_bandwidth;
        }
        relative[n] = cut_off[n] / half;
        if cut_off[n] < BASS_CUT_OFF {
            lower[n] = (relative[n] * bass_half as f32) as i32;
            bass_bars += 1;
            if bass_bars > 1 {
                first_bar = false;
            }
            lower[n] = lower[n].min(bass_half);
        } else {
            lower[n] = f64::from(relative[n] * half_size as f32).ceil() as i32;
            if n == bass_bars {
                first_bar = true;
                if n > 0 {
                    upper[n - 1] = (relative[n] * bass_half as f32 - 1.0) as i32;
                }
            } else {
                first_bar = false;
            }
            lower[n] = lower[n].min(half_size);
        }
        if n > 0 {
            if first_bar {
                if upper[n - 1] < lower[n - 1] {
                    upper[n - 1] = lower[n - 1] + 1;
                }
            } else {
                upper[n - 1] = lower[n] - 1;
                // Bars bunched in the bass are pushed up a bin at a time
                if lower[n] <= lower[n - 1] {
                    let room = if n < bass_bars { lower[n - 1] < bass_half } else { lower[n - 1] < half_size };
                    if room {
                        lower[n] = lower[n - 1] + 1;
                        upper[n - 1] = lower[n] - 1;
                    }
                }
            }
        }
        relative[n] = lower[n] as f32 / if n < bass_bars { bass_half as f32 } else { half_size as f32 };
        cut_off[n] = relative[n] * (rate as f32 / 2.0);
    }
    let eq = (0..bars)
        .map(|n| {
            let fft = if n < bass_bars { bass_size } else { size };
            1.0 / 268_435_456.0 * f64::from(cut_off[n + 1]).powf(0.85) / (fft as f64).log2()
                / f64::from(upper[n] - lower[n] + 1)
        })
        .collect();
    // Kept inside the spectrum: past its end cava reads out of bounds
    let bins = (0..bars)
        .map(|n| {
            let len = if n < bass_bars { bass_size / 2 + 1 } else { size / 2 + 1 } as i32;
            let lo = lower[n].clamp(0, len);
            lo as usize..(upper[n] + 1).clamp(lo, len) as usize
        })
        .collect();
    (bins, eq, bass_bars)
}

impl Input {
    /// `cava_execute`'s first half: `new` frames into the ring, and the bass
    /// ones kept. True when every frame of them was silent
    fn take_in(&mut self, new: &[[i16; 2]]) -> bool {
        let len = self.len;
        // cava keeps the oldest of an oversized batch
        let new = &new[..new.len().min(len)];
        if new.is_empty() {
            self.frame_skip = self.frame_skip.saturating_add(1);
            return true;
        }
        self.framerate -= self.framerate / 64.0;
        self.framerate += f64::from(self.rate) * f64::from(self.frame_skip) / new.len() as f64 / 64.0;
        self.frame_skip = 1;
        let was_silent = self.quiet == len;
        let loud = new.iter().rposition(|f| f[0] != 0 || f[1] != 0);
        let silence = loud.is_none();
        self.quiet = match loud {
            Some(i) => new.len() - 1 - i,
            None => (self.quiet + new.len()).min(len),
        };
        // The decimator filters each frame it keeps with the ones before
        // it, so a batch near the ring's length goes in two halves: each
        // is filtered before the next one lands on that history
        let half = if self.decimated.is_some() && new.len() > len - TAPS.len() { new.len() / 2 } else { new.len() };
        for part in [&new[..half], &new[half..]] {
            if part.is_empty() {
                continue;
            }
            // Silence written over silence changes nothing but where the
            // oldest frame is
            if !(silence && was_silent) {
                let (l, r) = self.ring.split_at_mut(len);
                let (a, b) = part.split_at(part.len().min(len - self.head));
                for ((l, r), f) in l[self.head..].iter_mut().zip(&mut r[self.head..]).zip(a) {
                    *l = f[0];
                    *r = f[1];
                }
                for ((l, r), f) in l.iter_mut().zip(r.iter_mut()).zip(b) {
                    *l = f[0];
                    *r = f[1];
                }
            }
            self.head = (self.head + part.len()) % len;
            if let Some(d) = &mut self.decimated {
                d.push(&self.ring, self.head, part.len(), silence && was_silent);
            }
        }
        silence
    }

    /// Every row's band sums from the newest frames, or zero once every
    /// window is silent
    fn spectra(&mut self, rows: &mut [Row]) {
        if self.quiet >= self.len {
            for r in rows.iter_mut() {
                r.out.fill(0.0);
            }
            return;
        }
        let raw = (&*self.ring, self.head);
        match (&mut self.ffts, &self.decimated) {
            (Ffts::Fast(b, t, x), Some(d)) => fill_rows((b, t, &mut **x), raw, (&*d.ring, d.head), self.used, rows),
            (Ffts::Fast(b, t, x), None) => fill_rows((b, t, &mut **x), raw, raw, self.used, rows),
            (Ffts::Exact(b, t, x), _) => fill_rows((b, t, &mut **x), raw, raw, self.used, rows),
        }
    }
}

impl Row {
    fn new(bands: Bands, per_channel: usize, bars: usize) -> Self {
        let zeros = || vec![0.0; per_channel * 2].into_boxed_slice();
        let zeros32 = || vec![0.0f32; per_channel].into_boxed_slice();
        Self {
            bands,
            sens: 1.0,
            sens_init: true,
            out: zeros(),
            fall: zeros(),
            mem: zeros(),
            peak: zeros(),
            prev: zeros(),
            left: zeros32(),
            right: zeros32(),
            envelope: vec![0.0; per_channel].into_boxed_slice(),
            parabolas: Parabolas::new(f64::from((HEIGHT / 912.76) as f32), per_channel),
            frame: vec![0; bars].into_boxed_slice(),
        }
    }

    /// `cava_execute`'s second half over this row's sums: sensitivity,
    /// falloff and integral, and the sensitivity's next step
    #[expect(clippy::suboptimal_flops, reason = "cavacore's unfused arithmetic, so the frames match its own")]
    fn settle(&mut self, silence: bool, (autosens, fused): (bool, bool), framerate_mod: f64, mods: (f64, f64, f64)) {
        if autosens {
            for v in &mut self.out {
                *v *= self.sens;
            }
        }
        let bars = &mut Bars { out: &mut self.out, fall: &mut self.fall, mem: &mut self.mem, peak: &mut self.peak, prev: &mut self.prev };
        let overshoot = if fused { smooth::<true>(bars, mods, autosens) } else { smooth::<false>(bars, mods, autosens) };
        if autosens {
            if overshoot {
                self.sens *= 1.0 - 0.02 * framerate_mod;
                self.sens_init = false;
            } else if !silence {
                self.sens *= 1.0 + 0.001 * framerate_mod;
                if self.sens_init {
                    self.sens *= 1.0 + 0.1 * framerate_mod;
                }
            }
        }
    }

    /// cava.c's output stage: the sums scaled to its 16 bits, monstercat or
    /// waves, and the channels laid out into `frame`
    fn output(&mut self, settings: &Settings, used: [bool; 2]) {
        let n = self.left.len();
        for (i, v) in self.out.iter().enumerate() {
            let v = (v * settings.sens).clamp(0.0, 1.0) * HEIGHT;
            if i < n {
                self.left[i] = v as f32;
            } else {
                self.right[i - n] = v as f32;
            }
        }
        if settings.monstercat != 0.0 {
            for (_, bars) in [&mut self.left, &mut self.right].into_iter().enumerate().filter(|(ch, _)| used[*ch]) {
                if settings.waves {
                    waves(bars, &mut self.parabolas);
                } else if settings.monstercat > 0.0 {
                    monstercat(bars, settings.monstercat * 1.5, &mut self.envelope);
                }
            }
        }
        let cells = &mut *self.frame;
        let cell = |v: f32| (v as i32).clamp(0, 65_535) as u16;
        match settings.layout {
            Layout::Stereo => {
                let (l, r) = cells.split_at_mut(self.left.len());
                for (c, v) in l.iter_mut().zip(self.left.iter().rev()) {
                    *c = cell(*v);
                }
                for (c, v) in r.iter_mut().zip(&*self.right) {
                    *c = cell(*v);
                }
            }
            Layout::Average => {
                for ((c, l), r) in cells.iter_mut().zip(&*self.left).zip(&*self.right) {
                    *c = cell((l + r) / 2.0);
                }
            }
            Layout::Left => cells.iter_mut().zip(&*self.left).for_each(|(c, v)| *c = cell(*v)),
            Layout::Right => cells.iter_mut().zip(&*self.right).for_each(|(c, v)| *c = cell(*v)),
        }
    }
}

/// The smoothing state of every bar, borrowed apart
struct Bars<'a> {
    out: &'a mut [f64],
    fall: &'a mut [f64],
    mem: &'a mut [f64],
    peak: &'a mut [f64],
    prev: &'a mut [f64],
}

/// cavacore's falloff and integral over every bar, with selects where it
/// branches, so there is nothing for the branch predictor to guess and the
/// compiler can fill lanes. `FUSED` folds each multiply-add into one; off,
/// the arithmetic is cavacore's, step for step, for its bits. True when a
/// bar went over 1 with automatic sensitivity on
#[expect(clippy::suboptimal_flops, reason = "cavacore's unfused arithmetic, so the frames match its own")]
#[expect(clippy::needless_bitwise_bool, reason = "a lazy && is the branch this loop does without")]
#[inline(never)]
fn smooth<const FUSED: bool>(b: &mut Bars<'_>, (noise_reduction, gravity_mod, integral_mod): (f64, f64, f64), autosens: bool) -> bool {
    let gate = noise_reduction > 0.1;
    let integral = noise_reduction / integral_mod;
    let mut overshoot = false;
    let n = b.out.len();
    let (fall, mem, peak, prev) = (&mut b.fall[..n], &mut b.mem[..n], &mut b.peak[..n], &mut b.prev[..n]);
    for i in 0..n {
        let v = b.out[i];
        let falling = gate & (v < prev[i]);
        let held = if FUSED { fma64(-fall[i] * fall[i], gravity_mod, 1.0) } else { 1.0 - fall[i] * fall[i] * gravity_mod };
        let fallen = (peak[i] * held).max(0.0);
        let shown = if falling { fallen } else { v };
        peak[i] = if falling { peak[i] } else { v };
        fall[i] = if falling { fall[i] + 0.028 } else { 0.0 };
        prev[i] = shown;
        let summed = if FUSED { fma64(mem[i], integral, shown) } else { shown + mem[i] * noise_reduction / integral_mod };
        let kept = if summed < FLUSH { 0.0 } else { summed };
        mem[i] = kept;
        let over = autosens & (kept > 1.0);
        overshoot |= over;
        b.out[i] = if over { 1.0 } else { kept };
    }
    overshoot
}

/// cava.c's frame: what to take from the input, cavacore, the output stage.
/// One input and one pair of FFTs serve a row for each bar count asked for
pub struct Engine {
    input: Input,
    rows: Box<[Row]>,
    settings: Settings,
    /// `noise_reduction`, clamped as cavacore takes it
    noise_reduction: f64,
    /// Frames cava takes per frame when it meters its input, and whether it
    /// does
    per_frame: usize,
    buffered: bool,
    /// Silent frames in a row, for the sleep timer
    silent: u32,
    sleep_after: u32,
}

impl Engine {
    /// One row, of `settings.bars`
    ///
    /// # Errors
    /// Settings cavacore refuses
    pub fn new(settings: Settings) -> Result<Self, String> {
        Self::with_counts(settings, &[settings.bars])
    }

    /// A row for each of `counts`, every one reading one input and one pair
    /// of FFTs: `settings.bars` is not read
    ///
    /// # Errors
    /// Settings cavacore refuses
    #[cold]
    #[inline(never)]
    pub fn with_counts(settings: Settings, counts: &[usize]) -> Result<Self, String> {
        // A NaN passes every clamp and stays in the smoothing for good
        for (name, v) in [("sensitivity", settings.sens), ("noise_reduction", settings.noise_reduction), ("monstercat", settings.monstercat)] {
            if !v.is_finite() {
                return Err(format!("{name} must be a finite number, not {v}"));
            }
        }
        if counts.is_empty() {
            return Err("no bar count to analyse for".to_owned());
        }
        let stereo = settings.layout == Layout::Stereo;
        if let Some(n) = counts.iter().find(|n| stereo && !n.is_multiple_of(2)) {
            return Err(format!("stereo needs an even bar count, not {n}"));
        }
        // Automatic sensitivity reacts to both channels, shown or not, so
        // only without it is a hidden channel left out
        let used = match settings.layout {
            Layout::Left if !settings.autosens => [true, false],
            Layout::Right if !settings.autosens => [false, true],
            _ => [true, true],
        };
        let (rate, low, high) = (settings.rate, settings.low_cut_off, settings.high_cut_off);
        let size = fft_size(rate);
        if !(1..=384_000).contains(&rate) {
            return Err(format!("sample rate {rate} is outside 1..384000"));
        }
        let bass_size = size * 2;
        let mut rows = Vec::with_capacity(counts.len());
        // One past the highest bin any row's bars read in each FFT
        let (mut bass_top, mut treble_top) = (1, 1);
        for &bars in counts {
            let per_channel = if stereo { bars / 2 } else { bars };
            if per_channel < 1 || per_channel > size / 2 + 1 {
                return Err(format!("{per_channel} bars per channel is outside 1..{} at {rate} Hz", size / 2 + 1));
            }
            if low < 1 || low >= high || high > rate / 2 {
                return Err(format!("cut-offs {low}..{high} Hz must rise and stay under {} Hz", rate / 2));
            }
            let (bins, eq, bass) = bands(per_channel, rate, bass_size, size, low, high);
            let top = |r: &[std::ops::Range<usize>]| r.iter().map(|b| b.end).max().unwrap_or(1);
            bass_top = bass_top.max(top(&bins[..bass]));
            treble_top = treble_top.max(top(&bins[bass..]));
            rows.push(Row::new(Bands { bins: bins.into_boxed_slice(), eq: eq.into_boxed_slice(), bass }, per_channel, bars));
        }
        // Decimated, the bass bins must stay under the kept rate's Nyquist
        let decimate = !settings.precise && bass_top <= bass_size / DECIMATE / 2 + 1;
        let ffts = if settings.precise {
            let mut planner = RealFftPlanner::new();
            let (bass, treble) = (Fft::new(bass_size, &mut planner), Fft::new(size, &mut planner));
            let scratch = vec![Complex::new(0.0, 0.0); bass.scratch_len().max(treble.scratch_len())].into_boxed_slice();
            Ffts::Exact(bass, treble, scratch)
        } else {
            let mut planner = rustfft::FftPlanner::new();
            let bass = if decimate { FastFft::decimated(bass_size, bass_top, &mut planner) } else { FastFft::new(bass_size, bass_top, &mut planner) };
            let treble = FastFft::new(size, treble_top, &mut planner);
            let scratch = vec![Complex::new(0.0, 0.0); bass.scratch_len().max(treble.scratch_len())].into_boxed_slice();
            Ffts::Fast(bass, treble, scratch)
        };
        let framerate = settings.framerate.max(1);
        let per_frame = (rate / framerate) as usize;
        Ok(Self {
            input: Input {
                rate,
                framerate: 75.0,
                frame_skip: 1,
                used,
                ring: vec![0; bass_size * 2].into_boxed_slice(),
                len: bass_size,
                head: 0,
                quiet: bass_size,
                ffts,
                decimated: decimate.then(|| Decimated::new(bass_size / DECIMATE)),
            },
            rows: rows.into_boxed_slice(),
            settings,
            noise_reduction: settings.noise_reduction.clamp(0.0, 1.0),
            per_frame,
            buffered: per_frame < 512,
            silent: 0,
            sleep_after: framerate.saturating_mul(settings.sleep_timer),
        })
    }

    /// Bars in row `i`'s frames
    pub fn bars(&self, i: usize) -> usize {
        self.rows[i].frame.len()
    }

    /// How many of `pending` frames the next frame takes. cava takes all of
    /// them, unless its frame rate outruns its input buffer and it meters
    /// them out
    pub const fn take(&self, pending: usize) -> usize {
        if !self.buffered || pending < self.per_frame {
            return pending;
        }
        if pending > 512 + self.per_frame { pending - 512 } else { self.per_frame }
    }

    /// Frames past this are discarded whole, as cava's input thread does
    pub const PENDING_CAP: usize = PENDING_CAP / 2;

    /// Whether the sleep timer has run out: no frames until a sample is not
    /// silent
    pub const fn asleep(&self) -> bool {
        self.sleep_after > 0 && self.silent > self.sleep_after
    }

    /// The sleep timer's step, on whether everything pending is silent, as
    /// cava judges it before a frame. True while asleep: take nothing and
    /// make no frame
    pub const fn sleeps(&mut self, pending_silent: bool) -> bool {
        if self.sleep_after == 0 {
            return false;
        }
        if !pending_silent {
            self.silent = 0;
        } else if self.silent <= self.sleep_after {
            self.silent += 1;
        }
        self.asleep()
    }

    /// Every row's next frame of cava's raw 16-bit output, from the frames
    /// `take` chose; `row` reads them
    pub fn frame(&mut self, samples: &[[i16; 2]]) {
        let silence = self.input.take_in(samples);
        self.input.spectra(&mut self.rows);
        let framerate_mod = 66.0 / self.input.framerate;
        let nr = self.noise_reduction;
        // Used only past the gate; below it, at 0, it would be infinite
        let gravity_mod = if nr > 0.1 { framerate_mod.powf(2.5) * 2.0 / nr } else { 0.0 };
        let integral_mod = framerate_mod.powf(0.1);
        let modes = (self.settings.autosens, matches!(self.input.ffts, Ffts::Fast(..)));
        for row in &mut self.rows {
            row.settle(silence, modes, framerate_mod, (nr, gravity_mod, integral_mod));
            row.output(&self.settings, self.input.used);
        }
    }

    /// Row `i`'s newest frame, a height a bar
    pub fn row(&self, i: usize) -> &[u16] {
        &self.rows[i].frame
    }

    /// Silent input, and nothing left falling: every frame from here is zero
    /// until a sample is not
    #[cfg(test)]
    fn settled(&self) -> bool {
        self.input.quiet == self.input.len && self.rows.iter().all(|r| r.mem.iter().chain(&*r.prev).all(|v| *v == 0.0))
    }
}

/// The upper envelope of downward parabolas of one width, `y - h (x - v)^2`,
/// added with rising vertices and asked at points right of all of them
struct Parabolas {
    h: f64,
    /// Vertex, height, and where each starts to be the highest
    v: Vec<f64>,
    y: Vec<f64>,
    from: Vec<f64>,
    at: usize,
}

impl Parabolas {
    fn new(h: f64, capacity: usize) -> Self {
        Self { h, v: Vec::with_capacity(capacity), y: Vec::with_capacity(capacity), from: Vec::with_capacity(capacity), at: 0 }
    }

    fn clear(&mut self) {
        self.v.clear();
        self.y.clear();
        self.from.clear();
        self.at = 0;
    }

    /// Right of where it meets the last parabola the new one is higher, and
    /// any last one whose stretch starts there or later is buried
    #[inline]
    fn push(&mut self, v: f64, y: f64) {
        while let (Some(&lv), Some(&ly), Some(&lf)) = (self.v.last(), self.y.last(), self.from.last()) {
            let meet = (lv + v) / 2.0 + (ly - y) / (2.0 * self.h * (v - lv));
            if meet > lf {
                self.v.push(v);
                self.y.push(y);
                self.from.push(meet);
                return;
            }
            self.v.pop();
            self.y.pop();
            self.from.pop();
            self.at = self.at.min(self.v.len().saturating_sub(1));
        }
        self.v.push(v);
        self.y.push(y);
        self.from.push(f64::NEG_INFINITY);
    }

    /// The envelope at `x`; asked points only ever move right
    #[inline]
    fn at(&mut self, x: f64) -> f64 {
        if self.v.is_empty() {
            return f64::NEG_INFINITY;
        }
        while self.at + 1 < self.v.len() && self.from[self.at + 1] <= x {
            self.at += 1;
        }
        let d = x - self.v[self.at];
        fma64(-self.h * d, d, self.y[self.at])
    }
}

/// cava's waves: in turn each bar shrinks by 1.25, then props up every other
/// on a parabola below it. A bar shrinks after the bars left of it have
/// propped it up and before the ones right of it do, so the result is two
/// sweeps over an upper envelope of parabolas: O(n) where cava's loop is
/// O(n^2)
fn waves(bars: &mut [f32], env: &mut Parabolas) {
    let n = bars.len();
    env.clear();
    for (z, bar) in bars.iter_mut().enumerate() {
        let at_turn = env.at(z as f64).max(f64::from(*bar));
        *bar = (at_turn / 1.25) as f32;
        env.push(z as f64, f64::from(*bar));
    }
    // Mirrored, so vertices still rise: what later bars prop each one up to
    env.clear();
    for m in (0..n).rev() {
        let x = (n - 1 - m) as f64;
        let own = f64::from(bars[m]);
        let later = env.at(x);
        if later > own {
            bars[m] = later as f32;
        }
        env.push(x, own);
    }
}

/// cava's monstercat: every bar props up the others at its height divided
/// by `k` per bar of distance. With `k >= 1` cava's in-place sweep comes to
/// the upper envelope of those decays, which one pass each way finds; below
/// 1 the sweep compounds, and runs as cava wrote it
fn monstercat(bars: &mut [f32], k: f64, envelope: &mut [f64]) {
    if k < 1.0 {
        for z in 0..bars.len() {
            for m in 0..bars.len() {
                if m != z {
                    let v = f64::from(bars[z]) / k.powf(m.abs_diff(z) as f64);
                    if v > f64::from(bars[m]) {
                        bars[m] = v as f32;
                    }
                }
            }
        }
        return;
    }
    let mut run = 0.0f64;
    for (e, b) in envelope.iter_mut().zip(bars.iter()) {
        run = (run / k).max(f64::from(*b));
        *e = run;
    }
    run = 0.0;
    for (b, e) in bars.iter_mut().zip(envelope.iter()).rev() {
        run = (run / k).max(f64::from(*b));
        *b = run.max(*e) as f32;
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::suboptimal_flops, reason = "tests compare exact values and keep their maths independent of the code they check")]
mod tests {
    use super::*;

    /// A test signal anyone can rebuild exactly, in C as well: square waves
    /// and a noise generator, integers only. The reference harness in
    /// scripts/cava-reference.c makes the same samples
    pub(crate) fn stimulus(frames: usize, offset: usize) -> Vec<[i16; 2]> {
        let mut seed: u32 = 0x3039 ^ offset as u32;
        (offset..offset + frames)
            .map(|t| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let noise = ((seed >> 16) & 0x7ff) as i32 - 1024;
                let sq = |period: usize, amp: i32| if (t / (period / 2)).is_multiple_of(2) { amp } else { -amp };
                // A slow swell, so levels and the falloff both move
                let swell = ((t / 2_400) % 8) as i32;
                let l = sq(218, 900 * swell) + sq(37, 2_500) + sq(1_100, 4_000) + noise;
                let r = sq(96, 3_000) + sq(18, 1_200 * (8 - swell)) + noise / 2;
                [l.clamp(-32_768, 32_767) as i16, r.clamp(-32_768, 32_767) as i16]
            })
            .collect()
    }

    #[test]
    fn fft_sizes_follow_the_rate_as_cava_picks_them() {
        assert_eq!(fft_size(44_100), 4_096);
        assert_eq!(fft_size(48_000), 4_096);
        assert_eq!(fft_size(16_000), 1_024);
        assert_eq!(fft_size(96_000), 8_192);
    }

    /// Every bar sums at least one bin, the ranges rise and never overlap,
    /// and the bass bars are the ones under 100 Hz
    #[test]
    fn bands_cover_the_spectrum_in_order() {
        for bars in [1usize, 8, 23, 46, 128, 256] {
            let (bins, eq, bass) = bands(bars, 48_000, 8_192, 4_096, 50, 8_000);
            assert!(bass > 0 && bass < bars.max(2), "{bars} bars: {bass} in the bass");
            for n in 0..bars {
                assert!(!bins[n].is_empty(), "{bars} bars, bar {n}: {:?}", bins[n]);
                assert!(eq[n] > 0.0 && eq[n].is_finite());
                if n + 1 < bars && n + 1 != bass {
                    assert!(bins[n].end <= bins[n + 1].start, "{bars} bars, bar {n} overlaps the next");
                }
            }
        }
    }

    /// The envelope is cava's in-place sweep, whatever the shape
    #[test]
    fn monstercat_in_two_passes_is_cavas_sweep() {
        let mut seed = 7u32;
        for _ in 0..200 {
            let bars: Vec<f32> = (0..40)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    if seed >> 31 == 1 { (seed >> 8) as f32 % 65_535.0 } else { 0.0 }
                })
                .collect();
            let k: f64 = 2.25;
            let mut sweep = bars.clone();
            for z in 0..sweep.len() {
                for m in 0..sweep.len() {
                    if m != z {
                        let v = f64::from(sweep[z]) / k.powf(m.abs_diff(z) as f64);
                        if v > f64::from(sweep[m]) {
                            sweep[m] = v as f32;
                        }
                    }
                }
            }
            let mut fast = bars;
            let mut scratch = vec![0.0; fast.len()];
            monstercat(&mut fast, k, &mut scratch);
            for (a, b) in fast.iter().zip(&sweep) {
                assert!((a - b).abs() <= b.abs() * 1e-6 + 1e-6, "{a} against {b}");
            }
        }
    }

    /// The two sweeps are cava's in-turn loop, whatever the shape
    #[test]
    fn waves_in_two_sweeps_are_cavas_loop() {
        let h = f64::from((HEIGHT / 912.76) as f32);
        let mut seed = 11u32;
        for len in [1usize, 2, 7, 40, 128] {
            for _ in 0..100 {
                let bars: Vec<f32> = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                        if seed >> 30 == 0 { 0.0 } else { (seed >> 8) as f32 % 65_535.0 }
                    })
                    .collect();
                let mut slow = bars.clone();
                for z in 0..len {
                    slow[z] = (f64::from(slow[z]) / 1.25) as f32;
                    for m in 0..len {
                        let de = m.abs_diff(z) as f64;
                        let v = f64::from(slow[z]) - h * de * de;
                        if m != z && v > f64::from(slow[m]) {
                            slow[m] = v as f32;
                        }
                    }
                }
                let mut fast = bars;
                waves(&mut fast, &mut Parabolas::new(h, len));
                for (a, b) in fast.iter().zip(&slow) {
                    assert!((a - b).abs() <= b.abs() * 1e-5 + 1e-2, "{len} bars: {a} against {b}");
                }
            }
        }
    }

    /// Without automatic sensitivity a channel is computed alone exactly as
    /// it is beside the other
    #[test]
    fn one_channel_alone_matches_it_beside_the_other() {
        let base = Settings { autosens: false, sens: 3.0, monstercat: 1.5, ..Settings::default() };
        let mut alone = Engine::new(Settings { bars: 16, layout: Layout::Left, ..base }).unwrap();
        let mut both = Engine::new(Settings { bars: 32, layout: Layout::Stereo, ..base }).unwrap();
        assert_eq!(alone.input.used, [true, false]);
        for k in 0..120 {
            let samples = stimulus(800, k * 800);
            alone.frame(&samples);
            both.frame(&samples);
            let (a, b) = (alone.row(0), both.row(0));
            for i in 0..16 {
                assert_eq!(a[i], b[15 - i], "frame {k}, bar {i}");
            }
        }
    }

    /// A silent input skips the FFTs and still lets the bars fall, and once
    /// they are down the frame is zero without any work
    #[test]
    fn silence_falls_then_settles() {
        let mut e = Engine::new(Settings { bars: 16, ..Settings::default() }).unwrap();
        let loud = stimulus(24_000, 0);
        for chunk in loud.chunks(800) {
            e.frame(chunk);
        }
        assert!(e.row(0).iter().any(|b| *b != 0), "music lifts the bars");
        let quiet = vec![[0i16; 2]; 800];
        let mut frames = 0;
        while !e.settled() {
            e.frame(&quiet);
            frames += 1;
            assert!(frames < 2_000, "never settled");
        }
        assert!(e.row(0).iter().all(|b| *b == 0));
    }

    /// The sleep timer counts silent frames and wakes on the first sound
    #[test]
    fn the_sleep_timer_stops_frames_and_wakes() {
        let mut e = Engine::new(Settings { bars: 8, framerate: 10, sleep_timer: 1, ..Settings::default() }).unwrap();
        let awake = (0..12).filter(|_| !e.sleeps(true)).count();
        assert_eq!(awake, 10, "ten frames, then asleep");
        assert!(e.asleep());
        assert!(!e.sleeps(false), "the first sound wakes it");
    }

    /// A batch as long as the ring, as after a stall, decimates as the same
    /// frames do in small pieces: the filter reads its history before the
    /// batch's end lands on it
    #[test]
    fn a_whole_ring_at_once_decimates_as_pieces_do() {
        let engine = || Engine::new(Settings { bars: 64, autosens: false, high_cut_off: 10_000, ..Settings::default() }).unwrap();
        let (mut whole, mut pieces) = (engine(), engine());
        assert!(whole.input.decimated.is_some(), "the fast path decimates its bass");
        let wave = |n: usize, step: usize| -> Vec<[i16; 2]> {
            (0..n)
                .map(|i| {
                    let v = ((i * step) % 2000) as i16 - 1000;
                    [v, v / 2]
                })
                .collect()
        };
        for chunk in wave(3000, 7).chunks(800) {
            whole.frame(chunk);
            pieces.frame(chunk);
        }
        let batch = wave(whole.input.len, 13);
        whole.frame(&batch);
        for chunk in batch.chunks(800) {
            pieces.frame(chunk);
        }
        let (a, b) = (whole.input.decimated.as_ref().unwrap(), pieces.input.decimated.as_ref().unwrap());
        assert_eq!(a.head, b.head);
        assert!(a.ring == b.ring, "the decimated rings differ");
    }

    /// Rows of several bar counts on one input give each the frames an
    /// engine of its own count would, on either path
    #[test]
    fn rows_share_one_spectrum_and_match_engines_of_their_own() {
        for precise in [false, true] {
            for (layout, counts) in [(Layout::Average, [12, 40]), (Layout::Stereo, [16, 76])] {
                let base = Settings { layout, autosens: true, monstercat: 1.5, precise, ..Settings::default() };
                let mut shared = Engine::with_counts(base, &counts).unwrap();
                let mut own: Vec<Engine> = counts.iter().map(|&bars| Engine::new(Settings { bars, ..base }).unwrap()).collect();
                for k in 0..200 {
                    let samples = stimulus(800, k * 800);
                    shared.frame(&samples);
                    for (i, e) in own.iter_mut().enumerate() {
                        e.frame(&samples);
                        assert_eq!(shared.row(i), e.row(0), "{layout:?} {} bars, precise {precise}, frame {k}", counts[i]);
                    }
                }
            }
        }
    }

    #[test]
    fn a_setting_that_is_not_a_number_is_refused() {
        assert!(Engine::new(Settings { noise_reduction: f64::NAN, ..Settings::default() }).is_err());
        assert!(Engine::new(Settings { monstercat: f64::INFINITY, ..Settings::default() }).is_err());
        assert!(Engine::new(Settings { sleep_timer: u32::MAX, framerate: 60, ..Settings::default() }).is_ok(), "a sleep timer past u32 saturates");
    }

    /// Time a frame takes at a few bar counts. A measurement, not a check: run
    /// it alone and pinned, `taskset -c 2 cargo test --release engine_speed -- --ignored --nocapture`
    #[test]
    #[ignore = "a timing"]
    fn engine_speed() {
        let mut seed = 1u32;
        let samples: Vec<[i16; 2]> = (0..1066 * 64)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let v = (seed >> 16) as i16 / 4;
                [v, v / 2]
            })
            .collect();
        for bars in [12, 87, 200] {
            let mut e = Engine::new(Settings { rate: 48_000, framerate: 45, bars, layout: Layout::Average, autosens: false, ..Settings::default() }).unwrap();
            for chunk in samples.chunks(1066).take(64) {
                e.frame(chunk);
            }
            let start = std::time::Instant::now();
            let mut n = 0u32;
            for _ in 0..100 {
                for chunk in samples.chunks(1066) {
                    e.frame(chunk);
                    n += 1;
                }
            }
            eprintln!("{bars:>3} bars: {:.2} us a frame", start.elapsed().as_secs_f64() * 1e6 / f64::from(n));
        }
    }

    /// cava meters its input only when its frames outrun its buffer
    #[test]
    fn takes_what_cava_takes() {
        let slow = Engine::new(Settings { framerate: 60, ..Settings::default() }).unwrap();
        assert_eq!(slow.take(2_500), 2_500, "800 a frame is over 512: everything");
        let fast = Engine::new(Settings { framerate: 120, ..Settings::default() }).unwrap();
        assert_eq!(fast.take(300), 300);
        assert_eq!(fast.take(500), 400);
        assert_eq!(fast.take(2_500), 2_500 - 512);
    }

    /// What cavacore and cava.c make of the same samples, from the reference
    /// harness: each frame's bars may be one off, from the FFT's rounding
    #[test]
    fn frames_match_cavas() {
        frames_against_cava(true, 1);
    }

    /// In f32, with the bass FFT on decimated input, a bar lands within
    /// 1/2000 of the full height of cava's
    #[test]
    fn single_precision_stays_close_to_cava() {
        frames_against_cava(false, 32);
    }

    fn frames_against_cava(precise: bool, tolerance: u16) {
        for (name, settings, golden) in reference::CASES {
            let mut e = Engine::new(Settings { precise, ..*settings }).unwrap();
            // cava writes each height as two bytes, little endian
            let golden: Vec<u16> = golden.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
            let bars = settings.bars;
            let frames = golden.len() / bars;
            let (mut worst, mut off) = (0u16, 0usize);
            for k in 0..frames {
                let samples = stimulus(reference::CHUNK, k * reference::CHUNK);
                e.frame(&samples);
                let want = &golden[k * bars..(k + 1) * bars];
                for (&got, &want) in e.row(0).iter().zip(want) {
                    worst = worst.max(got.abs_diff(want));
                    off += usize::from(got != want);
                }
            }
            eprintln!("{name}, {}: {off} of {} bars differ, by at most {worst}", if precise { "f64" } else { "f32" }, golden.len());
            assert!(worst <= tolerance, "{name}: a bar off by {worst} of 65535");
        }
    }
}

#[cfg(test)]
mod reference {
    use super::{Layout, Settings};

    /// Interleaved frames handed over per frame, as cava's PipeWire input
    /// delivers them at 48 kHz and 60 fps
    pub const CHUNK: usize = 800;

    const fn s(bars: usize, layout: Layout, autosens: bool, sens: f64, nr: f64, monstercat: f64, waves: bool) -> Settings {
        Settings {
            rate: 48_000,
            framerate: 60,
            bars,
            layout,
            autosens,
            sens,
            noise_reduction: nr,
            monstercat,
            waves,
            sleep_timer: 0,
            low_cut_off: 50,
            high_cut_off: 8_000,
            precise: true,
        }
    }

    /// Frames from `scripts/cava-reference.c` for each setting, 16-bit
    /// little endian as cava writes them
    pub const CASES: &[(&str, Settings, &[u8])] = &[
        ("stereo", s(32, Layout::Stereo, true, 1.0, 0.77, 0.0, false), include_bytes!("../tests/cava/stereo.bin")),
        ("mono, fixed sensitivity, monstercat", s(46, Layout::Average, false, 4.0, 0.6, 1.5, false), include_bytes!("../tests/cava/mono-monstercat.bin")),
        ("left, waves", s(24, Layout::Left, true, 1.0, 0.77, 1.0, true), include_bytes!("../tests/cava/left-waves.bin")),
    ];
}
