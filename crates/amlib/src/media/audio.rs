//! Reads an MP3 or M4A file the user owns, and builds the "clean" copy that gets uploaded:
//! the untouched audio with the tags stripped, which is what Music.app sends too.
//! DRM-protected or purchased (`pinf`/`sinf`) files are refused; nothing here decrypts.

use crate::error::fault;
use crate::wire::codec;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::process::Command;

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Tags {
  pub title: String,
  pub artist: String,
  pub album: String,
  pub album_artist: String,
  pub composer: String,
  pub genre: String,
  pub year: u32,
  pub track: (u32, u32),
  pub disc: (u32, u32),
  /// 1 explicit, 2 clean, 0 neither: the numbers Apple uses for `content-rating`.
  pub rating: u32,
  pub compilation: bool,
  pub bpm: u32,
  /// Other texts, under the names the track description has for them.
  pub more: BTreeMap<&'static str, String>,
  /// The front cover stored in the file, or else its first picture. Empty when it has none.
  pub picture: Vec<u8>,
  /// Plain lyrics, lines ending in LF.
  pub lyrics: String,
  /// `YYYY-MM-DD`, only when the file has the full date.
  pub released: String,
  /// The day to give as "date added"; empty for now. No file says this, and it cannot be changed later.
  pub added: String,
  /// The song stays out of the library, and goes into a playlist.
  pub only_in_playlist: bool,
}

/// The day at the start of a date tag such as `2013-11-21T08:00:00Z`; empty for just a year.
fn day(v: &str) -> String {
  let n = |r: std::ops::Range<usize>| {
    v.get(r)
      .filter(|x| x.bytes().all(|b| b.is_ascii_digit()))
      .and_then(|x| x.parse::<u32>().ok())
  };

  let sound = matches!(
    (n(0..4), n(5..7), n(8..10)),
    (Some(1..), Some(1..=12), Some(1..=31))
  );
  let dashes = v.get(4..5) == Some("-") && v.get(7..8) == Some("-");

  if sound && dashes {
    v[..10].into()
  } else {
    String::new()
  }
}

fn lines(v: &str) -> String {
  v.replace("\r\n", "\n")
    .replace('\r', "\n")
    .trim()
    .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Codec {
  Mp3,
  Aac,
  Alac,
}

/// Encoder padding from a LAME info frame or an iTunSMPB note, in samples.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gapless {
  pub delay: u32,
  pub drain: u32,
  pub samples: u64,
}

#[derive(Clone)]
pub struct Song {
  pub tags: Tags,
  pub codec: Codec,
  pub duration_ms: u64,
  pub sample_rate: u32,
  /// Average, kbit/s.
  pub bit_rate: u32,
  pub original_size: u64,
  pub gapless: Option<Gapless>,
  /// SHA-256 from byte 0 of the original file to where 10 s of audio have passed.
  pub reporting_hash: String,
  pub clean: Vec<u8>,
  /// Where the audio sits inside `clean`.
  audio: Range<usize>,
  /// Set when this is our AAC version of a lossless file: the SHA-256 of that file's audio.
  pub made_from: Option<String>,
}

impl Tags {
  fn add(&mut self, key: &'static str, text: String) {
    if !text.is_empty() {
      self.more.insert(key, text);
    }
  }

  /// Files say 1 (or, from old iTunes versions, 4) for explicit and 2 for clean.
  fn rate(&mut self, n: u32) {
    self.rating = match n {
      1 | 4 => 1,
      2 => 2,
      _ => 0,
    };
  }
}

impl Song {
  pub fn load(path: &Path) -> Result<Self> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut song = Self::from_bytes(&bytes).with_context(|| format!("{}", path.display()))?;

    if song.tags.title.is_empty() {
      song.tags.title = path
        .file_stem()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    }

