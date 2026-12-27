//! Playlists: what one is, how to make one, and how to change one.

use crate::Image;
use crate::library::{PlaylistId, SongId};
use crate::ops::playlists::Action;
use crate::smart::SmartRules;
use std::fmt;
use std::time::SystemTime;

/// A playlist or folder of the library.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Playlist {
  pub id: PlaylistId,
  /// Empty for one that was added from Apple Music: the library holds only a link to it.
  pub name: String,
  pub description: String,
  pub kind: PlaylistKind,
  /// The folder it is in; None at the top level.
  pub folder: Option<PlaylistId>,
  /// The songs, in order. Empty for a smart playlist, whose rules decide them.
  pub songs: Vec<SongId>,
  /// The rules of a smart playlist. None for any other, and for rules that this crate cannot read,
  /// such as one about other playlists: every Mac knows them by ids of its own, and iPhones ignore it.
  pub rules: Option<SmartRules>,
  /// Whether others can see it.
  pub public: bool,
  /// Whether it is yours to change.
  pub editable: bool,
}

/// What sort of playlist it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PlaylistKind {
  Ordinary,
  Smart,
  Genius,
  Folder,
  /// Added from Apple Music.
  Added,
  /// One of Apple's own, such as Favorite Songs, by Apple's number for it.
  Special(u8),
}

/// A playlist or folder to be made. It is private unless [`public`](Self::public) says otherwise.
///
/// ```
/// use amlib::{NewPlaylist, SongId};
///
/// let list = NewPlaylist::new("Night Drive", [SongId(11), SongId(12)]);
/// ```
#[derive(Clone, Debug)]
pub struct NewPlaylist(New);

#[derive(Clone, Debug)]
enum New {
  Ordinary {
    name: String,
    songs: Vec<SongId>,
    public: bool,
  },
  Genius {
    name: String,
    seed: SongId,
    songs: Vec<SongId>,
  },
  Smart {
    name: String,
    rules: SmartRules,
  },
  Folder {
    name: String,
  },
}

impl NewPlaylist {
  /// A playlist of these songs, in order.
  pub fn new(name: impl Into<String>, songs: impl IntoIterator<Item = SongId>) -> Self {
    Self(New::Ordinary {
      name: name.into(),
      songs: songs.into_iter().collect(),
      public: false,
    })
  }

  /// A playlist marked as Genius, starting from `seed`. Apple does not pick the songs: you do.
  pub fn genius(
    name: impl Into<String>,
    seed: SongId,
    songs: impl IntoIterator<Item = SongId>,
  ) -> Self {
    Self(New::Genius {
      name: name.into(),
      seed,
      songs: songs.into_iter().collect(),
    })
  }

  /// A smart playlist, which holds the songs that fit its rules.
  pub fn smart(name: impl Into<String>, rules: SmartRules) -> Self {
    Self(New::Smart {
      name: name.into(),
      rules,
    })
  }

  /// An empty folder.
  pub fn folder(name: impl Into<String>) -> Self {
    Self(New::Folder { name: name.into() })
  }

  /// Let others see it once it is made. Only an ordinary playlist can be public; the others stay
  /// private.
  pub fn public(mut self) -> Self {
    if let New::Ordinary { public, .. } = &mut self.0 {
      *public = true;
    }

    self
  }

  pub(crate) fn rules(&self) -> Option<&SmartRules> {
    match &self.0 {
      New::Smart { rules, .. } => Some(rules),
      _ => None,
    }
  }

  pub(crate) fn action(self) -> Action {
    let ids = |songs: Vec<SongId>| songs.into_iter().map(|s| s.0).collect();

    match self.0 {
      New::Ordinary {
        name,
        songs,
        public,
      } => Action::Create {
        name,
        songs: ids(songs),
        publish: public,
      },
      New::Genius { name, seed, songs } => Action::CreateGenius {
        name,
        seed: seed.0,
        songs: ids(songs),
      },
      New::Smart { name, rules } => Action::CreateSmart { name, rules },
      New::Folder { name } => Action::CreateFolder { name },
    }
  }
}

/// One change to a playlist or folder.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum PlaylistEdit {
  Rename(String),
  Describe(String),
  /// Add songs at the end.
  AddSongs(Vec<SongId>),
  /// Take songs out. They stay in the library.
  RemoveSongs(Vec<SongId>),
  /// Move a song to a place, counting from 0.
  MoveSong {
    song: SongId,
    to: usize,
  },
  /// Move it into a folder; None is the top level.
  MoveInto(Option<PlaylistId>),
  /// Set when it was made.
  SetCreated(SystemTime),
  /// Sort by a column, as Apple numbers them; 8 is the order the songs were put in.
  SortBy(u8),
  SortReversed(bool),
  /// Draw its cover in a style and colors.
  DrawCover(DrawnCover),
  /// Use a picture as its cover, best a square one.
  SetPhoto(Image),
  /// Take the picture off. The playlist gets the drawn cover that new ones have.
  RemovePhoto,
  /// Replace all rules of a smart playlist. Rules that this crate [cannot read](Playlist::rules)
  /// are not replaced.
  SetRules(SmartRules),
  /// Let others see it, or no longer.
  Public(bool),
}

impl PlaylistEdit {
  pub(crate) fn action(self, id: PlaylistId) -> Action {
    let id = id.0;
    let ids = |songs: Vec<SongId>| songs.into_iter().map(|s| s.0).collect();

    match self {
      Self::Rename(name) => Action::Rename(id, name),
      Self::Describe(text) => Action::Describe(id, text),
      Self::AddSongs(songs) => Action::AddSongs(id, ids(songs)),
      Self::RemoveSongs(songs) => Action::RemoveSongs(id, ids(songs)),
      Self::MoveSong { song, to } => Action::MoveSong {
        playlist: id,
        song: song.0,
        place: to.saturating_add(1),
      },
      Self::MoveInto(folder) => Action::MoveInto(id, folder.map_or(0, |f| f.0)),
      Self::SetCreated(at) => Action::SetCreated(id, at),
      Self::SortBy(column) => Action::SortBy(id, column),
      Self::SortReversed(on) => Action::SortReversed(id, on),
      Self::DrawCover(cover) => Action::DrawCover(id, cover),
      Self::SetPhoto(image) => Action::SetPhoto(id, image),
      Self::RemovePhoto => Action::RemovePhoto(id),
      Self::SetRules(rules) => Action::SetRules(id, rules),
      Self::Public(true) => Action::Publish(id),
      Self::Public(false) => Action::Unpublish(id),
    }
  }
}

/// A cover the apps draw: a pattern in four colors, with the name on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawnCover {
  /// The pattern, from 1 to 9.
  pub style: u8,
  pub colors: [Color; 4],
  /// The color of the name.
  pub text: Color,
}

/// Red, green and blue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Color(pub u8, pub u8, pub u8);

impl fmt::Display for Color {
  /// As `FFD400`.
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{:02X}{:02X}{:02X}", self.0, self.1, self.2)
  }
}
