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

use crate::math::fma64;
use realfft::num_complex::Complex;
use realfft::num_traits::Float;
use realfft::{FftNum, RealFftPlanner, RealToComplex};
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
    /// Off, they run in f32 and the bass one on an eighth of the frames, for
    /// under half the cost, and a bar lands within 1/2000 of its height of
    /// cava's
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

/// The float an FFT runs in
trait Sample: FftNum + Float + From<i16> + Into<f64> {}
impl Sample for f32 {}
impl Sample for f64 {}

/// One FFT of the two cavacore runs: its window, plan and buffers
struct Fft<T: Sample> {
    size: usize,
    /// The Hann window in the ring's oldest-first order: cava fills newest
    /// first, and this is its window reversed to match
    window: Box<[T]>,
    plan: Arc<dyn RealToComplex<T>>,
    input: Box<[T]>,
    /// Left and right spectra
    spectra: [Box<[Complex<T>]>; 2],
    scratch: Box<[Complex<T>]>,
    /// Empty, or per bin what brings a decimated FFT's magnitudes back to
    /// the full one's: the filter's response undone, and the gain of keeping
    /// an eighth of the frames
    weights: Box<[f64]>,
}

/// cava's Hann window over `len` frames, at frame `n`
fn hann(n: f64, len: usize) -> f64 {
    0.5 * (1.0 - (2.0 * std::f64::consts::PI * n / (len - 1) as f64).cos())
}

impl<T: Sample> Fft<T> {
    fn new(size: usize, planner: &mut RealFftPlanner<T>) -> Self {
        Self::with_window(size, (0..size).map(|i| hann((size - 1 - i) as f64, size)), Box::default(), planner)
    }

    /// The bass FFT of `full` frames, run on `Decimated` input: the same
    /// span and bins with an eighth of the frames. Its window is the full
    /// one sampled at each kept frame's centre
    fn decimated(full: usize, planner: &mut RealFftPlanner<T>) -> Self {
        let size = full / DECIMATE;
        let at = |j: usize| hann((j * DECIMATE) as f64 + (DECIMATE - 1) as f64 / 2.0, full);
        let sum = |n: usize, w: &dyn Fn(usize) -> f64| (0..n).map(w).sum::<f64>();
        let gain = f64::from(TAPS.iter().sum::<i32>());
        let scale = sum(full, &|n| hann(n as f64, full)) / (sum(size, &at) * gain);
        // The filter is a running sum of DECIMATE twice over
        let response = |k: usize| {
            let half = std::f64::consts::PI * k as f64 / full as f64;
            if k == 0 { 1.0 } else { ((DECIMATE as f64 * half).sin() / (DECIMATE as f64 * half.sin())).powi(2) }
        };
        let weights = (0..=size / 2).map(|k| scale / response(k)).collect();
        Self::with_window(size, (0..size).map(at), weights, planner)
    }

    fn with_window(size: usize, window: impl Iterator<Item = f64>, weights: Box<[f64]>, planner: &mut RealFftPlanner<T>) -> Self {
        let plan = planner.plan_fft_forward(size);
        Self {
            size,
            window: window.map(|w| T::from_f64(w).unwrap_or_else(T::zero)).collect(),
            input: plan.make_input_vec().into_boxed_slice(),
            spectra: [plan.make_output_vec().into_boxed_slice(), plan.make_output_vec().into_boxed_slice()],
            scratch: plan.make_scratch_vec().into_boxed_slice(),
            plan,
            weights,
        }
    }

    /// The spectra of the newest `size` frames of the ring, windowed, for
    /// the channels in use; `head` is the ring's oldest frame
    fn run<S: Copy>(&mut self, ring: &[[S; 2]], head: usize, used: [bool; 2])
    where
        T: From<S>,
    {
        let start = (head + ring.len() - self.size) % ring.len();
        let first = &ring[start..(start + self.size).min(ring.len())];
        let second = &ring[..self.size - first.len()];
        for ch in (0..2).filter(|&ch| used[ch]) {
            let (a, b) = self.input.split_at_mut(first.len());
            let (wa, wb) = self.window.split_at(first.len());
            for ((x, f), w) in a.iter_mut().zip(first).zip(wa) {
                *x = *w * <T as From<S>>::from(f[ch]);
            }
            for ((x, f), w) in b.iter_mut().zip(second).zip(wb) {
                *x = *w * <T as From<S>>::from(f[ch]);
            }
            self.plan
                .process_with_scratch(&mut self.input, &mut self.spectra[ch], &mut self.scratch)
                .expect("buffers come from the plan");
        }
    }

