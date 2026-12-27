//! Adding songs, music videos, albums and playlists of the Apple Music catalog to the library, as the apps' "Add to Library" does,
//! and taking such an addition back. Only under the account's own subscription; Apple decides what it may have.
//!
//! ```text
//! POST databases/1/cloud-add
//! ajCA { mstc; mlid=0; musr; mikd=2; mida { ajCI "catalog id of a song or album" … } }   [recorded on Windows]
//! ajCA { mstc; mlid=0; musr; mikd=1; mida { ajPG "pl.…" } }                              [iOS code]
//! ```

use crate::error::fault;
use crate::net::catalog::Catalog;
use crate::net::client::{StoreClient, listed};
use crate::ops::history::{Change, Entry, Run};
use crate::ops::playlists;
use crate::wire::daap::{self, Node, container, tlv, u8_, u32_};
use anyhow::{Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

const ADDED: &str = "added from Apple Music";
/// `aeCM` of a song and `aePK` of a playlist that come from Apple Music.
const APPLES_SONG: u64 = 8;
const APPLES_LIST: u64 = 7;
const ASKED: &str = "asked Apple Music for";
const REMOVED: &str = "taken out again";

/// Something in the Apple Music catalog, by the id its page on music.apple.com has.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CatalogItem {
  /// One song.
  Song(u64),
  /// One music video.
  MusicVideo(u64),
  /// A whole album.
  Album(u64),
  /// A playlist, by an id like `pl.f4d106fed2bd41149aaacabb233eb5eb`.
  Playlist(String),
}

impl CatalogItem {
  fn request(&self, revision: u32, time: u32) -> Vec<u8> {
    let (kind, key) = match self {
      CatalogItem::Song(id) | CatalogItem::MusicVideo(id) | CatalogItem::Album(id) => {
        (2, tlv("ajCI", id.to_string().as_bytes()))
      }
      CatalogItem::Playlist(id) => (1, tlv("ajPG", id.as_bytes())),
    };

    container(
      "ajCA",
      &[
        u32_("mstc", time),
        u32_("mlid", 0),
        u32_("musr", revision),
        u8_("mikd", kind),
        container("mida", &key),
      ]
      .concat(),
    )
  }
}

/// `mebr` as in delete.rs; `kind` 2 for songs, 1 for playlists.
fn removal(kind: u8, ids: &[u32], revision: u32, time: u32) -> Vec<u8> {
  let list: Vec<u8> = ids.iter().flat_map(|i| u32_("miid", *i)).collect();
  let mut body = [
    u32_("mstc", time),
    u32_("mlid", 0),
    u32_("musr", revision),
    u8_("mikd", kind),
  ]
  .concat();

  if kind == 2 {
    body.extend(u32_("ajDM", 0));
  }

  body.extend(container("mida", &list));

  if kind == 2 {
    body.extend(u32_("aeMk", 1));
  }

  container("mebr", &body)
}

/// An entry's own value of a code: a playlist also holds the ids of its songs, and lists them first.
fn own(row: &[Node], want: &str) -> u64 {
  row
    .iter()
    .find_map(|n| match n {
      Node::Leaf { code, bytes } if code == want && bytes.len() <= 8 => {
        Some(bytes.iter().fold(0, |a, b| a << 8 | u64::from(*b)))
      }
      _ => None,
    })
    .unwrap_or(0)
}

fn id_of(row: &[Node]) -> u32 {
  own(row, "miid") as u32
}

type Rows = BTreeMap<u32, Vec<Vec<u8>>>;

/// Each entry's fields, sorted.
fn rows(nodes: &[Node]) -> Rows {
  listed(nodes)
    .into_iter()
    .map(|r| {
      let mut f: Vec<Vec<u8>> = r
        .iter()
        .map(|n| daap::encode(std::slice::from_ref(n)))
        .collect();
      f.sort();
      (id_of(r), f)
    })
    .collect()
}

fn text(row: &[Node], code: &str) -> String {
  daap::find_str(row, code).unwrap_or_default()
}

