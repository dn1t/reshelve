//! Changes to the fields of songs: one song or many, by hand or from a snapshot.
//!
//! Every way in ends in a list of journal entries, which the caller can show before `apply`
//! records and sends them in batches. The whole plan is in the journal before the first request,
//! so a run that stops for any reason can be resumed or taken back.

use crate::edit::{Edit, Field, Restore, Value};
use crate::error::fault;
use crate::net::client::{StoreClient, Track, is_video, listed, no_video};
use crate::ops::backup::LYRICS_TOKEN;
use crate::ops::history::{self, Change, Entry, Run, Verdict, same};
use crate::ops::link;
use crate::ops::upload::album_artist;
use crate::plan::Stage;
use crate::wire::body::{self, ChangeTracks, Form, Spec, TrackEdit};
use crate::wire::daap::{self, Node};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How many songs an error message names.
const SHOWN: usize = 40;

/// The songs at one revision.
#[derive(Clone)]
pub struct Listing {
  pub revision: u32,
  pub items: Arc<Vec<Node>>,
}

impl Listing {
  pub async fn read(cli: &StoreClient) -> Result<Listing> {
    // The revision first: anything that changes from here on makes it move.
    let revision = cli.current_revision().await?;
    let items = cli.items().await?;
    ensure!(
      listed(&items).len() as u64 >= daap::find_u64(&items, "mtco"),
      "the server did not list all songs; nothing was sent"
    );

    Ok(Listing {
      revision,
      items: items.into(),
    })
  }
}

/// The entries of a listing by song id.
pub fn by_id(listing: &[Node]) -> HashMap<u32, &[Node]> {
  listed(listing)
    .into_iter()
    .filter_map(|it| Some((daap::find_u32(it, "miid")?, it)))
    .collect()
}

/// What an edit comes to. Nothing has been sent.
#[derive(Debug)]
pub struct Plan {
  pub entries: Vec<Entry>,
  /// Things the server will do that the user may not expect.
  pub notes: Vec<String>,
}

/// A field and the bytes for its codes: its own first, then perhaps its sort form.
type Values = Vec<(&'static Spec, Vec<(&'static str, Vec<u8>)>)>;

/// The changes of a field, and with stars the mark that says who gave them.
pub fn with_status(row: &[Node], field: &Spec, mut changes: Vec<Change>) -> Vec<Change> {
  let Some(new) = changes.first().and_then(|c| c.new.clone()) else {
    return changes;
  };

  let code = match field.name {
    "albumStars" => body::ALBUM_STATUS,
    // The server cannot be made to drop this one again, so it is touched only where it says otherwise.
    "stars" if history::now(row, body::SONG_STATUS) == [body::COMPUTED] => body::SONG_STATUS,
    _ => return changes,
  };

  let status = if new.iter().all(|b| *b == 0) {
    body::COMPUTED
  } else {
    1
  };

  changes.push(Change::of(row, code, Some(vec![status])));
  changes
}

fn wanted_values(set: &[(Field, Value)]) -> Result<Values> {
  let mut out: Values = Vec::new();

  for (field, value) in set {
    ensure!(
      !out.iter().any(|(f, _)| f.name == field.name()),
      fault!(Invalid, "{field} is given twice")
    );
    out.push((
      field.spec(),
      vec![(field.spec().code, value.encode(*field)?)],
    ));
  }

  Ok(out)
}

/// The songs meant, in order.
fn chosen<'a>(ids: &[u32], listing: &'a [Node]) -> Result<Vec<(u32, &'a [Node])>> {
  ensure!(!ids.is_empty(), fault!(Invalid, "which songs?"));
  let rows = by_id(listing);
  let mut seen = HashSet::new();

  ids
    .iter()
    .map(|&id| {
      ensure!(seen.insert(id), fault!(Invalid, "song {id} is given twice"));
      let row = rows
        .get(&id)
        .ok_or_else(|| fault!(NotFound, "track {id} is not in this library"))?;
      ensure!(
        !is_video(row),
        no_video(&daap::find_str(row, "minm").unwrap_or_default())
      );

      Ok((id, *row))
    })
    .collect()
}

