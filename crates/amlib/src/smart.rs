//! The rules of smart playlists. Apple only stores them (`aePD`, a property list); every device
//! works out the songs itself.
//!
//! ```text
//! contentFilter  "SLst" 0 1 0 1 · rules u32 · any 0/1 u32 · 120 zeros · rules            (big-endian)
//! a rule         field u32 · operation u32 · 44 zeros · length u32 · UTF-16 text, or 68 bytes:
//!                { value u64, days i64, unit u64 } twice, 20 zeros
//! smartInfo      live 1 · rules on · limit on · unit (3 songs) · choice u32 · limit u32 · checked only · turned round · … · 7
//! ```
//!
//! The layout is from recordings of Apple's Windows app. The numbers of fields, operations and
//! choices were tried one by one in Music on the Mac [live 2026-12-28].

use crate::edit::{Field, Love, Value};
use crate::error::fault;
use crate::library::Song;
use anyhow::{Result, ensure};
use std::fmt;
use std::time::{Duration, SystemTime};

/// Which songs a smart playlist holds.
///
/// Every device works that out by itself, and goes on doing so as the library changes.
/// [`Library::matching`](crate::Library::matching) does the same here, to show the songs before
/// there is a playlist.
///
/// ```
/// use amlib::{NumberField, NumberMatch, Pick, Rule, SmartRules, TextField, TextMatch};
///
/// let rules = SmartRules::all([
///   Rule::Number(NumberField::Year, NumberMatch::Between(1990, 1999)),
///   Rule::Text(TextField::Artist, TextMatch::IsNot("Nas".into())),
/// ])
/// .limit(25, Pick::MostPlayed);
///
/// assert_eq!(
///   rules.to_string(),
///   r#"year is between 1990 and 1999 and artist is not "Nas", up to 25 songs, the most played"#
/// );
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SmartRules {
  pub rules: Vec<Rule>,
  /// Whether one rule that fits is enough. Otherwise all have to.
  pub any: bool,
  /// How many songs there can be at most, and which ones.
  pub limit: Option<(u32, Pick)>,
}

/// One rule of a smart playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Rule {
  Text(TextField, TextMatch),
  Number(NumberField, NumberMatch),
  Date(DateField, DateMatch),
  /// Whether it is on an album by various artists.
  Compilation(bool),
  /// Whether the song itself is loved.
  Loved(bool),
  /// Whether the song itself is disliked.
  Disliked(bool),
}

macro_rules! rule_fields {
  ($($(#[$doc:meta])* $name:ident { $($(#[$note:meta])* $variant:ident = $code:literal, $words:literal;)* })*) => {
    $(
      $(#[$doc])*
      #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
      #[non_exhaustive]
      pub enum $name {
        $($(#[$note])* $variant,)*
      }

      impl $name {
        /// Every one there is.
        pub const ALL: &'static [$name] = &[$($name::$variant,)*];

        fn code(self) -> u32 {
          match self {
            $($name::$variant => $code,)*
          }
        }

        fn from_code(code: u32) -> Option<Self> {
          Self::ALL.iter().find(|f| f.code() == code).copied()
        }
      }

      impl fmt::Display for $name {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
          f.write_str(match self {
            $($name::$variant => $words,)*
          })
        }
      }
    )*
  };
}

rule_fields! {
  /// A text that a [`Rule`] can look at.
  TextField {
    Title = 0x02, "title";
    Album = 0x03, "album";
    Artist = 0x04, "artist";
    Genre = 0x08, "genre";
    Comment = 0x0e, "comment";
    Composer = 0x12, "composer";
    Grouping = 0x27, "grouping";
    AlbumArtist = 0x47, "album artist";
  }

  /// A number that a [`Rule`] can look at.
  NumberField {
    /// In kbit/s.
    BitRate = 0x05, "bit rate";
    Year = 0x07, "year";
    TrackNumber = 0x0b, "track number";
    /// Its length in whole seconds: a song of 300.2 seconds is not above 300.
    Seconds = 0x0d, "length in seconds";
    Plays = 0x16, "plays";
    DiscNumber = 0x18, "disc number";
    /// Whole stars, from 0 to 5.
    Stars = 0x19, "stars";
    Bpm = 0x23, "beats per minute";
    Skips = 0x44, "skips";
  }

  /// A date that a [`Rule`] can look at.
  DateField {
    Added = 0x10, "added";
    Played = 0x17, "played";
    Skipped = 0x45, "skipped";
  }
}

/// What a text has to be like. Upper and lower case are the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextMatch {
  Is(String),
  IsNot(String),
  Contains(String),
  ContainsNot(String),
  StartsWith(String),
  StartsNotWith(String),
  EndsWith(String),
  EndsNotWith(String),
}

/// What a number has to be like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberMatch {
  Is(u32),
  IsNot(u32),
  Above(u32),
  Below(u32),
  /// From one number to another, both included.
  Between(u32, u32),
}

/// How long ago something has to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateMatch {
  InLastDays(u32),
  /// Longer ago, or never.
  NotInLastDays(u32),
}

/// Which songs a smart playlist takes if more fit than it can hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Pick {
  Random,
  Title,
  Album,
  Artist,
  Genre,
  MostRecentlyAdded,
  LeastRecentlyAdded,
  MostPlayed,
  LeastPlayed,
  MostRecentlyPlayed,
  LeastRecentlyPlayed,
  HighestRated,
  LowestRated,
}

