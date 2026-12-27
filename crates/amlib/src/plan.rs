//! Changes worked out in advance: look at a plan, then have the client apply it.

use crate::client::{Client, Shared};
use crate::edit::{Edit, Love};
use crate::error::{Result, fault};
use crate::history::{Change, RunId};
use crate::library::{Item, Library, PlaylistId, SongId};
use crate::net::client::{StoreClient, Track};
use crate::net::courier::Image;
use crate::ops::add::{self, CatalogItem};
use crate::ops::delete::{self, Deletion};
use crate::ops::edits::{self, Left, Sent};
use crate::ops::history::{self as journal, Entry};
use crate::ops::import::{self, Importer};
use crate::ops::keep;
use crate::ops::link::{self, Goal};
use crate::ops::marks::{self, PinAction, Shelf};
use crate::ops::playlists::{self, Action};
use crate::ops::{artwork, undo};
use crate::playlist::{NewPlaylist, PlaylistEdit};
use crate::signer::blocking;
use crate::smart::SmartRules;
use crate::upload::{MusicFiles, UploadOptions};
use anyhow::Context;
use std::fmt;
use std::path::PathBuf;

/// Changes that are ready to be sent, and what there is to know about them first.
///
/// A [`Planner`] makes one. Nothing has been sent yet: show it, or have a program look at it, and
/// then give it to [`Client::apply`]. Dropping it does nothing.
#[must_use = "a plan does nothing until `Client::apply` sends it"]
pub struct Plan {
  pub(crate) work: Work,
  /// What the plan was made from; None if it does not depend on that.
  pub(crate) library: Option<Library>,
  changes: Vec<Change>,
  notes: Vec<String>,
  skipped: Vec<Skipped>,
  risks: Vec<Risk>,
  pub(crate) accepted: Vec<Risk>,
  pub(crate) max_requests: Option<usize>,
}

/// Something that cannot be taken back, or that others will notice. A [`Plan`] with a risk is
/// refused until the risk is [accepted](Plan::accept).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Risk {
  /// Apple may link songs to albums of its catalog, which cannot be removed again. It looks up the
  /// names of uploads that have no cover of their own.
  MayLink,
  /// Others will see it: on the profile, by link and in search.
  Public,
  /// It cannot be undone, neither with this crate nor in Apple's apps.
  Permanent,
  /// A cover is lost: it was not sent from here, so there is no copy to put back. A
  /// [backup](Client::backup) made before has one.
  LosesCover,
  /// Songs are lost: they are only in this playlist and not in the library, so they go with it. If
  /// Apple has the only copy of an upload, it is gone. The [notes](Plan::notes) name them.
  LosesSongs,
}

impl fmt::Display for Risk {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Risk::MayLink => {
        "Apple may link songs to albums of its catalog, which cannot be taken away again"
      }
      Risk::Public => "others will see it, on your Apple Music profile, by link and in search",
      Risk::Permanent => "it cannot be undone",
      Risk::LosesCover => "a cover is lost, because there is no copy of it to put back",
      Risk::LosesSongs => {
        "songs are lost for good, because they are in no other playlist and not in the library"
      }
    })
  }
}

/// Something asked for that the plan leaves alone.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Skipped {
  pub change: Change,
  pub why: String,
}

impl Skipped {
  pub(crate) fn read(left: Left) -> Self {
    Self {
      change: Change::read(&left.entry),
      why: left.why,
    }
  }
}

const ONLY_THERE: &str = "songs that are only in playlists live only as long as one has them; when the last one lets go of a song, Apple deletes it for good";

/// What a plan does when it is applied.
pub(crate) enum Work {
  Nothing,
  Edit(Vec<Entry>),
  SetCovers(Vec<(Vec<u32>, Image)>),
  RemoveCovers(Vec<u32>),
  Playlists(playlists::Plan),
  Delete(Deletion),
  Add { item: CatalogItem, title: String },
  Marks(marks::Plan),
  Link { goal: Goal, files: Vec<PathBuf> },
  Upload(Box<(MusicFiles, UploadOptions)>),
  UndoSongs(undo::Plan),
  UndoAdd(add::Removal),
  Move(keep::Move),
  ResumeEdit(RunId),
  ResumeLink(RunId),
}