/// The values from a snapshot, for the songs that are still the same ones.
fn from_snapshot(restore: &Restore) -> impl Fn(u32, &[Node]) -> Result<Values> + use<> {
  let old = restore.from.items();
  let fields: Vec<&'static Spec> = restore.fields.iter().map(|f| f.spec()).collect();
  let rows: HashMap<u32, Vec<Node>> = by_id(old)
    .into_iter()
    .map(|(id, row)| (id, row.to_vec()))
    .collect();

  move |id: u32, now: &[Node]| {
    let old = rows
      .get(&id)
      .ok_or_else(|| fault!(NotFound, "song {id} is not in the snapshot"))?;

    for (code, what) in [("mper", "identity"), ("astm", "length")] {
      let (a, b) = (history::now(old, code), history::now(now, code));
      ensure!(
        a.is_empty() || b.is_empty() || a == b,
        fault!(
          Invalid,
          "song {id} has another {what} than in the snapshot, so it may not be the same song"
        )
      );
    }

    Ok(
      fields
        .iter()
        .map(|f| {
          let mut v = vec![(f.code, history::now(old, f.code))];

          if let Some(width) = f.form.width() {
            if v[0].1.is_empty() {
              v[0].1 = vec![0; width]; // not listed is 0
            }
          } else if let Some(sort) = f
            .partner
            .filter(|s| !same(s, &history::now(old, s), &history::now(now, s)))
          {
            v.push((sort, history::now(old, sort)));
          }

          (*f, v)
        })
        .collect(),
    )
  }
}

