//! Likely duplicates in a saved snapshot. A report and nothing more: it never deletes, and it does
//! not contact Apple.

use crate::net::client::listed;
use crate::ops::{edits, playlists};
use crate::wire::daap::{self, Node};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

/// Copies of one recording can differ this much in length, in ms: padding and other encoders.
const LEEWAY: u64 = 2000;

fn fold(s: &str) -> String {
  let plain: String = s
    .to_lowercase()
    .chars()
    .map(|c| {
      if c.is_alphanumeric() {
        c
      } else if c == '\'' || c == '’' {
        '\0'
      } else {
        ' '
      }
    })
    .filter(|c| *c != '\0')
    .collect();
  let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");

  // A title of signs only, such as "!!!".
  if words.is_empty() {
    s.trim().to_lowercase()
  } else {
    words
  }
}

fn is_guest(part: &str) -> bool {
  ["feat", "ft", "featuring", "with", "prod"].contains(&part.split(' ').next().unwrap_or_default())
}

/// A title without guests and qualifiers, and the qualifiers: what is in brackets or after " - ".
fn parts(title: &str) -> (String, BTreeSet<String>) {
  let (mut core, mut inside, mut depth, mut found) = (String::new(), String::new(), 0, Vec::new());

  for c in title.chars() {
    match c {
      '(' | '[' => depth += 1,
      ')' | ']' if depth > 0 => {
        depth -= 1;

        if depth == 0 {
          found.push(std::mem::take(&mut inside));
        }
      }
      _ if depth > 0 => inside.push(c),
      _ => core.push(c),
    }
  }

  found.push(inside);

  if let Some((a, b)) = core.clone().split_once(" - ") {
    found.push(b.into());
    core = a.into();
  }

  if core.trim().is_empty() {
    return (fold(title), BTreeSet::new());
  }

  let extra = found
    .iter()
    .filter(|x| !x.trim().is_empty())
    .map(|x| fold(x))
    .filter(|x| !is_guest(x))
    .collect();
  (first_named(&fold(&core)), extra)
}

/// "a feat b" -> "a"
fn first_named(folded: &str) -> String {
  let words: Vec<&str> = folded.split(' ').collect();
  let end = words
    .iter()
    .skip(1)
    .position(|w| ["feat", "ft", "featuring"].contains(w))
    .map_or(words.len(), |i| i + 1);
  words[..end].join(" ")
}

pub struct Song {
  pub id: u32,
  pub title: String,
  pub artist: String,
  pub album: String,
  pub ms: u64,
  pub kbps: u64,
  pub status: u64,
  pub rating: u64,
  pub track: (u64, u64),
  pub catalog: u64,
  core: String,
  extra: BTreeSet<String>,
}

impl Song {
  fn read(row: &[Node]) -> Song {
    let (t, n) = (
      |c| daap::find_str(row, c).unwrap_or_default(),
      |c| daap::find_u64(row, c),
    );
    let (core, extra) = parts(&t("minm"));
    Song {
      id: n("miid") as u32,
      artist: t("asar"),
      album: t("asal"),
      ms: n("astm"),
      kbps: n("asbr"),
      status: n("aeCM"),
      rating: n("ascr"),
      track: (n("asdn"), n("astn")),
      catalog: n("ajsa"),
      title: t("minm"),
      core,
      extra,
    }
  }

  /// Matched, uploaded, purchased or from Apple Music; other statuses have no audio to play.
  pub fn has_audio(&self) -> bool {
    [1, 2, 3, 8].contains(&self.status)
  }

  pub fn kind(&self) -> &'static str {
    match self.status {
      1 => "purchased",
      2 => "matched",
      3 => "uploaded",
      8 => "Apple Music",
      _ => "NO AUDIO",
    }
  }
}

/// How sure it is that a group is one recording twice.
#[derive(Debug, PartialEq, PartialOrd, Eq, Ord, Clone, Copy)]
pub enum Level {
  VeryLikely,
  Likely,
  Possible,
}

struct Group {
  level: Level,
  /// Places in the list of songs, the strongest copy first.
  songs: Vec<usize>,
  why: Vec<String>,
  beware: Vec<String>,
}