impl Work {
  /// Whether it can be sent to a library that someone else has changed since. Each write then looks
  /// for itself whether what it changes is still as it was.
  fn merges(&self, then: &Library, now: &Library) -> bool {
    match self {
      Work::Edit(entries) => !edits::names(entries),
      Work::UndoSongs(plan) => plan.merges(),
      Work::Marks(_) | Work::Move(_) => true,
      // It may be about to put any of them into a playlist.
      Work::Playlists(plan) => {
        plan.merges() && then.songs().iter().all(|s| now.song(s.id).is_some())
      }
      _ => false,
    }
  }
}

impl Plan {
  /// Every change, in the order it will be made. An upload lists its songs.
  pub fn changes(&self) -> &[Change] {
    &self.changes
  }

  /// Whether there is nothing to do, because everything is as it should be already.
  pub fn is_empty(&self) -> bool {
    matches!(self.work, Work::Nothing)
  }

  /// What Apple will do along with it, and other things worth telling a person.
  pub fn notes(&self) -> &[String] {
    &self.notes
  }

  /// What was asked for and will not be done, such as undoing something that was changed again.
  pub fn skipped(&self) -> &[Skipped] {
    &self.skipped
  }

  /// The risks that have to be [accepted](Self::accept) and were not yet.
  pub fn risks(&self) -> Vec<Risk> {
    self
      .risks
      .iter()
      .copied()
      .filter(|r| !self.accepted.contains(r))
      .collect()
  }

  /// Go ahead in spite of a risk. Accepting one that the plan does not have changes nothing.
  pub fn accept(mut self, risk: Risk) -> Self {
    self.accepted.push(risk);
    self
  }

  /// Stop an edit of many songs after this many requests, to look at the result. What was not sent
  /// is counted in [`Outcome::remaining`], and [`Client::resume`] goes on with it. Other plans do
  /// not stop.
  pub fn max_requests(mut self, n: usize) -> Self {
    self.max_requests = Some(n);
    self
  }

  /// A plan of these writes; it does nothing if there are none.
  fn new<'a>(work: Work, entries: impl IntoIterator<Item = &'a Entry>) -> Self {
    let changes: Vec<Change> = entries.into_iter().map(Change::read).collect();

    Self {
      work: if changes.is_empty() {
        Work::Nothing
      } else {
        work
      },
      library: None,
      changes,
      notes: Vec::new(),
      skipped: Vec::new(),
      risks: Vec::new(),
      accepted: Vec::new(),
      max_requests: None,
    }
  }

  fn nothing() -> Self {
    Self::new(Work::Nothing, [])
  }

  /// Refuse to send it once the library is no longer this one.
  fn from(mut self, library: &Library) -> Self {
    self.library = Some(library.clone());
    self
  }

  fn noting(mut self, notes: impl IntoIterator<Item = String>) -> Self {
    for note in notes {
      if !self.notes.contains(&note) {
        self.notes.push(note);
      }
    }

    self
  }

  fn skipping(mut self, left: impl IntoIterator<Item = Left>) -> Self {
    self.skipped.extend(left.into_iter().map(Skipped::read));
    self
  }

  fn risking(mut self, risk: Risk, really: bool) -> Self {
    if really && !self.is_empty() {
      self.risks.push(risk);
    }

    self
  }

  fn edit(library: &Library, entries: Vec<Entry>) -> Self {
    let link = !edits::at_risk(library.items(), &entries).is_empty();

    Self::new(Work::Edit(vec![]), &entries)
      .filled(Work::Edit(entries))
      .from(library)
      .risking(Risk::MayLink, link)
  }

  /// Put in what was only borrowed for `new`.
  fn filled(mut self, work: Work) -> Self {
    if !self.is_empty() {
      self.work = work;
    }

    self
  }

  fn playlists(library: &Library, mut plan: playlists::Plan) -> Self {
    let (public, cover) = (plan.makes_public(), plan.loses_photo);
    let songs = !plan.loses_songs.is_empty();
    let notes = std::mem::take(&mut plan.notes);
    let out = Self::new(Work::Edit(vec![]), &plan.entries);

    out
      .filled(Work::Playlists(plan))
      .from(library)
      .noting(notes)
      .risking(Risk::Public, public)
      .risking(Risk::LosesCover, cover)
      .risking(Risk::LosesSongs, songs)
  }

  fn moved(library: &Library, songs: keep::Move) -> Self {
    let note = songs.is_out().then(|| ONLY_THERE.to_string());
    let out = Self::new(Work::Edit(vec![]), songs.entries());
    let note = note.filter(|_| !out.is_empty());

    out.filled(Work::Move(songs)).from(library).noting(note)
  }

  pub(crate) fn allows(&self, risk: Risk) -> bool {
    self.accepted.contains(&risk)
  }
}

