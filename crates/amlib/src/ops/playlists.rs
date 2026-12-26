//! Playlists as the library lists them.

use crate::net::client::listed;
use crate::ops::history::{self, same};
use crate::wire::body;
use crate::wire::daap::{self, Node};
use anyhow::{Result, ensure};

const ORDINARY: u8 = 1;
const SMART: u8 = 2;
const GENIUS: u8 = 3;
const FOLDER: u8 = 4;

/// What can be changed, each by a request of its own, and what it is called.
const FIELDS: [(&str, &str); 5] = [
  ("minm", "name"),
  ("aepd", "description"),
  ("mpco", "folder"),
  ("mida", "songs"),
  ("aePD", "rules"),
];
/// Only sent when a playlist is made: kind, sort order, sort direction, when it was added.
const FIXED: [&str; 5] = ["aePK", "aePs", "aePr", "meia", SEED];
/// The song a Genius playlist was made from. A container of `miid`; here it is kept as a list of ids, like the songs.
const SEED: &str = "aeGS";

/// The rest that can be changed, also by a request of its own [live 2026-12-25].
const MORE: [(&str, &str); 6] = [
  (SEED, "Genius seed"),
  ("aePs", "sort order"),
  ("aePr", "sort direction"),
  ("meia", "date created"),
  (COVER, "cover"),
  (PUBLIC, "visibility"),
];
/// 1 while others can see the playlist: on the profile, by link and in search [capture published.flows].
const PUBLIC: &str = "ajiv";
/// How the apps draw the cover: a style, four colors and the color of the name. The server also makes such a cover itself.
const COVER: &str = "ajAR";
/// The cover's token. A drawn cover's starts with `rt.`, a photo's is a path the server makes up, unlike a song's [live 2026-12-25].
const TOKEN: &str = "aeCT";

fn all_fields() -> impl Iterator<Item = (&'static str, &'static str)> {
  FIELDS.into_iter().chain(MORE)
}

/// One playlist or folder as listed. `row` holds FIELDS and FIXED; a missing one is empty.
#[derive(Clone)]
struct List {
  id: u32,
  row: Vec<Node>,
}

fn leaf(code: &str, bytes: Vec<u8>) -> Node {
  Node::Leaf {
    code: code.into(),
    bytes,
  }
}

fn ids(bytes: &[u8]) -> Vec<u32> {
  bytes
    .as_chunks::<4>()
    .0
    .iter()
    .map(|c| u32::from_be_bytes(*c))
    .collect()
}

fn pack(ids: &[u32]) -> Vec<u8> {
  ids.iter().flat_map(|i| i.to_be_bytes()).collect()
}

impl List {
  fn get(&self, code: &str) -> Vec<u8> {
    history::now(&self.row, code)
  }

  fn name(&self) -> String {
    String::from_utf8_lossy(&self.get("minm")).into_owned()
  }

  fn songs(&self) -> Vec<u32> {
    ids(&self.get("mida"))
  }

  fn set(&mut self, code: &str, bytes: &[u8]) {
    self
      .row
      .retain(|n| !matches!(n, Node::Leaf { code: c, .. } if c == code));
    self.row.push(leaf(code, bytes.to_vec()));
  }

  fn all(nodes: &[Node]) -> Result<Vec<List>> {
    // A playlist's songs are entries too, so do not look inside an entry.
    fn entries<'a>(nodes: &'a [Node], out: &mut Vec<&'a [Node]>) {
      for n in nodes {
        match n {
          Node::Container { code, children } if code == "mlit" => out.push(children),
          Node::Container { children, .. } => entries(children, out),
          Node::Leaf { .. } => {}
        }
      }
    }

    let mut rows = Vec::new();
    entries(nodes, &mut rows);
    ensure!(
      rows.len() as u64 >= daap::find_u64(nodes, "mtco"),
      "the server did not list all playlists; nothing was sent"
    );

    rows.into_iter().map(List::read).collect()
  }

  fn read(entry: &[Node]) -> Result<List> {
    let fields: Vec<Node> = entry
      .iter()
      .filter(|n| matches!(n, Node::Leaf { .. }))
      .cloned()
      .collect();
    let n = |code| daap::find_u64(&fields, code);
    let (id, kind) = (n("miid") as u32, n("aePK") as u8);
    ensure!(
      id != 0,
      "a playlist was listed without an id; nothing was sent"
    );
    // ajPE is 1 on everything made by hand, public or not, and 0 on Favorite Songs and on what others made.
    let own = [ORDINARY, SMART, GENIUS, FOLDER].contains(&kind) && n("ajPE") != 0;

    let codes = FIELDS
      .iter()
      .map(|f| f.0)
      .chain(FIXED)
      .chain([COVER, TOKEN, PUBLIC])
      .filter(|c| *c != "mida");
    let mut row: Vec<Node> = codes.map(|c| leaf(c, history::now(&fields, c))).collect();

    for part in entry {
      if let Node::Container { code, children } = part {
        if code == SEED {
          let seeds: Vec<u32> = children
            .iter()
            .filter_map(|n| daap::find_u32(std::slice::from_ref(n), "miid"))
            .collect();
          row.retain(|n| !matches!(n, Node::Leaf { code, .. } if code == SEED));
          row.push(leaf(SEED, pack(&seeds)));
        }
        // What a smart playlist holds is worked out from its rules.
        if code == "apso" && kind != SMART {
          let songs: Vec<u32> = listed(children)
            .iter()
            .filter_map(|s| daap::find_u32(s, "miid"))
            .collect();
          // Others are left alone anyway, so a short list there must not stop work on the rest.
          ensure!(
            !own || daap::find_u64(children, "mtco") == songs.len() as u64,
            "playlist {id} was listed without all its songs; nothing was sent"
          );
          row.push(leaf("mida", pack(&songs)));
        }
      }
    }

    Ok(List { id, row })
  }
}

