//! Link uploaded songs to an album of Apple's catalog, so that their library album gets its release
//! date, genre and texts, and the apps can load the rest (copyright line, "Show Complete Album").
//!
//! There is no field for it. The server looks for a cover by album title and album artist when a
//! song has none of its own, and what it finds also links the song. The link then stays with the
//! song whatever it is called and whatever cover it gets. So: own cover off, catalog names in,
//! wait, own names and cover back. No way to take a link away was found, only to replace it by
//! another. Hence it goes song by song.

use crate::error::fault;
use crate::media::files::Found;
use crate::net::catalog::Catalog;
use crate::net::client::{List, StoreClient, Track, listed};
use crate::net::courier::{Courier, Image};
use crate::ops::artwork;
use crate::ops::edits::{self, Listing, Sending};
use crate::ops::history::{self, Change, Entry, Run, Verdict};
use crate::ops::undo;
use crate::ops::upload::album_artist;
use crate::plan::Stage;
use crate::signer::blocking;
use crate::wire::body::Spec;
use crate::wire::daap::{self, Node};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What the journal calls a song that is done.
pub const LINK: &str = "link";
const PLAN: &str = "link.json";

/// What is missing on an album page whose catalog album is withdrawn: the apps load these from the
/// catalog.
const MISSING: &str = "the copyright line, the description, the editor's notes and Show Full Album will be missing; the release date does come along";

/// A song that had no cover of its own may get Apple's, and with it another number of covers.
const COVER_CODES: [&str; 2] = ["aeCT", "asac"];

/// What to link to. Kept beside the journal, so that a broken run can go on.
pub struct Goal {
  /// The catalog album's title, exactly as the catalog spells it.
  pub title: String,
  /// The album artist as the catalog spells it.
  pub artist: String,
  /// Take this catalog album id as right, although its name differs or cannot be looked up.
  pub accept: Option<u64>,
  pub songs: Vec<u32>,
}

/// What linking needs.
pub struct Linker<'a> {
  pub cli: &'a StoreClient,
  pub sending: &'a Sending,
  /// Needed to put covers back on.
  pub courier: Option<&'a Courier>,
  pub catalog: &'a Catalog,
}

/// What a run would do, found without changing anything.
#[derive(Debug)]
pub struct Preview {
  /// Songs whose own cover comes off and goes back on.
  pub own_covers: usize,
  /// Songs without one, which get and keep Apple's.
  pub bare: usize,
  /// Album artists with a sort name, which Apple may take off on the way; it is put back.
  pub sort_names: Vec<(String, String)>,
  /// Whether the store offers such an album today. None with `Goal::accept`.
  pub offered: Option<String>,
}

/// A song, its album artist, and its sort name for that: Apple keeps one for all songs of an album
/// artist, and a song that comes to another artist and back carries its own, or none, to all of
/// them.
type Sorts = Vec<(u32, String, String)>;

/// The sort names of every album artist a run touches; nothing if there are none that could get
/// lost.
fn sorts(items: &[Node], goal: &Goal) -> Result<Sorts> {
  let rows = listed(items);
  let id = |r: &[Node]| daap::find_u32(r, "miid").unwrap_or(0);

  let mut artists: Vec<String> = rows
    .iter()
    .filter(|r| goal.songs.contains(&id(r)))
    .map(|r| album_artist(r))
    .collect();
  artists.push(goal.artist.clone());

  let all: Sorts = rows
    .iter()
    .map(|r| (id(r), album_artist(r), text(r, "assl")))
    .filter(|s| artists.contains(&s.1))
    .collect();
  if let Some((_, artist, _)) = all
    .iter()
    .find(|a| all.iter().any(|b| a.1 == b.1 && a.2 != b.2))
  {
    bail!(fault!(
      Invalid,
      "the songs by {artist:?} have different sort names for the album artist, and linking would give all of them the same. Set one first. Nothing was sent"
    ));
  }

  Ok(if all.iter().all(|s| s.2.is_empty()) {
    vec![]
  } else {
    all
  })
}

