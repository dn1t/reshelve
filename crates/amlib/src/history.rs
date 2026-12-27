//! What was written, kept on this computer so that it can be looked at and taken back.

use crate::edit::Field;
use crate::error::{Error, Result, fault};
use crate::library::{Cover, Item, Library, PlaylistId, SongId};
use crate::ops::history::{self as journal, Entry};
use crate::ops::{add, edits, link, marks, playlists, undo};
use crate::wire::body;
use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

/// The name of a run, such as `20261225-024512`: when it began, in UTC.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(String);

impl RunId {
  pub(crate) fn known(id: &str) -> Self {
    Self(id.into())
  }

  /// The name as text, which [`parse`](str::parse) takes back.
  pub fn as_str(&self) -> &str {
    &self.0
  }
}

impl fmt::Display for RunId {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl FromStr for RunId {
  type Err = Error;

  fn from_str(id: &str) -> Result<Self> {
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
      return Err(fault!(Invalid, "{id:?} is not the name of a run").into());
    }

    Ok(Self(id.into()))
  }
}

/// The folder that every write is recorded in, before it is sent.
///
/// Each run has the library as it was before, and a list of its writes. Copies of the covers that
/// were sent are there too, to put them back from. All of it is private to the account, and without
/// it nothing can be undone.
#[derive(Clone, Debug)]
pub struct History {
  root: PathBuf,
}

impl History {
  /// The history in this folder. It does not have to exist yet.
  pub fn open(dir: impl Into<PathBuf>) -> Self {
    Self { root: dir.into() }
  }

  /// The folder it is in.
  pub fn path(&self) -> &Path {
    &self.root
  }

  /// Every run, oldest first.
  pub fn runs(&self) -> Vec<Run> {
    let runs = journal::runs(&self.root);
    let undone: HashSet<String> = runs
      .iter()
      .filter_map(|(_, entries)| entries.as_ref().ok())
      .flatten()
      .filter(|e| e.state == "confirmed")
      .filter_map(|e| e.undoes.clone())
      .collect();

    runs
      .into_iter()
      .map(|(id, entries)| match entries {
        Ok(entries) => Run::read(&self.root, &id, &entries, &undone),
        Err(e) => Run {
          damage: Some(format!("{e:#}")),
          ..Run::read(&self.root, &id, &[], &undone)
        },
      })
      .collect()
  }

  /// One run.
  pub fn run(&self, id: &RunId) -> Result<Run> {
    // Reading it says what is wrong with it.
    journal::load(&self.root, id.as_str())?;

    let run = self.runs().into_iter().find(|r| r.id == *id);

    Ok(run.ok_or_else(|| fault!(NotFound, "there is no run {id}"))?)
  }

  /// The copy of a song's [own cover](Cover::Own), if it was sent from here. For the others, see
  /// [`Client::backup`](crate::Client::backup).
  pub fn cover(&self, cover: &Cover) -> Option<PathBuf> {
    match cover {
      Cover::Own(sha256) => journal::cover(&self.root, sha256.as_bytes()),
      _ => None,
    }
  }

  /// The library as it was before a run, to look at or to
  /// [restore](crate::Edit::restore) fields from. It lacks the loves of albums, artists and
  /// playlists, and the pins.
  pub fn before(&self, id: &RunId) -> Result<Library> {
    Library::open(self.root.join(id.as_str()))
  }
}

/// A recorded run: what one [`Plan`](crate::Plan) sent.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Run {
  pub id: RunId,
  /// When it began.
  pub at: Option<SystemTime>,
  pub writes: Vec<Write>,
  /// Why its writes cannot be read, if they cannot.
  pub damage: Option<String>,
  can_undo: bool,
  can_resume: bool,
}

impl Run {
  fn read(root: &Path, id: &str, entries: &[Entry], undone: &HashSet<String>) -> Self {
    let writes: Vec<Write> = entries.iter().map(|e| Write::read(id, e, undone)).collect();

    let reversible = |e: &Entry| e.what != link::LINK;
    let open = |w: &Write| !w.undone && !matches!(w.state, State::Waiting | State::LeftAlone);
    let can_undo = undo::kind(id, entries).is_ok()
      && entries
        .iter()
        .zip(&writes)
        .any(|(e, w)| reversible(e) && open(w));

    Self {
      id: RunId::known(id),
      at: moment(id),
      can_undo,
      can_resume: match link::is_link(root, id) {
        true => link::unfinished(root, id, entries),
        false => {
          let over = |w: &Write| matches!(w.state, State::Confirmed | State::LeftAlone);
          edits::resumable(entries) && !writes.iter().all(over)
        }
      },
      writes,
      damage: None,
    }
  }

