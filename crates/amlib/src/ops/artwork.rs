//! The covers of songs: set, restore Apple's, remove, and what is needed to take that back.
//!
//! Every change is recorded in a `Run` before it is sent, together with a copy of each new cover,
//! so that the one before can be put back later.

use crate::net::catalog::Catalog;
use crate::net::client::{StoreClient, Track};
use crate::net::courier::{Courier, Image};
use crate::ops::edits::Sending;
use crate::ops::history::{self, Change, Entry, Run};
use crate::ops::link;
use crate::wire::body;
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::Url;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long to wait for one cover.
pub const PATIENCE: Duration = Duration::from_secs(300);

/// The songs of one album; an error when the title is missing or shared by several album artists.
pub fn album<'a>(
  tracks: &'a [Track],
  album: &str,
  album_artist: Option<&str>,
) -> Result<Vec<&'a Track>> {
  let hits: Vec<&Track> = tracks
    .iter()
    .filter(|t| t.album == album && album_artist.is_none_or(|a| t.album_artist == a))
    .collect();
  let first = hits
    .first()
    .ok_or_else(|| anyhow!("no tracks found for album {album:?}"))?;
  ensure!(
    hits.iter().all(|t| t.album_artist == first.album_artist),
    "several albums are called {album:?}; name the album artist too"
  );

  Ok(hits)
}

/// Where the old cover of a song can come from.
pub enum OldCover {
  Take(PathBuf),
  /// Apple's own picture for this catalog album.
  Catalog(u64),
  None,
}

/// How to get back the cover that `token` stands for, or why that cannot be done.
pub fn old_cover(
  history: &Path,
  token: &[u8],
  track: &Track,
) -> std::result::Result<OldCover, String> {
  if token.is_empty() {
    return Ok(OldCover::None);
  }

  if let Some(path) = history::cover(history, token) {
    return Ok(OldCover::Take(path));
  }

  let custom = token.len() == 64 && token.iter().all(u8::is_ascii_hexdigit);
  match track.catalog_album.filter(|_| !custom) {
    Some(id) => Ok(OldCover::Catalog(id)),
    None => Err("its old cover was not sent by this tool, so there is no copy to put back".into()),
  }
}

/// The songs whose present cover could not be put back after replacing or removing it.
pub fn unrecoverable<'a>(history: &Path, targets: &[&'a Track]) -> Vec<&'a Track> {
  targets
    .iter()
    .copied()
    .filter(|t| old_cover(history, t.artwork_token.as_bytes(), t).is_err())
    .collect()
}

/// Re-read the library until every target passes `ok`. The listing can lag a change by a moment,
/// so a miss is read again before it counts as a failure.
async fn confirm(
  cli: &StoreClient,
  targets: &[&Track],
  what: &str,
  ok: impl Fn(&Track) -> bool,
  run: &mut Run,
) -> Result<()> {
  let (mut hits, mut after) = (0, Vec::new());

  for attempt in 0..3 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await;
    }

    after = cli
      .tracks()
      .await
      .map_err(|e| e.context("the change was sent, but re-reading the library failed"))?;
    hits = targets
      .iter()
      .filter(|t| after.iter().any(|a| a.miid == t.miid && ok(a)))
      .count();

    if hits == targets.len() {
      break;
    }
  }

  for i in 0..run.entries.len() {
    let e = &mut run.entries[i];
    if e.state != "planned" || !targets.iter().any(|t| t.miid == e.song) {
      continue;
    }

    let now = after.iter().find(|a| a.miid == e.song);
    e.changes[0].after = now.map(|t| t.artwork_token.clone().into_bytes());

    let state = if now.is_some_and(&ok) {
      "confirmed"
    } else {
      "sent, but the library does not show it"
    };

    run.finish(i, state)?;
  }

  log::info!("{what} {hits} of {} track(s)", targets.len());
  ensure!(
    hits == targets.len(),
    "the library does not show the change on every track"
  );

  Ok(())
}

fn entry(t: &Track, new: &str, run: &Run) -> Entry {
  let change = Change {
    code: "aeCT".into(),
    old: t.artwork_token.clone().into_bytes(),
    new: Some(new.into()),
    after: None,
  };

  let mut e = Entry::new(history::COVER, t.miid, &t.title, vec![change]);
  e.undoes = run.cover_undoes.get(&t.miid).cloned();

  e
}