/// Letters and digits only. Unlike for songs, "(Deluxe)" and the like count: they name another
/// album.
fn plain(s: &str) -> String {
  s.chars()
    .filter(|c| c.is_alphanumeric())
    .flat_map(char::to_lowercase)
    .collect()
}

fn text(row: &[Node], code: &str) -> String {
  daap::find_str(row, code).unwrap_or_default()
}

/// The catalog album that the library's album `ajAi` is linked to; 0 for none.
fn linked(albums: &[Node], album: &str) -> u64 {
  listed(albums)
    .into_iter()
    .find(|g| text(g, "ajAi") == album)
    .map_or(0, |g| daap::find_u64(g, "aePI"))
}

/// The copy of the cover a song has now.
fn kept(history: &Path, t: &Track) -> Result<PathBuf> {
  let path = history::cover(history, t.artwork_token.as_bytes()).ok_or_else(|| {
    fault!(NotFound,
      "there is no copy of the cover of {} {}, so it could not be put back. Give the files the songs came from. Nothing was sent",
      t.miid, t.title
    )
  })?;
  ensure!(
    Image::load(&path)?
      .sha256_hex()
      .eq_ignore_ascii_case(&t.artwork_token),
    fault!(
      Storage,
      "the copy in {} is damaged; nothing was sent",
      path.display()
    )
  );

  Ok(path)
}

fn songs_of<'a>(tracks: &'a [Track], goal: &Goal) -> Result<Vec<&'a Track>> {
  ensure!(
    !goal.title.trim().is_empty() && !goal.artist.trim().is_empty(),
    fault!(Invalid, "the album and its artist must not be empty")
  );

  let songs: Vec<&Track> = goal
    .songs
    .iter()
    .map(|id| {
      tracks
        .iter()
        .find(|t| t.miid == *id)
        .ok_or_else(|| fault!(NotFound, "song {id} is not in this library"))
    })
    .collect::<Result<_>>()?;
  ensure!(!songs.is_empty(), fault!(Invalid, "which songs?"));

  for t in &songs {
    ensure!(
      t.has_audio && t.matched.is_none() && t.catalog_album.is_none(),
      fault!(
        Invalid,
        "{} {} is not an upload of yours, so Apple decides its album; nothing was sent",
        t.miid,
        t.title
      )
    );
  }

  let named = |t: &Track| {
    t.album.to_lowercase() == goal.title.to_lowercase()
      && t.album_artist.to_lowercase() == goal.artist.to_lowercase()
  };

  if let Some(t) = tracks
    .iter()
    .find(|t| named(t) && !goal.songs.contains(&t.miid))
  {
    bail!(fault!(
      Invalid,
      "the library already has an album {:?} by {:?} with {} {} in it. The songs would mix with it for a moment, and its link could be taken for theirs. Nothing was sent",
      goal.title,
      goal.artist,
      t.miid,
      t.title
    ));
  }

  Ok(songs)
}

/// Covers found in the songs' own files that are exactly the ones in the library.
fn covers_in(files: &[PathBuf], own: &[&Track]) -> Result<Vec<Image>> {
  if files.is_empty() {
    return Ok(vec![]);
  }

  let found = blocking(|| Found::load(files)?.covers(None))?;

  Ok(
    found
      .into_iter()
      .map(|c| c.image)
      .filter(|i| {
        own
          .iter()
          .any(|t| t.artwork_token.eq_ignore_ascii_case(&i.sha256_hex()))
      })
      .collect(),
  )
}

enum Picked {
  Right(u64, String),
  /// Why it is not, or may not be, the album asked for.
  Doubt(String),
}

