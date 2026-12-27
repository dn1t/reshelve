//! Songs that are in playlists and not in the library: taking songs out of the library that way,
//! and putting them back in.
//!
//! ```text
//! out   POST …/edit       mebr { mstc; mlid=0; musr; mikd=2; ajDM=1; mida { miid … }; aeMk=1 }
//! in    POST …/cloud-add  ajCA { mstc; mlid=0; musr; mikd=1; mida { miid … } }
//! ```
//!
//! Such a song has `ajpo` 1, and its dates added (`asda`, `meia`) are 0; both come back with it
//! [live]. An upload can start out like this: `is-playlist-only` in its description [live].
//!
//! `ajDM` 1 means "as the user's setting for playlist songs says". The setting comes with the
//! revision, as `ajFA`: 1 adds them to the library, 2 only to the playlist [code]. With 1 Apple's
//! Mac app deletes the song everywhere instead, so this goes on only with 2, and never sends the
//! setting. A song that no playlist has is deleted for good by the same request [live].

use crate::error::fault;
use crate::net::client::{
  SUBSCRIPTION, StoreClient, UPLOADED, is_video, listed, no_video, only_in_playlists,
};
use crate::ops::edits::{Left, Listing};
use crate::ops::history::{Change, Entry, Run};
use crate::ops::playlists::{self, Action};
use crate::wire::daap::{self, Node, container, u8_, u32_};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const OUT: &str = "out of the library, kept in playlists";
const BACK: &str = "back into the library";
/// What may change on a song that goes out or comes back.
const MOVES: [&str; 3] = ["ajpo", "asda", "meia"];
/// `ajFA`: songs that are put into a playlist stay out of the library.
const PLAYLIST_ONLY: u64 = 2;
/// More in one request was not tried with Apple's server.
const MOST: usize = 100;

/// Songs to move out of the library or back into it. Nothing has been sent.
pub struct Move {
  out: bool,
  /// Where the library stands. At any other revision it is read again before each request.
  pub revision: u32,
  entries: Vec<Entry>,
  items: Arc<Vec<Node>>,
  lists: Arc<Vec<Node>>,
}

impl Move {
  /// What will be in the journal.
  pub fn entries(&self) -> &[Entry] {
    &self.entries
  }

  /// Whether the songs leave the library.
  pub fn is_out(&self) -> bool {
    self.out
  }
}

/// Fails unless the account keeps songs of playlists out of the library, by what
/// `StoreClient::current_state` says.
pub fn check_setting(setting: Option<u64>) -> Result<()> {
  match setting {
    Some(PLAYLIST_ONLY) => Ok(()),
    Some(_) => bail!(fault!(
      Invalid,
      "this account adds songs of playlists to the library, by a setting in Music. Apple would then take the songs out of their playlists too, so nothing was sent"
    )),
    None => bail!(fault!(
      Unexpected,
      "the server did not say how this account treats songs of playlists, so nothing was sent"
    )),
  }
}

/// Work out how to move songs, each with the write it takes back. Those that are where they should
/// be are left out. Offline.
pub fn plan(
  lib: &Listing,
  lists: &Arc<Vec<Node>>,
  out: bool,
  songs: impl IntoIterator<Item = (u32, Option<String>)>,
) -> Result<Move> {
  let all = rows(&lib.items)?;
  let held = playlists::held(lists)?;
  let (mut seen, mut entries) = (BTreeSet::new(), Vec::new());

  for (song, undoes) in songs {
    let row = all
      .get(&song)
      .ok_or_else(|| fault!(NotFound, "song {song} is not in this library"))?;

    if !seen.insert(song) || only_in_playlists(row) == out {
      continue;
    }

    let title = daap::find_str(row, "minm").unwrap_or_default();

    if out {
      ensure!(!is_video(row), no_video(&title));
      ensure!(
        [UPLOADED, SUBSCRIPTION].contains(&daap::find_u64(row, "aeCM")),
        fault!(
          Invalid,
          "{song} {title:?} is neither an upload nor from Apple Music; taking such songs out of the library was not tried"
        )
      );
      ensure!(
        held.contains(&song),
        fault!(
          Invalid,
          "{song} {title:?} is in no ordinary playlist, so Apple would delete it for good. Put it into one first"
        )
      );
    }

    // `new` stays None, so that nothing can take this for values to send.
    let changes = MOVES.map(|code| Change::of(row, code, None)).to_vec();
    entries.push(Entry {
      undoes,
      ..Entry::new(if out { OUT } else { BACK }, song, &title, changes)
    });
  }

  Ok(Move {
    out,
    revision: lib.revision,
    entries,
    items: lib.items.clone(),
    lists: lists.clone(),
  })
}