const IS: u32 = 0x01;
const CONTAINS: u32 = 0x02;
const STARTS: u32 = 0x04;
const ENDS: u32 = 0x08;
const ABOVE: u32 = 0x10;
const BELOW: u32 = 0x40;
const BETWEEN: u32 = 0x100;
const IN_LAST: u32 = 0x200;
const TEXT: u32 = 0x0100_0000;
const NOT: u32 = 0x0200_0000;

const COMPILATION: u32 = 0x1f;
const LOVE: u32 = 0x9a;

const DAY: u32 = 86_400;
/// Stands for "now" in a date.
const NOW: u64 = 0x2dae_2dae_2dae_2dae;

/// Where the rules begin.
const HEAD: usize = 136;

/// The number of a choice, whether it is turned round, and what it is called.
const PICKS: [(Pick, u32, bool, &str); 13] = [
  (Pick::Random, 0x02, false, "at random"),
  (Pick::Title, 0x05, false, "by title"),
  (Pick::Album, 0x06, false, "by album"),
  (Pick::Artist, 0x07, false, "by artist"),
  (Pick::Genre, 0x09, false, "by genre"),
  (
    Pick::MostRecentlyAdded,
    0x15,
    false,
    "the most recently added",
  ),
  (
    Pick::LeastRecentlyAdded,
    0x15,
    true,
    "the least recently added",
  ),
  (Pick::MostPlayed, 0x19, false, "the most played"),
  (Pick::LeastPlayed, 0x19, true, "the least played"),
  (
    Pick::MostRecentlyPlayed,
    0x1a,
    false,
    "the most recently played",
  ),
  (
    Pick::LeastRecentlyPlayed,
    0x1a,
    true,
    "the least recently played",
  ),
  (Pick::HighestRated, 0x1c, false, "the highest rated"),
  (Pick::LowestRated, 0x1c, true, "the lowest rated"),
];

impl TextMatch {
  /// The operation, and the text.
  fn parts(&self) -> (u32, &str) {
    match self {
      Self::Is(t) => (IS, t),
      Self::IsNot(t) => (IS | NOT, t),
      Self::Contains(t) => (CONTAINS, t),
      Self::ContainsNot(t) => (CONTAINS | NOT, t),
      Self::StartsWith(t) => (STARTS, t),
      Self::StartsNotWith(t) => (STARTS | NOT, t),
      Self::EndsWith(t) => (ENDS, t),
      Self::EndsNotWith(t) => (ENDS | NOT, t),
    }
  }

  fn from_parts(operation: u32, text: String) -> Option<Self> {
    let make = match (operation & !NOT, operation & NOT != 0) {
      (IS, false) => Self::Is,
      (IS, true) => Self::IsNot,
      (CONTAINS, false) => Self::Contains,
      (CONTAINS, true) => Self::ContainsNot,
      (STARTS, false) => Self::StartsWith,
      (STARTS, true) => Self::StartsNotWith,
      (ENDS, false) => Self::EndsWith,
      (ENDS, true) => Self::EndsNotWith,
      _ => return None,
    };

    Some(make(text))
  }