    Ok(song)
  }

  pub fn from_bytes(b: &[u8]) -> Result<Self> {
    if b.get(4..8) == Some(b"ftyp") {
      mp4::load(b)
    } else if b.starts_with(b"ID3") || mp3::Frame::at(b, 0).is_some() {
      mp3::load(b)
    } else {
      bail!(fault!(
        Media,
        "only MP3 and M4A (AAC or Apple Lossless) files are supported"
      ))
    }
  }

  /// SHA-256 of the audio bytes only: the same for the original and the clean file, because
  /// cleaning copies the audio unchanged.
  pub fn audio_sha256(&self) -> String {
    codec::hex_upper(&codec::sha256(&self.clean[self.audio.clone()]))
  }
  pub fn file_sha256(&self) -> String {
    codec::hex_upper(&codec::sha256(&self.clean))
  }
  pub fn file_md5(&self) -> String {
    codec::hex_upper(&codec::md5(&self.clean))
  }

  /// The file type as Music.app names it in a track entry.
  pub fn format(&self) -> &'static str {
    if self.codec == Codec::Mp3 {
      "mp3"
    } else {
      "m4a"
    }
  }

  /// Music.app's codec number (a four-character code) and sub-type for a track entry. The
  /// AAC sub-type is taken to be the MPEG-4 object type, 2 = LC; the other two are certain.
  pub fn codec_ids(&self) -> (i64, i64) {
    let (name, sub_type) = match self.codec {
      Codec::Mp3 => (b"mpeg", 3),
      Codec::Aac => (b"mp4a", 2),
      Codec::Alac => (b"alac", 1),
    };

    (u32::from_be_bytes(*name).into(), sub_type)
  }

  /// An AAC version of this lossless song, with its tags. Left alone, the server asks for
  /// 256 kbit/s; an AAC file it takes as it is, so converting first is how to get more.
  pub fn to_aac(&self, original: &Path, kbps: u32) -> Result<Song> {
    // Encoders have a limit per channel and sample rate: mono, for one, cannot have 320.
    let steps = [kbps, 256, 192, 160, 128, 96, 64, 48, 32];
    let mut last = None;

    for (n, k) in steps
      .into_iter()
      .enumerate()
      .filter(|(n, k)| *n == 0 || *k < kbps)
    {
      match Self::encode(original, k, true) {
        Ok(mut song) => {
          if n > 0 {
            log::warn!(
              "{}: {kbps} kbit/s is not possible for this file; using {k}",
              self.tags.title
            );
          }

          song.tags = self.tags.clone();
          song.made_from = Some(self.audio_sha256());
          return Ok(song);
        }
        Err(e) => last = last.or(Some(e)),
      }
    }

    Err(last.context("no bit rate to try")?)
      .with_context(|| format!("converting {}", original.display()))
  }

  /// Re-encode to AAC the way the server asks for it.
  pub fn transcode(original: &Path, kbps: u32) -> Result<Song> {
    Self::encode(original, kbps, false)
  }

  fn encode(original: &Path, kbps: u32, constant: bool) -> Result<Song> {
    let out = TempFile::new("m4a")?;
    let bits = (kbps * 1000).to_string();
    let strategy: &[&str] = if constant { &["-s", "0"] } else { &[] };

    match Converter::find()? {
      Converter::Afconvert => run(
        Command::new(AFCONVERT)
          .args(["-f", "m4af", "-d", "aac", "-b", &bits, "-q", "127"])
          .args(strategy)
          .arg(original)
          .arg(&out.0),
      )?,
      Converter::Ffmpeg => run(
        ffmpeg(original)
          .args(["-map_metadata", "-1", "-c:a", "aac", "-b:a", &bits])
          // Hi-res files go down to 48 kHz, as Apple's converter does.
          .args([
            "-af",
            "aformat=sample_rates=48000|44100|32000|24000|22050|16000",
            "-f",
            "ipod",
          ])
          .arg(&out.0),
      )?,
    };

    // Converting again must give the same bytes: after a broken run the server may still
    // expect the file that run made.
    let mut bytes = std::fs::read(&out.0).context("reading the converted file")?;
    mp4::undate(&mut bytes)?;
    Song::from_bytes(&bytes).context("the converted file")
  }
}

const AFCONVERT: &str = "/usr/bin/afconvert";

/// The program that decodes and encodes audio: Apple's where there is one, else ffmpeg.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Converter {
  Afconvert,
  Ffmpeg,
}

impl Converter {
  pub fn find() -> Result<Self> {
    if Path::new(AFCONVERT).exists() {
      return Ok(Self::Afconvert);
    }

    let there = Command::new("ffmpeg")
      .arg("-version")
      .output()
      .is_ok_and(|o| o.status.success());

    if !there {
      bail!(fault!(
        Media,
        "music upload needs ffmpeg on this system; install it and make sure it is on the PATH"
      ));
    }

    Ok(Self::Ffmpeg)
  }
}

/// ffmpeg reading the first audio track of `from`; what to write is up to the caller.
fn ffmpeg(from: &Path) -> Command {
  let mut c = Command::new("ffmpeg");
  c.args(["-nostdin", "-v", "error", "-y", "-i"])
    .arg(from)
    .args(["-map", "0:a:0"]);
  c
}

fn run(c: &mut Command) -> Result<Vec<u8>> {
  let name = c.get_program().to_string_lossy().into_owned();
  let out = c.output().with_context(|| format!("running {name}"))?;

  if !out.status.success() {
    bail!(
      "{name} failed: {}",
      String::from_utf8_lossy(&out.stderr).trim()
    );
  }

  Ok(out.stdout)
}

/// The whole file as mono samples at `rate`, full scale 1.0. The channels are averaged here,
/// because each converter has its own idea of how loud a mix should be.
pub fn decode(path: &Path, rate: u32) -> Result<Vec<f32>> {
  let wav = match Converter::find()? {
    Converter::Ffmpeg => run(ffmpeg(path).args([
      "-ar",
      &rate.to_string(),
      "-c:a",
      "pcm_f32le",
      "-f",
      "wav",
      "-",
    ]))?,
    Converter::Afconvert => {
      let out = TempFile::new("wav")?;
      let format = format!("LEF32@{rate}");
      run(
        Command::new(AFCONVERT)
          .args(["-f", "WAVE", "-d", &format, "-r", "127"])
          .arg(path)
          .arg(&out.0),
      )?;
      std::fs::read(&out.0)?
    }
  };

  mono(&wav).context("the converter wrote no usable audio")
}

/// Average the channels of a 32-bit float WAV file.
fn mono(wav: &[u8]) -> Option<Vec<f32>> {
  let (mut at, mut channels) = (12, None);

  loop {
    let size = u32::from_le_bytes(wav.get(at + 4..at + 8)?.try_into().ok()?) as usize;
    let body = wav.get(at + 8..)?;

    match &wav[at..at + 4] {
      b"fmt " => channels = Some(usize::from(*body.get(2)?)).filter(|n| *n > 0),
      // Written to a pipe, the size is not filled in.
      b"data" => {
        let n = channels?;
        let frames = body[..size.min(body.len())].chunks_exact(4 * n);

        return Some(
          frames
            .map(|f| {
              f.as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .sum::<f32>()
                / n as f32
            })
            .collect(),
        );
      }
      _ => {}
    }

    at += 8 + size + size % 2;
  }
}

/// A private temporary path, removed on drop.
pub struct TempFile(pub std::path::PathBuf);

impl TempFile {
  pub fn new(ext: &str) -> Result<Self> {
    let mut id = [0u8; 8];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut id)
      .map_err(|_| anyhow!("no randomness"))?;

    Ok(Self(
      std::env::temp_dir().join(format!("amlib-{}.{ext}", codec::hex_upper(&id))),
    ))
  }
}