/// Work out what an edit of these songs would change. Offline.
pub fn plan(lib: &Listing, ids: &[u32], edit: &Edit) -> Result<Plan> {
  let set = wanted_values(&edit.set)?;
  let mut replace: Vec<(&'static Spec, &str, &str)> = Vec::new();

  for r in &edit.replace {
    let field = r.field.spec();
    ensure!(
      field.form == Form::Text,
      fault!(
        Invalid,
        "replacing works on text fields, not {}",
        field.name
      )
    );
    ensure!(
      !r.old.is_empty(),
      fault!(Invalid, "replacing needs some text to look for")
    );
    ensure!(
      !set.iter().any(|(f, _)| f.name == field.name)
        && !replace.iter().any(|(f, ..)| f.name == field.name),
      fault!(Invalid, "{} is given twice", field.name)
    );

    replace.push((field, &r.old, &r.new));
  }

  let clash = |(f, _): &(&Spec, Vec<_>)| ["trackNumber", "trackCount"].contains(&f.name);
  ensure!(
    !edit.number_tracks || !set.iter().any(clash),
    fault!(Invalid, "numbering sets trackNumber and trackCount itself")
  );
  let restore = edit.restore.as_ref().map(from_snapshot);

  let mut songs = chosen(ids, &lib.items)?;
  let picked: HashSet<u32> = songs.iter().map(|s| s.0).collect();
  let given = |name: &str| set.iter().any(|(f, _)| f.name == name);

  if given("albumStars") {
    // They are kept on every song of the album, each on its own.
    let on = |row: &[Node]| history::now(row, "ajAi");
    let albums: HashSet<Vec<u8>> = songs
      .iter()
      .map(|(_, row)| on(row))
      .filter(|a| !a.is_empty())
      .collect();
    ensure!(
      !albums.is_empty(),
      fault!(Invalid, "these songs are on no album")
    );

    let mut more: Vec<_> = by_id(&lib.items)
      .into_iter()
      .filter(|(id, row)| !picked.contains(id) && !is_video(row) && albums.contains(&on(row)))
      .collect();
    more.sort_by_key(|(id, _)| *id);
    songs.extend(more);
  }

  let mut notes = Vec::new();

  for (field, _) in &set {
    if let (Form::Text, Some(partner)) = (field.form, field.partner)
      && !set.iter().any(|(f, _)| f.code == partner)
    {
      notes.push(format!(
        "the sort form of {} is not sent; Apple's client sends both",
        field.name
      ));
    }
  }

  if given("sortAlbumArtist") {
    notes.push(
      "the server gives sortAlbumArtist to every song with the same album artist, not only the chosen ones"
        .into(),
    );
  }

  if let Some((_, v)) = set.iter().find(|(f, _)| f.name == "albumArtist")
    && !given("sortAlbumArtist")
  {
    let to = String::from_utf8_lossy(&v[0].1).into_owned();
    let rows = by_id(&lib.items);

    if let Some(has) = rows
      .values()
      .filter(|it| album_artist(it) == to)
      .filter_map(|it| daap::find_str(it, "assl"))
      .find(|s| !s.is_empty())
    {
      notes.push(format!(
        "songs by {to:?} have the sort name {has:?} for the album artist, and the server probably takes it off all of them now; set sortAlbumArtist to keep it"
      ));
    }
  }

  if given("compilation") {
    notes.push(
      "the server changes compilation for every song of the album, not only the chosen ones; undo takes all of it back"
        .into(),
    );
  }

  let mut entries = Vec::new();

  for (i, (song, row)) in songs.iter().enumerate() {
    let mut values = set.clone();

    if !picked.contains(song) {
      values.retain(|(f, _)| f.name == "albumStars"); // here only for its album
    }

    for (field, old, new) in &replace {
      let now = String::from_utf8(history::now(row, field.code)).map_err(|_| {
        fault!(
          Invalid,
          "{} of song {song} is not readable text",
          field.name
        )
      })?;
      values.push((
        field,
        vec![(field.code, now.replace(old, new).into_bytes())],
      ));
    }

    // Songs pulled in for their album come after the chosen ones and are not numbered.
    if edit.number_tracks && picked.contains(song) {
      let n = |n: usize| {
        u16::try_from(n)
          .map(|n| n.to_be_bytes().to_vec())
          .map_err(|_| fault!(Invalid, "too many tracks to number"))
      };
      for (name, v) in [("trackNumber", n(i + 1)?), ("trackCount", n(picked.len())?)] {
        let field = Spec::named(name)?;
        values.push((field, vec![(field.code, v)]));
      }
    }

    if let Some(restore) = &restore {
      values.extend(restore(*song, row)?);
    }

    entries.extend(entries_for(*song, row, &values)?);
  }

  Ok(Plan { entries, notes })
}

/// The journal entries for new values of one song; none for a value it already has.
fn entries_for(song: u32, row: &[Node], values: &Values) -> Result<Vec<Entry>> {
  let title = daap::find_str(row, "minm").unwrap_or_default();
  let sent: Vec<&str> = values
    .iter()
    .flat_map(|(_, v)| v.iter().map(|(c, _)| *c))
    .collect();
  let mut out = Vec::new();
  // A sort name set for itself wins over the one that goes along with a title.
  let own = |code: &str| values.iter().any(|(f, _)| f.code == code);

  for (field, v) in values {
    let mut changes: Vec<Change> = v
      .iter()
      .enumerate()
      .filter(|(i, (c, _))| *i == 0 || !own(c))
      .map(|(_, (c, b))| Change::of(row, c, Some(b.clone())))
      .collect();
    // Watch the partner, unless this edit sets it anyway.
    changes.extend(
      field
        .partner
        .filter(|p| !sent.contains(p))
        .map(|p| Change::of(row, p, None)),
    );

    let e = Entry::new(field.name, song, &title, with_status(row, field, changes));
    if e.changes_something() {
      ensure!(
        field.name != "title" || !v[0].1.is_empty(),
        fault!(
          Invalid,
          "song {song} {title:?} would be left without a title"
        )
      );
      out.push(e);
    }
  }

  Ok(out)
}

/// Whether Apple would look for an album for this song by its names: an upload without a cover of
/// its own.
pub fn open(t: &Track) -> bool {
  t.has_audio && t.matched.is_none() && t.catalog_album.is_none() && !t.has_custom_artwork()
}

/// The songs whose new album or artist names could make Apple link them to an album of its
/// catalog, which cannot be taken away again.
pub fn at_risk<'a>(listing: &[Node], entries: &'a [Entry]) -> Vec<&'a Entry> {
  let open: HashSet<u32> = Track::list(listing)
    .iter()
    .filter(|t| open(t))
    .map(|t| t.miid)
    .collect();
  let mut seen = HashSet::new();

  entries
    .iter()
    .filter(|e| {
      open.contains(&e.song)
        && e
          .changes
          .iter()
          .any(|c| c.new.is_some() && ["asal", "asaa", "asar"].contains(&c.code.as_str()))
    })
    .filter(|e| seen.insert(e.song))
    .collect()
}

