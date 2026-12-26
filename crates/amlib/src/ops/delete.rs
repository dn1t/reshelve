//! Taking one song out of the library. There is no way back: an upload Apple holds is gone, and
//! adding the song again makes a new entry with a new id, date added and play count.
//!
//! The request was read in Apple's code; the server took it, and took the song out of its playlist
//! too [live, once]:
//!
//! ```text
//! mebr { mstc; mlid=0; musr; mikd=2; ajDM=0; mida { miid }; aeMk=1 }
//! ```

use crate::net::client::{StoreClient, listed};
use crate::ops::history::{Change, Entry, Run};
use crate::ops::playlists;
use crate::wire::daap::{self, Node, container, u8_, u32_};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub const DELETED: &str = "song deleted";

fn request(song: u32, revision: u32, time: u32) -> Vec<u8> {
  let body = [
    u32_("mstc", time),
    u32_("mlid", 0),
    u32_("musr", revision),
    u8_("mikd", 2),
    // BulkDeleteMode: 0 everywhere, 1 what the user's setting says.
    u32_("ajDM", 0),
    container("mida", &u32_("miid", song)),
    u32_("aeMk", 1),
  ];

  container("mebr", &body.concat())
}

/// Every song's fields, sorted: the server lists them in another order each time [live]. Fails when one id is listed twice.
fn rows(items: &[Node]) -> Result<BTreeMap<u32, Vec<Vec<u8>>>> {
  let mut out = BTreeMap::new();
  ensure!(
    listed(items).len() as u64 >= daap::find_u64(items, "mtco"),
    "the server did not list all songs"
  );

  for row in listed(items) {
    let id = daap::find_u32(row, "miid").unwrap_or(0);
    let mut fields: Vec<Vec<u8>> = row
      .iter()
      .map(|n| daap::encode(std::slice::from_ref(n)))
      .collect();
    fields.sort();
    ensure!(
      id != 0 && out.insert(id, fields).is_none(),
      "song id {id} is listed twice or missing, so it is not clear what would be deleted"
    );
  }

  Ok(out)
}

fn text(row: &[Node], code: &str) -> String {
  daap::find_str(row, code).unwrap_or_default()
}

/// What is not as deleting only `song` should leave it.
fn differences(
  song: u32,
  before: &BTreeMap<u32, Vec<Vec<u8>>>,
  lists: &[Node],
  items: &[Node],
  lists_now: &[Node],
) -> Result<Vec<String>> {
  let after = rows(items)?;
  let mut wrong = Vec::new();

  if after.contains_key(&song) {
    wrong.push(format!("song {song} is still in the library"));
  }
  for (id, row) in before.iter().filter(|(id, _)| **id != song) {
    match after.get(id) {
      None => wrong.push(format!("song {id} is gone too")),
      Some(now) if now != row => wrong.push(format!("song {id} changed")),
      _ => {}
    }
  }
  wrong.extend(
    after
      .keys()
      .filter(|id| !before.contains_key(id))
      .map(|id| format!("song {id} is new")),
  );
  wrong.extend(playlists::changed_without(song, lists, lists_now)?);

  Ok(wrong)
}

/// What deleting one song would take away, to show before `delete`. Nothing has been sent.
pub struct Deletion {
  pub song: u32,
  pub title: String,
  pub artist: String,
  pub album: String,
  /// The playlists that list it, in words; smart ones are not looked at.
  pub playlists: Vec<String>,
  /// Other entries with this title and artist, which stay: id and album.
  pub same_named: Vec<(u32, String)>,
  revision: u32,
  items: Vec<Node>,
  lists: Vec<Node>,
}

/// Look up what would be deleted. Read-only.
pub async fn prepare(cli: &StoreClient, song: u32) -> Result<Deletion> {
  // The revision first: anything that changes from here on makes it move.
  let revision = cli.current_revision(0).await?;
  let (lists, items) = (cli.playlists().await?, cli.items().await?);

  describe(song, revision, lists, items)
}

fn describe(song: u32, revision: u32, lists: Vec<Node>, items: Vec<Node>) -> Result<Deletion> {
  rows(&items)?;

  let all = listed(&items);
  let row = all
    .iter()
    .find(|r| daap::find_u32(r, "miid") == Some(song))
    .ok_or_else(|| anyhow!("song {song} is not in this library"))?;
  let title = text(row, "minm");
  ensure!(
    !title.is_empty(),
    "song {song} has no title to confirm, so it is not deleted"
  );

  let artist = text(row, "asar");
  let same_named = all
    .iter()
    .filter_map(|r| {
      let id = daap::find_u32(r, "miid")?;
      (id != song && text(r, "minm") == title && text(r, "asar") == artist)
        .then(|| (id, text(r, "asal")))
    })
    .collect();
  let album = text(row, "asal");
  let playlists = playlists::places(song, &lists)?;

  Ok(Deletion {
    song,
    title,
    artist,
    album,
    playlists,
    same_named,
    revision,
    items,
    lists,
  })
}