impl fmt::Debug for Plan {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Plan")
      .field("changes", &self.changes)
      .field("notes", &self.notes)
      .field("skipped", &self.skipped)
      .field("risks", &self.risks())
      .finish_non_exhaustive()
  }
}

impl fmt::Display for Plan {
  /// The changes, notes and risks, a line each.
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    if self.is_empty() {
      writeln!(f, "nothing to change")?;
    }

    for change in &self.changes {
      writeln!(f, "{change}")?;
    }

    for skipped in &self.skipped {
      writeln!(f, "left alone: {} ({})", skipped.change, skipped.why)?;
    }

    for note in &self.notes {
      writeln!(f, "note: {note}")?;
    }

    for risk in self.risks() {
      writeln!(f, "risk: {risk}")?;
    }

    Ok(())
  }
}

/// How applying a [`Plan`] went.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Outcome {
  /// The runs it was recorded as, to undo or resume. There is none if there was nothing to do, and
  /// rarely more than one.
  pub runs: Vec<RunId>,
  /// How many songs were not sent because of [`Plan::max_requests`].
  pub remaining: usize,
  /// What was not sent after all, because someone else changed the same thing before its turn came:
  /// this field of this song, or this love. Their value stays.
  pub skipped: Vec<Skipped>,
  /// What a person should know now, such as a song that Apple may have matched wrongly.
  pub warnings: Vec<String>,
}

impl Outcome {
  /// The last run.
  pub fn run(&self) -> Option<&RunId> {
    self.runs.last()
  }
}

/// How far applying a plan has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
  pub stage: Stage,
  pub done: usize,
  pub total: usize,
}

/// What a plan is busy with. An upload goes through several.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Stage {
  /// Fields, counted in songs.
  Editing,
  /// Covers, counted in songs.
  Covers,
  /// Audio, counted in songs.
  Uploading,
  /// Linking to an album, counted in songs.
  Linking,
  /// Playlists, counted in requests.
  Playlists,
  /// Love and pins, counted in changes.
  Marks,
}

/// Works out changes to a [`Library`], without making them.
///
/// Get one from [`Client::plan`]. The methods that are not `async` work offline; the others ask
/// Apple something, and change nothing either.
#[derive(Debug)]
pub struct Planner<'a> {
  pub(crate) client: &'a Client,
  pub(crate) library: &'a Library,
}

