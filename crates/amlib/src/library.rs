//! The library as it was read: songs, albums and playlists. Looking at it sends nothing.

use crate::edit::{Field, Love, Rating, Stars, Value};
use crate::error::{Result, fault};
use crate::net::client::{StoreClient, Track, listed};
use crate::ops::edits::{self, Listing};
use crate::ops::{duplicates, playlists};
use crate::playlist::Playlist;
use crate::wire::body::{self, COMPUTED};
use crate::wire::daap::{self, Node};
use anyhow::{Context, ensure};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Apple's id of a song in this library. It is not the id the song has in the Apple Music catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SongId(pub u32);

/// Apple's id of a playlist or folder in this library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlaylistId(pub u32);

impl fmt::Display for SongId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.0.fmt(f)
  }
}

impl fmt::Display for PlaylistId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.0.fmt(f)
  }
}

/// Something that can be loved or pinned. Albums and artists have no id of their own here: any song
/// of theirs stands for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Item {
  Song(SongId),
  /// The album this song is on.
  Album(SongId),
  /// The artist of this song.
  Artist(SongId),
  Playlist(PlaylistId),
}

/// Where the audio behind a song comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Source {
  Purchased,
  /// Your file, for which Apple plays a song of its catalog.
  Matched,
  /// Your file.
  Uploaded,
  AppleMusic,
  /// Nothing to play: an upload that was not finished, or one that Apple turned down.
  Missing,
}

/// The cover a song has.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cover {
  None,
  /// One of its own, by the SHA-256 of the picture; see [`History::cover`](crate::History::cover).
  Own(String),
  /// Apple's, for the album the song is linked to; see
  /// [`Client::catalog_cover`](crate::Client::catalog_cover).
  Apple,
}

/// A song of the library. [`get`](Song::get) reads the fields that are not here.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Song {
  pub id: SongId,
  pub title: String,
  pub artist: String,
  pub album: String,
  pub album_artist: String,
  pub composer: String,
  pub genre: String,
  /// 0 if it has none, and so for the numbers below.
  pub year: u32,
  /// Its number, and how many there are.
  pub track: (u32, u32),
  /// The number of its disc, and how many there are.
  pub disc: (u32, u32),
  pub rating: Rating,
  pub stars: Stars,
  /// Whether Apple worked the stars out from those of the album, or the other way round.
  pub stars_computed: bool,
  pub love: Love,
  pub plays: u32,
  pub duration: Duration,
  /// In kbit/s.
  pub bit_rate: u32,
  pub added: Option<SystemTime>,
  pub source: Source,
  pub cover: Cover,
  /// The song of Apple's catalog behind it.
  pub catalog_song: Option<u64>,
  /// The album of Apple's catalog it is on. Apple does not list it for an upload that was
  /// [linked](crate::Planner::link) to one.
  pub catalog_album: Option<u64>,
  /// What Apple knows the album by.
  album_key: String,
  /// Every field that is set, as the library has it.
  fields: Vec<(Field, Vec<u8>)>,
}

impl Song {
  fn read(row: &[Node]) -> Option<Self> {
    let text = |code| daap::find_str(row, code).unwrap_or_default();
    let number = |code| daap::find_u64(row, code);
    let small = |code| number(code) as u32;
    let id = |code| Some(number(code)).filter(|n| *n != 0);
    let track = Track::read(row)?;

    Some(Self {
      id: SongId(track.miid),
      composer: text("ascp"),
      genre: text("asgn"),
      year: small("asyr"),
      track: (small("astn"), small("astc")),
      disc: (small("asdn"), small("asdc")),
      rating: Rating::from_code(small("ascr")),
      stars: Stars::from_points(number("asur") as u8),
      stars_computed: number(body::SONG_STATUS) == u64::from(COMPUTED),
      love: Love::from_code(small("aels")),
      plays: small("aspc"),
      duration: Duration::from_millis(track.duration.into()),
      bit_rate: small("asbr"),
      added: id("asda").map(|n| body::time(n as u32)),
      source: match number("aeCM") {
        1 => Source::Purchased,
        2 => Source::Matched,
        3 => Source::Uploaded,
        8 => Source::AppleMusic,
        _ => Source::Missing,
      },
      cover: match track.artwork_token.is_empty() {
        true => Cover::None,
        false if track.has_custom_artwork() => Cover::Own(track.artwork_token.to_lowercase()),
        false => Cover::Apple,
      },
      catalog_song: id("ajsa"),
      catalog_album: track.catalog_album,
      album_key: text("ajAi"),
      fields: Field::ALL
        .iter()
        .filter_map(|f| {
          let bytes = daap::find_bytes(row, f.spec().code)?;
          bytes.iter().any(|b| *b != 0).then(|| (*f, bytes.to_vec()))
        })
        .collect(),
      title: track.title,
      artist: track.artist,
      album: track.album,
      album_artist: track.album_artist,
    })
  }

  /// The value of any field.
  pub fn get(&self, field: Field) -> Value {
    self
      .fields
      .iter()
      .find(|(f, _)| *f == field)
      .map_or(Value::Empty, |(_, bytes)| Value::decode(field, bytes))
  }

