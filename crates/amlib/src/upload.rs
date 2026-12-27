//! Music files to upload.

use crate::edit::{Field, Stars, Value};
use crate::error::{Result, fault};
use crate::library::PlaylistId;
use crate::media::audio::{Codec, Tags};
use crate::media::files::{Cover, Found};
use crate::net::courier::Image;
use crate::ops::import::{self, Options};
use crate::ops::upload::DEFAULT_BAG;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The songs in some files and folders, read and ready to upload.
///
/// ```no_run
/// use amlib::{Image, MusicFiles};
///
/// # fn main() -> amlib::Result<()> {
/// let mut files = MusicFiles::read(["Music/The Infamous"])?;
/// files.convert_lossless(256)?;
/// files.set_cover(Image::open("cover.jpg")?);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct MusicFiles {
  pub(crate) found: Found,
  covers: Covers,
}

#[derive(Clone)]
enum Covers {
  /// Those in the files and folders.
  Found,
  Given(Image),
  None,
}

/// One song among [`MusicFiles`].
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct MusicFile<'a> {
  pub path: &'a Path,
  pub title: &'a str,
  pub artist: &'a str,
  pub album: &'a str,
  pub track: u32,
  pub disc: u32,
  /// Whether it is lossless. Apple keeps no lossless uploads; see
  /// [`convert_lossless`](MusicFiles::convert_lossless).
  pub lossless: bool,
}

impl MusicFiles {
  /// Read MP3 and M4A files, and all of them in folders, however deep. Any audio that cannot be
  /// uploaded is an error that names every such file, so that no album goes up with holes. This
  /// reads whole files, so keep it off a thread that must not wait.
  ///
  /// A song's cover is the picture in the file, or else an image called `cover`, `folder`,
  /// `front` or `album` in its folder or one above.
  pub fn read(paths: impl IntoIterator<Item = impl Into<PathBuf>>) -> Result<Self> {
    let paths: Vec<PathBuf> = paths.into_iter().map(Into::into).collect();

    Ok(Self {
      found: Found::load(&paths)?,
      covers: Covers::Found,
    })
  }

  /// The songs, in album order.
  pub fn songs(&self) -> impl ExactSizeIterator<Item = MusicFile<'_>> {
    self.found.songs.iter().map(|(path, song)| MusicFile {
      path,
      title: &song.tags.title,
      artist: &song.tags.artist,
      album: &song.tags.album,
      track: song.tags.track.0,
      disc: song.tags.disc.0,
      lossless: song.codec == Codec::Alac,
    })
  }

  /// Files left out because another has the same audio, each with that other.
  pub fn repeated(&self) -> impl ExactSizeIterator<Item = (&Path, &Path)> {
    self
      .found
      .skipped
      .iter()
      .map(|(left, kept)| (left.as_path(), kept.as_path()))
  }

  /// Leave out the songs for which `keep` says no.
  pub fn retain(&mut self, keep: impl Fn(MusicFile<'_>) -> bool) {
    let kept: Vec<bool> = self.songs().map(keep).collect();
    let mut kept = kept.into_iter();

    self
      .found
      .songs
      .retain(|_| kept.next().expect("one for each song"));
  }

  /// Give one song another tag than its file has, by its place in [`songs`](Self::songs). The file
  /// stays as it is. This works for the names, the genre, the composer, and the numbers and marks
  /// that files have too; anything else can be edited once the song is there.
  pub fn set(&mut self, song: usize, field: Field, value: impl Into<Value>) -> Result<()> {
    let count = self.found.songs.len();
    let (_, song) = self
      .found
      .songs
      .get_mut(song)
      .ok_or_else(|| fault!(NotFound, "there is no song {song} among {count}"))?;

    Ok(set(&mut song.tags, field, &value.into())?)
  }

  /// Give all songs this tag, such as the album artist.
  pub fn set_all(&mut self, field: Field, value: impl Into<Value>) -> Result<()> {
    let value = value.into();

    for (_, song) in &mut self.found.songs {
      set(&mut song.tags, field, &value)?;
    }

    Ok(())
  }

  /// Use this cover for all of the songs.
  pub fn set_cover(&mut self, cover: Image) {
    self.covers = Covers::Given(cover);
  }

  /// Upload the songs without any cover.
  pub fn without_covers(&mut self) {
    self.covers = Covers::None;
  }

  /// Turn lossless songs into AAC with this many kbit/s, 64 to 320. The files stay as they are. It
  /// needs `afconvert`, which every Mac has, or `ffmpeg`, and takes a few seconds for each song.
  ///
  /// Without this, they are converted during the upload to what Apple asks for, which is 256.
  pub fn convert_lossless(&mut self, kbps: u32) -> Result<()> {
    if !(64..=320).contains(&kbps) {
      return Err(fault!(Invalid, "the bit rate goes from 64 to 320, not {kbps}").into());
    }

    Ok(self.found.convert_lossless(kbps)?)
  }

  /// The covers, and the places of the songs that each goes on.
  pub(crate) fn covers(&self) -> anyhow::Result<Vec<Cover>> {
    match &self.covers {
      Covers::Found => self.found.covers(None),
      Covers::Given(image) => self.found.covers(Some(image)),
      Covers::None => Ok(vec![]),
    }
  }
}