/// Delete the song for good. `confirm_title` must be its exact title. This cannot be undone, by
/// this library or by Apple's apps; if the only copy is Apple's, it is lost. Returns the run's name
/// in the history, which keeps the library as it was and this song's entry.
pub async fn delete(
  cli: &StoreClient,
  history: &Path,
  what: Deletion,
  confirm_title: &str,
) -> Result<String> {
  let Deletion {
    song,
    ref title,
    revision,
    ..
  } = what;
  ensure!(
    !cli.is_dry_run(),
    "this client is a dry run, so nothing can be sent"
  );
  ensure!(
    confirm_title == title,
    "the title to confirm is {confirm_title:?}, but song {song} is {title:?}; nothing was deleted"
  );

  let all = listed(&what.items);
  let row = all
    .iter()
    .find(|r| daap::find_u32(r, "miid") == Some(song))
    .context("the song is not in the listing")?;
  let before = rows(&what.items)?;

  let mut run = Run::begin(history, cli, &what.items).await?;

  let mut kept: Vec<Change> = row
    .iter()
    .filter_map(|n| match n {
      Node::Leaf { code, .. } => Some(Change::of(row, code, None)),
      Node::Container { .. } => None,
    })
    .collect();
  kept.sort_by_key(|c| c.code != "minm");
  // `new` stays None throughout, so that nothing can take this entry for a value to send.
  kept.push(Change {
    code: "places".into(),
    old: what.playlists.join("; ").into(),
    new: None,
    after: None,
  });

  let current = cli.current_revision(0).await?;
  ensure!(
    current == revision,
    "the library was changed elsewhere meanwhile (revision {revision} -> {current}); nothing was deleted. Run it again"
  );

  let at = run.plan(Entry::new(DELETED, song, title, kept), revision)?;
  let time = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)?
    .as_secs() as u32;
  let reply = match cli.send_edit(&request(song, revision, time)).await {
    Ok(r) => r,
    Err(e) => {
      run.finish(at, "failed, may or may not have been applied")?;
      return Err(e.context(format!("run {}", run.id)));
    }
  };
  run.finish(at, "sent")?;

  let mut wrong = Vec::new();

  for attempt in 0..3 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await; // the listing can lag an edit by a moment
    }

    let (items, lists) = (cli.items().await?, cli.playlists().await?);
    wrong = differences(song, &before, &what.lists, &items, &lists)?;
    if wrong.is_empty() {
      break;
    }
  }

  let now = daap::find_u32(&reply, "musr").unwrap_or(0);
  if now != revision + 1 {
    wrong.push(format!(
      "the revision went from {revision} to {now}, not up by one"
    ));
  }

  if !wrong.is_empty() {
    run.finish(at, &format!("sent, but {}", wrong.join("; ")))?;
    bail!(
      "the library is not as deleting only this song should leave it (run {}). Stop and look:\n  {}",
      run.id,
      wrong.join("\n  ")
    );
  }
  run.finish(at, "confirmed")?;

  Ok(run.id.clone())
}

/// A deleted song has no way back, so undo and resume must not try.
pub fn refuse(run: &str, entries: &[Entry]) -> Result<()> {
  if let Some(e) = entries.iter().find(|e| e.what == DELETED) {
    bail!(
      "deleting {} {:?} cannot be undone or gone on with. What is known about it is in history run {run}: its entry and playlists in journal.jsonl, the whole library before it in items.dmap",
      e.song,
      e.title
    );
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// The layout read in Apple's code.
  #[test]
  fn request_layout() {
    let want = "6d656272000000596d7374630000000400000005\
                6d6c696400000004000000006d757372000000040000004d6d696b640000000102\
                616a444d00000004000000006d6964610000000c6d696964000000040000000b61654d6b0000000400000001";

    assert_eq!(daap::hex(&request(11, 77, 5)).to_lowercase(), want);
  }

  #[test]
  fn says_what_would_go_and_what_stays() {
    let song = |id: u32| Node::Container {
      code: "mlit".into(),
      children: vec![
        Node::Leaf {
          code: "miid".into(),
          bytes: id.to_be_bytes().to_vec(),
        },
        Node::Leaf {
          code: "minm".into(),
          bytes: b"one".to_vec(),
        },
      ],
    };
    let what = describe(1, 4, vec![], vec![song(1), song(2)]).unwrap();

    assert_eq!(what.title, "one");
    assert_eq!(what.same_named, [(2, String::new())]);
    assert!(describe(3, 4, vec![], vec![song(1)]).is_err());
    assert!(describe(1, 4, vec![], vec![song(1), song(1)]).is_err());
  }
}
