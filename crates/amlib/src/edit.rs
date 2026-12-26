//! The fields of a song, their values, and an edit made of them.

use crate::error::{Error, fault};
use crate::library::Library;
use crate::wire::body::{self, Form, Spec};
use anyhow::ensure;
use std::fmt;
use std::str::FromStr;
use std::time::SystemTime;

macro_rules! fields {
  ($($(#[$doc:meta])* $variant:ident = $name:literal,)*) => {
    /// A field of a song that can be read and edited.
    ///
    /// Its [`name`](Field::name) is what the history calls it, and [`Field::ALL`] lists them all,
    /// for a table or a form.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    #[non_exhaustive]
    pub enum Field {
      $($(#[$doc])* $variant,)*
    }

    impl Field {
      /// Every field there is.
      pub const ALL: &'static [Field] = &[$(Field::$variant,)*];

      /// Its name, such as `albumArtist`.
      pub const fn name(self) -> &'static str {
        match self {
          $(Field::$variant => $name,)*
        }
      }
    }
  };
}

fields! {
  Title = "title",
  Artist = "artist",
  Album = "album",
  AlbumArtist = "albumArtist",
  Composer = "composer",
  Genre = "genre",
  Grouping = "grouping",
  Comment = "comment",
  Year = "year",
  TrackNumber = "trackNumber",
  TrackCount = "trackCount",
  DiscNumber = "discNumber",
  DiscCount = "discCount",
  /// Explicit, clean or neither: a [`Rating`].
  Rating = "rating",
  /// Beats per minute.
  Bpm = "bpm",
  /// Whether the album is by various artists. Apple changes it for every song of the album.
  Compilation = "compilation",
  /// Leave the song out when shuffling.
  SkipShuffle = "skipShuffle",
  /// Where playing starts, in milliseconds.
  StartTime = "startTime",
  /// Where playing stops, in milliseconds.
  StopTime = "stopTime",
  RememberPosition = "rememberPosition",
  /// The volume adjustment, as Apple stores it.
  Volume = "volume",
  /// The name of an equalizer preset.
  Equalizer = "equalizer",
  /// The work a classical piece belongs to.
  Work = "work",
  Movement = "movement",
  MovementNumber = "movementNumber",
  MovementCount = "movementCount",
  /// Show work and movement instead of the title.
  ShowWork = "showWork",
  ComposerAsArtist = "composerAsArtist",
  /// Loved, disliked or neither: a [`Love`].
  Love = "love",
  /// Your [`Stars`] for the song.
  Stars = "stars",
  /// What the title is sorted by. An edit of [`Field::Title`] leaves it as it is, and so for the
  /// others.
  SortTitle = "sortTitle",
  SortArtist = "sortArtist",
  SortAlbum = "sortAlbum",
  /// Apple keeps one for all songs of an album artist.
  SortAlbumArtist = "sortAlbumArtist",
  SortComposer = "sortComposer",
  /// Whether the box beside the song is unchecked. Music on the Mac may go on showing it checked.
  Unchecked = "unchecked",
  /// Whether the song is part of a gapless album.
  GaplessAlbum = "gaplessAlbum",
  /// Your [`Stars`] for the album. An edit sets them on every song of it.
  AlbumStars = "albumStars",
  /// How often the song was played.
  Plays = "plays",
  /// How often it was skipped.
  Skips = "skips",
  LastPlayed = "lastPlayed",
  LastSkipped = "lastSkipped",
  /// Whether the song was ever played.
  Played = "played",
  /// Where to go on playing, in milliseconds.
  ResumeAt = "resumeAt",
}

/// What sort of value a field takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldKind {
  Text,
  Number,
  Flag,
  Time,
  Rating,
  Stars,
  Love,
}

impl Field {
  /// What sort of value it takes, to pick the right control for it.
  pub fn kind(self) -> FieldKind {
    use Field::*;

    match self {
      Stars | AlbumStars => FieldKind::Stars,
      Love => FieldKind::Love,
      Compilation | SkipShuffle | RememberPosition | ShowWork | ComposerAsArtist | Unchecked
      | GaplessAlbum | Played => FieldKind::Flag,
      _ => match self.spec().form {
        Form::Text => FieldKind::Text,
        Form::Number | Form::Int(_) => FieldKind::Number,
        Form::Rating => FieldKind::Rating,
        Form::Day => FieldKind::Time,
      },
    }
  }

  pub(crate) fn spec(self) -> &'static Spec {
    Spec::named(self.name()).expect("every field has a spec")
  }
}

impl fmt::Display for Field {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(self.name())
  }
}