/// Put a value where the tags of a file have it.
fn set(tags: &mut Tags, field: Field, value: &Value) -> anyhow::Result<()> {
  // This checks it, and settles on one form of it.
  let bytes = value.encode(field)?;
  let number = || bytes.iter().fold(0u32, |n, b| n << 8 | u32::from(*b));
  let text = || String::from_utf8_lossy(&bytes).into_owned();

  match field {
    Field::Title => tags.title = text(),
    Field::Artist => tags.artist = text(),
    Field::Album => tags.album = text(),
    Field::AlbumArtist => tags.album_artist = text(),
    Field::Composer => tags.composer = text(),
    Field::Genre => tags.genre = text(),
    Field::Year => tags.year = number(),
    Field::TrackNumber => tags.track.0 = number(),
    Field::TrackCount => tags.track.1 = number(),
    Field::DiscNumber => tags.disc.0 = number(),
    Field::DiscCount => tags.disc.1 = number(),
    Field::Rating => tags.rating = number(),
    Field::Compilation => tags.compilation = number() != 0,
    Field::Bpm => tags.bpm = number(),
    _ => anyhow::bail!(fault!(
      Invalid,
      "{field} cannot be set before the upload; edit it afterwards"
    )),
  }

  Ok(())
}

impl std::fmt::Debug for MusicFiles {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_list().entries(self.songs()).finish()
  }
}

/// How to upload, and what no file says about a song.
#[derive(Clone, Debug, Default)]
pub struct UploadOptions {
  only_new: bool,
  take_over: bool,
  no_match: bool,
  spread_sort_name: bool,
  playlist: Option<PlaylistId>,
  added: Option<SystemTime>,
  listened: Vec<(Field, Value)>,
}

impl UploadOptions {
  /// Upload everything as it is.
  pub fn new() -> Self {
    Self::default()
  }

  /// Leave out songs that are in the library already.
  pub fn only_new(mut self) -> Self {
    self.only_new = true;
    self
  }

  /// Keep Apple from playing a song of its catalog in place of the file.
  pub fn no_match(mut self) -> Self {
    self.no_match = true;
    self
  }

  /// Take over an upload that another program or device has open.
  pub fn take_over(mut self) -> Self {
    self.take_over = true;
    self
  }

  /// Send the files' sort names of album artists even where the library has others. Apple gives
  /// them to all songs of that artist.
  pub fn spread_sort_names(mut self) -> Self {
    self.spread_sort_name = true;
    self
  }

