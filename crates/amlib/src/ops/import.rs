//! Put audio files into the library: the upload, then everything the upload itself cannot carry
//! (covers, the real album artist, sort names, stars and plays), with proof that the rest of the
//! library is as it was.

use crate::client::MatchCheck;
use crate::edit::{Field, Value};
use crate::error::{ErrorKind, Fault, fault};
use crate::library::SongId;
use crate::media::files::{Cover, Found};
use crate::net::catalog::Catalog;
use crate::net::client::{StoreClient, Track, listed};
use crate::net::courier::Courier;
use crate::ops::artwork;
use crate::ops::edits::{self, Left, Listing, Sending};
use crate::ops::history::{self, Change, Entry, Run};
use crate::ops::keep;
use crate::ops::link;
use crate::ops::playlists;
use crate::ops::upload::{self, Endpoints, Item, Playlist, Progress, Refusal, count};
use crate::signer::blocking;
use crate::wire::body::{self, Spec};
use crate::wire::daap::{self, Node};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

/// The album artist of an upload that has no cover yet. Apple finds no album by it, so it cannot
/// link the song.
pub const HOLD: &str = "reshelve upload";

/// How long the upload conversation for this many songs may take.
pub fn patience(songs: usize) -> Duration {
  Duration::from_secs(1800 + 300 * songs.saturating_sub(1) as u64)
}

/// What no file says, so it is set only when asked for.
type Listened = Vec<(&'static Spec, Vec<u8>)>;

pub fn encode(listened: &[(Field, Value)]) -> Result<Listened> {
  listened
    .iter()
    .map(|(field, value)| Ok((field.spec(), value.encode(*field)?)))
    .collect()
}

/// Give every song this "date added". It can only be set during the upload.
pub fn set_date_added(found: &mut Found, at: SystemTime) -> Result<()> {
  body::seconds(at)?;
  let day = body::moment_of(at);

  for (_, song) in &mut found.songs {
    song.tags.added = day.clone();
  }

  Ok(())
}

#[derive(Clone, Debug)]
pub struct Options {
  /// The account bag, which names the upload's addresses.
  pub bag_url: String,
  /// Send the files' sort names of album artists as they are, although Apple gives them to all
  /// songs of that artist.
  pub spread_sort_name: bool,
  /// Leave out songs that are in the library already.
  pub only_new: bool,
  /// Take over an upload that another run or device has open.
  pub take_over: bool,
  /// Tell the server that there is no fingerprint, so that it cannot match by sound.
  pub no_match: bool,
  /// The playlist that new songs go into instead of the library.
  pub playlist: Option<u32>,
  pub listened: Listened,
}

/// What an upload needs.
pub struct Importer<'a> {
  pub cli: &'a StoreClient,
  pub sending: &'a Sending,
  /// Speaks as the desktop client (`Courier::into_desktop`), with `patience` for all the songs.
  pub desktop: &'a Courier,
  /// For covers, which go up the way `artwork` sends them.
  pub covers: &'a Courier,
  /// To check what matched songs were matched to.
  pub catalog: &'a Catalog,
}

/// Titles of songs that have an album and no cover: Apple may link those.
pub fn bare<'a>(found: &'a Found, covers: &[Cover]) -> Vec<&'a str> {
  found
    .songs
    .iter()
    .enumerate()
    .filter(|(i, _)| !covers.iter().any(|c| c.songs.contains(i)))
    .map(|(_, (_, song))| &song.tags)
    .filter(|t| !t.album.is_empty())
    .map(|t| t.title.as_str())
    .collect()
}

/// The album artist a new song will have; `held` is the real one while a placeholder stands in.
fn filed_under(tags: &crate::media::audio::Tags, held: Option<&str>) -> String {
  [held.unwrap_or(&tags.album_artist), &tags.artist]
    .into_iter()
    .find(|a| !a.is_empty())
    .unwrap_or_default()
    .to_string()
}

/// The library's entry for an uploaded song.
fn landed<'a>(item: &Item, tracks: &'a [Track]) -> Option<&'a Track> {
  tracks
    .iter()
    .find(|t| Some(i64::from(t.miid)) == item.cloud_id)
}

/// The same, once the server has confirmed the song and the library shows its audio.
fn arrived<'a>(item: &Item, tracks: &'a [Track]) -> Option<&'a Track> {
  landed(item, tracks).filter(|t| item.progress == Progress::Complete && t.has_audio)
}