  fn fits(&self, text: &str) -> bool {
    let (operation, want) = self.parts();
    let (have, want) = (text.to_lowercase(), want.to_lowercase());

    let fits = match operation & !NOT {
      IS => have == want,
      CONTAINS => have.contains(&want),
      STARTS => have.starts_with(&want),
      _ => have.ends_with(&want),
    };

    fits == (operation & NOT == 0)
  }
}

impl fmt::Display for TextMatch {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let (operation, text) = self.parts();
    let words = match (operation & !NOT, operation & NOT != 0) {
      (IS, false) => "is",
      (IS, true) => "is not",
      (CONTAINS, false) => "contains",
      (CONTAINS, true) => "does not contain",
      (STARTS, false) => "starts with",
      (STARTS, true) => "does not start with",
      (_, false) => "ends with",
      (_, true) => "does not end with",
    };

    write!(f, "{words} {text:?}")
  }
}

impl NumberMatch {
  /// The operation, and the numbers from and to.
  fn parts(self) -> (u32, u32, u32) {
    match self {
      Self::Is(n) => (IS, n, n),
      Self::IsNot(n) => (IS | NOT, n, n),
      Self::Above(n) => (ABOVE, n, n),
      Self::Below(n) => (BELOW, n, n),
      Self::Between(a, b) => (BETWEEN, a, b),
    }
  }

  fn from_parts(operation: u32, a: u32, b: u32) -> Option<Self> {
    Some(match operation {
      BETWEEN => Self::Between(a, b),
      _ if a != b => return None,
      IS => Self::Is(a),
      op if op == IS | NOT => Self::IsNot(a),
      ABOVE => Self::Above(a),
      BELOW => Self::Below(a),
      _ => return None,
    })
  }

  /// `scale` is what one of the rule's numbers is in units of `have`.
  fn fits(self, have: u32, scale: u32) -> bool {
    let have = u64::from(have);
    let want = |n: u32| u64::from(n) * u64::from(scale);

    match self {
      Self::Is(n) => have == want(n),
      Self::IsNot(n) => have != want(n),
      Self::Above(n) => have > want(n),
      Self::Below(n) => have < want(n),
      Self::Between(a, b) => (want(a)..=want(b)).contains(&have),
    }
  }
}

impl fmt::Display for NumberMatch {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Is(n) => write!(f, "is {n}"),
      Self::IsNot(n) => write!(f, "is not {n}"),
      Self::Above(n) => write!(f, "is above {n}"),
      Self::Below(n) => write!(f, "is below {n}"),
      Self::Between(a, b) => write!(f, "is between {a} and {b}"),
    }
  }
}

impl DateMatch {
  /// Something that never was is not in the last days.
  fn fits(self, at: Option<SystemTime>, now: SystemTime) -> bool {
    let (Self::InLastDays(days) | Self::NotInLastDays(days)) = self;
    let since = now
      .checked_sub(Duration::from_secs(u64::from(days) * u64::from(DAY)))
      .unwrap_or(SystemTime::UNIX_EPOCH);

    at.is_some_and(|at| at >= since) == matches!(self, Self::InLastDays(_))
  }
}

impl fmt::Display for DateMatch {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::InLastDays(n) => write!(f, "in the last {n} days"),
      Self::NotInLastDays(n) => write!(f, "not in the last {n} days"),
    }
  }
}

impl NumberField {
  /// What Apple stores for a 1.
  fn unit(self) -> u32 {
    match self {
      Self::Seconds => 1000,
      Self::Stars => 20,
      _ => 1,
    }
  }
}