impl Planner<'_> {
  /// Change fields of songs. Songs that have the new values already are left out.
  pub fn edit(&self, songs: impl IntoIterator<Item = SongId>, edit: &Edit) -> Result<Plan> {
    edit.check()?;
    let plan = edits::plan(&self.library.listing()?, &ids(songs), edit)?;

    Ok(Plan::edit(self.library, plan.entries).noting(plan.notes))
  }

  /// Give songs a cover.
  pub fn set_cover(&self, songs: impl IntoIterator<Item = SongId>, cover: &Image) -> Result<Plan> {
    self.covers(vec![(ids(songs), cover.clone())])
  }

  /// Take the songs' own covers off. A song that is linked to an album of Apple's catalog then
  /// shows Apple's.
  pub fn remove_cover(&self, songs: impl IntoIterator<Item = SongId>) -> Result<Plan> {
    self.library.listing()?;

    let tracks = Track::list(self.library.items());
    let targets: Vec<&Track> = artwork::pick(&tracks, &ids(songs))?
      .into_iter()
      .filter(|t| t.has_custom_artwork())
      .collect();
    let entries: Vec<Entry> = targets.iter().map(|t| artwork::planned(t, "")).collect();
    let songs = targets.iter().map(|t| t.miid).collect();

    Ok(
      Plan::new(Work::RemoveCovers(songs), &entries)
        .from(self.library)
        .risking(
          Risk::MayLink,
          artwork::check_removal(&targets, false).is_err(),
        )
        .risking(Risk::LosesCover, self.loses_cover(&targets)),
    )
  }

  /// Put Apple's covers back on songs that are linked to albums of its catalog. This downloads
  /// them. Songs that show Apple's cover already are left out.
  pub async fn restore_cover(&self, songs: impl IntoIterator<Item = SongId>) -> Result<Plan> {
    self.library.listing()?;

    let (library, songs) = (self.library.clone(), ids(songs));
    let covers = self
      .client
      .task(move |shared| async move {
        let tracks = Track::list(library.items());
        let targets = artwork::pick(&tracks, &songs)?;
        let mut covers = Vec::new();

        for original in artwork::originals(&shared.catalog, &targets).await? {
          let bytes = shared.catalog.download(original.url).await?;
          let songs = original.songs.iter().map(|t| t.miid).collect();
          covers.push((songs, Image::read(bytes)?));
        }

        Ok(covers)
      })
      .await?;

    if covers.is_empty() {
      return Ok(Plan::nothing());
    }

    self.covers(covers)
  }

  fn covers(&self, covers: Vec<(Vec<u32>, Image)>) -> Result<Plan> {
    self.library.listing()?;
    self.client.shared.identity()?;

    let tracks = Track::list(self.library.items());
    let (mut entries, mut todo, mut targets) = (Vec::new(), Vec::new(), Vec::new());

    for (songs, image) in covers {
      let token = image.sha256_hex().to_lowercase();
      let songs: Vec<&Track> = artwork::pick(&tracks, &songs)?
        .into_iter()
        .filter(|t| !t.artwork_token.eq_ignore_ascii_case(&token))
        .collect();

      if songs.is_empty() {
        continue;
      }

      entries.extend(songs.iter().map(|t| artwork::planned(t, &token)));
      todo.push((songs.iter().map(|t| t.miid).collect(), image));
      targets.extend(songs);
    }

    Ok(
      Plan::new(Work::SetCovers(todo), &entries)
        .from(self.library)
        .risking(Risk::LosesCover, self.loses_cover(&targets)),
    )
  }

  fn loses_cover(&self, targets: &[&Track]) -> bool {
    !artwork::unrecoverable(&self.client.shared.history, targets).is_empty()
  }

  /// Make a playlist or folder. For a smart one, the [notes](Plan::notes) say how many songs fit its
  /// rules now.
  pub fn create_playlist(&self, new: NewPlaylist) -> Result<Plan> {
    let note = new.rules().map(|r| self.matching(r)).transpose()?;

    Ok(self.playlists(new.action())?.noting(note))
  }

  /// Change a playlist or folder.
  pub fn edit_playlist(&self, id: PlaylistId, edit: PlaylistEdit) -> Result<Plan> {
    if matches!(edit, PlaylistEdit::SetPhoto(_)) {
      self.client.shared.identity()?;
    }

    let note = match &edit {
      PlaylistEdit::SetRules(rules) => Some(self.matching(rules)?),
      _ => None,
    };

    Ok(self.playlists(edit.action(id))?.noting(note))
  }

  fn matching(&self, rules: &SmartRules) -> Result<String> {
    let (fit, all) = (
      self.library.matching(rules)?.len(),
      self.library.songs().len(),
    );
    let picks = rules.limit.map_or(String::new(), |(n, _)| {
      format!(", and each device picks up to {n} of them by itself")
    });

    let phone = match self.library.matching_on_iphone(rules)?.len() {
      n if n == fit => String::new(),
      n => {
        format!(
          "; an iPhone finds {n}, as it reads an empty composer or disc number in another way"
        )
      }
    };

    Ok(format!(
      "{fit} of {all} songs fit these rules now{picks}{phone}"
    ))
  }

  /// Delete a playlist or an empty folder. Its songs stay in the library, but for those that were
  /// never in it and are in no other playlist: see [`Risk::LosesSongs`]. Undoing this makes a new
  /// playlist with another id.
  pub fn delete_playlist(&self, id: PlaylistId) -> Result<Plan> {
    self.playlists(Action::Delete(id.0))
  }

  fn playlists(&self, action: Action) -> Result<Plan> {
    let plan = playlists::prepare(
      &self.client.shared.history,
      &self.library.listing()?,
      self.library.lists(),
      action,
    )?;

    Ok(Plan::playlists(self.library, plan))
  }

  /// Delete a song from the library for good, and from its playlists. If Apple has the only copy of
  /// an upload, it is lost. This always has [`Risk::Permanent`].
  pub fn delete_song(&self, id: SongId) -> Result<Plan> {
    let listing = self.library.listing()?;
    let gone = delete::describe(
      id.0,
      listing.revision,
      self.library.lists().clone(),
      listing.items,
    )?;
    let mut notes: Vec<String> = gone
      .playlists
      .iter()
      .map(|p| format!("it goes out of {p}"))
      .collect();
    notes.extend(gone.same_named.iter().map(|(id, album)| {
      format!("another entry with this title and artist stays: {id} on {album:?}")
    }));
    let entry = Entry::new(delete::DELETED, id.0, &gone.title, vec![]);

    Ok(
      Plan::new(Work::Delete(gone), [&entry])
        .from(self.library)
        .noting(notes)
        .risking(Risk::Permanent, true),
    )
  }

  /// Take songs out of the library and keep them in their playlists.
  ///
  /// From then on such a song lives only as long as an ordinary or Genius playlist has it: when the
  /// last one lets go of it, Apple deletes it for good, which has [`Risk::LosesSongs`]. Everything
  /// about it stays and can be edited, only the date added is hidden until it is
  /// [put back](Self::put_into_library).
  ///
  /// Each song has to be an upload or from Apple Music, and in an ordinary playlist. It works for
  /// accounts that do not add songs of playlists to the library, which is a setting in Music; this
  /// asks Apple for it.
  pub async fn take_out_of_library(&self, songs: impl IntoIterator<Item = SongId>) -> Result<Plan> {
    let songs = self.moving(true, songs)?;

    self
      .client
      .task(|shared| async move { keep::check_setting(shared.store.current_state().await?.1) })
      .await?;

    Ok(Plan::moved(self.library, songs))
  }

  /// Put songs into the library that are [only in playlists](crate::Song::only_in_playlists). They get the
  /// date added that they had before.
  pub fn put_into_library(&self, songs: impl IntoIterator<Item = SongId>) -> Result<Plan> {
    Ok(Plan::moved(self.library, self.moving(false, songs)?))
  }

  fn moving(&self, out: bool, songs: impl IntoIterator<Item = SongId>) -> Result<keep::Move> {
    let songs = ids(songs).into_iter().map(|s| (s, None));

    Ok(keep::plan(
      &self.library.listing()?,
      self.library.lists(),
      out,
      songs,
    )?)
  }

  /// Add a song, music video, album or playlist of Apple Music to the library. It needs a
  /// subscription.
  pub async fn add(&self, item: CatalogItem) -> Result<Plan> {
    add::check(&item)?;
    self.library.listing()?;

    let there = add::present(&item, self.library.items());
    let (item, title) = self
      .client
      .task(move |shared| async move {
        let title = add::title(&shared.catalog, &item).await?;
        Ok((item, title))
      })
      .await?;
    let entry = add::planned(&title);
    let note = (there > 0).then(|| format!("{there} song(s) of it are in the library already"));

    Ok(
      Plan::new(Work::Add { item, title }, [&entry])
        .from(self.library)
        .noting(note),
    )
  }

  /// Love something, dislike it, or neither.
  pub fn love(&self, item: Item, love: Love) -> Result<Plan> {
    self.marks(marks::plan_love(self.shelf()?, item, love)?)
  }

  /// Pin something to the top of the library, unpin it, or move its pin.
  pub fn pin(&self, item: Item, action: PinAction) -> Result<Plan> {
    self.marks(marks::plan_pin(self.shelf()?, item, action)?)
  }

  /// Give the songs, albums, artists and playlists the loves, and the library the pins, that they
  /// had in a library that was [saved](Library::save) before.
  ///
  /// Loves and pins given since are taken away. What is no longer in the library is
  /// [skipped](Plan::skipped), and what is new since keeps its love.
  pub fn restore_marks(&self, saved: &Library) -> Result<Plan> {
    let saved = saved.shelf().ok_or_else(|| {
      fault!(
        Invalid,
        "that library was saved without the loves of albums and artists and without the pins, so they cannot be restored from it"
      )
    })?;

    self.marks(marks::restore(self.shelf()?, saved)?)
  }

  fn shelf(&self) -> Result<Shelf<'_>> {
    self.library.listing()?;
    let shelf = self.library.shelf();

    Ok(shelf.ok_or_else(|| fault!(Invalid, "this library was read without its pins"))?)
  }

  fn marks(&self, plan: marks::Plan) -> Result<Plan> {
    Ok(Plan::marks(plan).from(self.library))
  }

  /// Link uploads to an album of Apple's catalog, which gives them its release date, copyright line
  /// and description. A link can be replaced, and never removed, so this always has
  /// [`Risk::Permanent`].
  ///
  /// The songs' names and covers are changed for a moment and put back. A cover that was not sent
  /// from here has to be found again for that, in the songs' files; see [`LinkTo::files`].
  pub async fn link(&self, songs: impl IntoIterator<Item = SongId>, to: LinkTo) -> Result<Plan> {
    self.client.shared.identity()?;

    let listing = self.library.listing()?;
    let goal = Goal {
      title: to.title,
      artist: to.artist,
      accept: to.album,
      songs: ids(songs),
    };
    let entries = link::planned(&listing, &goal)?;

    let (goal, files, found) = self
      .client
      .task(move |shared| async move {
        let sending = shared.sending(None, false);
        let linker = shared.linker(&shared.store, &sending, None);
        let found = linker.preview(&listing, &goal, &to.files).await?;

        Ok((goal, to.files, found))
      })
      .await?;

    let mut notes = vec![format!(
      "the names of all songs change for a moment, and {} cover(s) come off and go back on",
      found.own_covers
    )];
    notes.extend(found.offered);

    if found.bare > 0 {
      notes.push(format!(
        "{} song(s) without a cover get and keep Apple's",
        found.bare
      ));
    }

    notes.extend(found.sort_names.iter().map(|(artist, sort)| {
      format!("the sort name {sort:?} of {artist:?} may come off on the way, and is put back")
    }));

    Ok(
      Plan::new(Work::Link { goal, files }, &entries)
        .from(self.library)
        .noting(notes)
        .risking(Risk::Permanent, true),
    )
  }
}