/// Sorting instead of comparing every pair, so that a big library takes no longer than its size.
fn groups(all: &[Song]) -> Vec<Group> {
  let mut parent: Vec<usize> = (0..all.len()).collect();
  fn top(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
      parent[i] = parent[parent[i]];
      i = parent[i];
    }

    i
  }

  let mut names: BTreeMap<(&str, String), Vec<usize>> = BTreeMap::new();
  let mut catalog: BTreeMap<u64, Vec<usize>> = BTreeMap::new();

  for (i, s) in all.iter().enumerate() {
    if !s.core.is_empty() {
      names
        .entry((&s.core, first_named(&fold(&s.artist))))
        .or_default()
        .push(i);
    }

    if s.catalog != 0 {
      catalog.entry(s.catalog).or_default().push(i);
    }
  }

  let mut links = Vec::new();

  for bucket in names.values_mut() {
    bucket.sort_by_key(|i| all[*i].ms);
    links.extend(
      bucket
        .windows(2)
        .filter(|w| all[w[1]].ms - all[w[0]].ms <= LEEWAY)
        .map(|w| (w[0], w[1])),
    );
  }

  links.extend(
    catalog
      .values()
      .flat_map(|b| b.windows(2).map(|w| (w[0], w[1]))),
  );

  for (a, b) in links {
    let (a, b) = (top(&mut parent, a), top(&mut parent, b));
    parent[a] = b;
  }

  let mut sets: BTreeMap<usize, Vec<usize>> = BTreeMap::new();

  for i in 0..all.len() {
    sets.entry(top(&mut parent, i)).or_default().push(i);
  }

  let mut out: Vec<Group> = sets
    .into_values()
    .filter(|g| g.len() > 1)
    .map(|g| judge(all, g))
    .collect();
  out.sort_by_key(|g| (g.level, all[g.songs[0]].core.clone(), g.songs[0]));
  out
}

fn judge(all: &[Song], mut songs: Vec<usize>) -> Group {
  let of = |i: &usize| &all[*i];
  let first = of(&songs[0]);
  let every = |f: &dyn Fn(&Song) -> bool| songs.iter().map(of).all(f);
  let (low, high) = songs
    .iter()
    .map(|i| of(i).ms)
    .fold((u64::MAX, 0), |(l, h), ms| (l.min(ms), h.max(ms)));
  let spread = (high - low) as f64 / 1000.0;
  let (mut why, mut beware) = (Vec::new(), Vec::new());

  let catalog = first.catalog != 0 && every(&|s| s.catalog == first.catalog);
  let names = every(&|s| s.core == first.core)
    && every(&|s| first_named(&fold(&s.artist)) == first_named(&fold(&first.artist)));
  let extra = every(&|s| s.extra == first.extra);
  let album = every(&|s| fold(&s.album) == fold(&first.album));
  let rating = every(&|s| s.rating == first.rating);
  let place = every(&|s| s.track == first.track);

  if catalog {
    why.push("Apple gives them the same catalog number".into());
  }

  if names {
    why.push(
      if extra {
        "same title and artist"
      } else {
        "same title and artist apart from what is in brackets"
      }
      .into(),
    );
  }

  if album && !first.album.is_empty() {
    why.push(
      if place && first.track.1 != 0 {
        "same album and track number"
      } else {
        "same album"
      }
      .into(),
    );
  }

  why.push(if spread < 0.05 {
    "same length".into()
  } else {
    format!("lengths within {spread:.1} s")
  });

  if !extra {
    beware.push("the brackets differ: probably another version (live, remix, remaster …)".into());
  }

  if !rating {
    beware.push("the explicit marks differ: may be the clean and the explicit version".into());
  }

  if !album {
    beware.push("different albums: deleting one leaves a gap in its album".into());
  } else if !place {
    beware.push("different track numbers on one album: may be two different tracks".into());
  }

  if !names {
    beware.push(
      "the names differ although Apple gave them one number: one may be wrongly matched".into(),
    );
  }

  if spread > 1.0 {
    beware.push("the lengths are not quite the same: may be another recording".into());
  }

  if first.artist.is_empty() {
    beware.push("no artist to compare".into());
  }

  let level = match () {
    _ if !extra
      || !rating
      || !names
      || spread > LEEWAY as f64 / 1000.0
      || first.artist.is_empty() =>
    {
      Level::Possible
    }
    _ if catalog || (album && place && spread <= 1.0) => Level::VeryLikely,
    _ => Level::Likely,
  };

  songs.sort_by_key(|i| (!of(i).has_audio(), std::cmp::Reverse(of(i).kbps), of(i).id));
  Group {
    level,
    songs,
    why,
    beware,
  }
}

/// Songs that may be copies of each other.
pub struct Duplicates {
  pub level: Level,
  /// The copy with audio and the highest bit rate first; that is no advice to delete the others.
  pub songs: Vec<Found>,
  /// What speaks for it.
  pub why: Vec<String>,
  /// What speaks against deleting any.
  pub beware: Vec<String>,
}

/// One of them, and the playlists it is in.
pub struct Found {
  pub song: Song,
  pub playlists: Vec<String>,
}