fn guard_names(listing: &[Node], entries: &[Entry], allow_link: bool) -> Result<()> {
  let songs = at_risk(listing, entries);
  let Some(first) = songs.first().filter(|_| !allow_link) else {
    return Ok(());
  };

  bail!(fault!(
    Refused,
    "new names for {} song(s), first {} {}, could make Apple link them to an album of its catalog, which cannot be taken away again: they are uploads without a cover of their own. Give them a cover first. Nothing was sent",
    songs.len(),
    first.song,
    first.title
  ))
}

/// How to send.
#[derive(Clone, Debug)]
pub struct Sending {
  /// Where writes are recorded.
  pub history: PathBuf,
  /// Songs in one request.
  pub batch: usize,
  /// Time between requests.
  pub pause: Duration,
  /// Stop after this many requests; `resume` goes on.
  pub max_requests: Option<usize>,
  /// Send new names even where Apple may link the songs to its catalog because of them.
  pub allow_link: bool,
}

fn change_tracks(revision: u32, edits: Vec<TrackEdit>) -> Result<Vec<u8>> {
  // Apple's client stamps the second it sends.
  let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;

  Ok(
    ChangeTracks {
      database_revision: revision,
      utc_time: now.as_secs() as u32,
      edits,
    }
    .encode(),
  )
}

/// Places of the entries, song by song.
fn grouped(entries: &[Entry]) -> Vec<Vec<usize>> {
  let mut at: HashMap<u32, usize> = HashMap::new();
  let mut out: Vec<Vec<usize>> = Vec::new();

  for (i, e) in entries.iter().enumerate() {
    let g = *at.entry(e.song).or_insert_with(|| {
      out.push(vec![]);
      out.len() - 1
    });
    out[g].push(i);
  }

  out
}

fn track_edit(entries: &[Entry], places: &[usize]) -> TrackEdit {
  let mut values: Vec<(String, Vec<u8>)> = Vec::new();

  for c in places.iter().flat_map(|i| &entries[*i].changes) {
    if let Some(new) = c
      .new
      .as_ref()
      .filter(|_| !values.iter().any(|(code, _)| *code == c.code))
    {
      values.push((c.code.clone(), new.clone()));
    }
  }

  TrackEdit {
    item_id: entries[places[0]].song,
    values,
  }
}

/// Whether these entries give songs other names. Apple finds albums and links by them, so such a run
/// stops when someone else changes the library.
pub fn names(entries: &[Entry]) -> bool {
  entries
    .iter()
    .any(|e| ["album", "albumArtist", "artist"].contains(&e.what.as_str()))
}

/// Whether an entry can still be sent, given its song as it is now. Err says why not: someone else
/// has changed what it was to replace.
fn still_fits(e: &mut Entry, row: Option<&[Node]>) -> std::result::Result<(), String> {
  let row = row.ok_or("the song is no longer in the library")?;
  // An edit can also be sent for its own sake, with nothing to change.
  let mut there = e.changes_something();

  for c in &mut e.changes {
    let is = history::now(row, &c.code);

    let Some(new) = &c.new else {
      // Only watched, so as to see what the server does to it.
      c.old = is;
      continue;
    };

    let done = same(&c.code, new, &is);
    there &= done;

    if !done && !same(&c.code, &c.old, &is) {
      return Err(format!(
        "someone else has just changed it to {}",
        history::shown(&c.code, &is)
      ));
    }
  }

  if there {
    return Err("someone else has just made the same change".into());
  }

  Ok(())
}

/// What came of sending.
#[derive(Debug, Default)]
pub struct Sent {
  /// How many songs were left for later.
  pub remaining: usize,
  /// What was not sent, because someone else changed it first.
  pub left: Vec<Left>,
}