pub fn wrote(entries: &[Entry]) -> bool {
  entries.iter().any(|e| [OUT, BACK].contains(&&*e.what))
}

/// Work out how to take such a run back. Songs that are gone meanwhile are left.
pub fn undo(
  lib: &Listing,
  lists: &Arc<Vec<Node>>,
  id: &str,
  entries: &[Entry],
) -> Result<(Move, Vec<Left>)> {
  let was_out = entries.first().is_some_and(|e| e.what == OUT);
  let all = rows(&lib.items)?;
  let (here, gone): (Vec<&Entry>, Vec<&Entry>) =
    entries.iter().partition(|e| all.contains_key(&e.song));

  let songs = here
    .into_iter()
    .map(|e| (e.song, Some(format!("{id}:{}", e.n))));
  let left = gone
    .into_iter()
    .map(|e| Left {
      entry: e.clone(),
      why: "it is gone for good".into(),
    })
    .collect();

  Ok((plan(lib, lists, !was_out, songs)?, left))
}

fn request(out: bool, songs: &[u32], revision: u32, time: u32) -> Vec<u8> {
  let list: Vec<u8> = songs.iter().flat_map(|s| u32_("miid", *s)).collect();
  let mut body = [
    u32_("mstc", time),
    u32_("mlid", 0),
    u32_("musr", revision),
    u8_("mikd", if out { 2 } else { 1 }),
  ]
  .concat();

  if out {
    body.extend(u32_("ajDM", 1));
  }

  body.extend(container("mida", &list));

  if out {
    body.extend(u32_("aeMk", 1));
  }

  container(if out { "mebr" } else { "ajCA" }, &body)
}

/// The songs by id. Fails if one is listed twice or some are missing.
fn rows(items: &[Node]) -> Result<BTreeMap<u32, &[Node]>> {
  let mut out = BTreeMap::new();
  ensure!(
    listed(items).len() as u64 >= daap::find_u64(items, "mtco"),
    "the server did not list all songs"
  );

  for row in listed(items) {
    let id = daap::find_u32(row, "miid").unwrap_or(0);
    ensure!(
      id != 0 && out.insert(id, row).is_none(),
      "song id {id} is listed twice or missing"
    );
  }

  Ok(out)
}

/// A song's fields in one order, but for those in `without`.
fn fields(row: &[Node], without: &[&str]) -> Vec<Vec<u8>> {
  let mut out: Vec<Vec<u8>> = row
    .iter()
    .filter(|n| match n {
      Node::Leaf { code, .. } | Node::Container { code, .. } => !without.contains(&&**code),
    })
    .map(|n| daap::encode(std::slice::from_ref(n)))
    .collect();
  out.sort();
  out
}

/// What is not as moving only these songs should leave it.
fn differences(out: bool, songs: &[u32], before: &[Node], now: &[Node]) -> Result<Vec<String>> {
  let (old, new) = (rows(before)?, rows(now)?);
  let mut wrong = Vec::new();

  for (id, was) in &old {
    let Some(is) = new.get(id) else {
      wrong.push(format!("song {id} is gone"));
      continue;
    };

    let ours = songs.contains(id);
    let without: &[&str] = if ours { &MOVES } else { &[] };

    if fields(was, without) != fields(is, without) {
      wrong.push(format!("song {id} changed"));
    }

    if ours && only_in_playlists(is) != out {
      let place = if out { "still in" } else { "not in" };
      wrong.push(format!("song {id} is {place} the library"));
    }
  }

  wrong.extend(
    new
      .keys()
      .filter(|id| !old.contains_key(id))
      .map(|id| format!("song {id} is new")),
  );

  Ok(wrong)
}