fn ids(songs: impl IntoIterator<Item = SongId>) -> Vec<u32> {
  songs.into_iter().map(|s| s.0).collect()
}

/// The album of Apple's catalog that [`Planner::link`] should link songs to.
#[derive(Clone, Debug)]
pub struct LinkTo {
  title: String,
  artist: String,
  album: Option<u64>,
  files: Vec<PathBuf>,
}

impl LinkTo {
  /// An album by its title and album artist, spelled exactly as on Apple Music.
  pub fn new(title: impl Into<String>, artist: impl Into<String>) -> Self {
    Self {
      title: title.into(),
      artist: artist.into(),
      album: None,
      files: Vec::new(),
    }
  }

  /// Take the catalog album with this id as right, although its name differs or it cannot be looked
  /// up.
  pub fn album(mut self, id: u64) -> Self {
    self.album = Some(id);
    self
  }

  /// The songs' own files or folders, to find covers in that there is no copy of.
  pub fn files(mut self, paths: impl IntoIterator<Item = impl Into<PathBuf>>) -> Self {
    self.files.extend(paths.into_iter().map(Into::into));
    self
  }
}

impl Plan {
  fn marks(mut plan: marks::Plan) -> Self {
    let left = std::mem::take(&mut plan.left);

    Self::new(Work::Edit(vec![]), plan.entries())
      .filled(Work::Marks(plan))
      .skipping(left)
  }