    /// Bar `n`'s summed magnitudes in channel `ch`. The square root of the
    /// square sum where cava calls hypot: the same to the last bit or two,
    /// at a fraction of the cost
    fn band(&self, ch: usize, bins: std::ops::Range<usize>) -> f64 {
        let magnitude = |c: &Complex<T>| -> f64 {
            let sq = if cfg!(target_feature = "fma") { c.re.mul_add(c.re, c.im * c.im) } else { c.re * c.re + c.im * c.im };
            sq.sqrt().into()
        };
        let spectrum = &self.spectra[ch][bins.clone()];
        if self.weights.is_empty() {
            return spectrum.iter().map(magnitude).sum();
        }
        spectrum.iter().zip(&self.weights[bins]).map(|(c, w)| magnitude(c) * w).sum()
    }
}

/// One frame kept per this many, for the bass FFT
const DECIMATE: usize = 8;
/// Two eight-frame running sums in one: zero at every multiple of the kept
/// rate, so nothing folds onto the bass, and within 0.1% of flat below 100 Hz
const TAPS: [i32; 15] = [1, 2, 3, 4, 5, 6, 7, 8, 7, 6, 5, 4, 3, 2, 1];

/// The input low-passed and kept at an eighth of the rate, as long as the
/// bass FFT's span, oldest first from `head`
struct Decimated {
    ring: Box<[[f32; 2]]>,
    head: usize,
    /// Input frames taken since the last one kept
    since: usize,
}

impl Decimated {
    fn new(len: usize) -> Self {
        Self { ring: vec![[0.0; 2]; len].into_boxed_slice(), head: 0, since: 0 }
    }

    /// Keep every eighth of the `count` newest frames in `raw`, which end
    /// before `end`. Silent ones filter to silence
    fn push(&mut self, raw: &[[i16; 2]], end: usize, count: usize, silent: bool) {
        let len = raw.len();
        let mut i = DECIMATE - 1 - self.since;
        while i < count {
            self.ring[self.head] = if silent { [0.0; 2] } else { lowpass(raw, (end + len - count + i) % len) };
            self.head = (self.head + 1) % self.ring.len();
            i += DECIMATE;
        }
        self.since = (self.since + count) % DECIMATE;
    }
}

/// The filtered frame at `at` in `raw`, from it and the ones before it
fn lowpass(raw: &[[i16; 2]], at: usize) -> [f32; 2] {
    let mut sum = [0i32; 2];
    let mut add = |f: [i16; 2], h: i32| {
        sum[0] += h * i32::from(f[0]);
        sum[1] += h * i32::from(f[1]);
    };
    if at + 1 >= TAPS.len() {
        raw[at + 1 - TAPS.len()..=at].iter().zip(TAPS).for_each(|(f, h)| add(*f, h));
    } else {
        let start = at + raw.len() + 1 - TAPS.len();
        TAPS.iter().enumerate().for_each(|(m, &h)| add(raw[(start + m) % raw.len()], h));
    }
    // Exact: at most 2^21 in size
    [sum[0] as f32, sum[1] as f32]
}

/// Both FFTs, in the precision asked for
enum Ffts {
    Single(Fft<f32>, Fft<f32>),
    Double(Fft<f64>, Fft<f64>),
}

/// Which FFT bins each bar sums, and its eq
struct Bands {
    /// In the bass spectrum below `bass`, in the treble one from there
    bins: Box<[std::ops::Range<usize>]>,
    eq: Box<[f64]>,
    bass: usize,
}