impl Drop for TempFile {
  fn drop(&mut self) {
    let _ = std::fs::remove_file(&self.0);
  }
}

fn be32(b: &[u8], at: usize) -> Option<usize> {
  Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn be64(b: &[u8], at: usize) -> Option<usize> {
  usize::try_from(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?)).ok()
}

/// "3/12" -> (3, 12)
fn pair(v: &str) -> (u32, u32) {
  let mut it = v.split('/').map(|n| n.trim().parse().unwrap_or(0));
  (it.next().unwrap_or(0), it.next().unwrap_or(0))
}

mod mp3 {
  use super::*;

  pub struct Frame {
    pub size: usize,
    pub rate: u32,
    pub samples: u32,
    /// Bytes of side information between the header and the Xing/LAME tag.
    side: usize,
  }

  impl Frame {
    /// The MPEG Layer III frame whose header is at `at`.
    pub fn at(b: &[u8], at: usize) -> Option<Frame> {
      let h = b.get(at..at + 4)?;
      if h[0] != 0xff || h[1] & 0xe0 != 0xe0 || (h[1] >> 1) & 3 != 1 {
        return None;
      }

      let version = (h[1] >> 3) & 3; // 3 = MPEG1, 2 = MPEG2, 0 = MPEG2.5
      let v1 = version == 3;
      const V1: [u32; 14] = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
      ];
      const V2: [u32; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

      let kbps = *(if v1 { V1 } else { V2 }).get(usize::from(h[2] >> 4).checked_sub(1)?)?;
      let base = *[44100, 48000, 32000].get(usize::from((h[2] >> 2) & 3))?;

      let rate = match version {
        3 => base,
        2 => base / 2,
        0 => base / 4,
        _ => return None,
      };

      let samples = if v1 { 1152 } else { 576 };
      let mono = h[3] >> 6 == 3;

      Some(Frame {
        size: (samples / 8 * kbps * 1000 / rate + u32::from((h[2] >> 1) & 1)) as usize,
        rate,
        samples,
        side: match (v1, mono) {
          (true, false) => 32,
          (false, true) => 9,
          _ => 17,
        },
      })
    }
  }

  fn syncsafe(b: &[u8]) -> usize {
    b.iter().fold(0, |n, x| n << 7 | usize::from(x & 0x7f))
  }

  pub fn load(b: &[u8]) -> Result<Song> {
    let mut at = 0;
    let mut tags = Tags::default();

    while b.get(at..at + 3) == Some(b"ID3") && b.len() >= at + 10 {
      let end = (at + 10 + syncsafe(&b[at + 6..at + 10])).min(b.len());
      id3(&b[at..end], &mut tags);
      at = end + if b[at + 5] & 0x10 != 0 { 10 } else { 0 };
    }

    // Some encoders pad with zeros. Two frames in a row prove a real sync.
    let start = (at..b.len().min(at + 65536))
      .find(|&i| {
        Frame::at(b, i).is_some_and(|f| {
          i + f.size == b.len() || Frame::at(b, i + f.size).is_some_and(|g| g.rate == f.rate)
        })
      })
      .ok_or_else(|| fault!(Media, "no MP3 audio found"))?;
    let first = Frame::at(b, start).expect("checked above");
    let info = start + 4 + first.side;
    let has_info = matches!(b.get(info..info + 4), Some(b"Xing" | b"Info"))
      || b.get(start + 36..start + 40) == Some(b"VBRI");

    let (mut end, mut samples, mut ten) = (start, 0u64, None);

    while let Some(f) = Frame::at(b, end).filter(|f| end + f.size <= b.len()) {
      if f.rate != first.rate {
        bail!(fault!(
          Media,
          "the sample rate changes inside the file; not supported"
        ));
      }

      if ten.is_none() && samples * 1000 >= u64::from(f.rate) * 10_000 {
        ten = Some(end);
      }

      if !(end == start && has_info) {
        samples += u64::from(f.samples);
      }

      end += f.size;
    }

    // Only tags may follow the audio; anything else means the frame walk lost sync.
    let tail = &b[end..];
    let is_tag = [b"TAG".as_slice(), b"APETAGEX", b"ID3", b"LYRICSBEGIN"]
      .iter()
      .any(|t| tail.starts_with(t));

    if !is_tag && tail.len() > first.size.max(1441) && tail.iter().any(|x| *x != 0) {
      bail!(fault!(
        Media,
        "damaged MP3: lost sync {} bytes before the end",
        tail.len()
      ));
    }

    if samples == 0 {
      bail!(fault!(Media, "no MP3 audio found"));
    }

    let clean = b[start..end].to_vec();
    let duration_ms = samples * 1000 / u64::from(first.rate);

    Ok(Song {
      tags,
      codec: Codec::Mp3,
      duration_ms,
      sample_rate: first.rate,
      bit_rate: (clean.len() as u64 * 8 / duration_ms.max(1)) as u32,
      original_size: b.len() as u64,
      gapless: if has_info {
        lame(&b[info..end], samples)
      } else {
        None
      },
      reporting_hash: codec::hex_upper(&codec::sha256(&b[..ten.unwrap_or(end)])),
      made_from: None,
      audio: 0..clean.len(),
      clean,
    })
  }

  /// Delay and padding from the LAME extension of a Xing/Info frame.
  fn lame(x: &[u8], total: u64) -> Option<Gapless> {
    let flags = be32(x, 4)?;
    let ext = 8
      + [(1, 4), (2, 4), (4, 100), (8, 4)]
        .iter()
        .filter(|(bit, _)| flags & bit != 0)
        .map(|(_, n)| n)
        .sum::<usize>();

    if !matches!(x.get(ext..ext + 4)?, b"LAME" | b"Lavc" | b"Lavf") {
      return None;
    }

    let p = x.get(ext + 21..ext + 24)?;
    let delay = u32::from(p[0]) << 4 | u32::from(p[1]) >> 4;
    let drain = u32::from(p[1] & 15) << 8 | u32::from(p[2]);

    Some(Gapless {
      delay,
      drain,
      samples: total.checked_sub(u64::from(delay + drain))?,
    })
  }