/// The data of a rule: two values with a distance in days each.
fn values(a: [u64; 3], b: [u64; 3]) -> Vec<u8> {
  let mut out: Vec<u8> = a
    .into_iter()
    .chain(b)
    .flat_map(|n| n.to_be_bytes())
    .collect();
  out.resize(68, 0);

  out
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
  Some(u32::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
  Some(u64::from_be_bytes(*bytes.get(at..)?.first_chunk()?))
}

impl Rule {
  fn check(&self) -> Result<()> {
    match self {
      Rule::Text(field, m) => {
        let length = m.parts().1.encode_utf16().count();
        ensure!(
          (1..=255).contains(&length),
          fault!(
            Invalid,
            "the rule on the {field} needs 1 to 255 characters, not {length}"
          )
        );
      }
      Rule::Number(field, m) => {
        let (_, a, b) = m.parts();
        ensure!(a <= b, fault!(Invalid, "no {field} is between {a} and {b}"));
        ensure!(
          *field != NumberField::Stars || b <= 5,
          fault!(Invalid, "stars go from 0 to 5, not {b}")
        );
      }
      Rule::Date(_, DateMatch::InLastDays(0) | DateMatch::NotInLastDays(0)) => {
        return Err(fault!(Invalid, "a rule on a date needs at least one day"));
      }
      _ => {}
    }

    Ok(())
  }

  fn encode(&self) -> Vec<u8> {
    let not = |on: bool| if on { IS } else { IS | NOT };
    let flag = |n: u64| values([n, 0, 1], [n, 0, 1]);

    let (field, operation, data) = match self {
      Rule::Text(field, m) => {
        let (operation, text) = m.parts();
        let text = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        (field.code(), operation | TEXT, text)
      }
      Rule::Number(field, m) => {
        let (operation, a, b) = m.parts();
        let stored = |n: u32| u64::from(n) * u64::from(field.unit());
        let data = values([stored(a), 0, 1], [stored(b), 0, 1]);
        (field.code(), operation, data)
      }
      Rule::Date(field, m) => {
        let (operation, days) = match m {
          DateMatch::InLastDays(n) => (IN_LAST, *n),
          DateMatch::NotInLastDays(n) => (IN_LAST | NOT, *n),
        };
        let back = (-i64::from(days)) as u64;
        let data = values([NOW, back, DAY.into()], [NOW, 0, 1]);
        (field.code(), operation, data)
      }
      Rule::Compilation(on) => (COMPILATION, not(*on), flag(1)),
      Rule::Loved(on) => (LOVE, not(*on), flag(Love::Loved.code().into())),
      Rule::Disliked(on) => (LOVE, not(*on), flag(Love::Disliked.code().into())),
    };

    [
      &field.to_be_bytes()[..],
      &operation.to_be_bytes(),
      &[0; 44],
      &(data.len() as u32).to_be_bytes(),
      &data,
    ]
    .concat()
  }

  /// `None` for a rule that is not known here.
  fn decode(field: u32, operation: u32, data: &[u8]) -> Option<Self> {
    if let Some(field) = TextField::from_code(field) {
      let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes(*c))
        .collect();
      let text = String::from_utf16(&units).ok()?;

      return Some(Rule::Text(
        field,
        TextMatch::from_parts(operation & !TEXT, text)?,
      ));
    }

    if let Some(field) = DateField::from_code(field) {
      let days = (u64_at(data, 8)? as i64).checked_neg()?.try_into().ok()?;

      return Some(Rule::Date(
        field,
        match operation & NOT != 0 {
          false => DateMatch::InLastDays(days),
          true => DateMatch::NotInLastDays(days),
        },
      ));
    }

    let (a, b) = (u64_at(data, 0)?, u64_at(data, 24)?);

    if let Some(field) = NumberField::from_code(field) {
      let read = |n: u64| u32::try_from(n / u64::from(field.unit())).ok();

      return Some(Rule::Number(
        field,
        NumberMatch::from_parts(operation, read(a)?, read(b)?)?,
      ));
    }

    let on = operation & NOT == 0;

    match (field, a) {
      (COMPILATION, 1) => Some(Rule::Compilation(on)),
      (LOVE, 2) => Some(Rule::Loved(on)),
      (LOVE, 3) => Some(Rule::Disliked(on)),
      _ => None,
    }
  }

  fn fits(&self, song: &Song, now: SystemTime) -> bool {
    let number = |field| match song.get(field) {
      Value::Number(n) => n,
      _ => 0,
    };
    let time = |field| match song.get(field) {
      Value::Time(t) => Some(t),
      _ => None,
    };

    match self {
      Rule::Text(field, m) => {
        let other = |field| song.get(field).to_string();

        match field {
          TextField::Title => m.fits(&song.title),
          TextField::Album => m.fits(&song.album),
          TextField::Artist => m.fits(&song.artist),
          TextField::Genre => m.fits(&song.genre),
          TextField::Comment => m.fits(&other(Field::Comment)),
          TextField::Composer => m.fits(&song.composer),
          TextField::Grouping => m.fits(&other(Field::Grouping)),
          TextField::AlbumArtist => m.fits(&song.album_artist),
        }
      }
      // Half stars count here, and seconds are whole ones.
      Rule::Number(NumberField::Stars, m) => {
        m.fits(song.stars.points().into(), NumberField::Stars.unit())
      }
      Rule::Number(field, m) => {
        let have = match field {
          NumberField::BitRate => song.bit_rate,
          NumberField::Year => song.year,
          NumberField::TrackNumber => song.track.0,
          NumberField::Seconds => song.duration.as_secs() as u32,
          NumberField::Plays => song.plays,
          NumberField::DiscNumber => song.disc.0,
          NumberField::Bpm => number(Field::Bpm),
          NumberField::Skips => number(Field::Skips),
          NumberField::Stars => unreachable!("done above"),
        };
        m.fits(have, 1)
      }
      Rule::Date(field, m) => {
        let at = match field {
          DateField::Added => song.added,
          DateField::Played => time(Field::LastPlayed),
          DateField::Skipped => time(Field::LastSkipped),
        };
        m.fits(at, now)
      }
      Rule::Compilation(on) => (song.get(Field::Compilation) == Value::Flag(true)) == *on,
      Rule::Loved(on) => (song.love == Love::Loved) == *on,
      Rule::Disliked(on) => (song.love == Love::Disliked) == *on,
    }
  }
}