/// Record field changes, send them, then compare the library with what was sent.
/// `run` is the run to record it in; without one a new one is begun. `Sending::max_requests` holds
/// only for a run of its own. `lib` can be newer than the one the entries were made from.
pub async fn apply(
  cli: &StoreClient,
  how: &Sending,
  lib: &Listing,
  mut entries: Vec<Entry>,
  run: Option<&mut Run>,
) -> Result<Sent> {
  let rows = by_id(&lib.items);
  let mut left = Vec::new();

  // Linking gives names back that Apple may have changed meanwhile.
  if !run.as_ref().is_some_and(|r| r.linking) {
    entries.retain_mut(|e| match still_fits(e, rows.get(&e.song).copied()) {
      Ok(()) => true,
      Err(why) => {
        let entry = e.clone();
        left.push(Left { entry, why });
        false
      }
    });
  }

  if entries.is_empty() {
    return Ok(Sent { remaining: 0, left });
  }

  if run.is_none() {
    guard_names(&lib.items, &entries, how.allow_link)?;
  }

  // New names can make Apple link the songs, or link them to another album. Say so afterwards.
  let watch = run.is_none() && names(&entries);
  let songs: Vec<u32> = grouped(&entries)
    .iter()
    .map(|g| entries[g[0]].song)
    .collect();

  let before = if watch {
    link::links(cli, &lib.items).await
  } else {
    None
  };

  // What is part of a longer run has to be done before the run goes on.
  let most = how.max_requests.filter(|_| run.is_none());

  let mut own = None;

  let run = match run {
    Some(run) => run,
    None => own.insert(Run::begin(&how.history, cli, &lib.items).await?),
  };

  let first = run.entries.len();
  let several = grouped(&entries).len() > how.batch;

  // With one request, "planned" right before it says as much.
  run.plan_all(
    entries,
    lib.revision,
    if several { "waiting" } else { "planned" },
  )?;

  let todo = (first..run.entries.len()).collect();
  let sent = send(cli, how, most, run, todo, lib.revision).await;

  if watch {
    link::report(cli, before, &songs, None).await;
  }

  let mut sent = sent?;
  left.append(&mut sent.left);

  Ok(Sent { left, ..sent })
}

/// Send these entries of the run in batches, and check them all against the library.
///
/// The server takes an edit made for an older revision too, and changes only the fields in it
/// [live 2026-12-28]. So when someone else changes the library meanwhile, it goes on with every
/// entry that still finds the value it is to replace, unless there are names among them.
async fn send(
  cli: &StoreClient,
  how: &Sending,
  most: Option<usize>,
  run: &mut Run,
  todo: Vec<usize>,
  mut revision: u32,
) -> Result<Sent> {
  let picked: Vec<Entry> = todo.iter().map(|i| run.entries[*i].clone()).collect();
  let songs: Vec<Vec<usize>> = grouped(&picked)
    .into_iter()
    .map(|g| g.into_iter().map(|i| todo[i]).collect())
    .collect();
  let batches: Vec<&[Vec<usize>]> = songs.chunks(how.batch).collect();
  let mut sent: Vec<usize> = Vec::new();
  // The server counts a request with a love in it as several changes: 3 each time [live 2026-12-26].
  let mut loved = false;

  let names = names(&picked);
  let mut out = Sent::default();
  let mut gone: HashSet<usize> = HashSet::new();
  // Whether someone else has changed something since the entries were last looked at.
  let mut moved = false;
  let mut first = true;
  cli.progress(Stage::Editing, 0, songs.len());

  for (n, batch) in batches.iter().enumerate() {
    if most.is_some_and(|m| n >= m) {
      check(cli, run, &sent).await?;
      out.remaining = songs.len() - n * how.batch;
      return Ok(out);
    }

    if n > 0 {
      tokio::time::sleep(how.pause).await;
    }

    let current = cli.current_revision().await?;

    if run.linking || loved {
      revision = current;
    }

    moved |= current != revision;
    ensure!(
      !(moved && names),
      fault!(
        Changed,
        "the library was changed elsewhere meanwhile (revision {revision} -> {current}), so nothing more was sent"
      )
    );

    if moved {
      let rest = batches[n..].iter().copied().flatten().flatten().copied();
      let rest = rest.filter(|i| !gone.contains(i)).collect();
      let left = changed_elsewhere(cli, run, rest).await?;

      for (i, left) in left {
        gone.insert(i);
        out.left.push(left);
      }

      (revision, moved) = (current, false);
    }

    let batch: Vec<Vec<usize>> = batch
      .iter()
      .map(|g| g.iter().copied().filter(|i| !gone.contains(i)).collect())
      .filter(|g: &Vec<usize>| !g.is_empty())
      .collect();
    let places: Vec<usize> = batch.iter().flatten().copied().collect();

    if places.is_empty() {
      continue;
    }

    loved = places.iter().any(|i| run.entries[*i].what == "love");

    if batches.len() > 1 {
      run.mark(&places, "planned")?;
    }

    let edits = batch.iter().map(|g| track_edit(&run.entries, g)).collect();
    let reply = match cli.send_edit(&change_tracks(revision, edits)?).await {
      Ok(r) => r,
      Err(e) => {
        run.mark(&places, "failed, may or may not have been applied")?;
        return Err(e.context(format!("request {} of {} failed", n + 1, batches.len())));
      }
    };

    cli.progress(
      Stage::Editing,
      ((n + 1) * how.batch).min(songs.len()),
      songs.len(),
    );

    let next = daap::find_u32(&reply, "musr").unwrap_or(0);
    let jumped = if loved {
      next <= revision
    } else {
      !run.linking && next != revision + 1
    };

    sent.extend(&places);

    if batches.len() > 1 {
      run.mark(&places, "sent")?;
    }

    // Look at the first batch before sending the rest.
    if first || jumped {
      check(cli, run, &sent).await?;
      sent.clear();
      (first, moved) = (false, jumped);
      ensure!(
        !(jumped && names),
        fault!(
          Changed,
          "something else changed the library at the same moment (revision {revision} -> {next}), so it stopped here"
        )
      );
    }

    revision = next;
  }

  check(cli, run, &sent).await?;
  Ok(out)
}