  /// Put the songs into this playlist and not into the library.
  ///
  /// It has to be an ordinary one. They live only as long as a playlist has them: see
  /// [`Planner::take_out_of_library`](crate::Planner::take_out_of_library), which also has what the
  /// account must be set to. Songs that are there already are left as they are.
  pub fn only_in_playlist(mut self, playlist: PlaylistId) -> Self {
    self.playlist = Some(playlist);
    self
  }

  /// Whether the songs stay out of the library.
  pub(crate) fn stays_out(&self) -> bool {
    self.playlist.is_some()
  }

  /// When the songs were added to the library. It cannot be changed later.
  pub fn date_added(mut self, at: SystemTime) -> Self {
    self.added = Some(at);
    self
  }

  /// Your stars for each song.
  pub fn stars(self, stars: Stars) -> Self {
    self.listened(Field::Stars, stars)
  }

  /// Your stars for the album.
  pub fn album_stars(self, stars: Stars) -> Self {
    self.listened(Field::AlbumStars, stars)
  }

  /// How often each song was played.
  pub fn plays(self, plays: u32) -> Self {
    self.listened(Field::Plays, plays)
  }

  /// How often each song was skipped.
  pub fn skips(self, skips: u32) -> Self {
    self.listened(Field::Skips, skips)
  }

  /// When each song was last played.
  pub fn last_played(self, at: SystemTime) -> Self {
    self.listened(Field::LastPlayed, at)
  }

  fn listened(mut self, field: Field, value: impl Into<Value>) -> Self {
    self.listened.retain(|(f, _)| *f != field);
    self.listened.push((field, value.into()));
    self
  }

  /// The songs and options as the upload takes them.
  pub(crate) fn prepare(self, found: &mut Found, bag_url: Option<&str>) -> anyhow::Result<Options> {
    if let Some(at) = self.added {
      import::set_date_added(found, at)?;
    }

    Ok(Options {
      bag_url: bag_url.unwrap_or(DEFAULT_BAG).into(),
      spread_sort_name: self.spread_sort_name,
      only_new: self.only_new,
      take_over: self.take_over,
      no_match: self.no_match,
      playlist: self.playlist.map(|p| p.0),
      listened: import::encode(&self.listened)?,
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::error::ErrorKind;
  use std::time::Duration;

  #[test]
  fn tags_are_set_as_an_edit_would() {
    let mut tags = Tags::default();

    set(&mut tags, Field::Title, &"One".into()).unwrap();
    set(&mut tags, Field::Year, &"1995".into()).unwrap();
    set(&mut tags, Field::TrackNumber, &3.into()).unwrap();
    set(&mut tags, Field::Compilation, &true.into()).unwrap();

    assert_eq!((tags.title.as_str(), tags.year), ("One", 1995));
    assert_eq!((tags.track, tags.compilation), ((3, 0), true));
    assert!(set(&mut tags, Field::Year, &"soon".into()).is_err());
    assert!(set(&mut tags, Field::Volume, &3.into()).is_err());
  }

  #[test]
  fn files_that_are_none_are_refused() {
    let file = std::env::temp_dir().join(format!("amlib-files-{}.flac", std::process::id()));
    std::fs::write(&file, b"fLaC").unwrap();
    let e = MusicFiles::read([&file]).unwrap_err();
    std::fs::remove_file(&file).unwrap();

    assert_eq!(e.kind(), ErrorKind::Media);
    assert!(e.to_string().contains(".flac"), "{e}");
  }

  #[test]
  fn the_last_of_two_stars_counts() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let options = UploadOptions::new()
      .stars(Stars::new(1.0).unwrap())
      .last_played(at)
      .stars(Stars::new(5.0).unwrap());
    let ready = options.prepare(&mut Found::default(), None).unwrap();
    let sent: Vec<_> = ready.listened.iter().map(|(f, v)| (f.name, v)).collect();

    assert_eq!(
      sent,
      [("lastPlayed", &vec![0, 0, 0, 1]), ("stars", &vec![100])]
    );
  }
}