impl fmt::Display for Rule {
  /// As `year is above 1995`.
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let is = |on: &bool| if *on { "is" } else { "is not" };

    match self {
      Rule::Text(field, m) => write!(f, "{field} {m}"),
      Rule::Number(field, m) => write!(f, "{field} {m}"),
      Rule::Date(field, m) => write!(f, "{field} {m}"),
      Rule::Compilation(on) => write!(f, "{} a compilation", is(on)),
      Rule::Loved(on) => write!(f, "{} loved", is(on)),
      Rule::Disliked(on) => write!(f, "{} disliked", is(on)),
    }
  }
}

impl SmartRules {
  /// The songs that all of these rules fit.
  pub fn all(rules: impl IntoIterator<Item = Rule>) -> Self {
    Self {
      rules: rules.into_iter().collect(),
      any: false,
      limit: None,
    }
  }

  /// The songs that at least one of these rules fits.
  pub fn any(rules: impl IntoIterator<Item = Rule>) -> Self {
    Self {
      any: true,
      ..Self::all(rules)
    }
  }

  /// Take at most this many songs. Each device picks them by itself.
  pub fn limit(mut self, songs: u32, pick: Pick) -> Self {
    self.limit = Some((songs, pick));
    self
  }

  /// Whether a song fits, leaving the limit aside.
  pub(crate) fn fits(&self, song: &Song, now: SystemTime) -> bool {
    if self.any {
      self.rules.iter().any(|r| r.fits(song, now))
    } else {
      self.rules.iter().all(|r| r.fits(song, now))
    }
  }

  pub(crate) fn check(&self) -> Result<()> {
    ensure!(
      !self.rules.is_empty(),
      fault!(Invalid, "a smart playlist needs a rule")
    );
    ensure!(
      self.limit.is_none_or(|(songs, _)| songs > 0),
      fault!(Invalid, "a smart playlist of at most 0 songs holds none")
    );

    self.rules.iter().try_for_each(Rule::check)
  }

  /// `contentFilter` and `smartInfo`.
  pub(crate) fn encode(&self) -> Result<(Vec<u8>, Vec<u8>)> {
    self.check()?;

    let mut filter = b"SLst\0\x01\0\x01".to_vec();
    filter.extend((self.rules.len() as u32).to_be_bytes());
    filter.extend(u32::from(self.any).to_be_bytes());
    filter.resize(HEAD, 0);
    filter.extend(self.rules.iter().flat_map(Rule::encode));

    // Without a limit it holds what Apple's app has there: 25 at random.
    let (songs, pick) = self.limit.unwrap_or((25, Pick::Random));
    let (_, choice, turned, _) = PICKS
      .iter()
      .find(|p| p.0 == pick)
      .expect("every pick is listed");

    let mut info = vec![0u8; 112];
    info[..4].copy_from_slice(&[1, 1, self.limit.is_some().into(), 3]);
    info[4..8].copy_from_slice(&choice.to_be_bytes());
    info[8..12].copy_from_slice(&songs.to_be_bytes());
    info[13] = (*turned).into();
    info[19] = 7;

    Ok((filter, info))
  }