/// Everything that was there and is not as it was, but for `gone`.
fn hurt(what: &str, before: &Rows, now: &Rows, gone: &BTreeSet<u32>) -> Vec<String> {
  let mut out = Vec::new();

  for (id, row) in before {
    match now.get(id) {
      None if !gone.contains(id) => out.push(format!("{what} {id} is gone")),
      Some(_) if gone.contains(id) => out.push(format!("{what} {id} is still there")),
      Some(r) if r != row => out.push(format!("{what} {id} changed")),
      _ => {}
    }
  }

  out
}

fn new_ids(before: &Rows, now: &Rows) -> Vec<u32> {
  now
    .keys()
    .filter(|i| !before.contains_key(i))
    .copied()
    .collect()
}

/// An id that can be one.
pub fn check(want: &CatalogItem) -> Result<()> {
  let sound = match want {
    CatalogItem::Song(id) | CatalogItem::MusicVideo(id) | CatalogItem::Album(id) => *id > 0,
    CatalogItem::Playlist(id) => {
      id.len() > 3
        && id.starts_with("pl.")
        && id
          .bytes()
          .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    }
  };

  ensure!(
    sound,
    fault!(Invalid, "{want:?} is not an id of the Apple Music catalog")
  );
  Ok(())
}

/// What the catalog calls it. A playlist's name is known only once it is added.
pub async fn title(catalog: &Catalog, want: &CatalogItem) -> Result<String> {
  Ok(match want {
    CatalogItem::Song(id) | CatalogItem::MusicVideo(id) => {
      let found = catalog.song(*id).await?;
      let video = matches!(want, CatalogItem::MusicVideo(_));
      ensure!(
        found.video == video,
        fault!(
          Invalid,
          "{id} is the {} {:?}, not a {}",
          if found.video { "music video" } else { "song" },
          found.title,
          if video { "music video" } else { "song" }
        )
      );

      found.title
    }
    CatalogItem::Album(id) => {
      catalog
        .album(*id)
        .await?
        .ok_or_else(|| fault!(NotFound, "album {id} is not in this country's catalog"))?
        .title
    }
    CatalogItem::Playlist(id) => id.clone(),
  })
}

/// How many songs of it are in the library already.
pub fn present(want: &CatalogItem, items: &[Node]) -> usize {
  let (code, id) = match want {
    CatalogItem::Song(id) | CatalogItem::MusicVideo(id) => ("ajsa", *id),
    CatalogItem::Album(id) => ("aePI", *id),
    CatalogItem::Playlist(_) => return 0,
  };

  listed(items)
    .iter()
    .filter(|r| daap::find_u64(r, code) == id)
    .count()
}

/// What the journal says before it is known what came.
pub fn planned(title: &str) -> Entry {
  Entry::new(ASKED, 0, title, vec![])
}