  /// Whose album it is: the album artist, or else the artist.
  pub fn filed_under(&self) -> &str {
    if self.album_artist.is_empty() {
      &self.artist
    } else {
      &self.album_artist
    }
  }
}

/// The songs of one album, in order.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Album<'a> {
  pub title: &'a str,
  pub artist: &'a str,
  pub songs: Vec<&'a Song>,
}

/// How sure it is that songs are the same recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Likeness {
  VeryLikely,
  Likely,
  Possible,
}

/// Songs that may be copies of each other.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Duplicates {
  pub likeness: Likeness,
  /// The copy with audio and the highest bit rate first. That is no advice to delete the others.
  pub songs: Vec<SongId>,
  /// What speaks for it.
  pub why: Vec<String>,
  /// What speaks against deleting any.
  pub beware: Vec<String>,
}

/// The songs and playlists of an account at one moment.
///
/// It comes from [`Client::library`](crate::Client::library), does not change by itself, and is
/// cheap to clone. After a write, read a new one.
#[derive(Clone)]
pub struct Library {
  inner: Arc<Inner>,
}

struct Inner {
  /// Apple's count of changes; None for one from a folder.
  revision: Option<u32>,
  items: Arc<Vec<Node>>,
  lists: Arc<Vec<Node>>,
  songs: Vec<Song>,
  places: HashMap<SongId, usize>,
  playlists: Vec<Playlist>,
}

const SONGS: &str = "items.dmap";
const PLAYLISTS: &str = "playlists.dmap";

impl Library {
  pub(crate) async fn read(cli: &StoreClient) -> anyhow::Result<Self> {
    // The revision comes first: anything that changes from there on makes it move.
    let listing = Listing::read(cli).await?;
    let lists = cli.playlists().await?;

    Self::new(Some(listing.revision), listing.items, lists.into())
  }

  fn new(
    revision: Option<u32>,
    items: Arc<Vec<Node>>,
    lists: Arc<Vec<Node>>,
  ) -> anyhow::Result<Self> {
    let songs: Vec<Song> = listed(&items).into_iter().filter_map(Song::read).collect();
    let places = songs.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
    let playlists = playlists::list(&lists)?;

    Ok(Self {
      inner: Arc::new(Inner {
        revision,
        items,
        lists,
        songs,
        places,
        playlists,
      }),
    })
  }

  /// A library that was [saved](Self::save) into a folder. It can be looked at, compared and
  /// restored from, but nothing can be planned from it.
  pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
    let read = |file: &str| -> anyhow::Result<Vec<Node>> {
      let path = dir.as_ref().join(file);
      let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
      let nodes = daap::parse(&bytes);

      ensure!(
        !listed(&nodes).is_empty() || daap::find_u32(&nodes, "mtco") == Some(0),
        fault!(Storage, "{} is not a listing", path.display())
      );

      Ok(nodes)
    };

    let items = read(SONGS)?;
    if (listed(&items).len() as u64) < daap::find_u64(&items, "mtco") {
      return Err(
        fault!(
          Storage,
          "the library in {} is cut short",
          dir.as_ref().display()
        )
        .into(),
      );
    }