/// These songs, in the order given.
fn pick<'a>(tracks: &'a [Track], songs: &[u32]) -> Result<Vec<&'a Track>> {
  ensure!(!songs.is_empty(), "which songs?");

  songs
    .iter()
    .map(|id| {
      tracks
        .iter()
        .find(|t| t.miid == *id)
        .ok_or_else(|| anyhow!("track {id} is not in this library"))
    })
    .collect()
}

fn not_dry(cli: &StoreClient) -> Result<()> {
  ensure!(
    !cli.is_dry_run(),
    "this client is a dry run, so nothing can be sent"
  );

  Ok(())
}

/// Give these songs the cover `img`. Returns the run's name. See `unrecoverable` first: a cover
/// that this library never sent cannot be put back.
pub async fn set(
  cli: &StoreClient,
  courier: &Courier<'_>,
  history: &Path,
  songs: &[u32],
  img: &Image,
) -> Result<String> {
  not_dry(cli)?;

  let listing = cli.items().await?;
  let tracks = Track::list(&listing);
  let targets = pick(&tracks, songs)?;

  let mut run = Run::begin(history, cli, &listing).await?;
  let id = run.id.clone();
  upload(cli, courier, &targets, img, &mut run)
    .await
    .with_context(|| format!("run {id}"))?;

  Ok(id)
}

/// Take the custom covers off those of these songs that have one. Returns the run's name; None if
/// no song has one. Refuses where Apple could link a song because of it, unless
/// `Sending::allow_link`; see `check_removal`.
pub async fn remove(cli: &StoreClient, how: &Sending, songs: &[u32]) -> Result<Option<String>> {
  not_dry(cli)?;

  let listing = cli.items().await?;
  let tracks = Track::list(&listing);
  let mut targets = pick(&tracks, songs)?;

  targets.retain(|t| t.has_custom_artwork());

  if targets.is_empty() {
    return Ok(None);
  }

  check_removal(&targets, how.allow_link)?;

  // Where linking is allowed, say afterwards whether it happened.
  let before = if how.allow_link {
    link::links(cli, &listing).await
  } else {
    None
  };

  let mut run = Run::begin(&how.history, cli, &listing).await?;
  let id = run.id.clone();
  let done = take_off(cli, &targets, &mut run).await;

  if how.allow_link {
    let songs: Vec<u32> = targets.iter().map(|t| t.miid).collect();
    link::report(cli, before, &songs, None).await;
  }

  done.with_context(|| format!("run {id}"))?;

  Ok(Some(id))
}

/// Put Apple's pictures back on those of these songs that have a cover of their own or none. The
/// server keeps no copy of the original token, so the catalog image goes up as custom artwork: the
/// same picture, still "custom" to the library. Returns the run's name; None if all songs have
/// Apple's picture already.
pub async fn restore(
  cli: &StoreClient,
  courier: &Courier<'_>,
  catalog: &Catalog,
  history: &Path,
  songs: &[u32],
) -> Result<Option<String>> {
  not_dry(cli)?;

  let listing = cli.items().await?;
  let tracks = Track::list(&listing);
  let targets = pick(&tracks, songs)?;

  // Every picture is fetched before anything is changed.
  let mut ready = Vec::new();

  for o in originals(catalog, &targets).await? {
    let image = Image::from_bytes(catalog.download(o.url).await?)?;
    ready.push((o.songs, image));
  }

  if ready.is_empty() {
    return Ok(None);
  }

  let mut run = Run::begin(history, cli, &listing).await?;
  let id = run.id.clone();

  for (songs, image) in &ready {
    upload(cli, courier, songs, image, &mut run)
      .await
      .with_context(|| format!("run {id}"))?;
  }

  Ok(Some(id))
}

/// Upload `img` to every target, then re-read the library to see that it took.
pub(crate) async fn upload(
  cli: &StoreClient,
  courier: &Courier<'_>,
  targets: &[&Track],
  img: &Image,
  run: &mut Run,
) -> Result<()> {
  not_dry(cli)?;
  run.keep_cover(&img.sha256_hex(), &img.bytes)?;

  for (i, t) in targets.iter().enumerate() {
    log::info!("[{}/{}] {} ({})", i + 1, targets.len(), t.title, t.miid);

    let at = run.plan(entry(t, &img.sha256_hex().to_lowercase(), run), 0)?;

    if let Err(e) = courier.upload(t.miid, img).await {
      run.finish(at, "failed, may or may not have been applied")?;
      return Err(e.context(format!(
        "stopped at track {}; {i} of {} finished",
        t.miid,
        targets.len()
      )));
    }
  }

  // For custom artwork the library's token is the image's SHA-256, so success is exact.
  let want = img.sha256_hex();
  let shows = |t: &Track| t.artwork_token.eq_ignore_ascii_case(&want);

  confirm(cli, targets, "library now shows this cover on", shows, run).await
}