  fn text(b: &[u8]) -> String {
    let Some((enc, t)) = b.split_first() else {
      return String::new();
    };

    let wide = |t: &[u8], big: bool| {
      let u: Vec<u16> = t
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
          if big {
            u16::from_be_bytes([c[0], c[1]])
          } else {
            u16::from_le_bytes([c[0], c[1]])
          }
        })
        .collect();
      String::from_utf16_lossy(&u)
    };

    let v = match enc {
      1 if t.starts_with(&[0xfe, 0xff]) => wide(&t[2..], true),
      1 if t.starts_with(&[0xff, 0xfe]) => wide(&t[2..], false),
      1 => wide(t, false),
      2 => wide(t, true),
      3 => String::from_utf8_lossy(t).into_owned(),
      _ => t.iter().map(|c| char::from(*c)).collect(),
    };

    v.split('\0').next().unwrap_or_default().trim().to_string()
  }

  /// The name and value of a TXXX frame (or of a COMM frame without its language).
  fn named(b: &[u8]) -> Option<(String, String)> {
    let (enc, t) = b.split_first()?;

    let (end, next) = if matches!(enc, 1 | 2) {
      let at = 2 * t.as_chunks::<2>().0.iter().position(|c| *c == [0, 0])?;
      (at, at + 2)
    } else {
      let at = t.iter().position(|c| *c == 0)?;
      (at, at + 1)
    };

    let part = |p: &[u8]| text(&[&[*enc], p].concat());

    Some((part(&t[..end]), part(&t[next..])))
  }

  /// Undo unsynchronisation (FF 00 -> FF).
  fn resync(b: &mut Vec<u8>) {
    let mut prev = 0;
    b.retain(|x| {
      let keep = !(prev == 0xff && *x == 0);
      prev = *x;
      keep
    });
  }

  /// The picture type (3 = front cover) and image of an APIC or, in ID3v2.2, PIC frame.
  fn picture(b: &[u8], version: u8) -> Option<(u8, &[u8])> {
    let kind_at = if version == 2 {
      4
    } else {
      2 + b.get(1..)?.iter().position(|x| *x == 0)?
    };

    let rest = b.get(kind_at + 1..)?;

    let image = if matches!(b[0], 1 | 2) {
      2 + 2 * rest.as_chunks::<2>().0.iter().position(|c| *c == [0, 0])?
    } else {
      1 + rest.iter().position(|x| *x == 0)?
    };

    Some((b[kind_at], &rest[image..])).filter(|(_, i)| !i.is_empty())
  }

  /// One whole ID3v2.2/2.3/2.4 tag.
  fn id3(tag: &[u8], out: &mut Tags) {
    let version = tag[3];
    let mut body = tag[10..].to_vec();

    if tag[5] & 0x80 != 0 && version < 4 {
      resync(&mut body);
    }

    let mut at = match (tag[5] & 0x40 != 0, version) {
      (true, 3) => be32(&body, 0).map_or(0, |n| n + 4),
      (true, 4) => body.get(..4).map_or(0, syncsafe),
      _ => 0,
    };

    let (idlen, head) = if version == 2 { (3, 6) } else { (4, 10) };
    let mut front = false;

    while let Some(h) = body.get(at..at + head).filter(|h| h[0] != 0) {
      let size = match version {
        2 => h[3..6].iter().fold(0, |n, x| n << 8 | usize::from(*x)),
        4 => syncsafe(&h[4..8]),
        _ => be32(h, 4).unwrap_or(0),
      };
      let Some(data) = body.get(at + head..at + head + size) else {
        break;
      };

      let v = text(data);

      match &h[..idlen] {
        b"TIT2" | b"TT2" => out.title = v,
        b"TPE1" | b"TP1" => out.artist = v,
        b"TALB" | b"TAL" => out.album = v,
        b"TPE2" | b"TP2" => out.album_artist = v,
        b"TCOM" | b"TCM" => out.composer = v,
        b"TCON" | b"TCO" => out.genre = v,
        b"TYER" | b"TDRC" | b"TYE" => {
          out.year = v.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0);

          if out.released.is_empty() {
            out.released = day(&v);
          }
        }
        // The release date itself goes before the recording date.
        b"TDRL" if !day(&v).is_empty() => out.released = day(&v),
        // Encoding, language, a description, the words.
        b"USLT" | b"ULT" if data.len() > 4 && out.lyrics.is_empty() => {
          if let Some((_, words)) = named(&[&data[..1], &data[4..]].concat()) {
            out.lyrics = lines(&words);
          }
        }
        b"TRCK" | b"TRK" => out.track = pair(&v),
        b"TPOS" | b"TPA" => out.disc = pair(&v),
        b"TCMP" | b"TCP" => out.compilation = v == "1",
        b"TBPM" | b"TBP" => out.bpm = v.parse().unwrap_or(0),
        b"TCOP" | b"TCR" => out.add("copyright", v),
        b"TIT1" | b"TT1" | b"GRP1" | b"GP1" => out.add("grouping", v),
        b"TSOT" | b"TST" => out.add("sort-name", v),
        b"TSOA" | b"TSA" => out.add("album", v),
        b"TSOP" | b"TSP" => out.add("artist", v),
        b"TSO2" | b"TS2" => out.add("album-artist", v),
        b"TSOC" | b"TSC" => out.add("composer", v),
        // Taggers' convention for MP3, which has no frame of its own for this.
        b"TXXX" | b"TXX" => {
          if let Some((_, value)) =
            named(data).filter(|(n, _)| n.eq_ignore_ascii_case("ITUNESADVISORY"))
          {
            out.rate(value.parse().unwrap_or(0));
          }
        }
        // A comment with a name is a program's own note, such as iTunNORM.
        b"COMM" | b"COM" if data.len() > 4 => {
          if let Some((name, value)) = named(&[&data[..1], &data[4..]].concat())
            && name.is_empty()
          {
            out.add("comment", value);
          }
        }
        b"APIC" | b"PIC" => {
          // ID3v2.4 can put a length in front of a frame and unsynchronise it.
          let flags = if version == 4 { h[9] } else { 0 };
          let mut data = data
            .get(if flags & 1 != 0 { 4 } else { 0 }..)
            .unwrap_or_default()
            .to_vec();

          if flags & 2 != 0 {
            resync(&mut data);
          }

          if let Some((kind, image)) = picture(&data, version)
            && (out.picture.is_empty() || (kind == 3 && !front))
          {
            out.picture = image.to_vec();
            front = kind == 3;
          }
        }
        _ => {}
      }

      at += head + size;
    }
  }
}

