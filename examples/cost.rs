//! What cava's analysis costs here: per frame flat out, then the share of a
//! core it takes paced at its frame rate, as the visualiser runs it
//!
//! Usage: cargo run --release --example cost -- [seconds paced, default 10] [cold]
//!
//! `cold` runs 32 MB through the caches before each timed frame, as the
//! frames between the visualiser's own leave them

use cavawall::cava::{Engine, Layout, Settings};
use std::time::{Duration, Instant};

/// Square waves and noise at changing levels: every band moves
fn signal(frames: usize) -> Vec<[i16; 2]> {
    let mut seed = 1u32;
    (0..frames)
        .map(|t| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let noise = ((seed >> 16) & 0x7ff) as i32 - 1024;
            let sq = |period: usize, amp: i32| if (t / (period / 2)).is_multiple_of(2) { amp } else { -amp };
            let swell = ((t / 4_800) % 8) as i32;
            let l = sq(218, 900 * swell) + sq(37, 2_500) + sq(1_100, 4_000) + noise;
            let r = sq(96, 3_000) + sq(18, 1_200 * (8 - swell)) + noise / 2;
            [l as i16, r as i16]
        })
        .collect()
}

/// This thread's CPU time
fn cpu() -> Duration {
    let mut u = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage fills the struct it is handed
    unsafe { libc::getrusage(libc::RUSAGE_THREAD, u.as_mut_ptr()) };
    // SAFETY: zeroed above and filled by the call
    let u = unsafe { u.assume_init() };
    let t = |v: libc::timeval| Duration::new(v.tv_sec as u64, v.tv_usec as u32 * 1_000);
    t(u.ru_utime) + t(u.ru_stime)
}

/// Writes a line of every 64 bytes of `junk`, pushing everything else out
fn evict(junk: &mut [u8]) {
    for line in junk.chunks_mut(64) {
        line[0] = line[0].wrapping_add(1);
    }
    std::hint::black_box(&junk);
}

fn main() {
    let paced = std::env::args().nth(1).and_then(|s| s.parse::<u64>().ok()).unwrap_or(10);
    let cold = std::env::args().any(|a| a == "cold");
    let mut junk = if cold { vec![0u8; 32 << 20] } else { Vec::new() };
    let cases = [
        (
            "mono 46, monstercat, 45 fps",
            Settings { framerate: 45, bars: 46, layout: Layout::Average, autosens: false, sens: 4.0, noise_reduction: 0.6, monstercat: 1.5, ..Settings::default() },
        ),
        ("stereo 32, autosens, 60 fps", Settings::default()),
    ];
    for (name, s) in cases.into_iter().flat_map(|(n, s)| [(format!("{n}, as cava"), Settings { precise: true, ..s }), (format!("{n}, default"), s)]) {
        let per = (s.rate / s.framerate) as usize;
        let audio = signal(per * 4_000);
        let mut e = Engine::new(s).unwrap();
        let mut frame = vec![0u8; s.bars * 2];
        let chunk = |k: usize| &audio[(k % 4_000) * per..(k % 4_000 + 1) * per];
        for k in 0..200 {
            e.frame(chunk(k), &mut frame);
        }
        let (mut spent, frames) = (Duration::ZERO, if cold { 1_000u32 } else { 3_000 });
        for k in 0..frames as usize {
            if cold {
                evict(&mut junk);
            }
            let c = cpu();
            e.frame(chunk(k), &mut frame);
            spent += cpu().saturating_sub(c);
        }
        println!("{name}: {:.1?} a frame{}", spent / frames, if cold { " from cold caches" } else { " flat out" });
        if paced == 0 {
            continue;
        }
        let period = Duration::from_secs_f64(1.0 / f64::from(s.framerate));
        let (start, c) = (Instant::now(), cpu());
        let mut k = 0;
        while start.elapsed() < Duration::from_secs(paced) {
            e.frame(chunk(k), &mut frame);
            k += 1;
            if let Some(wait) = (start + period * k as u32).checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
        let used = cpu().saturating_sub(c);
        println!("  paced: {:.3}% of a core over {k} frames", used.as_secs_f64() / start.elapsed().as_secs_f64() * 100.0);
    }
}