impl FromStr for Field {
  type Err = Error;

  fn from_str(name: &str) -> Result<Self, Error> {
    let found = Field::ALL.iter().find(|f| f.name() == name).copied();

    Ok(found.ok_or_else(|| fault!(NotFound, "there is no field {name:?}"))?)
  }
}

/// Whether a song is marked as explicit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Rating {
  #[default]
  None,
  Explicit,
  Clean,
}

impl Rating {
  pub(crate) fn from_code(n: u32) -> Self {
    match n {
      1 => Rating::Explicit,
      2 => Rating::Clean,
      _ => Rating::None,
    }
  }
}

/// Loved, disliked ("Suggest Less"), or neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Love {
  Loved,
  Disliked,
  #[default]
  Neither,
}

impl Love {
  pub(crate) fn from_code(n: u32) -> Self {
    match n {
      2 => Love::Loved,
      3 => Love::Disliked,
      _ => Love::Neither,
    }
  }

  pub(crate) fn code(self) -> u8 {
    match self {
      Love::Loved => 2,
      Love::Disliked => 3,
      Love::Neither => 1,
    }
  }
}

/// Zero to five stars, in halves.
///
/// ```
/// use amlib::Stars;
///
/// assert_eq!(Stars::new(4.5).unwrap().to_string(), "4.5");
/// assert!(Stars::new(4.2).is_none());
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Stars(u8);

impl Stars {
  /// No stars, which takes them off.
  pub const NONE: Stars = Stars(0);

  /// `n` from 0 to 5, in halves; anything else is None.
  pub fn new(n: f32) -> Option<Self> {
    let points = n * 20.0;

    ((0.0..=100.0).contains(&points) && points % 10.0 == 0.0).then_some(Stars(points as u8))
  }

  /// How many there are.
  pub fn get(self) -> f32 {
    f32::from(self.0) / 20.0
  }

  pub(crate) fn from_points(points: u8) -> Self {
    Stars(points)
  }

  pub(crate) fn points(self) -> u8 {
    self.0
  }
}

impl fmt::Display for Stars {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}", self.get())
  }
}

/// The value of a [`Field`].
///
/// Most types turn into one, so `edit.set(Field::Year, 2009)` works. A text is accepted for every
/// field and read the way [`Display`](fmt::Display) writes it, as a cell of a table needs it.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum Value {
  /// Not set. An empty text, the number 0 and a field that is not there are all the same to Apple.
  #[default]
  Empty,
  Text(String),
  Number(u32),
  Flag(bool),
  Time(SystemTime),
  Rating(Rating),
  Stars(Stars),
  Love(Love),
}

macro_rules! value_from {
  ($($type:ty => |$v:ident| $value:expr,)*) => {
    $(impl From<$type> for Value {
      fn from($v: $type) -> Self {
        $value
      }
    })*
  };
}

// Only one kind of number, or a plain `2009` would not say which it is.
value_from! {
  &str => |v| Value::Text(v.into()),
  String => |v| Value::Text(v),
  &String => |v| Value::Text(v.clone()),
  u32 => |v| Value::Number(v),
  bool => |v| Value::Flag(v),
  SystemTime => |v| Value::Time(v),
  Rating => |v| Value::Rating(v),
  Stars => |v| Value::Stars(v),
  Love => |v| Value::Love(v),
}