    Ok(Self::new(None, items.into(), read(PLAYLISTS)?.into())?)
  }

  /// Save it into a new folder, which [`open`](Self::open) reads. It is private to the account.
  pub fn save(&self, dir: impl AsRef<Path>) -> Result<()> {
    let dir = dir.as_ref();
    let write = || -> anyhow::Result<()> {
      std::fs::create_dir(dir)
        .with_context(|| format!("making the new folder {}", dir.display()))?;
      std::fs::write(dir.join(SONGS), daap::encode(self.items()))?;
      std::fs::write(dir.join(PLAYLISTS), daap::encode(self.lists()))?;

      Ok(())
    };

    Ok(write()?)
  }

  /// Every song, in Apple's order.
  pub fn songs(&self) -> &[Song] {
    &self.inner.songs
  }

  /// The song with this id.
  pub fn song(&self, id: SongId) -> Option<&Song> {
    let at = self.inner.places.get(&id)?;
    self.inner.songs.get(*at)
  }

  /// The songs put together by album, as Apple does it, sorted by artist and title. Songs without
  /// an album are left out.
  pub fn albums(&self) -> Vec<Album<'_>> {
    let mut at: HashMap<(&str, &str, &str), usize> = HashMap::new();
    let mut out: Vec<Album<'_>> = Vec::new();

    for song in self.songs().iter().filter(|s| !s.album.is_empty()) {
      let key = if song.album_key.is_empty() {
        ("", song.album.as_str(), song.filed_under())
      } else {
        (song.album_key.as_str(), "", "")
      };

      let i = *at.entry(key).or_insert_with(|| {
        out.push(Album {
          title: &song.album,
          artist: song.filed_under(),
          songs: Vec::new(),
        });
        out.len() - 1
      });
      out[i].songs.push(song);
    }

    for album in &mut out {
      album.songs.sort_by_key(|s| (s.disc.0, s.track.0));
    }

    out.sort_by_cached_key(|a| (a.artist.to_lowercase(), a.title.to_lowercase()));
    out
  }

  /// Every playlist and folder.
  pub fn playlists(&self) -> &[Playlist] {
    &self.inner.playlists
  }

  /// The playlist or folder with this id.
  pub fn playlist(&self, id: PlaylistId) -> Option<&Playlist> {
    self.playlists().iter().find(|p| p.id == id)
  }

  /// The playlists that list a song. Smart ones are not looked at.
  pub fn playlists_with(&self, song: SongId) -> impl Iterator<Item = &Playlist> {
    self
      .playlists()
      .iter()
      .filter(move |p| p.songs.contains(&song))
  }

  /// Songs that may be in here more than once. It compares names, lengths and Apple's numbers, not
  /// the sound, so it can be wrong both ways.
  pub fn duplicates(&self) -> Vec<Duplicates> {
    duplicates::report(&self.inner.items)
  }

  /// Everything that is different in `later`, one line each.
  pub fn differences(&self, later: &Library) -> Result<Vec<String>> {
    let mut out = edits::compare(&self.inner.items, &later.inner.items);
    out.extend(playlists::compare(&self.inner.lists, &later.inner.lists)?);

    Ok(out)
  }

  /// Apple's count of the changes made to the library so far; None for one from a folder.
  pub fn revision(&self) -> Option<u32> {
    self.inner.revision
  }

  pub(crate) fn items(&self) -> &[Node] {
    &self.inner.items
  }

  pub(crate) fn lists(&self) -> &Arc<Vec<Node>> {
    &self.inner.lists
  }

  /// The songs for the operations that plan a change.
  pub(crate) fn listing(&self) -> anyhow::Result<Listing> {
    let revision = self.inner.revision.ok_or_else(|| {
      fault!(
        Invalid,
        "this library was read from a folder; plan from the one Apple has now"
      )
    })?;

    Ok(Listing {
      revision,
      items: self.inner.items.clone(),
    })
  }
}

impl fmt::Debug for Library {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Library")
      .field("revision", &self.inner.revision)
      .field("songs", &self.inner.songs.len())
      .field("playlists", &self.inner.playlists.len())
      .finish()
  }
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use crate::wire::daap::{container, tlv, u32_};

  /// A listed song: its id, title, album, track number, and more fields.
  pub fn song(id: u32, title: &str, album: &str, track: u8, more: &[(&str, &[u8])]) -> Vec<u8> {
    let mut row = [
      u32_("miid", id),
      tlv("minm", title.as_bytes()),
      tlv("asar", b"Someone"),
      tlv("asal", album.as_bytes()),
      tlv("astn", &[0, track]),
      tlv("aeCM", &[3]),
    ]
    .concat();
    row.extend(more.iter().flat_map(|(code, v)| tlv(code, v)));

    container("mlit", &row)
  }

  pub fn library(songs: &[Vec<u8>]) -> Library {
    let items = daap::parse(&container("mlcl", &songs.concat()));

    let lists = daap::parse(&u32_("mtco", 0));

    Library::new(Some(4), items.into(), lists.into()).unwrap()
  }

  #[test]
  fn songs_show_what_is_listed() {
    let own = "ab".repeat(32);
    let library = library(&[
      song(7, "One", "A", 2, &[("asur", &[90]), ("agrp", b"mine")]),
      song(8, "Two", "A", 1, &[("aeCT", own.as_bytes())]),
    ]);
    let one = library.song(SongId(7)).unwrap();

    assert_eq!(one.stars.get(), 4.5);
    assert_eq!(one.source, Source::Uploaded);
    assert_eq!(one.cover, Cover::None);
    assert_eq!(one.get(Field::Grouping), Value::Text("mine".into()));
    assert_eq!(one.get(Field::Comment), Value::Empty);
    assert_eq!(library.song(SongId(8)).unwrap().cover, Cover::Own(own));
    assert!(library.song(SongId(9)).is_none());
  }

  #[test]
  fn albums_are_in_track_order() {
    let library = library(&[
      song(1, "Second", "A", 2, &[]),
      song(2, "Loose", "", 0, &[]),
      song(3, "First", "A", 1, &[]),
    ]);
    let albums = library.albums();
    let titles: Vec<&str> = albums[0].songs.iter().map(|s| s.title.as_str()).collect();

    assert_eq!(albums.len(), 1);
    assert_eq!(titles, ["First", "Second"]);
  }

  #[test]
  fn a_saved_library_is_only_to_look_at() {
    let dir = std::env::temp_dir().join(format!("amlib-library-{}", std::process::id()));
    let now = library(&[song(1, "One", "A", 1, &[])]);
    now.save(&dir).unwrap();

    let saved = Library::open(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    let saved = saved.unwrap();

    assert_eq!(saved.songs(), now.songs());
    assert!(saved.differences(&now).unwrap().is_empty());
    assert!(saved.listing().is_err());
  }
}