/// Apple's picture for one catalog album, and the songs it goes back on.
pub struct Original<'a> {
  pub album: u64,
  pub title: String,
  pub url: Url,
  pub songs: Vec<&'a Track>,
}

/// Find Apple's pictures for those of `targets` that have a cover of their own or none. One library
/// album can mix songs from several catalog albums. Nothing is changed.
pub async fn originals<'a>(catalog: &Catalog, targets: &[&'a Track]) -> Result<Vec<Original<'a>>> {
  let mut groups: BTreeMap<u64, Vec<&Track>> = BTreeMap::new();

  for t in targets {
    if !t.artwork_token.is_empty() && !t.has_custom_artwork() {
      continue;
    }

    let id = t.catalog_album.with_context(|| {
      format!(
        "track {} has no catalog album id, so there is no original to restore",
        t.miid
      )
    })?;
    groups.entry(id).or_default().push(t);
  }

  let mut out = Vec::new();

  for (album, songs) in groups {
    let (title, url) = catalog.artwork(album).await?;
    out.push(Original {
      album,
      title,
      url,
      songs,
    });
  }

  Ok(out)
}

/// Take the custom covers off. The caller has made sure that Apple may link the songs or cannot.
pub(crate) async fn take_off(cli: &StoreClient, targets: &[&Track], run: &mut Run) -> Result<()> {
  not_dry(cli)?;

  if targets.is_empty() {
    return Ok(());
  }

  let ids: Vec<u32> = targets.iter().map(|t| t.miid).collect();
  let revision = cli.current_revision(0).await?;
  log::info!(
    "removing custom artwork from {} track(s) at revision {revision}",
    ids.len()
  );

  let mut mine = Vec::new();

  for t in targets {
    mine.push(run.plan(entry(t, "", run), revision)?);
  }

  let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
  let edit = body::remove_artwork(revision, now.as_secs() as u32, &ids);

  if let Err(e) = cli.send_edit(&edit).await {
    for i in mine {
      run.finish(i, "failed, may or may not have been applied")?;
    }

    return Err(e);
  }

  let bare = |t: &Track| !t.has_custom_artwork();

  confirm(cli, targets, "custom artwork gone from", bare, run).await
}

/// Stop before taking off covers would let Apple link songs to albums of its catalog: an upload
/// without a cover of its own is looked up by its names.
pub fn check_removal(targets: &[&Track], allow_link: bool) -> Result<()> {
  let mut songs = targets
    .iter()
    .filter(|t| t.matched.is_none() && t.catalog_album.is_none());
  let Some(first) = songs.next().filter(|_| !allow_link) else {
    return Ok(());
  };

  bail!(
    "taking the cover off {} song(s), first {} {}, could make Apple link them to an album of its catalog, which cannot be taken away again: they are uploads without a cover of their own then. Nothing was sent",
    songs.count() + 1,
    first.miid,
    first.title
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wire::daap::Node;

  fn track(id: u32, catalog_album: u64) -> Track {
    let leaf = |code: &str, bytes: Vec<u8>| Node::Leaf {
      code: code.into(),
      bytes,
    };

    let song = Node::Container {
      code: "mlit".into(),
      children: vec![
        leaf("miid", id.to_be_bytes().into()),
        leaf("aeCT", "ab".repeat(32).into()),
        leaf("aePI", catalog_album.to_be_bytes().into()),
      ],
    };

    Track::list(&[song]).remove(0)
  }

  #[test]
  fn a_cover_stays_on_where_apple_could_link_the_song() {
    let (upload, catalog) = (track(1, 0), track(2, 900));

    // Its audio is not there yet, but Apple may look for its album all the same.
    assert!(!upload.has_audio);
    assert!(check_removal(&[&catalog, &upload], false).is_err());
    assert!(check_removal(&[&catalog, &upload], true).is_ok());
    assert!(check_removal(&[&catalog], false).is_ok());
  }

  #[test]
  fn songs_are_picked_by_id_or_not_at_all() {
    let tracks = [track(1, 0), track(2, 0)];

    assert_eq!(pick(&tracks, &[2]).unwrap()[0].miid, 2);
    assert!(pick(&tracks, &[2, 3]).is_err());
    assert!(pick(&tracks, &[]).is_err());
  }
}
