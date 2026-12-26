//! Take back a run that changed fields and covers of songs, linking runs included.
//!
//! Playlist runs have their own undo in `playlists`; uploads and deletions have none.

use crate::net::catalog::Catalog;
use crate::net::client::Track;
use crate::net::courier::Image;
use crate::ops::artwork::{self, OldCover};
use crate::ops::edits::{self, Left, Library};
use crate::ops::history::{self, Entry, Run, Verdict};
use crate::ops::link::{self, Linker};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::path::Path;

/// A cover to put back.
pub struct CoverBack {
  pub song: Track,
  pub old: OldCover,
  /// The journal line it takes back.
  of: String,
}

/// What taking back a run comes to. Show it, then `apply` it.
pub struct Plan {
  /// The run being taken back.
  pub run: String,
  pub fields: Vec<Entry>,
  pub covers: Vec<CoverBack>,
  /// What stays as it is, and why. Links are among it: they cannot be taken away.
  pub left: Vec<Left>,
}

/// Work out how to take back these writes of run `id`, as `history::load` gives them. What someone
/// changed since is left alone unless `force`. Offline.
pub fn plan(
  history: &Path,
  lib: &Library,
  id: &str,
  chosen: &[Entry],
  force: bool,
) -> Result<Plan> {
  ensure!(
    !chosen.iter().any(|e| e.what == history::UPLOAD),
    "an upload cannot be undone here: that means deleting the song for good"
  );

  let own = format!("{id}:");
  // What a run took back itself is not to be brought back again.
  let (covers, fields): (Vec<Entry>, Vec<Entry>) = chosen
    .iter()
    .filter(|e| e.what != link::LINK)
    .filter(|e| !e.undoes.as_ref().is_some_and(|u| u.starts_with(&own)))
    .cloned()
    .partition(|e| e.what == history::COVER);

  let fields = edits::undo(lib, id, &fields, force)?;
  let mut out = Plan {
    run: id.to_string(),
    fields: fields.entries,
    covers: Vec::new(),
    left: fields.left,
  };

  let rows = edits::by_id(&lib.items);
  let tracks = Track::list(&lib.items);
  let tracks: BTreeMap<u32, &Track> = tracks.iter().map(|t| (t.miid, t)).collect();

  for e in covers {
    let (Some(row), Some(track)) = (rows.get(&e.song), tracks.get(&e.song)) else {
      out.left.push(Left {
        entry: e,
        why: "the song is no longer in the library".into(),
      });
      continue;
    };

    match e.judge(row, force) {
      Verdict::Already => {}
      Verdict::Changed(now) => out.left.push(Left {
        why: format!("{now}, changed after this write"),
        entry: e,
      }),
      Verdict::Restore(back) => match artwork::old_cover(history, &back[0].1, track) {
        Ok(old) => out.covers.push(CoverBack {
          song: (*track).clone(),
          old,
          of: format!("{id}:{}", e.n),
        }),
        Err(why) => out.left.push(Left { entry: e, why }),
      },
    }
  }

  Ok(out)
}

/// Send a plan, recorded as a run of its own. Covers go before names: Apple looks up the album of a
/// song that has no cover when its names change.
pub async fn apply(with: &Linker<'_>, lib: &Library, plan: Plan) -> Result<()> {
  let Plan {
    run: id,
    fields,
    covers,
    ..
  } = plan;
  let (cli, sending) = (with.cli, with.sending);

  // Songs that end up without a cover of their own, or get names while they have none.
  let on: Vec<u32> = covers
    .iter()
    .filter(|c| !matches!(c.old, OldCover::None))
    .map(|c| c.song.miid)
    .collect();
  let bare: Vec<&Track> = covers
    .iter()
    .filter(|c| matches!(c.old, OldCover::None))
    .map(|c| &c.song)
    .collect();

  if !link::is_link(&sending.history, &id) {
    artwork::check_removal(&bare, sending.allow_link)?;
    let named: Vec<Entry> = fields
      .iter()
      .filter(|e| !on.contains(&e.song))
      .cloned()
      .collect();
    ensure!(
      sending.allow_link || edits::at_risk(&lib.items, &named).is_empty(),
      "taking these names back could make Apple link uploads without a cover to albums of its catalog, which cannot be taken away again. Nothing was sent"
    );
  }

  if !fields.is_empty() || !covers.is_empty() {
    // Get every picture before changing anything.
    let mut images: Vec<(Image, Vec<&Track>)> = Vec::new();

    for c in &covers {
      let image = match &c.old {
        OldCover::None => continue,
        OldCover::Take(path) => Image::load(path)?,
        OldCover::Catalog(album) => picture(with.catalog, *album).await?,
      };
      match images.iter_mut().find(|(i, _)| i.bytes == image.bytes) {
        Some((_, songs)) => songs.push(&c.song),
        None => images.push((image, vec![&c.song])),
      }
    }

    let mut run = Run::begin(&sending.history, cli, &lib.items).await?;
    run.cover_undoes = covers.iter().map(|c| (c.song.miid, c.of.clone())).collect();

    for (image, songs) in &images {
      artwork::upload(cli, with.courier, songs, image, &mut run).await?;
    }

    if !fields.is_empty() {
      let again = if images.is_empty() {
        None
      } else {
        Some(Library::read(cli).await?)
      };

      let lib = again.as_ref().unwrap_or(lib);
      edits::apply(cli, sending, lib, fields, Some(&mut run)).await?;
    }

    artwork::remove(cli, &bare, &mut run).await?;
  }

  with.mend_run(&id).await
}

/// Apple's picture for a catalog album.
async fn picture(catalog: &Catalog, album: u64) -> Result<Image> {
  let (_, url) = catalog.artwork(album).await?;

  Image::from_bytes(catalog.download(url).await?)
}
