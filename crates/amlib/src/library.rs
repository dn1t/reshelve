//! The library as it was read: songs, albums and playlists. Looking at it sends nothing.

use crate::edit::{Field, Love, Rating, Stars, Value};
use crate::error::{Result, fault};
use crate::net::client::{StoreClient, Track, is_video, listed, only_in_playlists};
use crate::ops::edits::{self, Listing};
use crate::ops::marks::{self, Shelf, Tap};
use crate::ops::sync::{self, Had, Lists, Stand};
use crate::ops::{backup, duplicates, playlists};
use crate::playlist::Playlist;
use crate::smart::{On, SmartRules};
use crate::wire::body::{self, COMPUTED};
use crate::wire::daap::{self, Node};
use anyhow::ensure;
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
  /// [`Client::catalog_cover`](crate::Client::catalog_cover). For a music video, its own picture.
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
  /// Whether it is a music video. Those are in the list of songs too, mostly without an album; they
  /// can be added, put into playlists and deleted, and nothing else here can change them.
  pub music_video: bool,
  /// Whether it is in playlists and not in the library, as Apple's apps show it. It is gone for good
  /// once no ordinary or Genius playlist has it. See
  /// [`take_out_of_library`](crate::Planner::take_out_of_library).
  pub only_in_playlists: bool,
  pub cover: Cover,
  /// The SHA-256 of its own lyrics. None if it has none, also if Apple has lyrics for it.
  pub lyrics: Option<String>,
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
      music_video: is_video(row),
      only_in_playlists: only_in_playlists(row),
      cover: match track.artwork_token.is_empty() {
        true => Cover::None,
        false if track.has_custom_artwork() => Cover::Own(track.artwork_token.to_lowercase()),
        false => Cover::Apple,
      },
      lyrics: Some(text(backup::LYRICS_TOKEN).to_lowercase())
        .filter(|t| backup::is_own(t.as_bytes())),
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

/// Something pinned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pin {
  /// None if it is not in the library, or of a kind that this crate does not know.
  pub item: Option<Item>,
  /// What a tap on it does, if this crate knows it.
  pub tap: Option<Tap>,
}

/// The songs, albums, playlists and pins of an account at one moment.
///
/// It comes from [`Client::library`](crate::Client::library), does not change by itself, and is
/// cheap to clone. After a write, [refresh](crate::Client::refresh) it.
#[derive(Clone)]
pub struct Library {
  inner: Arc<Inner>,
}

struct Inner {
  /// None for one that was saved without it, such as those of the history.
  stand: Option<Stand>,
  /// Whether it comes from Apple and not from a folder.
  live: bool,
  lists: Lists,
  songs: Vec<Song>,
  places: HashMap<SongId, usize>,
  playlists: Vec<Playlist>,
}

impl Library {
  /// Read everything.
  pub(crate) async fn read(cli: &StoreClient) -> anyhow::Result<Self> {
    // The revision comes first: anything that changes from there on makes it move.
    let revision = cli.current_revision().await?;
    let whole = SystemTime::now();
    let lists = sync::read(cli, revision, None).await?;

    Self::new(Some(Stand { revision, whole }), true, lists)
  }

  /// Read what changed since. That is everything if this library does not say where it stands.
  pub(crate) async fn refresh(&self, cli: &StoreClient) -> anyhow::Result<Self> {
    let (Some(stand), Some(_)) = (self.inner.stand, &self.inner.lists.marks) else {
      return Self::read(cli).await;
    };

    let revision = cli.current_revision().await?;
    ensure!(
      revision >= stand.revision,
      fault!(
        Invalid,
        "the account's library is at revision {revision}, before this one at {}; it seems to be that of another account",
        stand.revision
      )
    );

    if revision == stand.revision {
      return match self.inner.live {
        true => Ok(self.clone()),
        false => Self::new(self.inner.stand, true, self.inner.lists.clone()),
      };
    }

    let had = Had {
      revision: stand.revision,
      lists: &self.inner.lists,
    };
    let lists = sync::read(cli, revision, Some(had)).await?;

    Self::new(Some(Stand { revision, ..stand }), true, lists)
  }

  /// Read everything again, and take it for what is right.
  pub(crate) async fn reread(&self, cli: &StoreClient) -> anyhow::Result<Self> {
    let now = Self::read(cli).await?;

    // One of Apple's servers can lag behind for a moment, so do not believe a difference at once.
    if now.revision() == self.revision() && !now.says_the_same(self) {
      tokio::time::sleep(Duration::from_secs(3)).await;
      return Self::read(cli).await;
    }

    Ok(now)
  }

  /// Whether nothing has changed since `old`, not even its revision.
  pub(crate) fn is_still(&self, old: &Library) -> bool {
    self.inner.live == old.inner.live
      && self.revision() == old.revision()
      && self.inner.lists.same(&old.inner.lists, true)
  }

  /// Whether both have the same content. The revision also moves for changes that do not show, some
  /// seconds after a love for example.
  pub(crate) fn says_the_same(&self, other: &Library) -> bool {
    self.inner.lists.same(&other.inner.lists, false)
  }