/// Add it, as "Add to Library" does; `title` is what `title` gave. Nothing new may appear, which is
/// only logged and written down.
pub async fn add(cli: &StoreClient, history: &Path, want: &CatalogItem, title: &str) -> Result<()> {
  let revision = cli.current_revision().await?;
  let (lists, items) = (cli.playlists_all().await?, cli.items().await?);

  if let CatalogItem::Playlist(id) = want {
    ensure!(
      !listed(&lists).iter().any(|r| text(r, "ajPG") == *id),
      fault!(Invalid, "this playlist is in the library already")
    );
  }

  let (songs, sets) = (rows(&items), rows(&lists));
  let mut run = Run::begin(history, cli, &items).await?;
  let current = cli.current_revision().await?;

  ensure!(
    current == revision,
    fault!(
      Changed,
      "the library was changed elsewhere meanwhile (revision {revision} -> {current}); nothing was added. Run it again"
    )
  );

  let at = run.plan(planned(title), revision)?;
  let time = playlists::now()?;

  if let Err(e) = cli.send("cloud-add", &want.request(revision, time)).await {
    run.finish(at, "failed, may or may not have been applied")?;
    return Err(e);
  }

  run.finish(at, "sent")?;

  let (mut items, mut lists, mut fresh) = (items, lists, (vec![], vec![]));
  let mut last = usize::MAX;

  for _ in 0..8 {
    tokio::time::sleep(Duration::from_secs(2)).await;
    (items, lists) = (cli.items().await?, cli.playlists_all().await?);
    fresh = (
      new_ids(&songs, &rows(&items)),
      new_ids(&sets, &rows(&lists)),
    );
    let n = fresh.0.len() + fresh.1.len();

    if n > 0 && n == last {
      break; // two listings in a row agree
    }

    last = n;
  }

  let none = BTreeSet::new();
  let mut wrong = hurt("song", &songs, &rows(&items), &none);
  wrong.extend(hurt("playlist", &sets, &rows(&lists), &none));

  let mut made = Vec::new();

  for (ids, nodes, kind) in [(&fresh.0, &items, "song"), (&fresh.1, &lists, "playlist")] {
    for r in listed(nodes)
      .into_iter()
      .filter(|r| ids.contains(&id_of(r)))
    {
      let (id, name) = (id_of(r), text(r, "minm"));
      log::info!("new {kind} {id}  {name:?}");
      made.push(Entry::new(
        &format!("{ADDED}: {kind}"),
        id,
        &name,
        vec![Change::of(
          r,
          if kind == "song" { "ajsa" } else { "ajPG" },
          None,
        )],
      ));
    }
  }

  let count = made.len();
  run.plan_all(made, revision, "confirmed")?;

  if !wrong.is_empty() {
    run.finish(at, &format!("sent, but {}", wrong.join("; ")))?;
    bail!(fault!(
      Unverified,
      "something else in the library is not as before. Stop and look:\n  {}",
      wrong.join("\n  ")
    ));
  }

  if count == 0 {
    run.finish(at, "sent, nothing new appeared")?;
    cli.warn(
      "Apple took the request, but nothing new is in the library (it may be there already)".into(),
    );
    return Ok(());
  }

  run.finish(at, "confirmed")?;

  log::info!("confirmed: {count} new; every other song and playlist is as before");

  Ok(())
}

pub fn wrote(entries: &[Entry]) -> bool {
  entries
    .iter()
    .any(|e| e.what.starts_with(ADDED) || e.what == ASKED || e.what == REMOVED)
}

/// Entries that an earlier run added, to be taken out again. Nothing has been sent.
pub struct Removal {
  /// The run that added them.
  id: String,
  force: bool,
  /// Where the library stands: the removal is refused at any other revision.
  pub revision: u32,
  items: Vec<Node>,
  lists: Vec<Node>,
  /// Id, title, and number in the journal of that run.
  songs: Vec<(u32, String, usize)>,
  sets: Vec<(u32, String, usize)>,
}

impl Removal {
  /// What will be in the journal.
  pub fn entries(&self) -> Vec<Entry> {
    self
      .sets
      .iter()
      .chain(&self.songs)
      .map(|x| self.entry(x))
      .collect()
  }

  fn entry(&self, (song, title, n): &(u32, String, usize)) -> Entry {
    Entry {
      undoes: Some(format!("{}:{n}", self.id)),
      ..Entry::new(REMOVED, *song, title, vec![])
    }
  }
}

/// Work out what the run added and is still there: entries it made, still the same Apple Music
/// thing, never anything else. Stars, plays and tag changes on the entries are lost with them. With
/// `force`, songs that are in playlists by now are taken out all the same. None if nothing is left.
/// Read-only.
pub async fn plan_undo(
  cli: &StoreClient,
  id: &str,
  entries: &[Entry],
  force: bool,
) -> Result<Option<Removal>> {
  ensure!(
    !entries.iter().any(|e| e.what == REMOVED),
    fault!(
      Invalid,
      "run {id} took an addition out; add it again instead"
    )
  );
  let revision = cli.current_revision().await?;
  let (lists, items) = (cli.playlists_all().await?, cli.items().await?);
  let (mut songs, mut sets) = (Vec::new(), Vec::new());

  for e in entries.iter().filter(|e| e.what.starts_with(ADDED)) {
    let kind_song = e.what.ends_with("song");
    let (nodes, code) = if kind_song {
      (&items, "ajsa")
    } else {
      (&lists, "ajPG")
    };

    let Some(row) = listed(nodes).into_iter().find(|r| id_of(r) == e.song) else {
      log::info!("already gone: {} {:?}", e.song, e.title);
      continue;
    };

    let same = e
      .changes
      .iter()
      .any(|c| c.code == code && Change::of(row, code, None).old == c.old);

    let apples = if kind_song {
      own(row, "aeCM") == APPLES_SONG
    } else {
      own(row, "aePK") == APPLES_LIST
    };

    ensure!(
      same && apples,
      fault!(
        Invalid,
        "{} {:?} is no longer the Apple Music entry this run added; nothing was taken out",
        e.song,
        e.title
      )
    );

    if kind_song {
      let places = playlists::places(e.song, &lists)?;
      ensure!(
        places.is_empty() || force,
        fault!(
          Invalid,
          "{} {:?} is in {} by now; force it to take it out all the same",
          e.song,
          e.title,
          places.join("; ")
        )
      );
      songs.push((e.song, e.title.clone(), e.n));
    } else {
      sets.push((e.song, e.title.clone(), e.n));
    }

    log::info!("take out {} {:?}", e.song, e.title);
  }

  Ok((!songs.is_empty() || !sets.is_empty()).then(|| Removal {
    id: id.into(),
    force,
    revision,
    items,
    lists,
    songs,
    sets,
  }))
}