/// Which of these entries can no longer be sent, by the library as it is now.
async fn changed_elsewhere(
  cli: &StoreClient,
  run: &mut Run,
  places: Vec<usize>,
) -> Result<Vec<(usize, Left)>> {
  log::info!("the library was changed elsewhere; looking again at what is left to send");
  let items = cli.items().await?;
  let rows = by_id(&items);
  let mut left = Vec::new();

  for i in places {
    let e = &mut run.entries[i];

    if let Err(why) = still_fits(e, rows.get(&e.song).copied()) {
      let entry = e.clone();
      left.push((i, Left { entry, why }));
    }
  }

  let gone: Vec<usize> = left.iter().map(|(i, _)| *i).collect();
  run.mark(&gone, history::LEFT_ALONE)?;

  Ok(left)
}

/// Compare entries that were sent with the library, and write down what it shows.
async fn check(cli: &StoreClient, run: &mut Run, places: &[usize]) -> Result<()> {
  if places.is_empty() {
    return Ok(());
  }

  let mut wrong = Vec::new();

  for attempt in 0..3 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await; // the listing can lag an edit by a moment
    }

    let after = cli
      .items()
      .await
      .context("the edit was sent, but re-reading the library failed")?;
    let rows = by_id(&after);

    wrong.clear();

    for i in places {
      let e = &mut run.entries[*i];
      let seen = match rows.get(&e.song) {
        Some(row) => e.read_back(row),
        None => Err("the song is gone from the library".into()),
      };

      e.state = match &seen {
        Ok(()) => "confirmed".into(),
        Err(why) => format!("sent, but {why}"),
      };

      wrong.extend(
        seen
          .err()
          .map(|why| format!("{} {}: {why}", e.song, e.title)),
      );
    }

    if wrong.is_empty() {
      break;
    }
  }

  run.write(places)?;

  if !wrong.is_empty() {
    let more = if wrong.len() > SHOWN {
      format!("\n  … and {} more", wrong.len() - SHOWN)
    } else {
      String::new()
    };

    bail!(fault!(
      Unverified,
      "the library is not as the edit should leave it ({} of {} change(s) show):\n  {}{more}",
      places.len() - wrong.len(),
      places.len(),
      wrong[..wrong.len().min(SHOWN)].join("\n  ")
    ));
  }

  Ok(())
}

/// A write that is not going to be sent, and why.
#[derive(Debug)]
pub struct Left {
  pub entry: Entry,
  pub why: String,
}

/// Whether a run only changes fields, so that it can be resumed.
pub fn resumable(entries: &[Entry]) -> bool {
  entries.iter().all(|e| Spec::named(&e.what).is_ok())
}

/// What is still to do in a run.
#[derive(Debug, Default)]
pub struct Pending {
  /// Places of the entries that still have their old values.
  pub todo: Vec<usize>,
  /// Places of the entries that show their new values already.
  pub done: Vec<usize>,
  pub left: Vec<Left>,
}