  fn new(stand: Option<Stand>, live: bool, lists: Lists) -> anyhow::Result<Self> {
    let songs: Vec<Song> = listed(&lists.songs)
      .into_iter()
      .filter_map(Song::read)
      .collect();
    let places = songs.iter().enumerate().map(|(i, s)| (s.id, i)).collect();
    let playlists = playlists::list(&lists.playlists)?;

    Ok(Self {
      inner: Arc::new(Inner {
        stand,
        live,
        lists,
        songs,
        places,
        playlists,
      }),
    })
  }

  /// A library that was [saved](Self::save) into a folder, or that is in a
  /// [`History`](crate::History).
  ///
  /// It can be looked at, compared and restored from. Before anything can be planned from it, it
  /// has to be [refreshed](crate::Client::refresh).
  pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
    let (lists, stand) = Lists::open(dir.as_ref())?;

    Ok(Self::new(stand, false, lists)?)
  }

  /// Save it into a new folder, or in place of the one that was saved there before.
  /// [`open`](Self::open) reads it. It is private to the account.
  ///
  /// Use a folder for each account. For a safe copy that also has your covers and lyrics, see
  /// [`Client::backup`](crate::Client::backup).
  pub fn save(&self, dir: impl AsRef<Path>) -> Result<()> {
    Ok(self.inner.lists.save(dir.as_ref(), self.inner.stand)?)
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
    duplicates::report(self.items())
  }

  /// The songs that fit the rules of a smart playlist, worked out here from what this library says.
  ///
  /// It looks at the rules only: if there is a [limit](SmartRules::limit), each device picks some of
  /// these songs by itself. This is what Music on a Mac finds; an iPhone can differ, see
  /// [`matching_on_iphone`](Self::matching_on_iphone).
  pub fn matching(&self, rules: &SmartRules) -> Result<Vec<&Song>> {
    self.fitting(rules, On::Mac)
  }

  /// The same as an iPhone does it. It takes a missing disc number for 1, and no rule about the
  /// composer fits a song without one, not even a negative rule. Everything else that was compared
  /// came out the same.
  pub fn matching_on_iphone(&self, rules: &SmartRules) -> Result<Vec<&Song>> {
    self.fitting(rules, On::IPhone)
  }

  fn fitting(&self, rules: &SmartRules, on: On) -> Result<Vec<&Song>> {
    rules.check()?;
    let (now, songs) = (SystemTime::now(), self.songs().iter());

    Ok(songs.filter(|s| rules.fits(s, now, on)).collect())
  }

  /// Whether something is loved or disliked. None if it is not in the library, or if this one was
  /// saved without that, as those of the history are.
  pub fn love(&self, item: Item) -> Option<Love> {
    match item {
      Item::Song(id) => self.song(id).map(|s| s.love),
      _ => marks::love_of(self.shelf()?, item),
    }
  }

  /// What is pinned to the top of the library, in order. None if this library was saved without
  /// that, as those of the history are.
  pub fn pins(&self) -> Option<Vec<Pin>> {
    Some(marks::shown(self.shelf()?))
  }

  /// Everything that is different in `later`, one line each. Loves of albums, artists and
  /// playlists, and pins, are compared if both libraries have them.
  pub fn differences(&self, later: &Library) -> Result<Vec<String>> {
    let (old, new) = (&self.inner.lists, &later.inner.lists);
    let mut out = edits::compare(&old.songs, &new.songs);
    out.extend(playlists::compare(&old.playlists, &new.playlists)?);

    if let (Some(old), Some(new)) = (&old.marks, &new.marks) {
      out.extend(marks::compare(old, new));
    }

    Ok(out)
  }

  /// Apple's count of the changes made to the library so far. None for one that was saved without
  /// it, as those of the history are.
  pub fn revision(&self) -> Option<u32> {
    self.inner.stand.map(|s| s.revision)
  }

  /// When everything was last read whole, and not only what changed. See
  /// [`Client::refresh`](crate::Client::refresh).
  pub fn read_whole(&self) -> Option<SystemTime> {
    self.inner.stand.map(|s| s.whole)
  }

  pub(crate) fn items(&self) -> &[Node] {
    &self.inner.lists.songs
  }

  pub(crate) fn lists(&self) -> &Arc<Vec<Node>> {
    &self.inner.lists.playlists
  }

  /// The library for what has to do with love and pins; None if it was saved without them.
  pub(crate) fn shelf(&self) -> Option<Shelf<'_>> {
    Some(Shelf {
      songs: self.items(),
      marks: self.inner.lists.marks.as_ref()?,
    })
  }

  /// The songs for the operations that plan a change.
  pub(crate) fn listing(&self) -> anyhow::Result<Listing> {
    let revision = self.revision().filter(|_| self.inner.live).ok_or_else(|| {
      fault!(
        Invalid,
        "this library was read from a folder; refresh it before planning anything"
      )
    })?;

    Ok(Listing {
      revision,
      items: self.inner.lists.songs.clone(),
    })
  }
}

impl fmt::Debug for Library {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Library")
      .field("revision", &self.revision())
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

    let stand = Stand {
      revision: 4,
      whole: SystemTime::UNIX_EPOCH,
    };
    let lists = Lists {
      songs: items.into(),
      playlists: lists.into(),
      marks: None,
    };

    Library::new(Some(stand), true, lists).unwrap()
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
