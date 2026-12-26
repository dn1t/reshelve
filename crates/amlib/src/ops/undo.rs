//! Take back a run that changed fields and covers of songs, linking runs included.
//!
//! Runs of playlists, love and pins, and of songs added from Apple Music are taken back by their own
//! modules: `kind` says which. Uploads and deletions cannot be undone.

use crate::error::fault;
use crate::net::catalog::Catalog;
use crate::net::client::Track;
use crate::net::courier::Image;
use crate::ops::add;
use crate::ops::artwork::{self, OldCover};
use crate::ops::delete;
use crate::ops::edits::{self, Left, Listing};
use crate::ops::history::{self, Entry, Run, Verdict};
use crate::ops::link::{self, Linker};
use crate::ops::marks;
use crate::ops::playlists;
use anyhow::{Result, ensure};
use std::collections::BTreeMap;
use std::path::Path;
#[cfg(test)]
use std::sync::Arc;

/// Who takes a run back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
  /// Fields, covers and links of songs: `plan` and `apply`.
  Songs,
  /// Love and pins: `marks::undo`.
  Marks,
  /// Songs, albums and playlists added from Apple Music: `add::undo`.
  Added,
  /// `playlists::undo`.
  Playlists,
}

/// Which undo these writes of run `id` need, as `history::load` gives them; an error if there is
/// none.
pub fn kind(id: &str, chosen: &[Entry]) -> Result<Kind> {
  delete::refuse(id, chosen)?;
  ensure!(
    !chosen.iter().any(|e| e.what == history::UPLOAD),
    fault!(
      Invalid,
      "an upload cannot be undone here: that means deleting the song for good"
    )
  );

  Ok(if marks::wrote(chosen) {
    Kind::Marks
  } else if add::wrote(chosen) {
    Kind::Added
  } else if playlists::wrote(chosen) {
    Kind::Playlists
  } else {
    Kind::Songs
  })
}

/// A cover to put back.
struct CoverBack {
  song: Track,
  old: OldCover,
  /// The journal line it takes back.
  of: String,
}

/// What taking back a run comes to. Show it, then `apply` it.
pub struct Plan {
  /// The run being taken back.
  pub run: String,
  pub fields: Vec<Entry>,
  covers: Vec<CoverBack>,
  /// What stays as it is, and why. Links are among it: they cannot be taken away.
  pub left: Vec<Left>,
}

impl Plan {
  /// Every write, covers first, as they are sent.
  pub fn entries(&self) -> Vec<Entry> {
    let covers = self.covers.iter().map(|c| {
      let new = match &c.old {
        OldCover::None => String::new(),
        OldCover::Take(path) => path
          .file_name()
          .map(|n| n.to_string_lossy().into_owned())
          .unwrap_or_default(),
        OldCover::Catalog(album) => format!("Apple's cover of album {album}"),
      };

      Entry {
        undoes: Some(c.of.clone()),
        ..artwork::planned(&c.song, &new)
      }
    });

    covers.chain(self.fields.iter().cloned()).collect()
  }

  /// Whether a picture has to be sent.
  pub fn sends_covers(&self) -> bool {
    self.covers.iter().any(|c| !matches!(c.old, OldCover::None))
  }

  /// Whether Apple could link songs because of it.
  pub fn may_link(&self, lib: &Listing) -> bool {
    let (bare, named) = self.exposed();

    artwork::check_removal(&bare, false).is_err() || !edits::at_risk(&lib.items, &named).is_empty()
  }

  /// Songs that end up without a cover of their own, and new names for songs that get none.
  fn exposed(&self) -> (Vec<&Track>, Vec<Entry>) {
    let (bare, on): (Vec<&CoverBack>, Vec<_>) = self
      .covers
      .iter()
      .partition(|c| matches!(c.old, OldCover::None));
    let on: Vec<u32> = on.iter().map(|c| c.song.miid).collect();
    let named = self.fields.iter().filter(|e| !on.contains(&e.song));

    (
      bare.iter().map(|c| &c.song).collect(),
      named.cloned().collect(),
    )
  }
}

/// Work out how to take back these writes of run `id`, as `history::load` gives them. What someone
/// changed since is left alone unless `force`. Offline.
pub fn plan(
  history: &Path,
  lib: &Listing,
  id: &str,
  chosen: &[Entry],
  force: bool,
) -> Result<Plan> {
  ensure!(
    kind(id, chosen)? == Kind::Songs,
    fault!(
      Invalid,
      "run {id} did not change songs, so it is taken back another way"
    )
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

/// Send a plan, recorded as a run of its own. `lib` is what the plan was made from; nothing is sent
/// if the library has changed since. Covers go before names: Apple looks up the album of a
/// song that has no cover when its names change.
pub async fn apply(with: &Linker<'_>, lib: &Listing, plan: Plan) -> Result<()> {
  let (cli, sending) = (with.cli, with.sending);
  ensure!(
    link::is_link(&sending.history, &plan.run) || sending.allow_link || !plan.may_link(lib),
    fault!(
      Refused,
      "taking this back could make Apple link uploads without a cover to albums of its catalog, which cannot be taken away again. Nothing was sent"
    )
  );

  let Plan {
    run: id,
    fields,
    covers,
    ..
  } = plan;

  let bare: Vec<&Track> = covers
    .iter()
    .filter(|c| matches!(c.old, OldCover::None))
    .map(|c| &c.song)
    .collect();

  if !fields.is_empty() || !covers.is_empty() {
    let current = cli.current_revision(0).await?;
    ensure!(
      current == lib.revision,
      fault!(
        Changed,
        "the library was changed elsewhere meanwhile (revision {} -> {current}), so nothing was sent",
        lib.revision
      )
    );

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
      artwork::upload(cli, with.courier()?, songs, image, &mut run).await?;
    }

    if !fields.is_empty() {
      let again = if images.is_empty() {
        None
      } else {
        Some(Listing::read(cli).await?)
      };

      let lib = again.as_ref().unwrap_or(lib);
      edits::apply(cli, sending, lib, fields, Some(&mut run)).await?;
    }

    artwork::take_off(cli, &bare, &mut run).await?;
  }

  with.mend_run(&id).await
}

/// Apple's picture for a catalog album.
async fn picture(catalog: &Catalog, album: u64) -> Result<Image> {
  let url = catalog.artwork(album).await?;

  Image::read(catalog.download(url).await?)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn wrote(what: &str) -> Result<Kind> {
    kind("20261226-000000", &[Entry::new(what, 1, "One", vec![])])
  }

  #[test]
  fn every_write_finds_its_undo() {
    for (what, want) in [
      ("title", Kind::Songs),
      (history::COVER, Kind::Songs),
      (link::LINK, Kind::Songs),
      ("love of song", Kind::Marks),
      ("pins: unpin", Kind::Marks),
      ("added from Apple Music: song", Kind::Added),
      ("added from Apple Music: playlist", Kind::Added),
      ("playlist created", Kind::Playlists),
      ("playlist name", Kind::Playlists),
    ] {
      assert_eq!(wrote(what).unwrap(), want, "{what}");
    }

    assert!(wrote(history::UPLOAD).is_err());
    assert!(wrote(delete::DELETED).is_err());
  }

  #[test]
  fn a_plan_is_only_for_songs() {
    let lib = Listing {
      revision: 1,
      items: Arc::default(),
    };

    let pins = [Entry::new("pins: pin", 1, "One", vec![])];

    assert!(plan(Path::new("."), &lib, "20261226-000000", &pins, false).is_err());
  }
}