  /// Whether there is anything to take back with [`Client::undo`](crate::Client::undo). Uploads
  /// and deletions cannot be.
  pub fn can_undo(&self) -> bool {
    self.can_undo
  }

  /// Whether it broke off or was stopped, and [`Client::resume`](crate::Client::resume) can go on
  /// with it.
  pub fn can_resume(&self) -> bool {
    self.can_resume
  }
}

/// When the run of this name began.
fn moment(id: &str) -> Option<SystemTime> {
  let part = |at: std::ops::Range<usize>| id.get(at);
  let text = format!(
    "{}-{}-{}T{}:{}:{}Z",
    part(0..4)?,
    part(4..6)?,
    part(6..8)?,
    part(9..11)?,
    part(11..13)?,
    part(13..15)?
  );
  let bytes = Field::LastPlayed.spec().encode(&text).ok()?;

  Some(body::time(u32::from_be_bytes(bytes.try_into().ok()?)))
}

/// One write of a run.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Write {
  /// Its number in the run, from 1.
  pub n: usize,
  pub change: Change,
  pub state: State,
  /// Whether a later run took it back.
  pub undone: bool,
  /// The run it took something back from.
  pub undoes: Option<RunId>,
}

impl Write {
  fn read(id: &str, e: &Entry, undone: &HashSet<String>) -> Self {
    Self {
      n: e.n,
      change: Change::read(e),
      state: match e.state.as_str() {
        "waiting" => State::Waiting,
        "planned" => State::Planned,
        "sent" => State::Sent,
        "confirmed" => State::Confirmed,
        journal::LEFT_ALONE => State::LeftAlone,
        state if state.starts_with("was already there") => State::Confirmed,
        state => State::Failed(state.into()),
      },
      undone: undone.contains(&format!("{id}:{}", e.n)),
      undoes: e
        .undoes
        .as_ref()
        .map(|u| RunId::known(u.split(':').next().unwrap_or(u))),
    }
  }
}

/// How far a write has come.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
  /// Not its turn yet, so it was not sent.
  Waiting,
  /// About to be sent. If the run is over, it broke off here, and the write may have been applied.
  Planned,
  /// Sent, and not checked yet.
  Sent,
  /// The library showed it afterwards.
  Confirmed,
  /// Not sent, because someone else changed the same thing first.
  LeftAlone,
  /// What went wrong. It may have been applied all the same.
  Failed(String),
}

/// One thing that a plan will change, or that a run has changed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Change {
  /// What it is about, where that is known: something new has no id yet.
  pub item: Option<Item>,
  /// What the song, album, artist or playlist is called.
  pub title: String,
  /// What changes: the name of a [`Field`], or words like `cover` or `playlist created`.
  pub what: String,
  /// The value before, in words. Empty if there is none, or if it makes no sense here.
  pub old: String,
  /// The value after, in words.
  pub new: String,
}

impl Change {
  pub(crate) fn read(e: &Entry) -> Self {
    let (old, new) = e.words();

    Self {
      item: item(e),
      title: e.title.clone(),
      what: e.what.clone(),
      old,
      new,
    }
  }

  /// The field that changes, if it is one.
  pub fn field(&self) -> Option<Field> {
    self.what.parse().ok()
  }
}

impl fmt::Display for Change {
  /// As `One: title "Old" -> "New"`.
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{}: {}", self.title, self.what)?;

    if !self.old.is_empty() || !self.new.is_empty() {
      write!(f, " {:?} -> {:?}", self.old, self.new)?;
    }

    Ok(())
  }
}

/// What a journal entry is about. Its number alone does not say what sort of thing it is.
fn item(e: &Entry) -> Option<Item> {
  if e.song == 0 {
    return None;
  }

  let entries = std::slice::from_ref(e);
  let kind = e.what.rsplit([' ', ':']).next().unwrap_or_default();
  let song = SongId(e.song);

  if marks::wrote(entries) || add::wrote(entries) {
    return match kind {
      "song" => Some(Item::Song(song)),
      "album" => Some(Item::Album(song)),
      "artist" => Some(Item::Artist(song)),
      "playlist" => Some(Item::Playlist(PlaylistId(e.song))),
      _ => None,
    };
  }

  if playlists::wrote(entries) {
    return Some(Item::Playlist(PlaylistId(e.song)));
  }

  Some(Item::Song(song))
}