impl Linker<'_> {
  pub fn courier(&self) -> Result<&Courier> {
    self
      .courier
      .ok_or_else(|| fault!(Invalid, "covers need an `Identity`"))
  }

  /// Does the store offer such an album today? Apple also links to albums it has withdrawn.
  async fn offered(&self, goal: &Goal) -> String {
    let all = match self.catalog.albums_like(&goal.title, &goal.artist).await {
      Ok(all) => all,
      Err(e) => return format!("could not look whether the store offers this album: {e:#}"),
    };

    let editions = all
      .iter()
      .filter(|a| plain(&a.title) == plain(&goal.title) && plain(&a.artist) == plain(&goal.artist))
      .map(|a| format!("{} songs, {}", a.songs, a.rating))
      .reduce(|a, b| format!("{a}; {b}"));

    match editions {
      Some(editions) => format!(
        "offered in the store ({editions}). Should Apple pick an older, withdrawn edition instead, this stops after the first song"
      ),
      None => format!(
        "WARNING: a search of the store finds no album by exactly this title and artist. Apple may still link to one that is no longer offered; then {MISSING}"
      ),
    }
  }

  /// Everything `run` would check before it sends anything. The link cannot be removed again, only
  /// replaced, so show this first.
  pub async fn preview(&self, lib: &Listing, goal: &Goal, files: &[PathBuf]) -> Result<Preview> {
    let tracks = Track::list(&lib.items);
    let songs = songs_of(&tracks, goal)?;
    let own: Vec<&Track> = songs
      .iter()
      .copied()
      .filter(|t| t.has_custom_artwork())
      .collect();

    let mut sort_names: Vec<(String, String)> = sorts(&lib.items, goal)?
      .into_iter()
      .filter(|s| !s.2.is_empty())
      .map(|s| (s.1, s.2))
      .collect();
    sort_names.sort();
    sort_names.dedup();

    let offered = match goal.accept {
      Some(_) => None,
      None => Some(self.offered(goal).await),
    };

    let sources = covers_in(files, &own)?;

    for t in &own {
      if !sources
        .iter()
        .any(|i| i.sha256_hex().eq_ignore_ascii_case(&t.artwork_token))
      {
        kept(&self.sending.history, t)?;
      }
    }

    Ok(Preview {
      own_covers: own.len(),
      bare: songs.len() - own.len(),
      sort_names,
      offered,
    })
  }

  /// Link the songs. CANNOT be taken back, only replaced by another link. Names and covers are
  /// changed for a moment and put back. `files` are the songs' own files or folders, for covers
  /// there is no copy of.
  pub async fn run(&self, goal: &Goal, files: &[PathBuf]) -> Result<()> {
    let lib = Listing::read(self.cli).await?;
    let tracks = Track::list(&lib.items);
    let songs = songs_of(&tracks, goal)?;
    let own: Vec<&Track> = songs
      .iter()
      .copied()
      .filter(|t| t.has_custom_artwork())
      .collect();
    let was = sorts(&lib.items, goal)?;

    // Everything a cover needs is checked before the first one comes off.
    let history = &self.sending.history;

    for i in &covers_in(files, &own)? {
      history::keep_cover(history, &i.sha256_hex(), &i.bytes)?;
    }

    for t in &own {
      kept(history, t)?;
    }

    let mut run = Run::begin(history, self.cli, &lib.items).await?;
    run.linking = true;

    let plan = |sorts: &Sorts| {
      json!({
        "title": goal.title,
        "artist": goal.artist,
        "accept": goal.accept,
        "songs": goal.songs,
        "sorts": sorts,
      })
    };

    run.keep(PLAN, &plan(&was))?;
    log::info!(
      "run {}: if this breaks off, resume it to go on, or undo it to put names and covers back",
      run.id
    );

    // The server shows links by album, not by song. Alone in the target album, each song's own
    // link can be seen.
    let mut id = None;

    for (n, song) in songs.iter().enumerate() {
      self.cli.progress(Stage::Linking, n, songs.len());
      log::info!("[{}/{}] {} ({})", n + 1, songs.len(), song.title, song.miid);
      id = Some(self.pass(goal, song, &mut run, id, &was).await?);
    }

    let id = id.context("no songs")?;
    self.finish(&lib, goal, id).await?;

    // All is as it was. What the user changes from here on is not for an undo to take back.
    run.keep(PLAN, &plan(&vec![]))?;
    self.cli.progress(Stage::Linking, songs.len(), songs.len());

    Ok(())
  }

  /// One song through all the steps. Whatever happens in the middle, names and covers go back.
  async fn pass(
    &self,
    goal: &Goal,
    song: &Track,
    run: &mut Run,
    sure: Option<u64>,
    was: &Sorts,
  ) -> Result<u64> {
    let from = run.entries.len();

    let found = self.look(goal, song, run, sure).await;

    let back = match self.back(song, run, from).await {
      Ok(()) => self.mend(was, Some(run)).await,
      e => e,
    };

    let how = format!(
      "undo run {} to try again to put names and covers back",
      run.id
    );

    let (id, name) = match (found, back) {
      (Ok(Picked::Right(id, name)), Ok(())) => (id, name),
      (Ok(Picked::Doubt(why)), Ok(())) => bail!(fault!(
        Unverified,
        "{why}\nNames and covers are back as they were. The songs after this one were not touched."
      )),
      (Err(e), Ok(())) => return Err(e.context("stopped; names and covers are back as they were")),
      (Ok(Picked::Doubt(why)), Err(e)) => {
        return Err(e.context(format!(
          "{why}\nand names or covers are NOT all back; {how}"
        )));
      }
      (Ok(_), Err(e)) => {
        return Err(e.context(format!(
          "linked, but names or covers are NOT all back; {how}"
        )));
      }
      (Err(first), Err(e)) => {
        return Err(e.context(format!(
          "{first:#}\nand names or covers are NOT all back; {how}"
        )));
      }
    };

    log::info!("linked to catalog album {id}{name}");
    run.plan_all(
      vec![Entry::new(LINK, song.miid, &song.title, vec![])],
      0,
      "confirmed",
    )?;

    Ok(id)
  }

  /// Cover off, catalog names in, and see what the server found.
  async fn look(
    &self,
    goal: &Goal,
    song: &Track,
    run: &mut Run,
    sure: Option<u64>,
  ) -> Result<Picked> {
    if song.has_custom_artwork() {
      artwork::take_off(self.cli, &[song], run).await?;
    }

    let lib = Listing::read(self.cli).await?;
    let rows = edits::by_id(&lib.items);
    let row = rows
      .get(&song.miid)
      .ok_or_else(|| fault!(Changed, "the song is gone"))?;
    let old = linked(
      &self.cli.list(&List::ALBUMS, None).await?,
      &text(row, "ajAi"),
    );

    let mut names = Vec::new();

    for (what, value) in [("album", &goal.title), ("albumArtist", &goal.artist)] {
      let field = Spec::named(what)?;
      names.push(Entry::new(
        what,
        song.miid,
        &song.title,
        vec![Change::of(
          row,
          field.code,
          Some(value.clone().into_bytes()),
        )],
      ));
    }

    // Sent even where nothing changes: it is the edit that makes the server look.
    edits::apply(self.cli, self.sending, &lib, names, Some(run)).await?;

    let mut id = 0;

    for attempt in 0..4 {
      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(2)).await;
      }

      let items = self.cli.items().await?;
      let rows = edits::by_id(&items);
      let row = rows
        .get(&song.miid)
        .ok_or_else(|| fault!(Changed, "the song is gone"))?;

      id = linked(
        &self.cli.list(&List::ALBUMS, None).await?,
        &text(row, "ajAi"),
      );

      if id != 0 && id != old {
        break;
      }
    }

    if id == 0 {
      return Ok(Picked::Doubt(format!(
        "Apple found no album {:?} by {:?}. Check the spelling in Apple Music.",
        goal.title, goal.artist
      )));
    }

    let before = if id == old {
      " (the link it had before, so Apple probably found nothing by this name)"
    } else {
      ""
    };

    if let Some(sure) = sure {
      return Ok(if sure == id {
        Picked::Right(id, String::new())
      } else {
        Picked::Doubt(format!(
          "Apple picked album {id} for this song, but {sure} for the first{before}"
        ))
      });
    }

    if let Some(want) = goal.accept {
      return Ok(if want == id {
        Picked::Right(id, String::new())
      } else {
        Picked::Doubt(format!(
          "Apple picked album {id}, not {want}, and this song is linked to it now{before}"
        ))
      });
    }

    Ok(match self.catalog.album(id).await {
      Err(e) => Picked::Doubt(format!(
        "Apple picked album {id} and this song is linked to it now{before}, but its name could not be looked up: {e:#}. If it is right, accept album {id}"
      )),
      Ok(None) => Picked::Doubt(format!(
        "Apple picked album {id} and this song is linked to it now{before}, but the public catalog does not list it, so its name cannot be checked, and {MISSING}. To take it anyway, accept album {id}"
      )),
      Ok(Some(a))
        if plain(&a.title) == plain(&goal.title) && plain(&a.artist) == plain(&goal.artist) =>
      {
        Picked::Right(
          id,
          format!(
            ": {:?} by {:?}, {} songs, {}",
            a.title, a.artist, a.songs, a.rating
          ),
        )
      }
      Ok(Some(a)) => Picked::Doubt(format!(
        "Apple picked another album than asked: {id} {:?} by {:?}, {} songs, and this song is linked to it now{before}. To take it anyway, accept album {id}",
        a.title, a.artist, a.songs
      )),
    })
  }

  /// Take back what this pass wrote. The names go back even if the cover does not.
  async fn back(&self, song: &Track, run: &mut Run, from: usize) -> Result<()> {
    let lib = Listing::read(self.cli).await?;
    let rows = edits::by_id(&lib.items);
    let (mut names, mut trouble) = (Vec::new(), Vec::new());
    let mut bare = false;
    let written: Vec<Entry> = run.entries[from..].to_vec();

    for e in &written {
      let of = format!("{}:{}", run.id, e.n);

      let Some(row) = rows.get(&e.song) else {
        trouble.push(format!("{} {} is gone from the library", e.song, e.title));
        continue;
      };

      match e.judge(row, false) {
        Verdict::Already => {}
        Verdict::Changed(why) => trouble.push(format!("{} {}: {why}", e.song, e.title)),
        Verdict::Restore(_) if e.what == history::COVER => {
          run.cover_undoes.insert(e.song, of);
          bare = true;
        }
        Verdict::Restore(old) => {
          let changes = old
            .into_iter()
            .map(|(c, v)| Change::of(row, &c, Some(v)))
            .collect();
          let mut entry = Entry::new(&e.what, e.song, &e.title, changes);
          entry.undoes = Some(of);
          names.push(entry);
        }
      }
    }

    // The cover first: without one, a name that Apple knows would switch the link again.
    if bare {
      // The entry's old value is what the library shows now, not the cover from before.
      let now = self.cli.tracks().await?;
      let t = now
        .iter()
        .find(|t| t.miid == song.miid)
        .ok_or_else(|| fault!(Changed, "the song is gone"))?;
      let image = Image::load(&kept(&self.sending.history, song)?)?;

      if let Err(e) = artwork::upload(self.cli, self.courier()?, &[t], &image, run).await {
        trouble.push(format!("{e:#}"));
      }
    }

    if !names.is_empty() {
      let lib = Listing::read(self.cli).await?;
      if let Err(e) = edits::apply(self.cli, self.sending, &lib, names, Some(run)).await {
        trouble.push(format!("{e:#}"));
      }
    }

    ensure!(
      trouble.is_empty(),
      fault!(Unverified, "{}", trouble.join("\n"))
    );

    Ok(())
  }

  /// Put back the sort names that got lost. One song after the other, because the server hands each
  /// on to the rest.
  async fn mend(&self, was: &Sorts, mut run: Option<&mut Run>) -> Result<()> {
    if was.is_empty() {
      return Ok(());
    }

    let mut own = None;

    for _ in 0..=was.len() {
      let lib = Listing::read(self.cli).await?;
      let rows = edits::by_id(&lib.items);
      let lost = |s: &&(u32, String, String)| {
        rows
          .get(&s.0)
          .is_some_and(|r| album_artist(r) == s.1 && text(r, "assl") != s.2)
      };

      let Some((song, artist, sort)) = was.iter().find(lost) else {
        return Ok(());
      };

      log::info!("the sort name of {artist:?} goes back to {sort:?}");

      let run = match run.as_deref_mut() {
        Some(run) => run,
        None if own.is_some() => own.as_mut().expect("just checked"),
        None => own.insert(Run::begin(&self.sending.history, self.cli, &lib.items).await?),
      };

      let row = rows[song];
      let change = Change::of(row, "assl", Some(sort.clone().into_bytes()));
      let mut entry = Entry::new("sortAlbumArtist", *song, &text(row, "minm"), vec![change]);

      // An undo must not lose it again.
      entry.undoes = Some(format!("{}:sort", run.id));
      edits::apply(self.cli, self.sending, &lib, vec![entry], Some(run)).await?;
    }

    bail!(fault!(
      Unverified,
      "the sort names of the album artists do not stay as they were"
    ))
  }

  /// The same for a run that broke off, once its names are back.
  pub async fn mend_run(&self, id: &str) -> Result<()> {
    let history = &self.sending.history;
    if !is_link(history, id) {
      return Ok(());
    }

    let plan = read_plan(history, id)?;
    // Runs from before this was kept have none.
    let was = match &plan["sorts"] {
      serde_json::Value::Null => vec![],
      v => serde_json::from_value(v.clone())?,
    };

    self.mend(&was, None).await
  }

  /// Go on with a run that broke off: what is still changed goes back first, then the songs without
  /// a link go through.
  pub async fn resume(&self, id: &str) -> Result<()> {
    let history = &self.sending.history;
    let entries = history::load(history, id)?;
    let goal = left(history, id, &entries)?;
    log::info!("{} song(s) are still to be linked", goal.songs.len());

    let lib = Listing::read(self.cli).await?;
    let back = undo::plan(history, &lib, id, &entries, false)?;
    let left: Vec<String> = back
      .left
      .iter()
      .map(|l| format!("{} {}: {}", l.entry.song, l.entry.title, l.why))
      .collect();
    undo::apply(self, &lib, back).await?;
    ensure!(
      left.is_empty(),
      fault!(
        Unverified,
        "not everything could be put back, so linking does not go on:\n  {}",
        left.join("\n  ")
      )
    );

    if goal.songs.is_empty() {
      log::info!("nothing left to link");
      return Ok(());
    }

    self.run(&goal, &[]).await
  }

  /// Every song of the library as it was, the album linked.
  async fn finish(&self, lib: &Listing, goal: &Goal, id: u64) -> Result<()> {
    let items = self.cli.items().await?;
    let (then, now) = (edits::by_id(&lib.items), edits::by_id(&items));
    let mut wrong = Vec::new();

    for (song, old) in &then {
      let Some(new) = now.get(song) else {
        wrong.push(format!("{song} {} is gone", text(old, "minm")));
        continue;
      };

      let bare = goal.songs.contains(song) && text(old, "aeCT").len() != 64;
      let mut codes: Vec<&String> = old
        .iter()
        .chain(new.iter())
        .filter_map(|n| match n {
          Node::Leaf { code, .. } => Some(code),
          _ => None,
        })
        .collect();

      codes.sort();
      codes.dedup();

      for code in codes {
        let (a, b) = (history::now(old, code), history::now(new, code));

        if !history::same(code, &a, &b) && !(bare && COVER_CODES.contains(&code.as_str())) {
          wrong.push(format!("{song} {}: {code} changed", text(old, "minm")));
        }
      }
    }

    let albums = self.cli.list(&List::ALBUMS, None).await?;

    for song in &goal.songs {
      let got = now
        .get(song)
        .map_or(0, |r| linked(&albums, &text(r, "ajAi")));
      if got != id {
        wrong.push(format!(
          "the album of {song} is linked to {got}, not {id} (another song in it may have another link)"
        ));
      }
    }

    ensure!(
      wrong.is_empty(),
      fault!(
        Unverified,
        "linked, but not everything is as it was:\n  {}",
        wrong.join("\n  ")
      )
    );
    log::info!(
      "checked: {} song(s) linked to {id}; names, covers and all other songs are as before",
      goal.songs.len()
    );

    Ok(())
  }
}

