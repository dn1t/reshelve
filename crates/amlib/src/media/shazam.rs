//! Makes the audio fingerprint Music.app sends as "signature": the same one Apple's ShazamKit
//! makes, but without it, so it works on any system. Every rule here was measured by feeding
//! ShazamKit known audio and decoding what came out (../../work/notes/11-fingerprint.md);
//! tests/fingerprint.py repeats that comparison on a Mac.
//!
//! The audio, as 16 kHz mono, is cut into overlapping frames. A point of the spectrum is kept
//! when it is louder than everything around it in time and pitch, and among the loudest of its
//! band in its two-second block.

use crate::wire::codec::crc32;
use std::collections::VecDeque;
use std::f64::consts::PI;

pub const RATE: u32 = 16_000;
const FRAME: usize = 2048;
/// Samples from one frame to the next. Frame `t` ends with sample `(t + 1) * HOP`.
const HOP: usize = 128;
/// A point must be the loudest of its own and the two adjoining bins this many frames around it,
const REACH: usize = 45;
/// and of this many bins to both sides in the nearest frames.
const NEAR_FRAMES: usize = 3;
const NEAR_BINS: usize = 10;
/// Points are rationed per band in blocks of this many frames, counted from when a point is
/// certain, which is `REACH` frames after it.
const BLOCK: usize = 256;
const PER_BLOCK: usize = 24;
/// Silence added at the end, in seconds.
const TAIL: f64 = 0.24;
/// Pitch is counted in 1/64 bins. The bands are 250-520, -1450, -3500 and -5500 Hz.
const BANDS: [u32; 5] = [2048, 4260, 11879, 28672, 45057];
/// The bins those bands can touch, with room for the neighbours.
const LOW: usize = 20;
const HIGH: usize = 716;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Point {
  frame: usize,
  strength: u16,
  pitch: u16,
}

/// The fingerprint of `audio` (16 kHz mono, full scale 1.0), which had `rate` samples a second
/// before it was converted.
pub fn signature(audio: &[f32], rate: u32) -> Vec<u8> {
  encode(&points(audio), audio.len(), rate)
}

fn points(audio: &[f32]) -> [Vec<Point>; 4] {
  let total = (audio.len() + (TAIL * f64::from(RATE)) as usize) / HOP;
  let spectrum = Spectrum::new();
  let mut out: [Vec<Point>; 4] = Default::default();
  let mut block: [Vec<(f64, Point)>; 4] = Default::default();
  // The last frames, up to `REACH` on both sides of the one being judged.
  let mut near: VecDeque<Vec<f64>> = VecDeque::new();

  for newest in 0..total + REACH {
    near.push_back(if newest < total {
      spectrum.power(audio, newest)
    } else {
      vec![0.0; HIGH - LOW]
    });

    if near.len() > 2 * REACH + 1 {
      near.pop_front();
    }

    if newest >= REACH {
      judge(&near, newest - REACH, &mut block);
    }

    if (newest + 1) % BLOCK == 0 || newest + 1 == total + REACH {
      for (found, kept) in block.iter_mut().zip(&mut out) {
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.truncate(PER_BLOCK);
        found.sort_by_key(|(_, p)| (p.frame, p.pitch));
        kept.extend(found.drain(..).map(|(_, p)| p));
      }
    }
  }

  out
}

/// Find the points of `frame`, which `near` holds `REACH` places from its end.
fn judge(near: &VecDeque<Vec<f64>>, frame: usize, found: &mut [Vec<(f64, Point)>; 4]) {
  let at = near.len() - 1 - REACH;
  let row = &near[at];
  let close = at.saturating_sub(NEAR_FRAMES)..at + NEAR_FRAMES + 1;

  for i in NEAR_BINS..row.len() - NEAR_BINS {
    let p = row[i];
    let top = |r: &[f64]| r.iter().all(|x| *x <= p);

    if log(p) <= 0.0
      || !top(&row[i - 1..i + 2])
      || !near
        .range(close.clone())
        .all(|r| top(&r[i - NEAR_BINS..i + NEAR_BINS + 1]))
      || !near.iter().all(|r| top(&r[i - 1..i + 2]))
    {
      continue;
    }

    // The true pitch lies between bins; the parabola through three of them finds it.
    let (left, mid, right) = (log(row[i - 1]), log(p), log(row[i + 1]));
    let curve = 2.0 * mid - left - right;

    if curve <= 0.0 {
      continue;
    }

    let shift = ((right - left) * 32.0 / curve) as i32; // rounds towards zero, as ShazamKit does
    let pitch = ((LOW + i) as i32 * 64 + shift) as u32;

    let Some(band) = BANDS.windows(2).position(|b| (b[0]..b[1]).contains(&pitch)) else {
      continue;
    };

    found[band].push((
      p,
      Point {
        frame,
        strength: mid as u16,
        pitch: pitch as u16,
      },
    ));
  }
}

/// Loudness on the fingerprint's scale; `power` is relative to 16-bit full scale.
fn log(power: f64) -> f64 {
  ((power / 131_072.0).max(1.0 / 64.0).ln() * 1477.3 + 6144.0).max(0.0)
}

struct Spectrum {
  window: Vec<f64>,
  turns: Vec<(f64, f64)>,
}