mod mp4 {
  use super::*;

  struct Atom<'a> {
    kind: [u8; 4],
    /// Offset of the atom's header in the slice it was read from.
    at: usize,
    body: &'a [u8],
    size: usize,
  }

  fn atoms(b: &[u8]) -> Result<Vec<Atom<'_>>> {
    let (mut out, mut at) = (Vec::new(), 0);

    while at + 8 <= b.len() {
      let (head, size) = match be32(b, at).unwrap_or(0) {
        0 => (8, b.len() - at),
        1 => (16, be64(b, at + 8).unwrap_or(0)),
        n => (8, n),
      };

      let body = at
        .checked_add(size)
        .filter(|_| size >= head)
        .and_then(|end| b.get(at + head..end))
        .ok_or_else(|| fault!(Media, "damaged M4A: bad atom size"))?;
      out.push(Atom {
        kind: b[at + 4..at + 8].try_into()?,
        at,
        body,
        size,
      });
      at += size;
    }

    Ok(out)
  }

  fn child<'a>(b: &'a [u8], path: &[&[u8; 4]]) -> Result<&'a [u8]> {
    path.iter().try_fold(b, |b, kind| {
      atoms(b)?
        .into_iter()
        .find(|a| a.kind == **kind)
        .map(|a| a.body)
        .ok_or_else(|| fault!(Media, "M4A has no {} atom", String::from_utf8_lossy(*kind)))
    })
  }

  const DRM: [&[u8; 4]; 10] = [
    b"drms", b"drmi", b"enca", b"encv", b"aavd", b"sinf", b"pinf", b"schi", b"pssh", b"schm",
  ];

  pub fn load(b: &[u8]) -> Result<Song> {
    let top = atoms(b)?;
    let only = |kind: &[u8; 4]| {
      let mut found = top.iter().filter(|a| a.kind == *kind);
      match (found.next(), found.next()) {
        (Some(a), None) => Ok(a),
        _ => Err(fault!(
          Media,
          "M4A needs exactly one {} atom",
          String::from_utf8_lossy(kind)
        )),
      }
    };

    if top.iter().any(|a| &a.kind == b"moof") {
      bail!(fault!(Media, "fragmented M4A is not supported"));
    }

    let (ftyp, moov, mdat) = (only(b"ftyp")?, only(b"moov")?, only(b"mdat")?);
    let traks: Vec<Atom> = atoms(moov.body)?
      .into_iter()
      .filter(|a| &a.kind == b"trak")
      .collect();
    let [trak] = &traks[..] else {
      bail!(fault!(
        Media,
        "M4A has {} tracks; only plain one-track audio is supported",
        traks.len()
      ));
    };

    if child(trak.body, &[b"mdia", b"hdlr"])?.get(8..12) != Some(b"soun") {
      bail!(fault!(Media, "not an audio file"));
    }

    let stbl = child(trak.body, &[b"mdia", b"minf", b"stbl"])?;
    // A plain byte search also catches protection atoms at depths I don't walk.
    let stsd = child(stbl, &[b"stsd"])?;

    if DRM.iter().any(|d| stsd.windows(4).any(|w| w == *d))
      || top.iter().any(|a| &a.kind == b"pssh")
      || atoms(moov.body)?.iter().any(|a| &a.kind == b"pssh")
    {
      bail!(fault!(
        Media,
        "this file is DRM-protected or store-purchased; refusing to touch it"
      ));
    }

    let codec = match stsd.get(12..16) {
      Some(b"mp4a") => Codec::Aac,
      Some(b"alac") => Codec::Alac,
      other => bail!(fault!(
        Media,
        "unsupported audio codec {:?}",
        other.map(String::from_utf8_lossy)
      )),
    };

    let mdhd = child(trak.body, &[b"mdia", b"mdhd"])?;
    let (rate, ticks) = if mdhd.first() == Some(&1) {
      (be32(mdhd, 20), be64(mdhd, 24))
    } else {
      (be32(mdhd, 12), be32(mdhd, 16))
    };

    let (rate, ticks) = (
      rate.filter(|r| *r > 0).context("bad mdhd")?,
      ticks.context("bad mdhd")?,
    );
    let samples = sample_ranges(stbl)?;
    let start = samples
      .iter()
      .map(|r| r.start)
      .min()
      .ok_or_else(|| fault!(Media, "no audio samples"))?;
    let end = samples.iter().map(|r| r.end).max().unwrap_or(start);
    let head = mdat.size - mdat.body.len();

    if start < mdat.at + head || end > mdat.at + mdat.size {
      bail!(fault!(Media, "damaged M4A: audio lies outside mdat"));
    }

    let ten = ten_seconds(stbl, rate)?
      .and_then(|i| samples.get(i))
      .map_or(end, |r| r.start);

    // ftyp + moov without user data + mdat, with the chunk offsets moved to match.
    let slim = strip(moov.body)?;
    let new_mdat = ftyp.size + 8 + slim.len();
    let shift = new_mdat as i64 - mdat.at as i64;
    let mut clean = b[ftyp.at..ftyp.at + ftyp.size].to_vec();

    clean.extend(u32::try_from(slim.len() + 8)?.to_be_bytes());
    clean.extend(b"moov");

    let moov_at = clean.len();
    clean.extend(slim);
    shift_offsets(&mut clean[moov_at..], shift)?;
    clean.extend(&b[mdat.at..mdat.at + mdat.size]);

    if be32(b, mdat.at) == Some(0) {
      clean[new_mdat..new_mdat + 4].copy_from_slice(&u32::try_from(mdat.size)?.to_be_bytes());
    }

    let (mut tags, mut gapless) = (Tags::default(), None);

    if let Ok(meta) = child(moov.body, &[b"udta", b"meta"]) {
      // `meta` is a full atom: 4 version/flag bytes come before its children.
      if let Ok(ilst) = child(meta.get(4..).unwrap_or_default(), &[b"ilst"]) {
        read_tags(ilst, &mut tags)?;
        gapless = smpb(ilst);
      }
    }

    let duration_ms = ticks as u64 * 1000 / rate as u64;
    let audio = (start as i64 + shift) as usize..(end as i64 + shift) as usize;

    Ok(Song {
      tags,
      codec,
      duration_ms,
      sample_rate: rate as u32,
      bit_rate: (audio.len() as u64 * 8 / duration_ms.max(1)) as u32,
      original_size: b.len() as u64,
      gapless,
      reporting_hash: codec::hex_upper(&codec::sha256(&b[..ten])),
      clean,
      made_from: None,
      audio,
    })
  }

  /// Table entries of a full atom: `width` bytes each, after an entry count at `count_at`.
  fn table(b: &[u8], count_at: usize, width: usize) -> Result<std::slice::ChunksExact<'_, u8>> {
    let n = be32(b, count_at).context("damaged M4A table")?;
    let from = count_at + 4;
    let to = n.checked_mul(width).and_then(|l| l.checked_add(from));

    Ok(
      to.and_then(|to| b.get(from..to))
        .context("damaged M4A table")?
        .chunks_exact(width),
    )
  }

  fn sample_ranges(stbl: &[u8]) -> Result<Vec<Range<usize>>> {
    let stsz = child(stbl, &[b"stsz"])?;
    let sizes: Vec<usize> = match be32(stsz, 4) {
      Some(0) => table(stsz, 8, 4)?.map(|c| be32(c, 0).unwrap()).collect(),
      Some(n) => vec![n; be32(stsz, 8).filter(|c| *c < 1 << 26).context("bad stsz")?],
      None => bail!(fault!(Media, "damaged M4A: stsz")),
    };

    let chunks: Vec<usize> = match child(stbl, &[b"stco"]) {
      Ok(t) => table(t, 4, 4)?.map(|c| be32(c, 0).unwrap()).collect(),
      Err(_) => table(child(stbl, &[b"co64"])?, 4, 8)?
        .map(|c| be64(c, 0).context("bad co64"))
        .collect::<Result<_>>()?,
    };

    let runs: Vec<(usize, usize)> = table(child(stbl, &[b"stsc"])?, 4, 12)?
      .map(|c| (be32(c, 0).unwrap(), be32(c, 4).unwrap()))
      .collect();
    let (mut out, mut run, mut sizes) = (Vec::new(), 0, sizes.into_iter());

    for (i, offset) in chunks.into_iter().enumerate() {
      while runs.get(run + 1).is_some_and(|r| r.0 <= i + 1) {
        run += 1;
      }

      let mut at = offset;

      for size in sizes.by_ref().take(runs.get(run).context("bad stsc")?.1) {
        let end = at.checked_add(size).context("bad sample size")?;
        out.push(at..end);
        at = end;
      }
    }

    if sizes.next().is_some() {
      bail!(fault!(Media, "damaged M4A: samples without a chunk"));
    }

    Ok(out)
  }

  /// Index of the first sample starting at or after 10 s.
  fn ten_seconds(stbl: &[u8], rate: usize) -> Result<Option<usize>> {
    let (mut index, mut time) = (0usize, 0usize);

    for c in table(child(stbl, &[b"stts"])?, 4, 8)? {
      let (count, delta) = (be32(c, 0).unwrap(), be32(c, 4).unwrap());
      let left = (rate * 10).saturating_sub(time);

      if delta > 0 && left <= count * delta {
        return Ok(Some(index + left.div_ceil(delta)));
      }

      index += count;
      time += count * delta;
    }

    Ok(None)
  }

  /// Copy a container, dropping user data at every level that can hold it.
  fn strip(b: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();

    for a in atoms(b)? {
      match &a.kind {
        b"udta" | b"meta" | b"free" | b"skip" | b"uuid" => {}
        b"trak" | b"mdia" | b"minf" => {
          let inner = strip(a.body)?;
          out.extend(u32::try_from(inner.len() + 8)?.to_be_bytes());
          out.extend(a.kind);
          out.extend(inner);
        }
        _ => out.extend(&b[a.at..a.at + a.size]),
      }
    }

    Ok(out)
  }

  /// Blank the creation and modification times, into which afconvert writes the time of day.
  pub fn undate(b: &mut [u8]) -> Result<()> {
    let found: Vec<([u8; 4], Range<usize>)> = atoms(b)?
      .iter()
      .map(|a| (a.kind, a.at + a.size - a.body.len()..a.at + a.size))
      .collect();
    for (kind, r) in found {
      match &kind {
        b"moov" | b"trak" | b"mdia" => undate(&mut b[r])?,
        b"mvhd" | b"tkhd" | b"mdhd" => {
          let body = &mut b[r];
          let both = if body.first() == Some(&1) { 16 } else { 8 };
          body
            .get_mut(4..4 + both)
            .context("damaged M4A: short header")?
            .fill(0);
        }
        _ => {}
      }
    }

    Ok(())
  }

  fn shift_offsets(b: &mut [u8], shift: i64) -> Result<()> {
    let found: Vec<([u8; 4], Range<usize>)> = atoms(b)?
      .iter()
      .map(|a| (a.kind, a.at + a.size - a.body.len()..a.at + a.size))
      .collect();
    for (kind, r) in found {
      match &kind {
        b"trak" | b"mdia" | b"minf" | b"stbl" => shift_offsets(&mut b[r], shift)?,
        b"stco" => {
          for c in b[r].get_mut(8..).unwrap_or_default().as_chunks_mut::<4>().0 {
            let v = i64::from(u32::from_be_bytes(*c)) + shift;
            c.copy_from_slice(&u32::try_from(v)?.to_be_bytes());
          }
        }
        b"co64" => {
          for c in b[r].get_mut(8..).unwrap_or_default().as_chunks_mut::<8>().0 {
            let v = u64::from_be_bytes(*c).checked_add_signed(shift);
            c.copy_from_slice(&v.context("bad co64")?.to_be_bytes());
          }
        }
        _ => {}
      }
    }

    Ok(())
  }

  /// The padding iTunes and most AAC encoders note down as ` 00000000 <delay> <drain> <samples> …`, in hex.
  fn smpb(ilst: &[u8]) -> Option<Gapless> {
    let note = atoms(ilst)
      .ok()?
      .into_iter()
      .filter(|a| a.kind == *b"----")
      .find(|a| child(a.body, &[b"name"]).is_ok_and(|n| n.get(4..) == Some(b"iTunSMPB")))?;
    let text = String::from_utf8_lossy(child(note.body, &[b"data"]).ok()?.get(8..)?).into_owned();
    let n: Vec<u64> = text
      .split_whitespace()
      .take(4)
      .map_while(|x| u64::from_str_radix(x, 16).ok())
      .collect();
    let [_, delay, drain, samples] = n[..] else {
      return None;
    };

    Some(Gapless {
      delay: delay.try_into().ok()?,
      drain: drain.try_into().ok()?,
      samples,
    })
    .filter(|g| g.samples > 0)
  }

  fn read_tags(ilst: &[u8], out: &mut Tags) -> Result<()> {
    for item in atoms(ilst)? {
      let Ok(data) = child(item.body, &[b"data"]) else {
        continue;
      };

      let v = data.get(8..).unwrap_or_default(); // type + locale come first
      let text = || String::from_utf8_lossy(v).trim().to_string();
      let n = |i: usize| {
        v.get(i..i + 2)
          .map_or(0, |x| u32::from(x[0]) << 8 | u32::from(x[1]))
      };

      match &item.kind {
        b"\xa9nam" => out.title = text(),
        b"\xa9ART" => out.artist = text(),
        b"\xa9alb" => out.album = text(),
        b"aART" => out.album_artist = text(),
        b"\xa9wrt" => out.composer = text(),
        b"\xa9gen" => out.genre = text(),
        b"\xa9day" => {
          out.year = text().get(..4).and_then(|y| y.parse().ok()).unwrap_or(0);
          out.released = day(&text());
        }
        b"\xa9lyr" => out.lyrics = lines(&text()),
        b"trkn" => out.track = (n(2), n(4)),
        b"disk" => out.disc = (n(2), n(4)),
        b"rtng" => out.rate(v.first().copied().unwrap_or(0).into()),
        b"cpil" => out.compilation = v.first().is_some_and(|x| *x != 0),
        b"tmpo" => out.bpm = n(0),
        b"cprt" => out.add("copyright", text()),
        b"\xa9cmt" => out.add("comment", text()),
        b"\xa9grp" => out.add("grouping", text()),
        b"sonm" => out.add("sort-name", text()),
        b"soal" => out.add("album", text()),
        b"soar" => out.add("artist", text()),
        b"soaa" => out.add("album-artist", text()),
        b"soco" => out.add("composer", text()),
        b"covr" if out.picture.is_empty() => out.picture = v.to_vec(),
        _ => {}
      }
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn days() {
    for (tag, want) in [
      ("2013-11-21T08:00:00Z", "2013-11-21"),
      ("1994-04-19", "1994-04-19"),
      ("2009", ""),
      ("2009-06", ""),
      ("2009-13-01", ""),
      ("2009/06/09", ""),
      ("", ""),
      ("20é9-01-01", ""),
    ] {
      assert_eq!(day(tag), want, "{tag}");
    }
  }

  fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes()[..], kind, body].concat()
  }
  fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_be_bytes()).collect()
  }

  /// moov-first M4A: 3 samples in 2 chunks, a gap before the audio, tags to strip.
  fn m4a(entry: &[u8; 4]) -> Vec<u8> {
    let build = |base: u32| {
      let stsd = [words(&[0, 1]), atom(entry, &[0; 28])].concat();
      let stbl = [
        atom(b"stsd", &stsd),
        atom(b"stts", &words(&[0, 1, 3, 44100 * 6])),
        atom(b"stsc", &words(&[0, 2, 1, 2, 1, 2, 1, 1])),
        atom(b"stsz", &words(&[0, 0, 3, 10, 20, 30])),
        atom(b"stco", &words(&[0, 2, base + 4, base + 34])),
      ]
      .concat();
      let hdlr = [words(&[0, 0]), b"soun".to_vec()].concat();
      let mdia = [
        atom(b"mdhd", &words(&[0, 0, 0, 44100, 44100 * 18])),
        atom(b"hdlr", &hdlr),
        atom(b"minf", &atom(b"stbl", &stbl)),
      ]
      .concat();
      let name = atom(b"data", &[&words(&[1, 0])[..], b"Song"].concat());
      let trkn = atom(
        b"data",
        &[&words(&[0, 0])[..], &[0, 0, 0, 3, 0, 9]].concat(),
      );
      let ilst = atom(
        b"ilst",
        &[atom(b"\xa9nam", &name), atom(b"trkn", &trkn)].concat(),
      );
      let meta = atom(b"meta", &[&[0; 4][..], &ilst].concat());
      let moov = [atom(b"trak", &atom(b"mdia", &mdia)), atom(b"udta", &meta)].concat();

      [
        atom(b"ftyp", b"M4A \0\0\0\0"),
        atom(b"moov", &moov),
        atom(b"free", &[0; 9]),
      ]
      .concat()
    };

    let base = build(0).len() as u32 + 8;
    let data: Vec<u8> = (0..70).collect();

    [build(base), atom(b"mdat", &data)].concat()
  }

  #[test]
  fn m4a_is_stripped_and_offsets_still_hit_the_audio() {
    let raw = m4a(b"mp4a");
    let song = Song::from_bytes(&raw).unwrap();
    assert_eq!(
      (song.tags.title.as_str(), song.tags.track),
      ("Song", (3, 9))
    );
    assert_eq!((song.duration_ms, song.codec), (18_000, Codec::Aac));

    let audio: Vec<u8> = (4..64).collect();
    assert_eq!(song.clean[song.audio.clone()], audio);
    assert!(!song.clean.windows(4).any(|w| w == b"udta" || w == b"free"));

    // Sample 2 (12 s) is the first at or after 10 s; it starts 34 bytes into mdat.
    let until = raw.len() - 70 + 34;
    assert_eq!(
      song.reporting_hash,
      codec::hex_upper(&codec::sha256(&raw[..until]))
    );

    // Cleaning a clean file changes nothing.
    let again = Song::from_bytes(&song.clean).unwrap();
    assert_eq!(again.clean, song.clean);
    assert_eq!(again.audio_sha256(), song.audio_sha256());
  }

  #[test]
  fn only_the_times_are_blanked() {
    for (version, times) in [(0u32, 2), (1 << 24, 4)] {
      let file = |t: u32| {
        let head = |kind| {
          atom(
            kind,
            &words(&[&[version][..], &vec![t; times], &[7, 7, 7]].concat()),
          )
        };

        let trak = [head(b"tkhd"), atom(b"mdia", &head(b"mdhd"))].concat();
        [
          atom(b"moov", &[head(b"mvhd"), atom(b"trak", &trak)].concat()),
          atom(b"mdat", &words(&[t])),
        ]
        .concat()
      };

      let mut dated = file(9);
      mp4::undate(&mut dated).unwrap();
      let mut want = file(0);
      let end = want.len() - 4;
      want[end..].copy_from_slice(&words(&[9])); // the audio is left alone
      assert_eq!(dated, want);
    }
  }

  #[test]
  fn protected_and_foreign_files_are_refused() {
    for kind in [b"drms", b"enca", b"aavd"] {
      let e = Song::from_bytes(&m4a(kind)).err().unwrap().to_string();
      assert!(e.contains("DRM"), "{e}");
    }

    assert!(Song::from_bytes(b"RIFF....WAVEfmt ").is_err());
    let raw = m4a(b"mp4a");

    for n in 0..raw.len() {
      let _ = Song::from_bytes(&raw[..n]); // truncated input must not panic
    }
  }

  #[test]
  fn mp3_tags_and_info_frame() {
    // 128 kbit/s, 44.1 kHz stereo, no padding: 417-byte frames.
    let frame = |fill: u8| [&[0xff, 0xfb, 0x90, 0x00][..], &[fill; 413]].concat();
    let mut info = frame(0);
    info[36..40].copy_from_slice(b"Info");
    info[44..48].copy_from_slice(b"LAME");
    info[65..68].copy_from_slice(&[0x24, 0x04, 0x64]); // delay 576, padding 1124
    let title = [&b"TIT2"[..], &words(&[5]), &[0, 0, 0], b"Tune"].concat();
    // A back cover, then a front cover with a UTF-16 description.
    let apic = |body: &[u8]| [&b"APIC"[..], &words(&[body.len() as u32]), &[0, 0], body].concat();
    let pics = [
      apic(b"\0image/png\0\x04\0BACK"),
      apic(b"\x01image/jpeg\0\x03\xff\xfea\0\0\0FRONT"),
    ]
    .concat();
    let title = [title, pics].concat();
    let id3 = [&b"ID3\x03\0\0\0\0\0"[..], &[title.len() as u8], &title].concat();

    assert!(title.len() < 128);

    let audio = [info, frame(1), frame(2), frame(3)].concat();
    let raw = [&id3[..], &audio, b"TAG", &[0; 125]].concat();
    let song = Song::from_bytes(&raw).unwrap();

    assert_eq!(song.clean, audio);
    assert_eq!(
      (song.tags.title.as_str(), &song.tags.picture[..]),
      ("Tune", &b"FRONT"[..])
    );
    assert_eq!(song.duration_ms, 3 * 1152 * 1000 / 44100);
    assert_eq!(
      song.gapless,
      Some(Gapless {
        delay: 576,
        drain: 1124,
        samples: 3 * 1152 - 1700
      })
    );
    assert_eq!(song.audio_sha256(), song.file_sha256());

    for n in 0..raw.len() {
      let _ = Song::from_bytes(&raw[..n]);
    }
  }
}