fn read_plan(history: &Path, id: &str) -> Result<serde_json::Value> {
  let path = history.join(id).join(PLAN);
  serde_json::from_slice(&std::fs::read(path)?)
    .map_err(|_| fault!(Storage, "{PLAN} of run {id} is damaged"))
}

/// What is left to link of a run that broke off.
pub fn left(history: &Path, id: &str, entries: &[Entry]) -> Result<Goal> {
  let bad = || fault!(Storage, "{PLAN} of run {id} is damaged");
  let plan = read_plan(history, id)?;
  let word = |k: &str| plan[k].as_str().map(str::to_string).ok_or_else(bad);
  let done = |song: &u32| entries.iter().any(|e| e.what == LINK && e.song == *song);

  Ok(Goal {
    title: word("title")?,
    artist: word("artist")?,
    accept: plan["accept"].as_u64(),
    songs: plan["songs"]
      .as_array()
      .ok_or_else(bad)?
      .iter()
      .filter_map(|s| s.as_u64()?.try_into().ok())
      .filter(|s| !done(s))
      .collect(),
  })
}

/// Whether songs of a linking run are still without their link.
pub fn unfinished(history: &Path, id: &str, entries: &[Entry]) -> bool {
  left(history, id, entries).is_ok_and(|goal| !goal.songs.is_empty())
}