/// What to take back: a whole run, or one write of it.
#[derive(Clone, Debug)]
pub struct Undo {
  pub(crate) run: RunId,
  pub(crate) write: Option<usize>,
  pub(crate) force: bool,
}

impl Undo {
  /// Everything the run did.
  pub fn run(id: &RunId) -> Self {
    Self {
      run: id.clone(),
      write: None,
      force: false,
    }
  }

  /// Only the write with this [number](Write::n).
  pub fn only(mut self, n: usize) -> Self {
    self.write = Some(n);
    self
  }

  /// Take back even what was changed again since. Without this, such things are
  /// [skipped](crate::Plan::skipped).
  pub fn force(mut self) -> Self {
    self.force = true;
    self
  }

  /// The run's writes that are meant.
  pub(crate) fn entries(&self, root: &Path) -> anyhow::Result<Vec<Entry>> {
    let mut entries = journal::load(root, self.run.as_str())?;

    if let Some(n) = self.write {
      entries.retain(|e| e.n == n);
      anyhow::ensure!(
        !entries.is_empty(),
        fault!(NotFound, "run {} has no write {n}", self.run)
      );
    }

    Ok(entries)
  }
}

impl From<&RunId> for Undo {
  fn from(id: &RunId) -> Self {
    Undo::run(id)
  }
}

impl From<RunId> for Undo {
  fn from(id: RunId) -> Self {
    Undo::run(&id)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::ops::history::Change as Bytes;
  use std::time::Duration;

  fn entry(what: &str, state: &str) -> Entry {
    Entry {
      n: 1,
      state: state.into(),
      ..Entry::new(what, 7, "One", vec![])
    }
  }

  fn run(entries: &[Entry], undone: &[&str]) -> Run {
    let undone = undone.iter().map(|u| u.to_string()).collect();
    Run::read(Path::new("/nowhere"), "20261225-024512", entries, &undone)
  }

  #[test]
  fn the_name_of_a_run_says_when_it_began() {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_166_712);

    assert_eq!(run(&[], &[]).at, Some(at));
    assert_eq!(moment("20261225-024512-2"), Some(at));
    assert_eq!(moment("covers"), None);
    assert!("20261225-024512".parse::<RunId>().is_ok());
    assert!("../x".parse::<RunId>().is_err());
  }

  #[test]
  fn what_can_be_undone_and_resumed() {
    let asked = |what: &str, state: &str, undone: &[&str]| {
      let run = run(&[entry(what, state)], undone);
      (run.can_undo(), run.can_resume())
    };

    assert_eq!(asked("title", "confirmed", &[]), (true, false));
    assert_eq!(
      asked("title", "confirmed", &["20261225-024512:1"]),
      (false, false)
    );
    assert_eq!(asked("title", "waiting", &[]), (false, true));
    assert_eq!(asked("upload", "confirmed", &[]), (false, false));
    assert_eq!(asked("song deleted", "confirmed", &[]), (false, false));
    assert_eq!(asked("cover", "planned", &[]), (true, false));
  }

  #[test]
  fn a_change_knows_what_it_is_about() {
    let of = |what: &str| Change::read(&entry(what, "sent")).item;

    assert_eq!(of("title"), Some(Item::Song(SongId(7))));
    assert_eq!(of("love of album"), Some(Item::Album(SongId(7))));
    assert_eq!(of("playlist name"), Some(Item::Playlist(PlaylistId(7))));
    assert_eq!(
      of("added from Apple Music: playlist"),
      Some(Item::Playlist(PlaylistId(7)))
    );
    assert_eq!(of("pins: pin"), None);
  }

  #[test]
  fn a_change_in_words() {
    let bytes = Bytes {
      code: "asyr".into(),
      old: vec![0, 0],
      new: Some(vec![7, 0xcb]),
      after: None,
    };
    let change = Change::read(&Entry::new("year", 7, "One", vec![bytes]));

    assert_eq!(change.to_string(), r#"One: year "" -> "1995""#);
    assert_eq!(change.field(), Some(Field::Year));
  }
}