/// Look through a saved snapshot. Offline and read-only. It compares names, lengths and Apple's
/// numbers, not the sound, so it can be wrong both ways.
pub fn report(dir: &Path) -> Result<Vec<Duplicates>> {
  let items = edits::load(dir, "items.dmap")?;
  let all: Vec<Song> = listed(&items).into_iter().map(Song::read).collect();
  let places: HashMap<u32, Vec<String>> = playlists::holding(&edits::load(dir, "playlists.dmap")?)?;

  let found = groups(&all);
  let mut all: Vec<Option<Song>> = all.into_iter().map(Some).collect();

  Ok(
    found
      .into_iter()
      .map(|g| Duplicates {
        level: g.level,
        songs: g
          .songs
          .iter()
          .filter_map(|i| all[*i].take())
          .map(|song| Found {
            playlists: places.get(&song.id).cloned().unwrap_or_default(),
            song,
          })
          .collect(),
        why: g.why,
        beware: g.beware,
      })
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  fn song(id: u32, title: &str, artist: &str, album: &str, ms: u64) -> Song {
    let (core, extra) = parts(title);
    Song {
      id,
      title: title.into(),
      artist: artist.into(),
      album: album.into(),
      ms,
      kbps: 256,
      status: 3,
      rating: 0,
      track: (1, 1),
      catalog: 0,
      core,
      extra,
    }
  }

  fn found(all: &[Song]) -> Vec<(Level, Vec<u32>)> {
    groups(all)
      .iter()
      .map(|g| (g.level, g.songs.iter().map(|i| all[*i].id).collect()))
      .collect()
  }

  #[test]
  fn twins_are_found_and_lookalikes_are_not() {
    let a = || song(1, "Don't Stop (feat. B)", "A", "X", 200_000);
    assert_eq!(
      found(&[a(), song(2, "don’t stop", "A feat. B", "x", 200_900)]),
      [(Level::VeryLikely, vec![1, 2])]
    );
    assert_eq!(
      found(&[a(), song(2, "Don't Stop", "A", "Best of", 201_500)]),
      [(Level::Likely, vec![1, 2])]
    );
    assert_eq!(
      found(&[a(), song(2, "Don't Stop (Live)", "A", "X", 200_000)]),
      [(Level::Possible, vec![1, 2])]
    );
    assert_eq!(
      found(&[
        a(),
        song(2, "Don't Stop - 2011 Remaster", "A", "X", 200_000)
      ]),
      [(Level::Possible, vec![1, 2])]
    );

    for other in [
      song(2, "Don't Stop", "C", "X", 200_000),
      song(2, "Don't Stop", "A", "X", 203_000),
      song(2, "Don't Stop 2", "A", "X", 200_000),
      song(2, "", "A", "X", 200_000),
    ] {
      assert_eq!(found(&[a(), other]), []);
    }

    assert_eq!(
      found(&[
        song(1, "Full 1", "A", "X", 1000),
        song(2, "Full 10", "A", "X", 1000)
      ]),
      []
    );
    assert_eq!(
      found(&[
        song(1, "!!!", "A", "X", 1000),
        song(2, "???", "A", "X", 1000)
      ]),
      []
    );
  }

  #[test]
  fn versions_and_wrong_matches_are_only_possible() {
    let pair = |f: &dyn Fn(&mut Song)| {
      let mut b = song(2, "S", "A", "X", 1000);
      f(&mut b);
      found(&[song(1, "S", "A", "X", 1000), b])
    };

    assert_eq!(pair(&|b| b.rating = 1), [(Level::Possible, vec![1, 2])]);
    assert_eq!(pair(&|b| b.track = (1, 2)), [(Level::Likely, vec![1, 2])]);
    assert_eq!(
      pair(&|b| b.kbps = 320),
      [(Level::VeryLikely, vec![2, 1])],
      "the better copy first"
    );
    assert_eq!(
      pair(&|b| (b.kbps, b.status) = (320, 6)),
      [(Level::VeryLikely, vec![1, 2])],
      "no audio goes last"
    );

    let matched = |id, title| Song {
      catalog: 9,
      ..song(id, title, "A", "X", u64::from(id) * 60_000)
    };

    assert_eq!(
      found(&[matched(1, "S"), matched(2, "Mix")]),
      [(Level::Possible, vec![1, 2])]
    );
  }

  /// Steps of 1.5 s each link up, but the whole is no longer one recording.
  #[test]
  fn a_long_chain_is_only_possible() {
    let all: Vec<Song> = (0..5)
      .map(|i| song(i + 1, "S", "A", "X", 1000 + 1500 * u64::from(i)))
      .collect();
    assert_eq!(found(&all), [(Level::Possible, vec![1, 2, 3, 4, 5])]);
  }
}