  /// The other way round. `None` for anything that `encode` would not write byte for byte the same,
  /// such as rules within rules: it must not look as if it were understood.
  pub(crate) fn decode(filter: &[u8], info: &[u8]) -> Option<Self> {
    let mut rules = Vec::new();
    let mut at = HEAD;

    while at < filter.len() {
      let length = u32_at(filter, at + 52)? as usize;
      let data = filter.get(at + 56..)?.get(..length)?;
      rules.push(Rule::decode(
        u32_at(filter, at)?,
        u32_at(filter, at + 4)?,
        data,
      )?);
      at += 56 + length;
    }

    let limit = match info.get(2)? {
      1 => {
        let (choice, turned) = (u32_at(info, 4)?, *info.get(13)? == 1);
        let pick = PICKS.iter().find(|p| p.1 == choice && p.2 == turned)?.0;
        Some((u32_at(info, 8)?, pick))
      }
      _ => None,
    };

    let found = Self {
      rules,
      any: u32_at(filter, 12)? == 1,
      limit,
    };
    let (same_filter, same_info) = found.encode().ok()?;

    (same_filter == filter && same_info == info).then_some(found)
  }
}

impl fmt::Display for SmartRules {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let rules: Vec<String> = self.rules.iter().map(Rule::to_string).collect();
    f.write_str(&rules.join(if self.any { " or " } else { " and " }))?;