impl Value {
  /// The bytes to send for `field`.
  pub(crate) fn encode(&self, field: Field) -> anyhow::Result<Vec<u8>> {
    let spec = field.spec();
    let kind = field.kind();
    let points = |s: Stars| s.points().to_string();

    let typed = match (kind, self) {
      (FieldKind::Rating, Value::Empty) => "none".into(),
      (_, Value::Empty) => String::new(),
      (FieldKind::Stars, Value::Text(t)) if !t.is_empty() => t
        .parse()
        .ok()
        .and_then(Stars::new)
        .map(points)
        .ok_or_else(|| fault!(Invalid, "stars go from 0 to 5, in halves, not {t:?}"))?,
      (FieldKind::Flag, Value::Text(t)) => match t.as_str() {
        "yes" | "true" | "1" => "1".into(),
        "no" | "false" | "0" | "" => "0".into(),
        _ => anyhow::bail!(fault!(Invalid, "{field} is yes or no, not {t:?}")),
      },
      (FieldKind::Love, Value::Text(t)) => {
        let love = match t.as_str() {
          "loved" => Love::Loved,
          "disliked" => Love::Disliked,
          "neither" | "" => Love::Neither,
          _ => anyhow::bail!(fault!(
            Invalid,
            "love is loved, disliked or neither, not {t:?}"
          )),
        };
        love.code().to_string()
      }
      (FieldKind::Rating, Value::Text(t)) if t.is_empty() => "none".into(),
      (_, Value::Text(t)) => t.clone(),
      (FieldKind::Text | FieldKind::Number, Value::Number(n)) => n.to_string(),
      (FieldKind::Flag, Value::Flag(on)) => u8::from(*on).to_string(),
      (FieldKind::Stars, Value::Stars(s)) => points(*s),
      (FieldKind::Love, Value::Love(l)) => l.code().to_string(),
      (FieldKind::Rating, Value::Rating(_)) => self.to_string(),
      (FieldKind::Time, Value::Time(t)) => return Ok(body::seconds(*t)?.to_be_bytes().into()),
      _ => anyhow::bail!(fault!(Invalid, "{field} cannot be {self:?}")),
    };

    spec.encode(&typed)
  }

  /// The value behind the bytes the library has for `field`.
  pub(crate) fn decode(field: Field, bytes: &[u8]) -> Self {
    if bytes.iter().all(|b| *b == 0) {
      return Value::Empty;
    }

    let n = bytes.iter().fold(0u32, |n, b| n << 8 | u32::from(*b));

    match field.kind() {
      FieldKind::Text => Value::Text(String::from_utf8_lossy(bytes).into_owned()),
      FieldKind::Number => Value::Number(n),
      FieldKind::Flag => Value::Flag(true),
      FieldKind::Time => Value::Time(body::time(n)),
      FieldKind::Rating => Value::Rating(Rating::from_code(n)),
      FieldKind::Stars => Value::Stars(Stars::from_points(n as u8)),
      FieldKind::Love => match Love::from_code(n) {
        Love::Neither => Value::Empty,
        love => Value::Love(love),
      },
    }
  }
}

impl fmt::Display for Value {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Value::Empty => Ok(()),
      Value::Text(t) => f.write_str(t),
      Value::Number(n) => write!(f, "{n}"),
      Value::Flag(on) => f.write_str(if *on { "yes" } else { "no" }),
      Value::Time(t) => f.write_str(&body::moment_of(*t)),
      Value::Rating(r) => f.write_str(match r {
        Rating::None => "none",
        Rating::Explicit => "explicit",
        Rating::Clean => "clean",
      }),
      Value::Stars(s) => write!(f, "{s}"),
      Value::Love(l) => f.write_str(match l {
        Love::Loved => "loved",
        Love::Disliked => "disliked",
        Love::Neither => "neither",
      }),
    }
  }
}