/// Whether the library shows as much of a song as the server has confirmed.
fn there(item: &Item, tracks: &[Track]) -> bool {
  landed(item, tracks).is_some_and(|t| t.has_audio || item.progress != Progress::Complete)
}

fn name(item: &Item) -> String {
  format!("{} — {}", item.song.tags.title, item.song.tags.artist)
}

/// Ask the public catalog about a matched song; None for any other. A refusal to play is no sign of
/// a wrong match: a Mac that is not authorized for the account plays none.
pub async fn check_match(catalog: &Catalog, t: &Track) -> Option<MatchCheck> {
  let m = t.matched?;
  let (what, doubts) = match catalog.song(m.song).await {
    Ok(song) => (
      format!("{:?} by {} [{}]", song.title, song.artist, song.album),
      song.doubts(&t.title, t.duration.into(), m.rating),
    ),
    Err(e) => (
      "an unknown song".into(),
      vec![format!("it could not be looked up: {e:#}")],
    ),
  };

  Some(MatchCheck {
    song: SongId(t.miid),
    title: t.title.clone(),
    catalog_song: m.song,
    description: what,
    doubts,
  })
}

/// How an upload left the library.
struct After {
  listing: Vec<Node>,
  tracks: Vec<Track>,
}

impl Importer<'_> {
  /// Upload `found`, with `covers` (see `Found::covers`). Running the same files again finishes an
  /// upload that broke off.
  pub async fn run(&self, mut found: Found, covers: &[Cover], o: &Options) -> Result<()> {
    let total = found.songs.len();
    ensure!(total > 0, fault!(Invalid, "no songs to upload"));
    let listened = &o.listened;

    let without = bare(&found, covers);
    if let (Some(first), false) = (without.first(), self.sending.allow_link) {
      return Err(fault!(
        Refused,
        "{} of {} have no cover, first {first:?}. Apple may then link them to an album of its catalog, which cannot be taken away again. Give a cover, or allow linking. Nothing was sent",
        without.len(),
        count(total)
      ));
    }

    // A cover can only follow once the song is there. Until then Apple must not find its album.
    let mut names: Vec<Option<String>> = vec![None; total];

    if !self.sending.allow_link {
      for i in covers.iter().flat_map(|c| &c.songs) {
        let artist = &mut found.songs[*i].1.tags.album_artist;
        names[*i] = Some(std::mem::replace(artist, HOLD.into()));
      }
    }

    let listing = self.cli.items().await?;
    let before = Track::list(&listing);
    // What is sent claims to be the whole library, so a listing with a page missing will not do.
    let counted = daap::find_u64(&listing, "mtco");

    ensure!(
      before.len() as u64 >= counted,
      "the server did not list all songs ({} of {counted}); nothing was sent",
      before.len()
    );

    let lists = self.cli.playlists().await?;

    if let Some(list) = o.playlist {
      keep::check_setting(self.cli.current_state().await?.1)?;
      playlists::songs_in(&lists, list)?;
      found
        .songs
        .iter_mut()
        .for_each(|(_, song)| song.tags.only_in_playlist = true);
    }

    let playlists = Playlist::list(&lists)?;
    log::info!(
      "library has {} track(s) and {} playlist(s) now",
      before.len(),
      playlists.len()
    );

    let at = Endpoints::from_bag(self.desktop, &o.bag_url).await?;
    let mut plan = upload::Plan::new(
      found.songs,
      &self.desktop.ids,
      &listing,
      &playlists,
      o.only_new,
    )?;
    let claimed: Vec<i64> = plan.items.iter().filter_map(|i| i.cloud_id).collect();
    let ours = plan.items.iter_mut().zip(&names).map(|(i, n)| {
      let artist = filed_under(&i.song.tags, n.as_deref());
      (&mut i.song.tags, artist)
    });
    let said = upload::settle_sort_names(ours, &listed(&listing), &claimed, o.spread_sort_name)?;

    said.iter().for_each(|x| log::info!("{x}"));
    blocking(|| plan.prepare())?;

    let resumed: Vec<i64> = plan
      .items
      .iter()
      .filter(|i| i.resumed)
      .filter_map(|i| i.cloud_id)
      .collect();
    for i in plan.items.iter().filter(|i| i.resumed) {
      log::info!(
        "half uploaded earlier, picking it up again: {} {}",
        i.cloud_id.unwrap_or(0),
        i.song.tags.title
      );
    }

    let mut run = Run::begin(&self.sending.history, self.cli, &listing).await?;
    log::info!("run {}", run.id);

    for i in &plan.items {
      let song = i.cloud_id.unwrap_or(0) as u32;
      run.plan(
        Entry::new(history::UPLOAD, song, &i.song.tags.title, vec![]),
        0,
      )?;
    }

    let mut uploader = upload::Uploader::new(self.cli, self.desktop, plan);
    uploader.no_match = o.no_match;
    let done = uploader.run(&at, o.take_over).await;
    let items = &uploader.plan.items;

    for (at, i) in items.iter().enumerate() {
      run.entries[at].song = i.cloud_id.unwrap_or(0) as u32;

      let state = match &i.progress {
        _ if i.already => "was already there, not sent".into(),
        Progress::Complete => "confirmed".into(),
        Progress::Refused(r) => format!("refused: {}", r.why),
        Progress::Waiting => "not finished".into(),
      };

      run.finish(at, &state)?;
    }

    let refused: Vec<(&Item, &Refusal)> = items
      .iter()
      .filter_map(|i| match &i.progress {
        Progress::Refused(refusal) => Some((i, refusal)),
        _ => None,
      })
      .collect();
    let wanted: Vec<&Item> = items
      .iter()
      .filter(|i| !matches!(i.progress, Progress::Refused(_)))
      .collect();

    // Whatever happened, prove that the rest of the library is as it was.
    let result = format!("upload result: {done:?}");
    let settled = |after: &[Track]| done.is_err() || wanted.iter().all(|i| there(i, after));
    let after = self
      .unchanged(&before, &playlists, &result, settled)
      .await?;

    for t in &after.tracks {
      if !before.iter().any(|b| b.miid == t.miid) {
        log::info!(
          "new in the library: {} {} — {} [{}]",
          t.miid,
          t.title,
          t.artist,
          t.album
        );
      } else if t.has_audio && resumed.contains(&t.miid.into()) {
        log::info!(
          "finished: {} {} — {} [{}]",
          t.miid,
          t.title,
          t.artist,
          t.album
        );
      }
    }

    let present = wanted.iter().filter(|i| !i.resumed && !i.already);

    for t in present.filter_map(|i| landed(i, &before)) {
      log::info!(
        "this file was already in the library: {} {}",
        t.miid,
        t.title
      );
    }

    let is_new = |i: &&Item| landed(i, &after.tracks).is_some() && landed(i, &before).is_none();
    for i in items.iter().filter(is_new) {
      if let Some(t) = arrived(i, &after.tracks)
        && let Some(found) = check_match(self.catalog, t).await
      {
        log::info!(
          "matched, file not uploaded: {} {} -> catalog song {} {}",
          found.song,
          found.title,
          found.catalog_song,
          found.description
        );

        if !found.doubts.is_empty() {
          self.cli.warn(format!("DOUBTFUL MATCH: {}: {}. Listen to it. If it is wrong, delete this one entry in Apple Music, then upload its file again without matching.",
            found.title,
            found.doubts.join("; ")));
        }
      }

      let entry = listed(&after.listing)
        .into_iter()
        .find(|it| Some(daap::find_u64(it, "miid") as i64) == i.cloud_id);

      for what in entry.map(|it| i.lost(it)).unwrap_or_default() {
        self
          .cli
          .warn(format!("not taken over: {} ({what})", i.song.tags.title));
      }
    }

    // If the run broke off early, the songs' ids are not known yet; then go by what is new.
    let ours = |t: &Track| match items.iter().find(|i| i.cloud_id == Some(t.miid.into())) {
      Some(i) => !matches!(i.progress, Progress::Refused(_)),
      None => !before.iter().any(|b| b.miid == t.miid),
    };
    for t in after.tracks.iter().filter(|t| !t.has_audio && ours(t)) {
      self
        .cli
        .warn(format!("listed without audio: {} {}", t.miid, t.title));
    }

    // Before anything else can fail, also if the upload broke off: a song that is in no playlist and
    // not in the library may not last.
    if let Some(list) = o.playlist {
      let (new, old): (Vec<&Item>, Vec<&Item>) = items
        .iter()
        .filter(|i| landed(i, &after.tracks).is_some())
        .partition(|i| is_new(i) || i.resumed);
      let new: Vec<u32> = new
        .into_iter()
        .filter_map(|i| arrived(i, &after.tracks))
        .map(|t| t.miid)
        .collect();

      if !new.is_empty() {
        let settled = keep::settle(self.cli, &self.sending.history, list, &new).await;

        if let (Err(e), Err(_)) = (&done, &settled) {
          self.cli.warn(format!("the upload broke off too: {e:#}"));
        }

        settled?;
      }

      for i in old {
        self.cli.warn(format!(
          "{:?} was there already, so it is left as it is and not put into the playlist",
          i.song.tags.title
        ));
      }
    }

    if done.is_err() && after.tracks.iter().any(ours) {
      self
        .cli
        .warn("upload the same files again to finish; no covers were set".into());
    }

    done?;

    for c in covers {
      let mut targets = Vec::new();

      for i in c.songs.iter().map(|i| &items[*i]) {
        let Some(t) = arrived(i, &after.tracks) else {
          continue;
        };

        // A song that was there before may have a cover someone chose.
        if !t.artwork_token.is_empty() && before.iter().any(|b| b.miid == t.miid) {
          log::info!("{} already has a cover; leaving it", t.title);
        } else {
          targets.push(t);
        }
      }

      if targets.is_empty() {
        continue;
      }

      artwork::upload(self.cli, self.covers, &targets, &c.image, &mut run)
        .await
        .context("the songs are uploaded, but setting a cover failed; it can be set later")?;
    }

    // Now that the covers are there, the real album artist. This also finishes a run that broke
    // off here. What the server does not take from a description comes after it: together with the
    // name, right after an upload, it lost the sort name of the album artist [live 2026-12-25].
    let mut held = Vec::new();

    for last in [false, true] {
      let needed = if last {
        !listened.is_empty() || items.iter().any(|i| i.sort_names().next().is_some())
      } else {
        names.iter().any(Option::is_some)
      };
      if !needed {
        continue;
      }

      let fresh = Listing::read(self.cli).await?;
      let rows = edits::by_id(&fresh.items);
      let mut todo = Vec::new();

      for (i, item) in items.iter().enumerate() {
        let Some(t) = arrived(item, &after.tracks) else {
          continue;
        };
        let Some(row) = rows.get(&t.miid) else {
          continue;
        };

        let mut fields: Vec<(&str, Vec<u8>)> = Vec::new();

        if !last {
          let waiting = daap::find_str(row, "asaa").as_deref() == Some(HOLD);
          if let Some(artist) = names[i].as_ref().filter(|_| waiting) {
            fields.push(("albumArtist", artist.clone().into_bytes()));
            held.push(t.miid);
          }
        } else if held.contains(&t.miid) || is_new(&item) || item.resumed {
          // Any other song was there before, and may have been changed since.
          fields.extend(item.sort_names().map(|(f, v)| (f, v.as_bytes().to_vec())));
          fields.extend(listened.iter().map(|(f, v)| (f.name, v.clone())));
        }

        for (name, v) in fields {
          let f = Spec::named(name)?;
          if !history::same(f.code, &history::now(row, f.code), &v) {
            let change = Change::of(row, f.code, Some(v));
            let changes = edits::with_status(row, f, vec![change]);
            todo.push(Entry::new(f.name, t.miid, &t.title, changes));
          }
        }
      }

      if !todo.is_empty() {
        log::info!(
          "{}",
          if last {
            "now what the upload itself cannot carry"
          } else {
            "covers are on; now the real album artist"
          }
        );
        let sent = edits::apply(self.cli, self.sending, &fresh, todo, Some(&mut run))
          .await
          .with_context(|| {
            if last {
              "the songs are uploaded, but not all of their sort names, stars and plays are set"
                .to_string()
            } else {
              format!(
                "the songs are uploaded, but some still have the album artist {HOLD:?}; upload the same files again"
              )
            }
          })?;

        for Left { entry, why } in sent.left {
          self.cli.warn(format!(
            "the {} of {:?} was not set: {why}",
            entry.what, entry.title
          ));
        }
      }
    }

    if !o.spread_sort_name {
      self.sort_names_kept(&listing).await?;
    }

    let fresh: Vec<u32> = items
      .iter()
      .filter(is_new)
      .filter_map(|i| arrived(i, &after.tracks))
      .filter(|t| t.matched.is_none())
      .map(|t| t.miid)
      .collect();
    if !fresh.is_empty() {
      let listing = held.is_empty().then_some(&after.listing[..]);
      link::report(self.cli, Some(Default::default()), &fresh, listing).await;
    }

    let missing: Vec<String> = wanted
      .iter()
      .filter(|i| landed(i, &after.tracks).is_none())
      .map(|i| name(i))
      .collect();
    let half = after
      .tracks
      .iter()
      .filter(|t| !t.has_audio && ours(t))
      .collect::<Vec<_>>();
    let unsure: Vec<String> = wanted
      .iter()
      .filter(|i| i.progress == Progress::Waiting)
      .map(|i| name(i))
      .collect();

    if let Some((_, first)) = refused.first() {
      let full = |(_, r): &&(&Item, &Refusal)| r.kind == ErrorKind::LimitReached;
      let songs: Vec<String> = refused
        .iter()
        .map(|(i, r)| format!("{}: {}", name(i), r.why))
        .collect();

      bail!(Fault {
        kind: refused
          .iter()
          .find(full)
          .map_or(first.kind, |(_, r)| r.kind),
        message: format!(
          "{} of {} refused:\n  {}",
          songs.len(),
          count(total),
          songs.join("\n  ")
        ),
      });
    }

    ensure!(
      missing.is_empty(),
      fault!(
        Unverified,
        "the server finished, but the library shows no new track for:\n  {}",
        missing.join("\n  ")
      )
    );

    if let Some(t) = half.first() {
      return Err(fault!(
        Unverified,
        "the server says it is done, but {} of {} still have no audio, first {:?}",
        half.len(),
        count(total),
        t.title
      ));
    }

    ensure!(
      unsure.is_empty(),
      fault!(
        Unverified,
        "the server finished without confirming:\n  {}",
        unsure.join("\n  ")
      )
    );

    Ok(())
  }

  /// Read the library until `settled`, and stop if a song or playlist that was there is not as it
  /// was.
  async fn unchanged(
    &self,
    before: &[Track],
    playlists: &[Playlist],
    result: &str,
    settled: impl Fn(&[Track]) -> bool,
  ) -> Result<After> {
    let mut after = After {
      listing: Vec::new(),
      tracks: Vec::new(),
    };

    let mut renewed = 0;

    for attempt in 0..5 {
      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(2)).await;
      }

      after.listing = self
        .cli
        .items()
        .await
        .map_err(|e| e.context(format!("re-reading the library failed ({result})")))?;
      after.tracks = Track::list(&after.listing);

      let hurt: Vec<&Track> = before
        .iter()
        .filter(|t| !after.tracks.iter().any(|a| a.is_still(t)))
        .collect();
      for t in &hurt {
        self
          .cli
          .warn(format!("CHANGED OR MISSING: {} {}", t.miid, t.title));
      }

      ensure!(
        hurt.is_empty(),
        fault!(
          Unverified,
          "{} existing track(s) changed; stop and look ({result})",
          hurt.len()
        )
      );

      let lists = Playlist::list(&self.cli.playlists().await?)?;
      let hurt: Vec<&str> = playlists
        .iter()
        .filter(|p| p.compared(&lists) == upload::Change::Hurt)
        .map(|p| p.name.as_str())
        .collect();
      renewed = playlists
        .iter()
        .filter(|p| p.compared(&lists) == upload::Change::Owner)
        .count();
      ensure!(
        hurt.is_empty(),
        fault!(
          Unverified,
          "{} existing playlist(s) changed ({}); stop and look ({result})",
          hurt.len(),
          hurt.join(", ")
        )
      );

      if settled(&after.tracks) {
        break;
      }
    }

    if renewed > 0 {
      log::info!(
        "{renewed} playlist(s) added from Apple Music got new contents from their owner meanwhile, not from this run"
      );
    }

    log::info!(
      "the {} existing track(s) and {} playlist(s) are unchanged",
      before.len(),
      playlists.len() - renewed
    );

    Ok(after)
  }

  /// No older song got another sort name for its album artist.
  async fn sort_names_kept(&self, listing: &[Node]) -> Result<()> {
    let sorts = |rows: &[Node]| -> BTreeMap<u64, String> {
      listed(rows)
        .iter()
        .map(|it| {
          let sort = daap::find_str(it, "assl").unwrap_or_default();
          (daap::find_u64(it, "miid"), sort)
        })
        .collect()
    };

    let was = sorts(listing);
    if was.values().all(String::is_empty) {
      return Ok(());
    }

    let now = sorts(&self.cli.items().await?);
    let hurt = was
      .iter()
      .filter(|(i, v)| now.get(i).is_some_and(|n| n != *v))
      .count();
    ensure!(
      hurt == 0,
      fault!(
        Unverified,
        "the songs are uploaded, but {hurt} older song(s) have another sort name for the album artist now; setting it again puts it back"
      )
    );

    Ok(())
  }
}