/// A stored value as a person would read it.
fn show(code: &str, bytes: &[u8]) -> String {
  let empty = bytes.iter().all(|b| *b == 0);
  match code {
    "mpco" => ids(bytes)
      .first()
      .filter(|_| !empty)
      .map_or("the top level".into(), |f| format!("folder {f}")),
    "mida" => format!("{:?}", ids(bytes)),
    PUBLIC => if empty { "private" } else { "public" }.into(),
    "aePs" if bytes == [8] => "the order the songs were put in".into(),
    "aePs" => format!("column {}", bytes.first().unwrap_or(&0)),
    "aePr" => if empty { "normal" } else { "reversed" }.into(),
    _ => body::show(code, bytes),
  }
}

/// Where two states of the playlists differ, in words.
fn differences(want: &[List], got: &[List]) -> Vec<String> {
  let mut out = Vec::new();

  for w in want {
    match got.iter().find(|g| g.id == w.id) {
      None => out.push(format!("{:?} is missing", w.name())),
      Some(g) => out.extend(
        all_fields()
          .filter(|f| f.0 != COVER && !same(&w.get(f.0), &g.get(f.0)))
          .map(|(code, name)| {
            format!(
              "{:?}: {name} is {}, not {}",
              w.name(),
              show(code, &g.get(code)),
              show(code, &w.get(code))
            )
          }),
      ),
    }
  }
  out.extend(
    got
      .iter()
      .filter(|g| !want.iter().any(|w| w.id == g.id))
      .map(|g| format!("{:?} was not there before", g.name())),
  );

  out
}

/// Where a song is, in words: every playlist that lists it, with its places from 1.
pub fn places(song: u32, nodes: &[Node]) -> Result<Vec<String>> {
  let found = List::all(nodes)?.into_iter().filter_map(|l| {
    let at: Vec<String> = l
      .songs()
      .iter()
      .enumerate()
      .filter(|(_, s)| **s == song)
      .map(|(i, _)| (i + 1).to_string())
      .collect();

    (!at.is_empty()).then(|| format!("playlist {} {:?} at {}", l.id, l.name(), at.join(", ")))
  });

  Ok(found.collect())
}

/// How the playlists differ from the old ones without this song.
pub fn changed_without(song: u32, old: &[Node], new: &[Node]) -> Result<Vec<String>> {
  let mut want = List::all(old)?;

  for l in want.iter_mut().filter(|l| l.songs().contains(&song)) {
    let left: Vec<u32> = l.songs().into_iter().filter(|s| *s != song).collect();
    l.set("mida", &pack(&left));
  }

  Ok(differences(&want, &List::all(new)?))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn playlist(songs: &[u32]) -> Vec<Node> {
    let number = |code: &str, n: u32| leaf(code, n.to_be_bytes().to_vec());
    let mut entries: Vec<Node> = songs
      .iter()
      .map(|s| Node::Container {
        code: "mlit".into(),
        children: vec![number("miid", *s)],
      })
      .collect();
    entries.push(number("mtco", songs.len() as u32));

    let entry = Node::Container {
      code: "mlit".into(),
      children: vec![
        number("miid", 9),
        leaf("aePK", vec![ORDINARY]),
        leaf("ajPE", vec![1]),
        leaf("minm", b"Mix".to_vec()),
        Node::Container {
          code: "apso".into(),
          children: entries,
        },
      ],
    };

    // The listing's own count comes first, as in a real reply.
    vec![number("mtco", 1), entry]
  }

  #[test]
  fn a_deleted_song_may_only_leave_its_places() {
    let before = playlist(&[1, 2, 1]);

    assert_eq!(places(1, &before).unwrap(), ["playlist 9 \"Mix\" at 1, 3"]);
    assert!(
      changed_without(1, &before, &playlist(&[2]))
        .unwrap()
        .is_empty()
    );
    assert_eq!(
      changed_without(1, &before, &playlist(&[])).unwrap().len(),
      1
    );
  }
}