/// Move them.
pub async fn apply(cli: &StoreClient, history: &Path, what: Move) -> Result<()> {
  let Move {
    out,
    mut revision,
    entries,
    mut items,
    mut lists,
  } = what;

  if entries.is_empty() {
    return Ok(());
  }

  let songs: Vec<u32> = entries.iter().map(|e| e.song).collect();
  let mut run = Run::begin(history, cli, &items).await?;
  run.plan_all(entries, revision, "waiting")?;

  for (n, chunk) in songs.chunks(MOST).enumerate() {
    let places: Vec<usize> = (n * MOST..n * MOST + chunk.len()).collect();
    let (current, setting) = cli.current_state().await?;

    if out {
      check_setting(setting)?;
    }

    if current != revision {
      (items, lists) = (cli.items().await?.into(), cli.playlists().await?.into());
      revision = current;

      // For a song that left its last playlist meanwhile, going out would be the end.
      let (all, held) = (rows(&items)?, playlists::held(&lists)?);
      ensure!(
        chunk
          .iter()
          .all(|s| all.contains_key(s) && (!out || held.contains(s))),
        fault!(
          Changed,
          "the library was changed elsewhere meanwhile, and one of the songs is gone or in no playlist anymore; nothing more was sent. Read the library again and make a new plan"
        )
      );
    }

    run.mark(&places, "planned")?;

    let body = request(out, chunk, revision, playlists::now()?);
    let sent = match out {
      true => cli.send_edit(&body).await,
      false => cli.send("cloud-add", &body).await,
    };

    let reply = match sent {
      Ok(reply) => reply,
      Err(e) => {
        run.mark(&places, "failed, may or may not have been applied")?;
        return Err(e);
      }
    };

    run.mark(&places, "sent")?;

    let mut wrong = Vec::new();

    for attempt in 0..4 {
      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(2)).await; // the listing can lag an edit by a moment
      }

      let (now, lists_now) = (cli.items().await?, cli.playlists().await?);
      wrong = differences(out, chunk, &items, &now)?;
      wrong.extend(playlists::changed(&lists, &lists_now)?);

      if wrong.is_empty() {
        (items, lists) = (now.into(), lists_now.into());
        break;
      }
    }

    if !wrong.is_empty() {
      run.mark(&places, &format!("sent, but {}", wrong.join("; ")))?;
      bail!(fault!(
        Unverified,
        "the library is not as this should leave it. Stop and look:\n  {}",
        wrong.join("\n  ")
      ));
    }

    run.mark(&places, "confirmed")?;
    revision = daap::find_u32(&reply, "musr").unwrap_or(0);
  }

  Ok(())
}

/// Put songs that were just uploaded for one playlist only into it. If that fails they go into the
/// library, so that none is lost.
pub async fn settle(cli: &StoreClient, history: &Path, list: u32, songs: &[u32]) -> Result<()> {
  if let Err(e) = put_in(cli, history, list, songs).await {
    let saved = async {
      let (lib, lists) = (Listing::read(cli).await?, cli.playlists().await?.into());
      let songs = songs.iter().map(|s| (*s, None));
      apply(cli, history, plan(&lib, &lists, false, songs)?).await
    };

    return Err(match saved.await {
      Ok(()) => e.context(
        "the songs are uploaded, but could not be put into the playlist; they are in the library instead",
      ),
      Err(worse) => e.context(format!(
        "the songs are uploaded, but are neither in the playlist nor in the library ({worse:#}). Put {songs:?} into one of them before Apple drops them"
      )),
    });
  }

  let items = cli.items().await?;

  for row in listed(&items) {
    let id = daap::find_u32(row, "miid").unwrap_or(0);

    if songs.contains(&id) && !only_in_playlists(row) {
      let title = daap::find_str(row, "minm").unwrap_or_default();
      cli.warn(format!(
        "{title:?} is in the playlist, but Apple put it into the library too"
      ));
    }
  }

  Ok(())
}

async fn put_in(cli: &StoreClient, history: &Path, list: u32, songs: &[u32]) -> Result<()> {
  let (lib, lists) = (Listing::read(cli).await?, cli.playlists().await?);
  let there = playlists::songs_in(&lists, list)?;
  let new: Vec<u32> = songs
    .iter()
    .copied()
    .filter(|s| !there.contains(s))
    .collect();

  if new.is_empty() {
    return Ok(());
  }

  let plan = playlists::prepare(history, &lib, &lists, Action::AddSongs(list, new))?;
  playlists::apply(cli, history, plan, None, false)
    .await
    .context("adding them to the playlist failed")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn requests_as_sent_live() {
    let hex = |out| daap::hex(&request(out, &[11, 12], 77, 5)).to_lowercase();

    assert_eq!(
      hex(true),
      "6d656272000000656d7374630000000400000005\
       6d6c696400000004000000006d757372000000040000004d6d696b640000000102\
       616a444d00000004000000016d696461000000186d696964000000040000000b6d696964000000040000000c61654d6b0000000400000001"
    );
    assert_eq!(
      hex(false),
      "616a43410000004d6d7374630000000400000005\
       6d6c696400000004000000006d757372000000040000004d6d696b640000000101\
       6d696461000000186d696964000000040000000b6d696964000000040000000c"
    );
  }
}
