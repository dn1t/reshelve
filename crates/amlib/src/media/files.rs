//! Which files an upload takes: songs named one by one, or every song in a folder, and the
//! cover that goes with each.

use crate::media::audio::{Codec, Song};
use crate::net::courier::Image;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Audio this tool cannot upload. Finding some stops the run, so that no album goes up with holes.
const OTHER_AUDIO: [&str; 14] = [
  "flac", "wav", "wave", "aif", "aiff", "ogg", "oga", "opus", "wma", "ape", "wv", "aac", "m4b",
  "m4p",
];
/// Names of cover images, best first.
const COVER_NAMES: [&str; 4] = ["cover", "folder", "front", "album"];

#[derive(Default)]
pub struct Found {
  pub songs: Vec<(PathBuf, Song)>,
  /// Files left out because another has the same audio: (left out, kept).
  pub skipped: Vec<(PathBuf, PathBuf)>,
  /// The cover image of each folder that has one, and how good its name is.
  images: BTreeMap<PathBuf, (usize, PathBuf)>,
}

impl Found {
  /// Read every file named, and every song in every folder named. Any file that cannot be
  /// uploaded stops it, with all of them listed.
  pub fn load(paths: &[PathBuf]) -> Result<Self> {
    let (mut found, mut files, mut bad) = (Self::default(), Vec::new(), Vec::new());

    for p in paths {
      if p.is_dir() {
        found.walk(p, &mut files, &mut bad)?;
      } else {
        files.push(p.clone());
      }
    }

    let mut seen: HashMap<String, PathBuf> = HashMap::new();

    for path in files {
      match Song::load(&path) {
        Ok(song) => {
          if let Some(first) = seen.get(&song.audio_sha256()) {
            found.skipped.push((path, first.clone()));
            continue;
          }

          seen.insert(song.audio_sha256(), path.clone());
          found.songs.push((path, song));
        }
        Err(e) => bad.push(format!("{e:#}")),
      }
    }

    if !bad.is_empty() {
      bail!(
        "{} file(s) cannot be uploaded, so nothing was sent:\n  {}",
        bad.len(),
        bad.join("\n  ")
      );
    }

    if found.songs.is_empty() {
      bail!("no MP3 or M4A files there");
    }

    // Album order; files without numbers stay in name order.
    found.songs.sort_by(|(_, a), (_, b)| {
      let key = |s: &Song| (s.tags.album.clone(), s.tags.disc.0, s.tags.track.0);
      key(a).cmp(&key(b))
    });

    Ok(found)
  }

  /// Replace every lossless song by an AAC version of it, a few at a time.
  pub fn convert_lossless(&mut self, kbps: u32) -> Result<()> {
    let mut todo: Vec<_> = self
      .songs
      .iter_mut()
      .filter(|(_, s)| s.codec == Codec::Alac)
      .collect();
    for some in todo.chunks_mut(4) {
      std::thread::scope(|scope| {
        let jobs: Vec<_> = some
          .iter_mut()
          .map(|(path, song)| scope.spawn(move || song.to_aac(path, kbps).map(|aac| *song = aac)))
          .collect();
        jobs
          .into_iter()
          .try_for_each(|j| j.join().expect("a conversion thread panicked"))
      })?;
    }

    Ok(())
  }

  fn walk(&mut self, dir: &Path, files: &mut Vec<PathBuf>, bad: &mut Vec<String>) -> Result<()> {
    let mut entries = std::fs::read_dir(dir)
      .and_then(|d| d.collect::<std::io::Result<Vec<_>>>())
      .with_context(|| format!("reading {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for e in entries {
      let path = e.path();

      if e.file_name().to_string_lossy().starts_with('.') {
        continue; // also macOS's ._ companions, which are not songs
      }

      if e.file_type()?.is_dir() {
        self.walk(&path, files, bad)?;
        continue;
      }

      let lower =
        |s: Option<&std::ffi::OsStr>| s.unwrap_or_default().to_string_lossy().to_lowercase();

      match lower(path.extension()).as_str() {
        "mp3" | "m4a" => files.push(path),
        "jpg" | "jpeg" | "png" => {
          let name = lower(path.file_stem());
          if let Some(rank) = COVER_NAMES.iter().position(|n| *n == name) {
            let best = self
              .images
              .entry(dir.to_path_buf())
              .or_insert((rank, path.clone()));
            if rank < best.0 {
              *best = (rank, path);
            }
          }
        }
        x if OTHER_AUDIO.contains(&x) => {
          bad.push(format!(
            "{}: only MP3 and M4A files are supported",
            path.display()
          ));
        }
        _ => {}
      }
    }

    Ok(())
  }

  /// Group the songs by the cover they get: `given` for all, else the picture inside the file,
  /// else the image in its folder or a folder above it (within the one named).
  pub fn covers(&self, given: Option<&Path>) -> Result<Vec<Cover>> {
    let mut out: Vec<Cover> = Vec::new();

    for (i, (path, song)) in self.songs.iter().enumerate() {
      let inside = || match &song.tags.picture[..] {
        [] => None,
        p => Image::from_bytes(p.to_vec())
          .map_err(|e| log::warn!("ignoring the picture in {}: {e:#}", path.display()))
          .ok(),
      };

      let (image, from) = if let Some(p) = given {
        (Image::load(p)?, p.display().to_string())
      } else if let Some(image) = inside() {
        (image, "inside the file".to_string())
      } else if let Some((_, p)) = path.ancestors().skip(1).find_map(|d| self.images.get(d)) {
        (Image::load(p)?, p.display().to_string())
      } else {
        continue;
      };

      match out.iter_mut().find(|c| c.image.bytes == image.bytes) {
        Some(c) => c.songs.push(i),
        None => out.push(Cover {
          image,
          from,
          songs: vec![i],
        }),
      }
    }

    Ok(out)
  }
}

pub struct Cover {
  pub image: Image,
  pub from: String,
  /// Positions in the list of songs.
  pub songs: Vec<usize>,
}