/// Sort a run's entries by what the library shows: what has its new value already is done, what
/// still has its old one is to be sent, and anything else was changed since and stays. Offline.
pub fn pending(lib: &Listing, entries: &[Entry]) -> Result<Pending> {
  ensure!(
    resumable(entries),
    fault!(
      Invalid,
      "only runs that change fields of songs can be resumed"
    )
  );

  let rows = by_id(&lib.items);
  let mut out = Pending::default();

  for (i, e) in entries
    .iter()
    .enumerate()
    .filter(|(_, e)| e.state != "confirmed")
  {
    let ours = || e.changes.iter().filter(|c| c.new.is_some());
    let shows = |want: fn(&Change) -> &[u8]| {
      rows
        .get(&e.song)
        .is_some_and(|row| ours().all(|c| same(&c.code, &history::now(row, &c.code), want(c))))
    };

    if shows(|c| c.new.as_deref().unwrap_or_default()) {
      out.done.push(i);
    } else if shows(|c| &c.old) {
      out.todo.push(i);
    } else {
      let why = if rows.contains_key(&e.song) {
        "changed since"
      } else {
        "the song is no longer in the library"
      };

      out.left.push(Left {
        entry: e.clone(),
        why: why.into(),
      });
    }
  }

  Ok(out)
}

/// Go on with a run that was stopped or broke off. What was changed since is left alone.
pub async fn resume(cli: &StoreClient, how: &Sending, id: &str) -> Result<Sent> {
  let entries = history::load(&how.history, id)?;
  let lib = Listing::read(cli).await?;
  let Pending { todo, done, .. } = pending(&lib, &entries)?;

  let planned: Vec<Entry> = todo.iter().map(|i| entries[*i].clone()).collect();
  guard_names(&lib.items, &planned, how.allow_link)?;

  let mut run = Run::reopen(&how.history, id, entries)?;
  cli.began(id);
  run.mark(&done, "confirmed")?;

  if todo.is_empty() {
    return Ok(Sent::default());
  }

  send(cli, how, how.max_requests, &mut run, todo, lib.revision).await
}

/// What taking back writes of a run comes to.
#[derive(Debug, Default)]
pub struct Undo {
  /// To be shown, then sent with `apply`.
  pub entries: Vec<Entry>,
  pub left: Vec<Left>,
}

/// Work out how to take back these writes of run `id`, as `history::load` gives them. What someone
/// changed since is left alone unless `force`. Field changes only. Offline.
pub fn undo(lib: &Listing, id: &str, chosen: &[Entry], force: bool) -> Result<Undo> {
  let rows = by_id(&lib.items);
  let mut out = Undo::default();

  for e in chosen.iter().filter(|e| e.state != history::LEFT_ALONE) {
    let mut leave = |why: String| {
      out.left.push(Left {
        entry: e.clone(),
        why,
      })
    };

    if Spec::named(&e.what).is_err() {
      leave("only changes to fields can be undone so far".into());
      continue;
    }

    let Some(row) = rows.get(&e.song) else {
      leave("the song is no longer in the library".into());
      continue;
    };

    match e.judge(row, force) {
      Verdict::Already => {}
      Verdict::Changed(now) => leave(format!("{now}, changed after this write")),
      Verdict::Restore(back) => {
        let changes = back
          .into_iter()
          .map(|(c, old)| Change::of(row, &c, Some(old)))
          .collect();
        let title = daap::find_str(row, "minm").unwrap_or_default();
        let mut undone = Entry::new(&e.what, e.song, &title, changes);

        undone.undoes = Some(format!("{id}:{}", e.n));
        out.entries.push(undone);
      }
    }
  }

  Ok(out)
}

/// Every difference between two listings of songs, one line each. Offline.
pub fn compare(a: &[Node], b: &[Node]) -> Vec<String> {
  let (rows, now) = (by_id(a), by_id(b));
  let title = |row: &[Node]| {
    let text = |code| daap::find_str(row, code).unwrap_or_default();
    format!("{} — {}", text("minm"), text("asar"))
  };

  let mut out = Vec::new();

  for row in listed(a) {
    let id = daap::find_u32(row, "miid").unwrap_or(0);
    let Some(then) = now.get(&id) else {
      out.push(format!("gone: {id} {}", title(row)));
      continue;
    };

    let mut codes: Vec<&str> = Vec::new();

    for n in row.iter().chain(then.iter()) {
      if let Node::Leaf { code, .. } = n
        && !codes.contains(&code.as_str())
      {
        codes.push(code);
      }
    }

    for code in codes {
      let (x, y) = (history::now(row, code), history::now(then, code));

      if x != y
        && !(same(code, &x, &y) && (code == "ajal" || body::FIELDS.iter().any(|f| f.code == code)))
      {
        out.push(format!(
          "{id} {}: {}: {} -> {}",
          title(row),
          called(code),
          short(code, &x),
          short(code, &y)
        ));
      }
    }
  }

  for row in listed(b) {
    let id = daap::find_u32(row, "miid").unwrap_or(0);
    if !rows.contains_key(&id) {
      out.push(format!("new: {id} {}", title(row)));
    }
  }

  out
}