  /// What an upload comes to.
  pub(crate) fn upload(shared: &Shared, files: MusicFiles, options: UploadOptions) -> Result<Self> {
    shared.identity()?.for_uploads()?;

    let covers = files.covers()?;
    let bare = import::bare(&files.found, &covers).len();
    let entries: Vec<Entry> = files
      .songs()
      .map(|s| Entry::new(journal::UPLOAD, 0, s.title, vec![]))
      .collect();
    let lossless = files.songs().filter(|s| s.lossless).count();

    let notes = [
      options.stays_out().then(|| ONLY_THERE.to_string()),
      (bare > 0).then(|| format!("{bare} song(s) have an album and no cover")),
      (lossless > 0).then(|| {
        format!("{lossless} lossless song(s) become AAC with the bit rate that Apple asks for")
      }),
    ];

    Ok(
      Self::new(Work::Upload(Box::new((files, options))), &entries)
        .noting(notes.into_iter().flatten())
        .risking(Risk::MayLink, bare > 0),
    )
  }
  /// What taking back a run comes to.
  pub(crate) async fn undo(shared: &Shared, undo: crate::history::Undo) -> anyhow::Result<Self> {
    let root = &shared.history;
    let (entries, id) = (undo.entries(root)?, undo.run.as_str());
    let kind = undo::kind(id, &entries)?;
    let library = Library::read(&shared.store).await?;
    let listing = library.listing()?;

    Ok(match kind {
      undo::Kind::Playlists => {
        let plan = playlists::undo(root, &listing, library.lists(), id, &entries, undo.force)?;
        Self::playlists(&library, plan)
      }
      undo::Kind::Marks => {
        let shelf = library.shelf().context("the library was just read")?;
        Self::marks(marks::undo(shelf, id, &entries, undo.force)?).from(&library)
      }
      undo::Kind::Added => match add::plan_undo(&shared.store, id, &entries, undo.force).await? {
        Some(removal) => {
          let entries = removal.entries();
          Self::new(Work::UndoAdd(removal), &entries)
            .from(&library)
            .noting(["stars, plays and edits of these entries are lost with them".into()])
        }
        None => Self::nothing(),
      },
      undo::Kind::Moved => {
        let (songs, left) = keep::undo(&listing, library.lists(), id, &entries)?;
        Self::moved(&library, songs).skipping(left)
      }
      undo::Kind::Songs => {
        let mut plan = undo::plan(root, &listing, id, &entries, undo.force)?;
        let left = std::mem::take(&mut plan.left);
        let mends = link::is_link(root, id);
        let may_link = !mends && plan.may_link(&listing);

        if plan.sends_covers() {
          shared.identity()?;
        }

        let entries = plan.entries();
        let mut out = Self::new(Work::Nothing, &entries).skipping(left);

        // A linking run may have sort names to mend although its writes are taken back already.
        if !entries.is_empty() || mends {
          out.work = Work::UndoSongs(plan);
        }

        out.from(&library).risking(Risk::MayLink, may_link)
      }
    })
  }

