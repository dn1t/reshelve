//! MD5, SHA-256, gzip and HTTP-date helpers.
//! gzip goes through the system zlib; MD5 is needed only because the wire format uses it.

use anyhow::{Result, bail};
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn sha256(data: &[u8]) -> Vec<u8> {
  ring::digest::digest(&ring::digest::SHA256, data)
    .as_ref()
    .to_vec()
}

pub fn md5(data: &[u8]) -> [u8; 16] {
  const R: [[u32; 4]; 4] = [
    [7, 12, 17, 22],
    [5, 9, 14, 20],
    [4, 11, 16, 23],
    [6, 10, 15, 21],
  ];

  let k: Vec<u32> = (1..=64)
    .map(|i| ((i as f64).sin().abs() * 4294967296.0) as u32)
    .collect();
  let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
  let mut msg = data.to_vec();

  msg.push(0x80);
  msg.resize(msg.len().next_multiple_of(64), 0);

  if data.len() % 64 >= 56 {
    msg.resize(msg.len() + 64, 0);
  }

  let n = msg.len();
  msg[n - 8..].copy_from_slice(&((data.len() as u64) * 8).to_le_bytes());

  for block in msg.as_chunks::<64>().0 {
    let w: Vec<u32> = block
      .as_chunks::<4>()
      .0
      .iter()
      .map(|c| u32::from_le_bytes(*c))
      .collect();
    let [mut a, mut b, mut c, mut d] = h;

    for i in 0..64 {
      let (f, g) = match i / 16 {
        0 => ((b & c) | (!b & d), i),
        1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
        2 => (b ^ c ^ d, (3 * i + 5) % 16),
        _ => (c ^ (b | !d), (7 * i) % 16),
      };
      let x = a.wrapping_add(f).wrapping_add(k[i]).wrapping_add(w[g]);
      (a, d, c) = (d, c, b);
      b = b.wrapping_add(x.rotate_left(R[i / 16][i % 4]));
    }

    for (s, v) in h.iter_mut().zip([a, b, c, d]) {
      *s = s.wrapping_add(v);
    }
  }

  let mut out = [0u8; 16];
  for (o, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
    *o = v.to_le_bytes();
  }
  out
}

pub fn hex_upper(b: &[u8]) -> String {
  b.iter().map(|x| format!("{x:02X}")).collect()
}

#[repr(C)]
struct ZStream {
  next_in: *const u8,
  avail_in: c_uint,
  total_in: c_ulong,
  next_out: *mut u8,
  avail_out: c_uint,
  total_out: c_ulong,
  msg: *const c_char,
  state: *mut c_void,
  zalloc: *const c_void, // null = zlib's default allocator
  zfree: *const c_void,
  opaque: *mut c_void,
  data_type: c_int,
  adler: c_ulong,
  reserved: c_ulong,
}

#[link(name = "z")]
unsafe extern "C" {
  fn zlibVersion() -> *const c_char;
  fn deflateInit2_(
    s: *mut ZStream,
    level: c_int,
    method: c_int,
    bits: c_int,
    mem: c_int,
    strategy: c_int,
    ver: *const c_char,
    size: c_int,
  ) -> c_int;
  fn deflate(s: *mut ZStream, flush: c_int) -> c_int;
  fn deflateEnd(s: *mut ZStream) -> c_int;
  fn inflateInit2_(s: *mut ZStream, bits: c_int, ver: *const c_char, size: c_int) -> c_int;
  fn inflate(s: *mut ZStream, flush: c_int) -> c_int;
  fn inflateEnd(s: *mut ZStream) -> c_int;
}

const GZIP: c_int = 15 + 16; // 32 KiB window, gzip framing
const FINISH: c_int = 4;
const STREAM_END: c_int = 1;
const MAX_INFLATED: usize = 8 << 20;