    if let Some((songs, pick)) = self.limit {
      let words = PICKS.iter().find(|p| p.0 == pick).map_or("", |p| p.3);
      write!(f, ", up to {songs} songs, {words}")?;
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::library::SongId;
  use crate::library::tests::{library, song};
  use crate::wire::body;

  fn text(field: TextField, make: fn(String) -> TextMatch, text: &str) -> Rule {
    Rule::Text(field, make(text.into()))
  }

  /// Every sort of rule at least once.
  fn many() -> Vec<Rule> {
    use {DateMatch::*, NumberMatch::*};

    let mut out = vec![
      Rule::Date(DateField::Added, InLastDays(30)),
      Rule::Date(DateField::Played, NotInLastDays(7)),
      Rule::Date(DateField::Skipped, NotInLastDays(1)),
    ];
    out.extend([true, false].map(Rule::Compilation));
    out.extend([true, false].map(Rule::Loved));
    out.extend([true, false].map(Rule::Disliked));

    for field in TextField::ALL {
      out.extend(
        [
          TextMatch::Is,
          TextMatch::IsNot,
          TextMatch::Contains,
          TextMatch::ContainsNot,
          TextMatch::StartsWith,
          TextMatch::StartsNotWith,
          TextMatch::EndsWith,
          TextMatch::EndsNotWith,
        ]
        .map(|m| text(*field, m, "노래 é 🎵")),
      );
    }

    for field in NumberField::ALL {
      out.extend(
        [Is(5), IsNot(0), Above(3), Below(4), Between(1, 5)].map(|m| Rule::Number(*field, m)),
      );
    }

    out
  }

  #[test]
  fn rules_come_back_as_they_were() {
    let there_and_back = |rules: &SmartRules| {
      let (filter, info) = rules.encode().unwrap();
      assert_eq!(SmartRules::decode(&filter, &info).as_ref(), Some(rules));
    };

    for rule in many() {
      there_and_back(&SmartRules::all([rule]));
    }

    for (pick, ..) in PICKS {
      there_and_back(&SmartRules::any(many()).limit(5, pick));
    }
  }

  #[test]
  fn what_is_not_known_is_not_read() {
    let rules = SmartRules::all([Rule::Number(NumberField::Stars, NumberMatch::Is(2))]);
    let (filter, info) = rules.encode().unwrap();
    let with = |at: usize, value: u8| {
      let mut filter = filter.clone();
      filter[at] = value;
      SmartRules::decode(&filter, &info)
    };

    assert_eq!(with(HEAD + 3, 0x99), None, "a field nobody knows");
    assert_eq!(with(HEAD + 7, 0x80), None, "an operation nobody knows");
    assert_eq!(with(HEAD + 10, 1), None, "something where nothing is known");
    assert_eq!(with(HEAD + 56 + 7, 50), None, "two and a half stars");
    assert_eq!(with(HEAD + 55, 0xff), None, "cut short");
    assert_eq!(SmartRules::decode(b"", b""), None);
  }

  #[test]
  fn rules_that_make_no_sense_are_refused() {
    use NumberMatch::*;

    let number = |field, m| SmartRules::all([Rule::Number(field, m)]);

    for bad in [
      SmartRules::all([]),
      SmartRules::all([text(TextField::Title, TextMatch::Is, "")]),
      SmartRules::all([text(TextField::Title, TextMatch::Is, &"x".repeat(256))]),
      number(NumberField::Year, Between(9, 5)),
      number(NumberField::Stars, Above(6)),
      SmartRules::all([Rule::Date(DateField::Added, DateMatch::InLastDays(0))]),
      number(NumberField::Year, Is(1)).limit(0, Pick::Random),
    ] {
      assert!(bad.encode().is_err(), "{bad}");
    }
  }

  #[test]
  fn songs_that_fit() {
    let long = 300_200u32.to_be_bytes();
    let (early, late) = (1_000_000u32.to_be_bytes(), 9_000_000u32.to_be_bytes());
    let library = library(&[
      song(
        1,
        "One",
        "A",
        1,
        &[
          ("astm", &long),
          ("asyr", &[7, 0xca]),
          ("asur", &[90]),
          ("asda", &early),
          ("aels", &[2]),
        ],
      ),
      song(
        2,
        "Two",
        "A",
        2,
        &[
          ("astm", &long),
          ("asyr", &[7, 0xd1]),
          ("asda", &late),
          ("aspl", &late),
          ("asco", &[1]),
        ],
      ),
    ]);
    let now = body::time(9_000_100);
    let hits = |rule: Rule| -> Vec<u32> {
      let rules = SmartRules::all([rule]);
      let songs = library.songs().iter().filter(|s| rules.fits(s, now));
      songs.map(|s| s.id).map(|SongId(id)| id).collect()
    };
    let number = |field, m| hits(Rule::Number(field, m));
    let date = |field, m| hits(Rule::Date(field, m));

    use {DateMatch::*, NumberMatch::*};

    assert_eq!(hits(text(TextField::Title, TextMatch::Is, "one")), [1]);
    assert_eq!(hits(text(TextField::Title, TextMatch::IsNot, "one")), [2]);
    assert_eq!(hits(text(TextField::Title, TextMatch::EndsWith, "O")), [2]);
    assert_eq!(number(NumberField::Year, Between(1994, 2001)), [1, 2]);
    assert_eq!(number(NumberField::Year, Below(2001)), [1]);
    assert_eq!(number(NumberField::Stars, Above(4)), [1]);
    assert_eq!(number(NumberField::Stars, Is(4)), [0; 0]);
    assert_eq!(number(NumberField::Seconds, Above(300)), [0; 0]);
    assert_eq!(number(NumberField::Seconds, Is(300)), [1, 2]);
    assert_eq!(date(DateField::Added, InLastDays(2)), [2]);
    assert_eq!(date(DateField::Added, NotInLastDays(2)), [1]);
    assert_eq!(date(DateField::Skipped, NotInLastDays(2)), [1, 2]);
    assert_eq!(date(DateField::Played, InLastDays(2)), [2]);
    assert_eq!(hits(Rule::Loved(true)), [1]);
    assert_eq!(hits(Rule::Disliked(false)), [1, 2]);
    assert_eq!(hits(Rule::Compilation(true)), [2]);

    let two = [
      text(TextField::Title, TextMatch::Is, "one"),
      Rule::Compilation(true),
    ];
    let count = |rules: SmartRules| {
      let songs = library.songs().iter();
      songs.filter(|s| rules.fits(s, now)).count()
    };
    assert_eq!(count(SmartRules::all(two.clone())), 0);
    assert_eq!(count(SmartRules::any(two)), 2);
  }
}