  /// What is still to do in a run.
  pub(crate) async fn resume(shared: &Shared, id: RunId) -> anyhow::Result<Self> {
    let entries = journal::load(&shared.history, id.as_str())?;
    delete::refuse(id.as_str(), &entries)?;
    let library = Library::read(&shared.store).await?;
    let listing = library.listing()?;

    if link::is_link(&shared.history, id.as_str()) {
      let goal = link::left(&shared.history, id.as_str(), &entries)?;
      let songs = Track::list(&listing.items);
      let entries: Vec<Entry> = songs
        .iter()
        .filter(|t| goal.songs.contains(&t.miid))
        .map(|t| Entry::new(link::LINK, t.miid, &t.title, vec![]))
        .collect();
      let mut out = Self::new(Work::Nothing, &entries);
      // Even with every song linked, names and covers may still have to go back.
      out.work = Work::ResumeLink(id);

      return Ok(out.from(&library).risking(Risk::Permanent, true));
    }

    let pending = edits::pending(&listing, &entries)?;
    let todo: Vec<Entry> = pending.todo.iter().map(|i| entries[*i].clone()).collect();
    let mut out = Self::new(Work::Nothing, &todo).skipping(pending.left);

    if !todo.is_empty() || !pending.done.is_empty() {
      out.work = Work::ResumeEdit(id);
    }

    let may_link = !edits::at_risk(&listing.items, &todo).is_empty();

    Ok(out.from(&library).risking(Risk::MayLink, may_link))
  }