/// Take them out.
pub async fn remove(cli: &StoreClient, history: &Path, what: Removal) -> Result<()> {
  let (before, before_sets) = (rows(&what.items), rows(&what.lists));
  let mut run = Run::begin(history, cli, &what.items).await?;
  let mut current = cli.current_revision().await?;

  ensure!(
    current == what.revision,
    fault!(
      Changed,
      "the library was changed elsewhere meanwhile; nothing was taken out"
    )
  );

  let mut gone = (BTreeSet::new(), BTreeSet::new());

  for (kind, list) in [(1u8, &what.sets), (2, &what.songs)] {
    if list.is_empty() {
      continue;
    }

    let first = run.entries.len();
    let planned = list.iter().map(|x| what.entry(x)).collect();
    run.plan_all(planned, current, "planned")?;

    let places: Vec<usize> = (first..run.entries.len()).collect();
    let ids: Vec<u32> = list.iter().map(|x| x.0).collect();
    let time = playlists::now()?;

    let reply = match cli.send_edit(&removal(kind, &ids, current, time)).await {
      Ok(r) => r,
      Err(e) => {
        run.mark(&places, "failed, may or may not have been applied")?;
        return Err(e);
      }
    };

    run.mark(&places, "sent")?;
    current = daap::find_u32(&reply, "musr").unwrap_or(current + 1);

    if kind == 2 {
      gone.0.extend(ids)
    } else {
      gone.1.extend(ids)
    }
  }

  let mut wrong = Vec::new();

  for attempt in 0..4 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await;
    }

    wrong = hurt("song", &before, &rows(&cli.items().await?), &gone.0);

    // Forced, the playlists the songs were in change too.
    if !what.force {
      wrong.extend(hurt(
        "playlist",
        &before_sets,
        &rows(&cli.playlists_all().await?),
        &gone.1,
      ));
    }

    if wrong.is_empty() {
      break;
    }
  }

  let all: Vec<usize> = (0..run.entries.len()).collect();

  if !wrong.is_empty() {
    run.mark(&all, &format!("sent, but {}", wrong.join("; ")))?;
    bail!(fault!(
      Unverified,
      "the library is not as expected. Stop and look:\n  {}",
      wrong.join("\n  ")
    ));
  }

  run.mark(&all, "confirmed")?;

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The recorded request that added an album, apart from its time.
  #[test]
  fn as_recorded() {
    let got = daap::hex(&CatalogItem::Album(1388853738).request(0x01312d01, 5)).to_lowercase();
    assert_eq!(
      got,
      "616a4341000000476d737463000000040000000\
            56d6c696400000004000000006d7573720000000401312d016d696b6400000001026d69646100000012616a43490000000a31333838383533373338"
    );
  }

  #[test]
  fn ids_that_cannot_be() {
    for bad in ["zz", "pl.", "pl.a b", "5"] {
      assert!(check(&CatalogItem::Playlist(bad.into())).is_err(), "{bad}");
    }

    assert!(check(&CatalogItem::Album(0)).is_err());
    assert!(check(&CatalogItem::Playlist("pl.f4d106fed2bd".into())).is_ok());
  }
}