impl Spectrum {
  fn new() -> Self {
    let step = 2.0 * PI / (FRAME + 1) as f64;
    Self {
      window: (1..=FRAME)
        .map(|i| (0.5 - 0.5 * (step * i as f64).cos()) * 32768.0)
        .collect(),
      turns: (0..FRAME / 2)
        .map(|k| (-2.0 * PI * k as f64 / FRAME as f64).sin_cos())
        .collect(),
    }
  }

  /// Power of the bins `LOW..HIGH` in one frame. The audio counts as silent outside its ends.
  fn power(&self, audio: &[f32], frame: usize) -> Vec<f64> {
    let end = (frame + 1) * HOP;
    let (mut re, mut im) = ([0.0; FRAME], [0.0; FRAME]);

    for (i, w) in self.window.iter().enumerate() {
      let sample = (end + i).checked_sub(FRAME).and_then(|n| audio.get(n));
      re[i.reverse_bits() >> (usize::BITS - FRAME.trailing_zeros())] =
        sample.map_or(0.0, |s| f64::from(*s) * w);
    }

    // Plain radix-2 Fourier transform.
    let mut half = 1;

    while half < FRAME {
      for start in (0..FRAME).step_by(2 * half) {
        for k in 0..half {
          let (sin, cos) = self.turns[k * (FRAME / 2 / half)];
          let (a, b) = (start + k, start + k + half);
          let (x, y) = (re[b] * cos - im[b] * sin, re[b] * sin + im[b] * cos);

          (re[b], im[b]) = (re[a] - x, im[a] - y);
          (re[a], im[a]) = (re[a] + x, im[a] + y);
        }
      }

      half *= 2;
    }

    (LOW..HIGH).map(|i| re[i] * re[i] + im[i] * im[i]).collect()
  }
}

fn encode(points: &[Vec<Point>; 4], samples: usize, rate: u32) -> Vec<u8> {
  let mut body = Vec::new();

  for (band, points) in points.iter().enumerate() {
    let (mut data, mut last) = (Vec::with_capacity(points.len() * 5), 0);

    for p in points {
      if p.frame - last >= 255 {
        data.push(255);
        data.extend((p.frame as u32).to_le_bytes());
        last = p.frame;
      }

      data.push((p.frame - last) as u8);
      data.extend(p.strength.to_le_bytes());
      data.extend(p.pitch.to_le_bytes());
      last = p.frame;
    }

    body.extend((0x6003_0040 + band as u32).to_le_bytes());
    body.extend((data.len() as u32).to_le_bytes());
    data.resize(data.len().next_multiple_of(4), 0);
    body.extend(data);
  }

  // ShazamKit knows four rates, and treats all others as 48 kHz.
  let (code, rate) = match rate {
    16_000 => (3, rate),
    32_000 => (4, rate),
    44_100 => (5, rate),
    _ => (6, 48_000),
  };

  let length = (samples as f64 / f64::from(RATE) + TAIL) * f64::from(rate);
  let size = body.len() as u32 + 8;
  let mut rest = Vec::new();

  for word in [
    size,
    0x4350_4010,
    0,
    0,
    0,
    code << 27,
    0,
    0,
    length.round() as u32,
    0x007c_0000,
    0x4000_0000,
    size,
  ] {
    rest.extend(word.to_le_bytes());
  }

  rest.extend(body);
  [
    &0xcafe_2580_u32.to_le_bytes()[..],
    &crc32(&rest).to_le_bytes(),
    &rest,
  ]
  .concat()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn beeps_are_found_where_they_are() {
    // 1000 Hz, one swell a second, each loudest in the middle of its second.
    let audio: Vec<f32> = (0..RATE * 4)
      .map(|i| {
        let t = f64::from(i) / f64::from(RATE);
        ((PI * t).sin().powi(2) * 0.5 * (2.0 * PI * 1000.0 * t).sin()) as f32
      })
      .collect();
    let found = points(&audio);
    let loud: Vec<&Point> = found[1].iter().filter(|p| p.strength > 30_000).collect();

    assert_eq!(loud.len(), 4, "{found:?}");

    for (i, p) in loud.iter().enumerate() {
      assert!(p.pitch.abs_diff(8192) <= 1, "{p:?}");
      let middle = (p.frame as f64 + 1.0) * HOP as f64 - FRAME as f64 / 2.0;
      assert!(
        (middle / f64::from(RATE) - (i as f64 + 0.5)).abs() < 0.02,
        "{p:?}"
      );
    }
  }

  #[test]
  fn header_and_odd_input() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);

    for n in [0, 1, 127, 5000] {
      let sig = signature(&vec![0.0; n], 44_100);
      assert_eq!(sig.len(), 48 + 8 + 4 * 8); // silence: four empty bands
      assert_eq!(sig[..4], [0x80, 0x25, 0xfe, 0xca]);
      assert_eq!(sig[8..12], (sig.len() as u32 - 48).to_le_bytes());
    }

    // Two points far apart need the long form of a time step.
    let p = |frame| Point {
      frame,
      strength: 1,
      pitch: 2,
    };

    let sig = encode(&[vec![p(3), p(300)], vec![], vec![], vec![]], 0, 16_000);
    assert_eq!(
      sig[64..80],
      [3, 1, 0, 2, 0, 255, 44, 1, 0, 0, 0, 1, 0, 2, 0, 0]
    );
  }
}