/// The links a run would make, or why it cannot. Offline.
pub fn planned(lib: &Listing, goal: &Goal) -> Result<Vec<Entry>> {
  let tracks = Track::list(&lib.items);
  let songs = songs_of(&tracks, goal)?;

  Ok(
    songs
      .iter()
      .map(|t| Entry::new(LINK, t.miid, &t.title, vec![]))
      .collect(),
  )
}

/// Whether run `id` was a linking run.
pub fn is_link(history: &Path, id: &str) -> bool {
  history.join(id).join(PLAN).is_file()
}

/// The catalog album behind each song's library album. None if the server does not say.
pub async fn links(cli: &StoreClient, listing: &[Node]) -> Option<HashMap<u32, u64>> {
  let albums = cli.list(&List::ALBUMS, None).await.ok()?;
  let by: HashMap<String, u64> = listed(&albums)
    .into_iter()
    .map(|g| (text(g, "ajAi"), daap::find_u64(g, "aePI")))
    .collect();

  Some(
    listed(listing)
      .into_iter()
      .filter_map(|r| {
        let album = by.get(&text(r, "ajAi")).copied().unwrap_or(0);
        Some((daap::find_u32(r, "miid")?, album))
      })
      .collect(),
  )
}

/// Say which of these songs' albums got another link than before.
pub async fn report(
  cli: &StoreClient,
  before: Option<HashMap<u32, u64>>,
  songs: &[u32],
  listing: Option<&[Node]>,
) {
  let now = match listing {
    Some(items) => links(cli, items).await,
    None => match cli.items().await {
      Ok(items) => links(cli, &items).await,
      Err(_) => None,
    },
  };

  let (Some(before), Some(now)) = (before, now) else {
    cli.warn("could not check whether an album got linked".into());
    return;
  };

  let mut seen: BTreeMap<(u64, u64), Vec<u32>> = BTreeMap::new();

  for s in songs {
    let (a, b) = (
      before.get(s).copied().unwrap_or(0),
      now.get(s).copied().unwrap_or(0),
    );

    if a != b {
      seen.entry((a, b)).or_default().push(*s);
    }
  }

  for ((a, b), songs) in seen {
    let name = |id: u64| {
      if id == 0 {
        "none".to_string()
      } else {
        format!("catalog album {id}")
      }
    };

    cli.warn(format!(
      "LINK CHANGED: the album of {songs:?} was linked to {}, now to {}",
      name(a),
      name(b)
    ));
  }
}

#[cfg(test)]
mod tests {
  #[test]
  fn editions_are_other_albums() {
    assert_eq!(
      super::plain("good kid, m.A.A.d city"),
      super::plain("Good Kid M.A.A.D City")
    );
    assert_ne!(
      super::plain("DAMN."),
      super::plain("DAMN. COLLECTORS EDITION.")
    );
    assert_ne!(
      super::plain("good kid, m.A.A.d city"),
      super::plain("good kid, m.A.A.d city (Deluxe)")
    );
  }
}