impl Bands {
    /// Each bar's eq'd sum of its bins, both channels into `out`, left
    /// first. An FFT no bar reads is not run: past 100 Hz the bass one's
    /// only use is the bars below it
    fn fill<T, S>(&self, ffts: (&mut Fft<T>, &mut Fft<T>), input: Input<'_, S>, used: [bool; 2], out: &mut [f64])
    where
        T: Sample + From<S>,
        S: Copy,
    {
        let (bass, treble) = ffts;
        let bars = self.eq.len();
        if self.bass > 0 {
            bass.run(input.bass.0, input.bass.1, used);
        }
        if self.bass < bars {
            treble.run(input.raw.0, input.raw.1, used);
        }
        for n in 0..bars {
            let fft = if n < self.bass { &*bass } else { &*treble };
            for ch in (0..2).filter(|&ch| used[ch]) {
                out[n + ch * bars] = fft.band(ch, self.bins[n].clone()) * self.eq[n];
            }
        }
    }
}

/// What the FFTs read: the input ring and its head, and the bass FFT's,
/// which is the same ring or a decimated one
#[derive(Clone, Copy)]
struct Input<'a, S> {
    raw: (&'a [[i16; 2]], usize),
    bass: (&'a [[S; 2]], usize),
}

/// cavacore's plan and state, for stereo input
struct Plan {
    rate: u32,
    autosens: bool,
    sens: f64,
    sens_init: bool,
    framerate: f64,
    frame_skip: u32,
    noise_reduction: f64,
    /// The channels anything shows: a one-sided layout leaves the other
    /// channel's FFTs and smoothing undone, and its bars at zero
    used: [bool; 2],
    /// The newest frames, left and right, as many as the bass FFT takes;
    /// `head` is the oldest and the next one written
    ring: Box<[[i16; 2]]>,
    head: usize,
    /// Frames since the last that was not silent, up to the ring's length:
    /// at the length, every window is silent and its spectrum zero
    quiet: usize,
    /// The bass FFT, twice cava's size, and the treble one
    ffts: Ffts,
    /// In f32, what the bass FFT reads
    decimated: Option<Decimated>,
    bands: Bands,
    /// Per bar of both channels, left first
    fall: Box<[f64]>,
    mem: Box<[f64]>,
    peak: Box<[f64]>,
    prev: Box<[f64]>,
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

impl Plan {
    #[cold]
    #[inline(never)]
    fn new(bars: usize, rate: u32, used: [bool; 2], autosens: bool, noise_reduction: f64, (low, high): (u32, u32), precise: bool) -> Result<Self, String> {
        let size = fft_size(rate);
        if !(1..=384_000).contains(&rate) {
            return Err(format!("sample rate {rate} is outside 1..384000"));
        }
        if bars < 1 || bars > size / 2 + 1 {
            return Err(format!("{bars} bars per channel is outside 1..{} at {rate} Hz", size / 2 + 1));
        }
        if low < 1 || low >= high || high > rate / 2 {
            return Err(format!("cut-offs {low}..{high} Hz must rise and stay under {} Hz", rate / 2));
        }
        let bass_size = size * 2;
        let (bins, eq, bass_bars) = bands(bars, rate, bass_size, size, low, high);
        // Decimated, the bass bins must stay under the kept rate's Nyquist
        let decimate = !precise && bins[..bass_bars].iter().all(|b| b.end <= bass_size / DECIMATE / 2 + 1);
        let ffts = if precise {
            let mut planner = RealFftPlanner::new();
            Ffts::Double(Fft::new(bass_size, &mut planner), Fft::new(size, &mut planner))
        } else {
            let mut planner = RealFftPlanner::new();
            let bass = if decimate { Fft::decimated(bass_size, &mut planner) } else { Fft::new(bass_size, &mut planner) };
            Ffts::Single(bass, Fft::new(size, &mut planner))
        };
        let zeros = || vec![0.0; bars * 2].into_boxed_slice();
        Ok(Self {
            rate,
            autosens,
            sens: 1.0,
            sens_init: true,
            framerate: 75.0,
            frame_skip: 1,
            noise_reduction,
            used,
            ring: vec![[0; 2]; bass_size].into_boxed_slice(),
            head: 0,
            quiet: bass_size,
            ffts,
            decimated: decimate.then(|| Decimated::new(bass_size / DECIMATE)),
            bands: Bands { bins: bins.into_boxed_slice(), eq: eq.into_boxed_slice(), bass: bass_bars },
            fall: zeros(),
            mem: zeros(),
            peak: zeros(),
            prev: zeros(),
        })
    }

    /// `cava_execute`: `new` frames in, both channels' bars out, left first
    #[expect(clippy::suboptimal_flops, reason = "cavacore's unfused arithmetic, so the frames match its own")]
    fn execute(&mut self, new: &[[i16; 2]], out: &mut [f64]) {
        let len = self.ring.len();
        // cava keeps the oldest of an oversized batch
        let new = &new[..new.len().min(len)];
        let mut silence = true;
        if new.is_empty() {
            self.frame_skip = self.frame_skip.saturating_add(1);
        } else {
            self.framerate -= self.framerate / 64.0;
            self.framerate += f64::from(self.rate.wrapping_mul(self.frame_skip)) / new.len() as f64 / 64.0;
            self.frame_skip = 1;
            let was_silent = self.quiet == len;
            let loud = new.iter().rposition(|f| f[0] != 0 || f[1] != 0);
            silence = loud.is_none();
            self.quiet = match loud {
                Some(i) => new.len() - 1 - i,
                None => (self.quiet + new.len()).min(len),
            };
            // Silence written over silence changes nothing but where the
            // oldest frame is
            if !(silence && was_silent) {
                let (head, tail) = new.split_at(new.len().min(len - self.head));
                self.ring[self.head..self.head + head.len()].copy_from_slice(head);
                self.ring[..tail.len()].copy_from_slice(tail);
            }
            self.head = (self.head + new.len()) % len;
            if let Some(d) = &mut self.decimated {
                d.push(&self.ring, self.head, new.len(), silence && was_silent);
            }
        }

        if self.quiet < len {
            let raw = (&*self.ring, self.head);
            match (&mut self.ffts, &self.decimated) {
                (Ffts::Single(bass, treble), Some(d)) => self.bands.fill((bass, treble), Input { raw, bass: (&d.ring, d.head) }, self.used, out),
                (Ffts::Single(bass, treble), None) => self.bands.fill((bass, treble), Input { raw, bass: raw }, self.used, out),
                (Ffts::Double(bass, treble), _) => self.bands.fill((bass, treble), Input { raw, bass: raw }, self.used, out),
            }
        } else {
            out.fill(0.0);
        }

        if self.autosens {
            for v in out.iter_mut() {
                *v *= self.sens;
            }
        }
        let framerate_mod = 66.0 / self.framerate;
        let gravity_mod = framerate_mod.powf(2.5) * 2.0 / self.noise_reduction;
        let integral_mod = framerate_mod.powf(0.1);
        let mut overshoot = false;
        for (n, v) in out.iter_mut().enumerate() {
            if *v < self.prev[n] && self.noise_reduction > 0.1 {
                *v = (self.peak[n] * (1.0 - self.fall[n] * self.fall[n] * gravity_mod)).max(0.0);
                self.fall[n] += 0.028;
            } else {
                self.peak[n] = *v;
                self.fall[n] = 0.0;
            }
            self.prev[n] = *v;
            *v += self.mem[n] * self.noise_reduction / integral_mod;
            if *v < FLUSH {
                *v = 0.0;
            }
            self.mem[n] = *v;
            if self.autosens && *v > 1.0 {
                overshoot = true;
                *v = 1.0;
            }
        }
        if self.autosens {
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

    /// Silent input, and nothing left falling: every frame from here is zero
    /// until a sample is not
    #[cfg(test)]
    fn settled(&self) -> bool {
        self.quiet == self.ring.len() && self.mem.iter().chain(&*self.prev).all(|v| *v == 0.0)
    }
}

/// cava.c's frame: what to take from the input, the plan, the output stage
pub struct Engine {
    plan: Plan,
    settings: Settings,
    /// `cava_out`, both channels
    out: Box<[f64]>,
    /// `bars_left` and `bars_right`, and the scratch monstercat and waves
    /// sweep with
    left: Box<[f32]>,
    right: Box<[f32]>,
    envelope: Box<[f64]>,
    parabolas: Parabolas,
    /// Frames cava takes per frame when it meters its input, and whether it
    /// does
    per_frame: usize,
    buffered: bool,
    /// Silent frames in a row, for the sleep timer
    silent: u32,
    sleep_after: u32,
}

impl Engine {
    /// # Errors
    /// Settings cavacore refuses
    #[cold]
    #[inline(never)]
    pub fn new(settings: Settings) -> Result<Self, String> {
        let per_channel = if settings.layout == Layout::Stereo { settings.bars / 2 } else { settings.bars };
        if settings.layout == Layout::Stereo && !settings.bars.is_multiple_of(2) {
            return Err(format!("stereo needs an even bar count, not {}", settings.bars));
        }
        // Automatic sensitivity reacts to both channels, shown or not, so
        // only without it is a hidden channel left out
        let used = match settings.layout {
            Layout::Left if !settings.autosens => [true, false],
            Layout::Right if !settings.autosens => [false, true],
            _ => [true, true],
        };
        let plan = Plan::new(
            per_channel,
            settings.rate,
            used,
            settings.autosens,
            settings.noise_reduction.clamp(0.0, 1.0),
            (settings.low_cut_off, settings.high_cut_off),
            settings.precise,
        )?;
        let framerate = settings.framerate.max(1);
        let per_frame = (settings.rate / framerate) as usize;
        let zeros32 = || vec![0.0f32; per_channel].into_boxed_slice();
        Ok(Self {
            plan,
            settings,
            out: vec![0.0; per_channel * 2].into_boxed_slice(),
            left: zeros32(),
            right: zeros32(),
            envelope: vec![0.0; per_channel].into_boxed_slice(),
            parabolas: Parabolas::new(f64::from((HEIGHT / 912.76) as f32), per_channel),
            per_frame,
            buffered: per_frame < 512,
            silent: 0,
            sleep_after: framerate * settings.sleep_timer,
        })
    }

    /// Bars in each frame
    pub const fn bars(&self) -> usize {
        self.settings.bars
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

    /// One frame of cava's raw 16-bit output into `frame`, two bytes a bar,
    /// little endian, from the frames `take` chose
    pub fn frame(&mut self, samples: &[[i16; 2]], frame: &mut [u8]) {
        self.plan.execute(samples, &mut self.out);
        let n = self.left.len();
        for (i, v) in self.out.iter().enumerate() {
            let v = (v * self.settings.sens).clamp(0.0, 1.0) * HEIGHT;
            if i < n {
                self.left[i] = v as f32;
            } else {
                self.right[i - n] = v as f32;
            }
        }
        if self.settings.monstercat != 0.0 {
            let used = self.plan.used;
            for (_, bars) in [&mut self.left, &mut self.right].into_iter().enumerate().filter(|(ch, _)| used[*ch]) {
                if self.settings.waves {
                    waves(bars, &mut self.parabolas);
                } else if self.settings.monstercat > 0.0 {
                    monstercat(bars, self.settings.monstercat * 1.5, &mut self.envelope);
                }
            }
        }
        let mut put = |i: usize, v: f32| {
            let v = (v as i32).clamp(0, 65_535) as u16;
            frame[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
        };
        match self.settings.layout {
            Layout::Stereo => {
                for (i, v) in self.left.iter().rev().chain(self.right.iter()).enumerate() {
                    put(i, *v);
                }
            }
            Layout::Average => {
                for (i, (l, r)) in self.left.iter().zip(self.right.iter()).enumerate() {
                    put(i, (l + r) / 2.0);
                }
            }
            Layout::Left => self.left.iter().enumerate().for_each(|(i, v)| put(i, *v)),
            Layout::Right => self.right.iter().enumerate().for_each(|(i, v)| put(i, *v)),
        }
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
        assert_eq!(alone.plan.used, [true, false]);
        let (mut a, mut b) = (vec![0u8; 32], vec![0u8; 64]);
        for k in 0..120 {
            let samples = stimulus(800, k * 800);
            alone.frame(&samples, &mut a);
            both.frame(&samples, &mut b);
            for i in 0..16 {
                assert_eq!(a[i * 2..i * 2 + 2], b[(15 - i) * 2..(15 - i) * 2 + 2], "frame {k}, bar {i}");
            }
        }
    }

    /// A silent input skips the FFTs and still lets the bars fall, and once
    /// they are down the frame is zero without any work
    #[test]
    fn silence_falls_then_settles() {
        let mut e = Engine::new(Settings { bars: 16, ..Settings::default() }).unwrap();
        let mut frame = vec![0u8; 32];
        let loud = stimulus(24_000, 0);
        for chunk in loud.chunks(800) {
            e.frame(chunk, &mut frame);
        }
        assert!(frame.iter().any(|b| *b != 0), "music lifts the bars");
        let quiet = vec![[0i16; 2]; 800];
        let mut frames = 0;
        while !e.plan.settled() {
            e.frame(&quiet, &mut frame);
            frames += 1;
            assert!(frames < 2_000, "never settled");
        }
        assert!(frame.iter().all(|b| *b == 0));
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
            let mut frame = vec![0u8; settings.bars * 2];
            let frames = golden.len() / frame.len();
            let (mut worst, mut off) = (0u16, 0usize);
            for k in 0..frames {
                let samples = stimulus(reference::CHUNK, k * reference::CHUNK);
                e.frame(&samples, &mut frame);
                let want = &golden[k * frame.len()..(k + 1) * frame.len()];
                for (got, want) in frame.as_chunks::<2>().0.iter().zip(want.as_chunks::<2>().0) {
                    let (got, want) = (u16::from_le_bytes(*got), u16::from_le_bytes(*want));
                    worst = worst.max(got.abs_diff(want));
                    off += usize::from(got != want);
                }
            }
            eprintln!("{name}, {}: {off} of {} bars differ, by at most {worst}", if precise { "f64" } else { "f32" }, golden.len() / 2);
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