  /// Send it. The client has checked that every risk is accepted.
  pub(crate) async fn send(mut self, shared: &Shared, cli: &StoreClient) -> anyhow::Result<Sent> {
    let history = &shared.history;
    let sending = shared.sending(self.max_requests, self.allows(Risk::MayLink));

    if let Some(library) = &mut self.library {
      let now = library.refresh(cli).await?;
      let same = now.says_the_same(library);
      anyhow::ensure!(
        same || self.work.merges(library, &now),
        fault!(
          Changed,
          "the library was changed elsewhere since it was read (revision {} -> {}), so nothing was sent. Read it again and make a new plan",
          library.revision().unwrap_or(0),
          now.revision().unwrap_or(0)
        )
      );

      if let Some(revision) = now.revision().filter(|_| same) {
        match &mut self.work {
          Work::Playlists(plan) => plan.at(revision),
          Work::Delete(gone) => gone.revision = revision,
          Work::UndoAdd(removal) => removal.revision = revision,
          Work::Move(songs) => songs.revision = revision,
          _ => {}
        }
      }

      *library = now;
    }

    let public = self.allows(Risk::Public);
    let listing = || {
      let library = self.library.as_ref().expect("this work has a library");
      library.listing()
    };

    match self.work {
      Work::Nothing => {}
      Work::Edit(entries) => {
        return edits::apply(cli, &sending, &listing()?, entries, None).await;
      }
      Work::SetCovers(covers) => {
        artwork::set(cli, &shared.covers()?, history, &listing()?, &covers).await?
      }
      Work::RemoveCovers(songs) => artwork::remove(cli, &sending, &listing()?, &songs).await?,
      Work::Playlists(plan) => {
        let courier = shared.covers().ok();
        playlists::apply(cli, history, plan, courier.as_ref(), public).await?
      }
      Work::Delete(gone) => delete::delete(cli, history, gone).await?,
      Work::Add { item, title } => add::add(cli, history, &item, &title).await?,
      Work::Marks(plan) => {
        let shelf = self.library.as_ref().and_then(Library::shelf);
        let shelf = shelf.context("this work has a library that was just read")?;
        let left = marks::apply(cli, history, shelf, plan).await?;

        return Ok(Sent { left, remaining: 0 });
      }
      Work::Link { goal, files } => {
        let courier = shared.covers()?;
        shared
          .linker(cli, &sending, Some(&courier))
          .run(&goal, &files)
          .await?
      }
      Work::Upload(upload) => {
        let (mut files, options) = *upload;
        let covers = blocking(|| files.covers())?;
        let options = options.prepare(&mut files.found, shared.endpoints.bag.as_deref())?;

        let importer = Importer {
          cli,
          sending: &sending,
          desktop: &shared.desktop(files.found.songs.len())?,
          covers: &shared.covers()?,
          catalog: &shared.catalog,
        };
        importer.run(files.found, &covers, &options).await?
      }
      Work::UndoSongs(plan) => {
        let listing = listing()?;
        let courier = shared.covers().ok();
        let linker = shared.linker(cli, &sending, courier.as_ref());
        return undo::apply(&linker, &listing, plan).await;
      }
      Work::UndoAdd(removal) => add::remove(cli, history, removal).await?,
      Work::Move(songs) => keep::apply(cli, history, songs).await?,
      Work::ResumeEdit(id) => return edits::resume(cli, &sending, id.as_str()).await,
      Work::ResumeLink(id) => {
        let courier = shared.covers()?;
        shared
          .linker(cli, &sending, Some(&courier))
          .resume(id.as_str())
          .await?
      }
    }

    Ok(Sent::default())
  }
}