fn called(code: &str) -> String {
  match body::FIELDS.iter().find(|f| f.code == code) {
    Some(f) => f.name.into(),
    _ if code == "aeCT" => "cover".into(),
    _ if code == "aeCM" => "cloud status".into(),
    _ if code == "aelr" => "date loved".into(),
    _ if code == LYRICS_TOKEN => "lyrics".into(),
    _ => format!("field {code}"),
  }
}

/// A value; for the fields we do not know, only its number or size, since some are account data.
fn short(code: &str, v: &[u8]) -> String {
  match v.len() {
    _ if body::FIELDS.iter().any(|f| f.code == code) => body::show(code, v),
    0 => "(empty)".into(),
    _ if ["aeCT", LYRICS_TOKEN].contains(&code) => format!(
      "{:?}",
      String::from_utf8_lossy(v)
        .chars()
        .take(12)
        .collect::<String>()
    ),
    1..=4 => v
      .iter()
      .fold(0u32, |n, b| n << 8 | u32::from(*b))
      .to_string(),
    n => format!("<{n} bytes>"),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn song(id: u32, title: &str, album: &str) -> Node {
    let leaf = |code: &str, bytes: &[u8]| Node::Leaf {
      code: code.into(),
      bytes: bytes.to_vec(),
    };

    Node::Container {
      code: "mlit".into(),
      children: vec![
        leaf("miid", &id.to_be_bytes()),
        leaf("minm", title.as_bytes()),
        leaf("asal", album.as_bytes()),
        // Uploaded, so there is audio and no catalog album.
        leaf("aeCM", &[3]),
      ],
    }
  }

  fn library() -> Listing {
    Listing {
      revision: 4,
      items: vec![song(1, "one", "A"), song(2, "two", "A")].into(),
    }
  }

  #[test]
  fn plans_only_what_would_change() {
    let lib = library();
    let plan = plan(&lib, &[1, 2], &Edit::new().set(Field::Title, "one")).unwrap();

    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].song, 2);
    assert_eq!(plan.notes.len(), 1);
  }

  #[test]
  fn numbers_tracks_in_the_order_given() {
    let edit = Edit::new().number_tracks();

    let entries = plan(&library(), &[2, 1], &edit).unwrap().entries;
    let numbers: Vec<_> = entries
      .iter()
      .filter(|e| e.what == "trackNumber")
      .map(|e| (e.song, e.changes[0].new.clone().unwrap()))
      .collect();

    assert_eq!(numbers, [(2, vec![0, 1]), (1, vec![0, 2])]);
    assert_eq!(grouped(&entries).len(), 2);
  }

  #[test]
  fn new_names_for_uploads_without_a_cover_are_stopped() {
    let lib = library();
    let entries = plan(&lib, &[1], &Edit::new().set(Field::Album, "B"))
      .unwrap()
      .entries;

    assert_eq!(at_risk(&lib.items, &entries).len(), 1);
    assert!(guard_names(&lib.items, &entries, false).is_err());
    assert!(guard_names(&lib.items, &entries, true).is_ok());
  }

  #[test]
  fn undo_puts_the_old_value_back() {
    let entries = plan(&library(), &[1], &Edit::new().set(Field::Title, "uno"))
      .unwrap()
      .entries;
    let after = Listing {
      revision: 5,
      items: vec![song(1, "uno", "A")].into(),
    };

    let undo = undo(&after, "20261226-000000", &entries, false).unwrap();

    assert!(undo.left.is_empty());
    assert_eq!(undo.entries[0].changes[0].new, Some(b"one".to_vec()));

    let pending = pending(&after, &entries).unwrap();
    assert_eq!(pending.done, [0]);
  }
}