fn run_zlib(data: &[u8], compress: bool) -> Result<Vec<u8>> {
  let mut out = Vec::new();
  let mut buf = vec![0u8; 64 * 1024];
  // SAFETY: an all-zero z_stream is zlib's documented initial state; next_in/next_out always
  // point at live buffers with matching avail_* counts, and *End runs on every path.
  unsafe {
    let mut z: ZStream = std::mem::zeroed();
    z.next_in = data.as_ptr();
    z.avail_in = data.len().try_into()?;

    let size = std::mem::size_of::<ZStream>() as c_int;
    let rc = if compress {
      deflateInit2_(&mut z, -1, 8, GZIP, 8, 0, zlibVersion(), size)
    } else {
      inflateInit2_(&mut z, GZIP, zlibVersion(), size)
    };

    if rc != 0 {
      bail!("zlib init failed ({rc})");
    }

    let rc = loop {
      z.next_out = buf.as_mut_ptr();
      z.avail_out = buf.len() as c_uint;

      let rc = if compress {
        deflate(&mut z, FINISH)
      } else {
        inflate(&mut z, 0)
      };
      out.extend_from_slice(&buf[..buf.len() - z.avail_out as usize]);
      if rc != 0 || (!compress && out.len() > MAX_INFLATED) {
        break rc;
      }
    };

    if compress {
      deflateEnd(&mut z)
    } else {
      inflateEnd(&mut z)
    };

    if rc != STREAM_END {
      bail!("zlib: incomplete or corrupt stream ({rc})");
    }
  }
  Ok(out)
}

pub fn gzip(data: &[u8]) -> Result<Vec<u8>> {
  run_zlib(data, true)
}

pub fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
  run_zlib(data, false)
}

/// UTC year, month, day, second of the day, and days since 1970.
fn civil(t: SystemTime) -> (i64, i64, i64, u64, i64) {
  let secs = t
    .duration_since(UNIX_EPOCH)
    .map(|d| d.as_secs())
    .unwrap_or(0);
  let (days, sod) = ((secs / 86400) as i64, secs % 86400);

  // Civil-from-days (Howard Hinnant's algorithm).
  let z = days + 719468;
  let era = z.div_euclid(146097);
  let doe = z.rem_euclid(146097);
  let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let day = doy - (153 * mp + 2) / 5 + 1;
  let month = if mp < 10 { mp + 3 } else { mp - 9 };

  (
    yoe + era * 400 + i64::from(month <= 2),
    month,
    day,
    sod,
    days,
  )
}

/// Property-list date, e.g. `2026-12-24T06:56:52Z`.
pub fn iso_date(t: SystemTime) -> String {
  let (y, m, d, sod, _) = civil(t);
  format!(
    "{y}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
    sod / 3600,
    sod / 60 % 60,
    sod % 60
  )
}

/// RFC 7231 date, e.g. `Thu, 24 Dec 2026 06:56:52 GMT`.
pub fn http_date(t: SystemTime) -> String {
  let (year, month, day, sod, days) = civil(t);
  const D: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
  const M: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
  ];
  format!(
    "{}, {day:02} {} {year} {:02}:{:02}:{:02} GMT",
    D[(days % 7) as usize],
    M[(month - 1) as usize],
    sod / 3600,
    sod / 60 % 60,
    sod % 60
  )
}

pub fn crc32(bytes: &[u8]) -> u32 {
  !bytes.iter().fold(!0, |crc, b| {
    (0..8).fold(crc ^ u32::from(*b), |c, _| {
      if c & 1 != 0 {
        c >> 1 ^ 0xedb8_8320
      } else {
        c >> 1
      }
    })
  })
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[test]
  fn md5_matches_known_digests() {
    let hex = |s: &str| hex_upper(&md5(s.as_bytes()));
    assert_eq!(hex(""), "D41D8CD98F00B204E9800998ECF8427E");
    assert_eq!(hex("abc"), "900150983CD24FB0D6963F7D28E17F72");
    // Long enough to need a second block.
    assert_eq!(
      hex(&"1234567890".repeat(8)),
      "57EDF4A22BE3C955AC49DA2E2107B67A"
    );
  }

  #[test]
  fn sha256_matches_a_known_digest() {
    assert_eq!(
      hex_upper(&sha256(b"abc")),
      "BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD"
    );
  }

  #[test]
  fn gzip_round_trips() {
    for data in [Vec::new(), b"reshelve".repeat(20_000)] {
      assert_eq!(gunzip(&gzip(&data).unwrap()).unwrap(), data);
    }
  }

  #[test]
  fn gunzip_refuses_bad_and_oversized_streams() {
    let good = gzip(b"reshelve").unwrap();
    assert!(gunzip(&good[..good.len() - 1]).is_err());
    assert!(gunzip(b"not gzip").is_err());
    assert!(gunzip(&gzip(&vec![0; MAX_INFLATED * 2]).unwrap()).is_err());
  }

  #[test]
  fn formats_dates() {
    let t = UNIX_EPOCH + Duration::from_secs(1_798_095_412);
    assert_eq!(iso_date(t), "2026-12-24T06:56:52Z");
    assert_eq!(http_date(t), "Thu, 24 Dec 2026 06:56:52 GMT");
  }
}