/// What to do to the fields of some songs. It is the same for each of them.
///
/// ```
/// use amlib::{Edit, Field, Rating};
///
/// let edit = Edit::new()
///   .set(Field::Album, "The Infamous")
///   .set(Field::Year, 1995)
///   .set(Field::Rating, Rating::Explicit)
///   .clear(Field::Comment)
///   .replace(Field::Title, " (Remastered)", "");
/// ```
#[derive(Clone, Debug, Default)]
pub struct Edit {
  pub(crate) set: Vec<(Field, Value)>,
  pub(crate) replace: Vec<Replace>,
  pub(crate) number_tracks: bool,
  pub(crate) restore: Option<Restore>,
}

#[derive(Clone, Debug)]
pub(crate) struct Replace {
  pub field: Field,
  pub old: String,
  pub new: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Restore {
  pub from: Library,
  pub fields: Vec<Field>,
}

impl Edit {
  /// An edit that changes nothing yet.
  pub fn new() -> Self {
    Self::default()
  }

  /// Give a field this value.
  pub fn set(mut self, field: Field, value: impl Into<Value>) -> Self {
    self.set.push((field, value.into()));
    self
  }

  /// Empty a field.
  pub fn clear(self, field: Field) -> Self {
    self.set(field, Value::Empty)
  }

  /// Replace a piece of text in a text field, wherever it is found.
  pub fn replace(mut self, field: Field, old: impl Into<String>, new: impl Into<String>) -> Self {
    self.replace.push(Replace {
      field,
      old: old.into(),
      new: new.into(),
    });
    self
  }

  /// Number the songs 1, 2, 3 … in the order they are given, and set the track count.
  pub fn number_tracks(mut self) -> Self {
    self.number_tracks = true;
    self
  }

  /// Put these fields back to what they were in a [saved](Library::open) library.
  pub fn restore(mut self, from: &Library, fields: impl IntoIterator<Item = Field>) -> Self {
    self.restore = Some(Restore {
      from: from.clone(),
      fields: fields.into_iter().collect(),
    });
    self
  }

  pub(crate) fn check(&self) -> anyhow::Result<()> {
    ensure!(
      !self.set.is_empty()
        || !self.replace.is_empty()
        || self.number_tracks
        || self.restore.as_ref().is_some_and(|r| !r.fields.is_empty()),
      fault!(Invalid, "the edit says nothing to change")
    );

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  #[test]
  fn fields_and_specs_are_the_same_list() {
    let names: Vec<&str> = Field::ALL.iter().map(|f| f.name()).collect();
    let specs: Vec<&str> = body::FIELDS.iter().map(|f| f.name).collect();

    assert_eq!(names, specs);
    assert_eq!("albumArtist".parse::<Field>().unwrap(), Field::AlbumArtist);
  }

  #[test]
  fn values_come_back_as_they_went() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_385_000_000);

    for (field, value) in [
      (Field::Title, Value::from("One")),
      (Field::Year, 2009.into()),
      (Field::Compilation, true.into()),
      (Field::Stars, Stars::new(4.5).unwrap().into()),
      (Field::Love, Love::Disliked.into()),
      (Field::Rating, Rating::Clean.into()),
      (Field::LastPlayed, at.into()),
    ] {
      let bytes = value.encode(field).unwrap();
      assert_eq!(Value::decode(field, &bytes), value);

      // And as a table cell would show and hand them back.
      let typed = Value::from(value.to_string()).encode(field).unwrap();
      assert_eq!(typed, bytes, "{field}");
    }
  }

  #[test]
  fn everything_can_be_emptied() {
    for field in Field::ALL {
      let bytes = Value::Empty.encode(*field).unwrap();
      assert_eq!(Value::decode(*field, &bytes), Value::Empty, "{field}");
    }
  }

  #[test]
  fn a_value_of_the_wrong_kind_is_refused() {
    assert!(Value::Flag(true).encode(Field::Title).is_err());
    assert!(Value::from("nine").encode(Field::Year).is_err());
    assert!(Value::Number(70_000).encode(Field::Year).is_err());
  }
}
