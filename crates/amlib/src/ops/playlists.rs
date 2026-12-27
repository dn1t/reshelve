//! Playlist edits, built from what Apple's Windows app was recorded sending.
//! All go to `/edit` with `mikd` 1 and return the new revision:
//!
//! ```text
//! create  meba { mstc; mlid=0; musr; mikd=1; mlcl { mlit { minm; [ajAR]; meia; aePK; aePs; aePr; [aePD]; [mida { miid … }] } } }
//! change  mebs { …; mlcl { mlit { miid; minm | aepd | mpco | aePD | mida { miid … } } } }
//! genius  meba { …; mlcl { mlit { minm; aePK=3; mida { miid … }; aePD; aeGS { miid } } } }   as Apple's iOS code writes it
//! delete  mebr { …; mida { miid } }
//! ```
//!
//! A change of the songs carries the WHOLE new list, so a list built on an old copy would throw out
//! what another device added. Hence: read, check that the revision has not moved, send, read back.

use crate::error::fault;
use crate::library::{PlaylistId, SongId};
use crate::net::client::{StoreClient, listed, only_in_playlists};
use crate::net::courier::{Courier, Image};
use crate::ops::edits::Listing;
use crate::ops::history::{self, Change, Entry, Run, Verdict, same};
use crate::plan::Stage;
use crate::playlist::{Color, DrawnCover, Playlist, PlaylistKind};
use crate::smart::SmartRules;
use crate::wire::body;
use crate::wire::daap::{self, Node, container, tlv, u8_, u32_};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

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
/// 1 while others can see the playlist: on the profile, by link and in search [capture published.flows]. Only `--publish` ever sets it.
const PUBLIC: &str = "ajiv";
/// How the apps draw the cover: a style, four colors and the color of the name. The server also makes such a cover itself.
const COVER: &str = "ajAR";
/// The cover's token. A drawn cover's starts with `rt.`, a photo's is a path the server makes up, unlike a song's [live 2026-12-25].
const TOKEN: &str = "aeCT";
const PHOTO: &str = "playlist photo";
/// Asks the server for a cover of its own, as when a playlist is made.
const AUTOMATIC: &[u8] = br#"{ "version":"0.1" }"#;
/// The cover that the server gives to a new playlist. It has to be spelled out to take a photo off,
/// since AUTOMATIC leaves the photo on [live 2026-12-26].
const FRESH: DrawnCover = DrawnCover {
  style: 1,
  colors: [
    Color(0xFF, 0xFF, 0xFF),
    Color(0xFF, 0x80, 0x80),
    Color(0xFF, 0xE6, 0xE6),
    Color(0xFF, 0x23, 0x3B),
  ],
  text: Color(0, 0, 0),
};

fn all_fields() -> impl Iterator<Item = (&'static str, &'static str)> {
  FIELDS.into_iter().chain(MORE)
}

const CREATED: &str = "playlist created";
const DELETED: &str = "playlist deleted";

/// Every playlist and folder in a listing.
pub fn list(nodes: &[Node]) -> Result<Vec<Playlist>> {
  Ok(
    List::all(nodes)?
      .into_iter()
      .map(|l| Playlist {
        id: PlaylistId(l.id),
        name: l.name(),
        description: String::from_utf8_lossy(&l.get("aepd")).into_owned(),
        kind: match l.kind {
          ORDINARY => PlaylistKind::Ordinary,
          SMART => PlaylistKind::Smart,
          GENIUS => PlaylistKind::Genius,
          FOLDER => PlaylistKind::Folder,
          7 => PlaylistKind::Added,
          k => PlaylistKind::Special(k),
        },
        folder: Some(l.folder()).filter(|f| *f != 0).map(PlaylistId),
        songs: l.songs().into_iter().map(SongId).collect(),
        rules: l.rules(),
        public: l.public(),
        editable: l.own,
      })
      .collect(),
  )
}

/// One change to make.
pub enum Action {
  /// A new playlist of these songs, in order.
  Create {
    name: String,
    songs: Vec<u32>,
    publish: bool,
  },
  /// A playlist marked as Genius. Apple does not pick the songs: the caller does.
  CreateGenius {
    name: String,
    seed: u32,
    songs: Vec<u32>,
  },
  CreateFolder {
    name: String,
  },
  CreateSmart {
    name: String,
    rules: SmartRules,
  },
  /// A playlist or an empty folder. Its songs stay in the library.
  Delete(u32),
  Rename(u32, String),
  Describe(u32, String),
  /// Add songs at the end.
  AddSongs(u32, Vec<u32>),
  /// Take songs out. They stay in the library, if they are in it.
  RemoveSongs(u32, Vec<u32>),
  /// Move a song to a place, 1 being the top.
  MoveSong {
    playlist: u32,
    song: u32,
    place: usize,
  },
  /// Move into a folder; 0 is the top level.
  MoveInto(u32, u32),
  /// Set when the playlist was made.
  SetCreated(u32, SystemTime),
  /// Sort by a column, as Apple numbers them; 8 is the order the songs were put in.
  SortBy(u32, u8),
  SortReversed(u32, bool),
  /// Draw the cover in a style and own colors.
  DrawCover(u32, DrawnCover),
  /// Use a picture as the cover.
  SetPhoto(u32, Image),
  /// Take a photo off; the server draws a cover of its own.
  RemovePhoto(u32),
  /// Replace all rules of a smart playlist.
  SetRules(u32, SmartRules),
  /// Others can see it: on the profile, by link and in search.
  Publish(u32),
  Unpublish(u32),
}

/// One playlist or folder as listed. `row` holds FIELDS and FIXED; a missing one is empty.
#[derive(Clone)]
struct List {
  id: u32,
  kind: u8,
  /// An ordinary, smart or Genius playlist or a folder that is the user's to edit.
  own: bool,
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

  fn folder(&self) -> u32 {
    ids(&self.get("mpco")).first().copied().unwrap_or(0)
  }

  fn public(&self) -> bool {
    self.get(PUBLIC).iter().any(|b| *b != 0)
  }

  fn songs(&self) -> Vec<u32> {
    ids(&self.get("mida"))
  }

  fn rules(&self) -> Option<SmartRules> {
    (self.kind == SMART)
      .then(|| rules_in(&self.get("aePD")))
      .flatten()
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

    Ok(List { id, kind, own, row })
  }
}

enum Op {
  /// FIELDS (but no description or folder: those are set afterwards) and FIXED.
  Create(Vec<Node>),
  /// Playlist 0 is the one this run has just made.
  Set(u32, &'static str, Vec<u8>),
  Delete(u32),
}

impl Op {
  fn encode(&self, revision: u32, time: u32) -> Vec<u8> {
    let songs = |b: &[u8]| {
      container(
        "mida",
        &ids(b)
          .iter()
          .flat_map(|i| u32_("miid", *i))
          .collect::<Vec<_>>(),
      )
    };

    let one = |body: &[u8]| container("mlcl", &container("mlit", body));

    let (command, rest) = match self {
      Op::Create(row) => {
        let mut b = Vec::new();

        for code in [
          "minm", "ajAR", "meia", "aePK", "aePs", "aePr", "aePD", "mida", SEED,
        ] {
          match (code, history::now(row, code)) {
            // Asks the server for one of its own covers.
            ("ajAR", _) if history::now(row, "aePK") == [ORDINARY] => {
              b.extend(tlv(code, AUTOMATIC))
            }
            ("ajAR", _) => {}
            ("mida", v) if !v.is_empty() => b.extend(songs(&v)),
            (SEED, v) if !v.is_empty() => b.extend(container(
              SEED,
              &ids(&v)
                .iter()
                .flat_map(|i| u32_("miid", *i))
                .collect::<Vec<_>>(),
            )),
            (_, v) if !v.is_empty() => b.extend(tlv(code, &v)),
            _ => {}
          }
        }

        ("meba", one(&b))
      }
      Op::Set(id, code, v) => {
        let value = if *code == "mida" {
          songs(v)
        } else {
          tlv(code, v)
        };

        ("mebs", one(&[u32_("miid", *id), value].concat()))
      }
      Op::Delete(id) => ("mebr", songs(&id.to_be_bytes())),
    };

    container(
      command,
      &[
        u32_("mstc", time),
        u32_("mlid", 0),
        u32_("musr", revision),
        u8_("mikd", 1),
        rest,
      ]
      .concat(),
    )
  }

  /// The playlists that have to be as they were for this to be right: playlist `id` itself, what is
  /// in it if it is a folder, and the folder that it goes into.
  fn touches(&self, id: u32, lists: &[List]) -> Vec<(u32, Vec<Vec<u8>>)> {
    let into = match self {
      Op::Set(_, "mpco", folder) => ids(folder).first().copied().unwrap_or(0),
      _ => 0,
    };
    let values = |l: &List| all_fields().map(|f| l.get(f.0)).collect();

    lists
      .iter()
      .filter(|l| [id, into].contains(&l.id) || (id != 0 && l.folder() == id))
      .map(|l| (l.id, values(l)))
      .collect()
  }

  /// The playlists as this leaves them.
  fn apply(&self, lists: &[List], made: u32) -> Vec<List> {
    let mut out = lists.to_vec();

    match self {
      Op::Create(row) => {
        let kind = history::now(row, "aePK").first().copied().unwrap_or(0);
        out.push(List {
          id: made,
          kind,
          own: true,
          row: row.clone(),
        });
      }
      Op::Set(id, code, v) => out
        .iter_mut()
        .filter(|l| l.id == *id)
        .for_each(|l| l.set(code, v)),
      Op::Delete(id) => out.retain(|l| l.id != *id),
    }

    out
  }
}

/// Rules as the Windows app writes them: a binary property list of the criteria and the options.
fn rule_data(rules: &SmartRules) -> Result<Vec<u8>> {
  let (filter, info) = rules.encode()?;
  ensure!(
    filter.len() < 60_000,
    fault!(Invalid, "these are too many rules for one smart playlist")
  );

  let data = |b: &[u8]| -> Vec<u8> {
    match b.len() {
      n @ 0..=255 => [&[0x4f, 0x10, n as u8], b].concat(),
      n => [&[0x4f, 0x11, (n >> 8) as u8, n as u8], b].concat(),
    }
  };

  Ok(binary_plist(&[
    vec![0xd3, 1, 2, 3, 4, 5, 6],
    [b"\x5d", &b"contentFilter"[..]].concat(),
    [b"\x5f\x10\x16", &b"isDefaultSmartPlaylist"[..]].concat(),
    [b"\x59", &b"smartInfo"[..]].concat(),
    data(&filter),
    vec![8], // false
    data(&info),
  ]))
}

/// The data of a Genius playlist, byte for byte as the Mac wrote it: the seed, no rules, up to 25 songs.
/// Apple's iOS code sends the seed alone, which the server takes too [live 2026-12-25].
fn genius_data(seed: u32) -> Vec<u8> {
  let mut filter = [0u8; 136];
  filter[..16].copy_from_slice(b"SLst\0\x01\0\x01\0\0\0\0\0\0\0\x01"); // no rules
  let mut info = [0u8; 112];
  info[..20].copy_from_slice(&[0, 0, 1, 3, 0, 0, 0, 2, 0, 0, 0, 25, 0, 0, 1, 0, 0, 0, 0, 7]);

  let number = if seed > i32::MAX as u32 {
    [&[0x13][..], &u64::from(seed).to_be_bytes()].concat()
  } else {
    [&[0x12][..], &seed.to_be_bytes()].concat()
  };

  binary_plist(&[
    vec![0xd4, 1, 2, 3, 4, 5, 7, 8, 9],
    [&b"\x5f\x10\x12"[..], b"geniusSeedTrackIDs"].concat(),
    [&b"\x5d"[..], b"contentFilter"].concat(),
    [&b"\x5f\x10\x16"[..], b"isDefaultSmartPlaylist"].concat(),
    [&b"\x59"[..], b"smartInfo"].concat(),
    vec![0xa1, 6],
    number,
    [&[0x4f, 0x10, 136][..], &filter].concat(),
    vec![8], // false
    [&[0x4f, 0x10, 112][..], &info].concat(),
  ])
}

/// Objects already encoded, the first being the outermost; offsets of 2 bytes, references of 1.
fn binary_plist(objects: &[Vec<u8>]) -> Vec<u8> {
  let mut out = b"bplist00".to_vec();
  let mut at = Vec::new();

  for object in objects {
    at.extend((out.len() as u16).to_be_bytes());
    out.extend(object);
  }

  let table = out.len() as u64;
  out.extend(at);
  out.extend([0, 0, 0, 0, 0, 0, 2, 1]);
  out.extend(
    [objects.len() as u64, 0, table]
      .iter()
      .flat_map(|n| n.to_be_bytes()),
  );
  out
}

/// The rules in this data; None if `SmartRules` would not write them just so.
fn rules_in(data: &[u8]) -> Option<SmartRules> {
  // Both parts are data objects: a mark, the length, the bytes.
  let at = data.windows(4).position(|w| w == b"SLst")?;
  let (from, length) = match data.get(at.checked_sub(4)?..at)? {
    [_, 0x4f, 0x10, n] => (at - 3, usize::from(*n)),
    [0x4f, 0x11, a, b] => (at - 4, usize::from(u16::from_be_bytes([*a, *b]))),
    _ => return None,
  };

  let filter = data.get(at..at + length)?;
  let info = [&data[..from], &data[at + length..]]
    .into_iter()
    .find_map(|part| {
      let at = part.windows(3).position(|w| w == [0x4f, 0x10, 112])?;
      part.get(at + 3..at + 115)
    })?;

  SmartRules::decode(filter, info)
}

pub fn field_name(code: &str) -> Option<&'static str> {
  all_fields()
    .find(|f| f.0 == code && code != "minm")
    .map(|f| f.1)
}

/// A stored value of FIELDS that songs do not have, as a person would read it.
pub fn show(code: &str, bytes: &[u8]) -> Option<String> {
  let empty = bytes.iter().all(|b| *b == 0);

  match code {
    "mpco" if empty => Some("the top level".into()),
    "mpco" => ids(bytes).first().map(|f| format!("folder {f}")),
    "mida" => Some(format!("{:?}", ids(bytes))),
    PUBLIC => Some(if empty { "private" } else { "public" }.into()),
    "aePs" if bytes == [8] => Some("the order the songs were put in".into()),
    "aePs" => Some(format!("column {}", bytes.first().unwrap_or(&0))),
    COVER if !empty => Some(drawn(bytes)),
    "aePr" => Some(if empty { "normal" } else { "reversed" }.into()),
    "aePD" if !empty => {
      Some(rules_in(bytes).map_or(format!("{} bytes of rules", bytes.len()), |r| r.to_string()))
    }
    _ => None,
  }
}

/// The same for any code, fields of songs included.
fn words(code: &str, bytes: &[u8]) -> String {
  show(code, bytes).unwrap_or_else(|| body::show(code, bytes))
}

/// The playlists at one revision, and the songs there are.
struct Library {
  revision: u32,
  lists: Vec<List>,
  items: Arc<Vec<Node>>,
  titles: BTreeMap<u32, String>,
  /// The songs that are only in playlists, not in the library.
  bare: BTreeSet<u32>,
}

impl Library {
  fn new(lib: &Listing, lists: &[Node]) -> Result<Library> {
    let titles = listed(&lib.items)
      .iter()
      .filter_map(|s| {
        Some((
          daap::find_u32(s, "miid")?,
          daap::find_str(s, "minm").unwrap_or_default(),
        ))
      })
      .collect();
    let bare = listed(&lib.items)
      .into_iter()
      .filter(|s| only_in_playlists(s))
      .filter_map(|s| daap::find_u32(s, "miid"))
      .collect();

    Ok(Library {
      revision: lib.revision,
      lists: List::all(lists)?,
      items: lib.items.clone(),
      titles,
      bare,
    })
  }

  fn find(&self, id: u32) -> Option<&List> {
    self.lists.iter().find(|l| l.id == id)
  }

  fn editable(&self, id: u32) -> Result<&List> {
    let l = self.find(id).ok_or_else(|| {
      fault!(
        NotFound,
        "there is no playlist {id}; list the playlists to see them"
      )
    })?;
    ensure!(
      l.own,
      fault!(
        Invalid,
        "{:?} is a special playlist (kind {}), which is left alone",
        l.name(),
        l.kind
      )
    );

    Ok(l)
  }

  /// The songs that are gone for good once the playlists look like `after`: those that are only in
  /// playlists, and then in none. Ordinary and Genius playlists keep a song, a smart one does not
  /// [live].
  fn lost(&self, after: &[List]) -> Vec<u32> {
    let held = |lists: &[List]| -> BTreeSet<u32> {
      lists
        .iter()
        .filter(|l| [ORDINARY, GENIUS].contains(&l.kind))
        .flat_map(List::songs)
        .collect()
    };
    let (then, now) = (held(&self.lists), held(after));

    then
      .difference(&now)
      .copied()
      .filter(|id| self.bare.contains(id))
      .collect()
  }

  fn deletable(&self, id: u32) -> Result<&List> {
    let l = self.editable(id)?;
    ensure!(
      l.kind != GENIUS,
      fault!(
        Invalid,
        "{:?} is a Genius playlist, which is not deleted, as Apple would not make it again; delete it in Music",
        l.name()
      )
    );
    let inside: Vec<String> = self
      .lists
      .iter()
      .filter(|x| x.folder() == id)
      .map(List::name)
      .collect();
    ensure!(
      inside.is_empty(),
      fault!(
        Invalid,
        "the folder {:?} is not empty: {}. What happens to them is not known, so move or delete them first",
        l.name(),
        inside.join(", ")
      )
    );

    Ok(l)
  }

  fn check_folder(&self, id: u32) -> Result<()> {
    ensure!(
      id == 0 || self.editable(id)?.kind == FOLDER,
      fault!(Invalid, "{id} is not a folder")
    );
    Ok(())
  }

  fn check_songs(&self, songs: &[u32]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();

    for s in songs {
      ensure!(
        self.titles.contains_key(s),
        fault!(NotFound, "song {s} is not in this library")
      );
      ensure!(seen.insert(s), fault!(Invalid, "song {s} is given twice"));
    }

    Ok(())
  }

  fn show(&self, code: &str, bytes: &[u8]) -> String {
    let title = |s: &u32| {
      self
        .titles
        .get(s)
        .map_or(format!("[{s}]"), |t| format!("{t:?}"))
    };

    match code {
      "mida" => format!(
        "{} song(s): {}",
        bytes.len() / 4,
        ids(bytes).iter().map(title).collect::<Vec<_>>().join(", ")
      ),
      "mpco" => self
        .find(ids(bytes).first().copied().unwrap_or(0))
        .map_or("the top level".into(), |f| {
          format!("in folder {:?}", f.name())
        }),
      _ => body::show(code, bytes),
    }
  }
}

/// An entry for every field at once: a playlist made (`old` empty) or deleted (`new` empty).
fn whole(what: &str, id: u32, name: &str, old: &[Node], new: &[Node]) -> Entry {
  let codes = FIELDS.iter().map(|f| f.0).chain(FIXED);
  Entry::new(
    what,
    id,
    name,
    codes
      .map(|c| Change::of(old, c, Some(history::now(new, c))))
      .collect(),
  )
}

fn setting(l: &List, code: &'static str, new: Vec<u8>) -> (Op, Entry) {
  let what = format!(
    "playlist {}",
    all_fields().find(|f| f.0 == code).expect("a field").1
  );
  (
    Op::Set(l.id, code, new.clone()),
    Entry::new(
      &what,
      l.id,
      &l.name(),
      vec![Change::of(&l.row, code, Some(new))],
    ),
  )
}

fn deletion(l: &List) -> (Op, Entry) {
  (
    Op::Delete(l.id),
    whole(DELETED, l.id, &l.name(), &l.row, &[]),
  )
}

/// Private first, as in the recording: what becomes of the page of a public playlist that is deleted is not known.
fn hidden_first(l: &List) -> Option<(Op, Entry)> {
  l.public().then(|| setting(l, PUBLIC, vec![0]))
}

fn creation(name: &str, kind: u8, time: u32, more: Option<Node>) -> Result<(Op, Entry)> {
  ensure!(
    !name.trim().is_empty(),
    fault!(Invalid, "a playlist needs a name")
  );
  let mut row = vec![
    leaf("minm", name.into()),
    leaf("aePK", vec![kind]),
    leaf("aePs", vec![8]),
    leaf("aePr", vec![0]),
    leaf("meia", time.to_be_bytes().into()),
  ];
  row.extend(more);

  Ok((Op::Create(row.clone()), whole(CREATED, 0, name, &[], &row)))
}

/// The cover as Apple's app writes it.
fn recipe(cover: &DrawnCover) -> Result<Vec<u8>> {
  ensure!(
    (1..=9).contains(&cover.style),
    fault!(
      Invalid,
      "a drawn cover has a style from 1 to 9, not {}",
      cover.style
    )
  );
  let [a, b, c, d] = cover.colors.map(|c| c.to_string());

  Ok(format!(r#"{{"version":"1.0","expressionId":{},"colorInfo":{{"color1":"{a}","color2":"{b}","color3":"{c}","color4":"{d}"}},"textColor":"{}"}}"#, cover.style, cover.text).into_bytes())
}

/// The other way round.
fn drawn(bytes: &[u8]) -> String {
  let v: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
  let c = |v: &serde_json::Value| v.as_str().unwrap_or("?").to_string();
  let colors: Vec<String> = ["color1", "color2", "color3", "color4"]
    .iter()
    .map(|k| c(&v["colorInfo"][k]))
    .chain([c(&v["textColor"])])
    .collect();

  format!("{}:{}", v["expressionId"], colors.join(","))
}

/// Whether a recipe draws a cover, and does not only ask the server for one.
fn has_colors(recipe: &[u8]) -> bool {
  drawn(recipe).starts_with(|c: char| c.is_ascii_digit())
}

fn steps(action: &Action, lib: &Library, time: u32) -> Result<Vec<(Op, Entry)>> {
  let mut steps = vec![wanted(action, lib, time)?];

  match action {
    // Apple's app makes it private and publishes it with an edit of its own; the request that makes it says nothing about this.
    Action::Create {
      name,
      publish: true,
      ..
    } => {
      let new = List {
        id: 0,
        kind: ORDINARY,
        own: true,
        row: vec![leaf("minm", name.clone().into())],
      };

      steps.push(setting(&new, PUBLIC, vec![1]));
    }
    Action::Delete(id) => {
      steps.splice(0..0, lib.find(*id).and_then(hidden_first));
    }
    _ => {}
  }

  Ok(steps)
}

fn a_name(name: &str) -> Result<Vec<u8>> {
  ensure!(
    !name.trim().is_empty(),
    fault!(Invalid, "a playlist needs a name")
  );
  Ok(name.into())
}

/// The songs of a list that can be changed song by song.
fn songs_of(lib: &Library, id: u32) -> Result<(&List, Vec<u32>)> {
  let l = lib.editable(id)?;
  ensure!(
    [ORDINARY, GENIUS].contains(&l.kind),
    fault!(
      Invalid,
      "{:?} is not an ordinary playlist, so its songs cannot be changed",
      l.name()
    )
  );

  Ok((l, l.songs()))
}

fn place(l: &List, songs: &[u32], s: u32) -> Result<usize> {
  let at: Vec<usize> = (0..songs.len()).filter(|i| songs[*i] == s).collect();
  match at[..] {
    [one] => Ok(one),
    [] => bail!(fault!(Invalid, "song {s} is not in {:?}", l.name())),
    _ => bail!(fault!(
      Invalid,
      "song {s} is in {:?} more than once, so it is not clear which one is meant",
      l.name()
    )),
  }
}

/// A setting that a Genius playlist and a folder do not have.
fn sortable(lib: &Library, id: u32) -> Result<&List> {
  let l = lib.editable(id)?;
  ensure!(
    l.kind != GENIUS,
    fault!(
      Invalid,
      "{:?} is a Genius playlist: only its name, description and songs can be changed",
      l.name()
    )
  );

  Ok(l)
}

fn wanted(action: &Action, lib: &Library, time: u32) -> Result<(Op, Entry)> {
  Ok(match action {
    Action::Create { name, songs, .. } => {
      ensure!(
        !songs.is_empty(),
        fault!(Invalid, "a new playlist needs songs")
      );
      lib.check_songs(songs)?;
      creation(name, ORDINARY, time, Some(leaf("mida", pack(songs))))?
    }
    Action::CreateGenius { name, seed, songs } => {
      lib.check_songs(&[*seed])?;
      lib.check_songs(songs)?;
      let songs: Vec<u32> = [*seed]
        .into_iter()
        .chain(songs.iter().copied().filter(|s| s != seed))
        .collect();
      ensure!(
        songs.len() > 1,
        fault!(
          Invalid,
          "a Genius playlist needs songs besides the one it starts from"
        )
      );

      let (op, _) = creation(name, GENIUS, time, Some(leaf("mida", pack(&songs))))?;
      let Op::Create(mut row) = op else {
        unreachable!()
      };

      row.extend([leaf("aePD", genius_data(*seed)), leaf(SEED, pack(&[*seed]))]);

      (Op::Create(row.clone()), whole(CREATED, 0, name, &[], &row))
    }
    Action::CreateFolder { name } => creation(name, FOLDER, time, None)?,
    Action::CreateSmart { name, rules } => {
      creation(name, SMART, time, Some(leaf("aePD", rule_data(rules)?)))?
    }
    Action::Delete(id) => deletion(lib.deletable(*id)?),
    Action::Rename(id, name) => setting(lib.editable(*id)?, "minm", a_name(name)?),
    Action::Describe(id, text) => {
      let l = lib.editable(*id)?;
      ensure!(
        l.kind != FOLDER,
        fault!(Invalid, "a folder has no description")
      );
      setting(l, "aepd", text.clone().into())
    }
    Action::AddSongs(id, more) => {
      let (l, mut songs) = songs_of(lib, *id)?;
      lib.check_songs(more)?;

      if let Some(s) = more.iter().find(|s| songs.contains(s)) {
        bail!(fault!(Invalid, "song {s} is already in {:?}", l.name()));
      }

      songs.extend(more);
      setting(l, "mida", pack(&songs))
    }
    Action::RemoveSongs(id, gone) => {
      let (l, mut songs) = songs_of(lib, *id)?;

      for s in gone {
        songs.remove(place(l, &songs, *s)?);
      }

      ensure!(
        !songs.is_empty(),
        fault!(
          Invalid,
          "that would leave {:?} without songs, which was not recorded; delete the playlist instead",
          l.name()
        )
      );
      setting(l, "mida", pack(&songs))
    }

    Action::MoveSong {
      playlist,
      song,
      place: to,
    } => {
      let (l, mut songs) = songs_of(lib, *playlist)?;
      let from = place(l, &songs, *song)?;
      ensure!(
        (1..=songs.len()).contains(to),
        fault!(Invalid, "place {to} is not between 1 and {}", songs.len())
      );
      let s = songs.remove(from);
      songs.insert(to - 1, s);
      setting(l, "mida", pack(&songs))
    }
    Action::MoveInto(id, folder) => {
      let l = sortable(lib, *id)?;
      ensure!(
        l.kind != FOLDER,
        fault!(
          Invalid,
          "moving a folder into a folder was not recorded, so it is not done"
        )
      );
      lib.check_folder(*folder)?;
      setting(l, "mpco", folder.to_be_bytes().into())
    }
    Action::SetCreated(id, day) => setting(
      sortable(lib, *id)?,
      "meia",
      body::seconds(*day)?.to_be_bytes().into(),
    ),
    Action::SortBy(id, column) => {
      let l = sortable(lib, *id)?;
      ensure!(l.kind != FOLDER, fault!(Invalid, "a folder has no sorting"));
      setting(l, "aePs", vec![*column])
    }
    Action::SortReversed(id, on) => {
      let l = sortable(lib, *id)?;
      ensure!(l.kind != FOLDER, fault!(Invalid, "a folder has no sorting"));
      setting(l, "aePr", vec![u8::from(*on)])
    }
    Action::DrawCover(id, typed) => {
      let l = sortable(lib, *id)?;
      ensure!(
        l.kind == ORDINARY,
        fault!(
          Invalid,
          "{:?} is not an ordinary playlist; only those were seen with a drawn cover",
          l.name()
        )
      );
      setting(l, COVER, recipe(typed)?)
    }
    Action::SetRules(id, rules) => {
      let l = sortable(lib, *id)?;
      ensure!(
        l.kind == SMART,
        fault!(Invalid, "{:?} is not a smart playlist", l.name())
      );
      ensure!(
        l.rules().is_some() || l.get("aePD").is_empty(),
        fault!(
          Invalid,
          "{:?} has rules of a kind that cannot be read here, so they are left alone; make a new smart playlist instead",
          l.name()
        )
      );
      setting(l, "aePD", rule_data(rules)?)
    }
    Action::Publish(id) => {
      let l = sortable(lib, *id)?;
      ensure!(
        l.kind == ORDINARY,
        fault!(
          Invalid,
          "{:?} is not an ordinary playlist; only those were recorded being made public",
          l.name()
        )
      );
      setting(l, PUBLIC, vec![1])
    }
    Action::Unpublish(id) => setting(sortable(lib, *id)?, PUBLIC, vec![0]),
    Action::SetPhoto(..) | Action::RemovePhoto(_) => bail!("a photo is not an edit"),
  })
}

pub fn now() -> Result<u32> {
  Ok(
    std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)?
      .as_secs() as u32,
  )
}

/// Where two states of the playlists differ, in words.
fn differences(want: &[List], got: &[List]) -> Vec<String> {
  let mut out = Vec::new();

  for w in want {
    match got.iter().find(|g| g.id == w.id) {
      None => out.push(format!("{:?} is missing", w.name())),
      Some(g) => out.extend(
        all_fields()
          .filter(|f| f.0 != COVER && !same(f.0, &w.get(f.0), &g.get(f.0)))
          .map(|(code, name)| {
            format!(
              "{:?}: {name} is {}, not {}",
              w.name(),
              words(code, &g.get(code)),
              words(code, &w.get(code))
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

/// What a change comes to. Nothing has been sent.
pub struct Plan {
  lib: Library,
  work: Work,
  /// The writes, to show before `apply`.
  pub entries: Vec<Entry>,
  /// Things the user should know before agreeing.
  pub notes: Vec<String>,
  /// Whether the present photo goes and there is no copy of it.
  pub loses_photo: bool,
  /// The songs that go for good, because no other playlist has them and the library neither.
  pub loses_songs: Vec<u32>,
}

enum Work {
  Steps(Vec<Op>),
  Photo(PhotoChange),
}

impl Plan {
  /// Whether it can go on after a change made elsewhere: not with photos.
  pub fn merges(&self) -> bool {
    matches!(self.work, Work::Steps(_))
  }

  /// Send it at this revision, where the library has the same content.
  pub fn at(&mut self, revision: u32) {
    self.lib.revision = revision;
  }

  /// Whether applying this lets others see something.
  pub fn makes_public(&self) -> bool {
    matches!(&self.work, Work::Steps(ops) if ops.iter().any(|op| matches!(op, Op::Set(_, PUBLIC, v) if v == &[1])))
  }
}

fn stepped(lib: Library, steps: Vec<(Op, Entry)>, mut notes: Vec<String>) -> Plan {
  let steps: Vec<_> = steps
    .into_iter()
    .filter(|(op, e)| !matches!(op, Op::Set(..)) || e.changes_something())
    .collect();

  for (op, _) in &steps {
    if let Op::Set(_, "aepd" | "mpco", v) = op
      && v.iter().all(|b| *b == 0)
    {
      notes.push(
        "Apple's app was never recorded doing this, so the result is checked but not certain"
          .into(),
      );
    }

    match op {
      Op::Set(_, PUBLIC, v) if v == &[1] => notes.push(
        "others will see it: the playlist, its name and its songs, on your Apple Music profile, by link and in search".into(),
      ),
      Op::Set(id, "mida", _) if lib.find(*id).is_some_and(|l| l.kind == GENIUS) => notes.push(
        "a Genius playlist: Refresh in Music on the Mac replaces these songs there with Genius's own choice".into(),
      ),
      Op::Set(id, code, _) if *code != PUBLIC && lib.find(*id).is_some_and(List::public) => {
        notes.push("this playlist is public, so others will see the change".into())
      }
      _ => {}
    }
  }

  let (ops, entries): (Vec<Op>, Vec<Entry>) = steps.into_iter().unzip();
  let (mut lists, mut lost) = (lib.lists.clone(), BTreeSet::new());

  // A song that goes in one step is not there anymore for the next.
  for op in &ops {
    lists = op.apply(&lists, 0);
    lost.extend(lib.lost(&lists));
  }

  let loses_songs: Vec<u32> = lost.into_iter().collect();

  if !loses_songs.is_empty() {
    let names: Vec<String> = loses_songs
      .iter()
      .map(|s| format!("{s} {:?}", lib.titles.get(s).map_or("?", String::as_str)))
      .collect();
    notes.push(format!(
      "{} song(s) are in no other playlist and not in the library, so they are gone for good, and undo cannot bring them back: {}",
      names.len(),
      names.join(", ")
    ));
  }

  Plan {
    lib,
    work: Work::Steps(ops),
    entries,
    notes,
    loses_photo: false,
    loses_songs,
  }
}

/// Work out what an action would do. Offline. `history` is where writes are recorded.
pub fn prepare(history: &Path, lib: &Listing, lists: &[Node], action: Action) -> Result<Plan> {
  let lib = Library::new(lib, lists)?;

  if let Some(change) = photo_change(&action, &lib)? {
    return photo_plan(history, lib, change);
  }

  if let Action::Delete(id) = &action {
    lib.deletable(*id)?;
  }

  let steps = steps(&action, &lib, now()?)?;

  Ok(stepped(lib, steps, vec![]))
}

/// Do the steps one by one, each checked against a new listing. `allow_public` must be set for anything that lets
/// others see a playlist. A photo goes up through `courier`.
pub async fn apply(
  cli: &StoreClient,
  history: &Path,
  plan: Plan,
  courier: Option<&Courier>,
  allow_public: bool,
) -> Result<()> {
  ensure!(
    allow_public || !plan.makes_public(),
    fault!(
      Refused,
      "this shows the playlist to others: on your Apple Music profile, by link and in search. Nothing was sent"
    )
  );

  let Plan {
    mut lib,
    work,
    entries,
    loses_songs,
    ..
  } = plan;

  let ops = match work {
    Work::Photo(change) => {
      return photo(cli, history, lib, change, courier).await;
    }
    Work::Steps(ops) => ops,
  };

  if ops.is_empty() {
    return Ok(());
  }

  let publishing = matches!(ops[..], [Op::Create(_), Op::Set(_, PUBLIC, _)]);
  let mut run = Run::begin(history, cli, &lib.items).await?;
  let steps = ops.into_iter().zip(entries);
  let done = perform(cli, &mut lib, &mut run, steps, &loses_songs).await;

  if publishing {
    done.context("the playlist may have been made without being public")
  } else {
    done
  }
}

async fn perform(
  cli: &StoreClient,
  lib: &mut Library,
  run: &mut Run,
  steps: impl ExactSizeIterator<Item = (Op, Entry)>,
  may_lose: &[u32],
) -> Result<()> {
  let mut made = 0;
  let total = steps.len();

  for (n, (mut op, mut e)) in steps.enumerate() {
    cli.progress(Stage::Playlists, n, total);

    if let Op::Set(id @ 0, ..) = &mut op {
      (*id, e.song) = (made, made);
    }

    let current = cli.current_revision().await?;

    if current != lib.revision {
      // Songs go as a whole list, so an old one would undo what someone else did to this playlist.
      // A change of anything else does no harm.
      let lists = List::all(&cli.playlists().await?)?;
      ensure!(
        op.touches(e.song, &lists) == op.touches(e.song, &lib.lists),
        fault!(
          Changed,
          "the library was changed elsewhere meanwhile (revision {} -> {current}), this playlist too; this step was not sent. Read the library again and make a new plan",
          lib.revision
        )
      );
      (lib.lists, lib.revision) = (lists, current);

      // Someone may have taken a song out of the other playlist that would have kept it.
      let lost = lib.lost(&op.apply(&lib.lists, made));
      ensure!(
        lost.iter().all(|s| may_lose.contains(s)),
        fault!(
          Changed,
          "the library was changed elsewhere meanwhile, and now this step would lose songs that are in no other playlist; it was not sent. Read the library again and make a new plan"
        )
      );
    }

    let at = run.plan(e, lib.revision)?;

    let reply = match cli.send_edit(&op.encode(lib.revision, now()?)).await {
      Ok(r) => r,
      Err(e) => {
        run.finish(at, "failed, may or may not have been applied")?;
        return Err(e);
      }
    };

    if let Op::Create(_) = op {
      made = daap::find_u32(&reply, "miid").unwrap_or(0);
      run.entries[at].song = made;
      run.finish(at, "sent")?; // the id must not get lost
      ensure!(
        made != 0,
        fault!(
          Unverified,
          "the server gave the new playlist no id; look for it in the list of playlists"
        )
      );
    }

    let want = op.apply(&lib.lists, made);
    let mut wrong = Vec::new();

    for attempt in 0..3 {
      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(2)).await; // the listing can lag an edit by a moment
      }

      lib.lists = List::all(&cli.playlists().await?)?;
      wrong = differences(&want, &lib.lists);

      // Only looked at when set: the server also draws covers on its own.
      if let Op::Set(id, COVER, v) = &op
        && lib.find(*id).is_some_and(|l| l.get(COVER) != *v)
      {
        wrong.push("the cover was not taken".into());
      }

      if wrong.is_empty() {
        break;
      }
    }

    let revision = daap::find_u32(&reply, "musr").unwrap_or(0);
    if revision != lib.revision + 1 {
      wrong.push(format!(
        "something else changed the library at the same moment (revision {} -> {revision}); check the playlist",
        lib.revision
      ));
    }

    lib.revision = revision;

    if !wrong.is_empty() {
      run.finish(at, &format!("sent, but {}", wrong.join("; ")))?;
      bail!(fault!(
        Unverified,
        "the playlists are not as this should leave them:\n  {}",
        wrong.join("\n  ")
      ));
    }

    run.finish(at, "confirmed")?;
  }

  Ok(())
}

/// A change of a cover where a photo comes or goes. A photo has its own way to the server, so this is not an Op.
struct PhotoChange {
  playlist: u32,
  new: Cover,
  undoes: Option<String>,
}

enum Cover {
  Photo(Image),
  /// A recipe.
  Drawn(Vec<u8>),
}

fn is_photo(token: &[u8]) -> bool {
  !token.is_empty() && !token.starts_with(b"rt.")
}

/// The copy of a photo this tool sent, by the token the server gave it.
fn kept_photo(root: &Path, token: &[u8]) -> Option<std::path::PathBuf> {
  let sent = |e: &Entry| {
    (e.what == PHOTO && e.changes.first()?.after.as_deref() == Some(token))
      .then(|| e.changes[0].new.clone())?
  };

  let runs = std::fs::read_dir(root)
    .ok()?
    .flatten()
    .filter_map(|d| history::load(root, d.file_name().to_str()?).ok());
  let mut hashes = runs.flatten().filter_map(|e| sent(&e));

  hashes.find_map(|sha| history::cover(root, &sha))
}

fn photo_change(action: &Action, lib: &Library) -> Result<Option<PhotoChange>> {
  let on_photo = |id| lib.find(id).is_some_and(|l| is_photo(&l.get(TOKEN)));

  let (playlist, new) = match action {
    Action::SetPhoto(id, image) => (*id, Cover::Photo(image.clone().for_playlist())),
    Action::DrawCover(id, typed) if on_photo(*id) => (*id, Cover::Drawn(recipe(typed)?)),
    Action::RemovePhoto(id) => {
      ensure!(
        lib.find(*id).is_none() || on_photo(*id),
        fault!(Invalid, "playlist {id} has no photo")
      );
      (*id, Cover::Drawn(recipe(&FRESH)?))
    }
    _ => return Ok(None),
  };

  Ok(Some(PhotoChange {
    playlist,
    new,
    undoes: None,
  }))
}

/// How a cover is put in words.
fn worded(token: &[u8], recipe: &[u8]) -> String {
  match is_photo(token) {
    true => "a photo".to_string(),
    false
      if token.is_empty() && !recipe.is_empty() && !has_colors(recipe) && recipe != AUTOMATIC =>
    {
      "none".into()
    }
    false if !has_colors(recipe) => "the server's own".into(),
    false => drawn(recipe),
  }
}

/// The change of a photo, as entries to show and notes.
fn photo_plan(history: &Path, lib: Library, change: PhotoChange) -> Result<Plan> {
  let l = lib.editable(change.playlist)?;
  ensure!(
    l.kind == ORDINARY,
    fault!(
      Invalid,
      "{:?} is not an ordinary playlist; only those were seen with a cover of their own",
      l.name()
    )
  );
  let (old_token, old_recipe) = (l.get(TOKEN), l.get(COVER));
  let copy = kept_photo(history, &old_token);

  // In the journal `new` is the photo's SHA-256, under which its copy is kept; `after` is the token.
  let (new_token, new_recipe) = match &change.new {
    Cover::Photo(i) => (i.sha256_hex().to_lowercase().into_bytes(), vec![]),
    Cover::Drawn(r) => (vec![], r.clone()),
  };

  let name = |p: &std::path::Path| p.file_name().map(|n| n.as_encoded_bytes().to_vec());
  let same_photo = is_photo(&old_token)
    && !new_token.is_empty()
    && copy.as_deref().and_then(name).as_ref() == Some(&new_token);

  let mut notes = Vec::new();

  if l.public() {
    notes.push("this playlist is public, so others will see the change".into());
  }

  let loses_photo = is_photo(&old_token) && copy.is_none();

  if loses_photo {
    notes.push(
      "this cannot be undone: the present photo was not sent from here, so there is no copy".into(),
    );
  }

  let mut entries = Vec::new();

  if !same_photo {
    let changes = vec![
      Change {
        code: TOKEN.into(),
        old: old_token,
        new: Some(new_token),
        after: None,
      },
      Change {
        code: COVER.into(),
        old: old_recipe,
        new: Some(new_recipe),
        after: None,
      },
    ];
    let mut e = Entry::new(PHOTO, l.id, &l.name(), changes);
    e.undoes = change.undoes.clone();
    entries.push(e);
  }

  let work = if same_photo {
    Work::Steps(vec![])
  } else {
    Work::Photo(change)
  };

  Ok(Plan {
    lib,
    work,
    entries,
    notes,
    loses_photo,
    loses_songs: vec![],
  })
}

/// Send it and read it back. The photo is kept beside the journal, so that it can be put back.
async fn photo(
  cli: &StoreClient,
  history: &Path,
  lib: Library,
  change: PhotoChange,
  courier: Option<&Courier>,
) -> Result<()> {
  let l = lib.editable(change.playlist)?;
  let (old_token, old_recipe) = (l.get(TOKEN), l.get(COVER));

  let (new_token, new_recipe) = match &change.new {
    Cover::Photo(i) => (i.sha256_hex().to_lowercase().into_bytes(), vec![]),
    Cover::Drawn(r) => (vec![], r.clone()),
  };

  if matches!(change.new, Cover::Photo(_)) {
    ensure!(courier.is_some(), "a photo needs a courier to go up");
  }

  let mut run = Run::begin(history, cli, &lib.items).await?;

  if let Cover::Photo(i) = &change.new {
    run.keep_cover(&i.sha256_hex(), &i.bytes)?;
  }

  let current = cli.current_revision().await?;
  ensure!(
    current == lib.revision,
    fault!(
      Changed,
      "the library was changed elsewhere meanwhile (revision {} -> {current}); nothing was sent. Run it again",
      lib.revision
    )
  );

  let changes = vec![
    Change {
      code: TOKEN.into(),
      old: old_token.clone(),
      new: Some(new_token),
      after: None,
    },
    Change {
      code: COVER.into(),
      old: old_recipe,
      new: Some(new_recipe),
      after: None,
    },
  ];
  let mut e = Entry::new(PHOTO, l.id, &l.name(), changes);
  e.undoes = change.undoes;

  let at = run.plan(e, lib.revision)?;

  let sent = match &change.new {
    Cover::Photo(i) => {
      let courier = courier.expect("checked above");
      match courier.upload(l.id, i).await {
        // It knows the file from an earlier time and leaves the cover as it is [live 2026-12-25].
        Ok(false) => {
          log::info!(
            "sending the picture again with a comment in the file, so that the server takes it"
          );
          courier.upload(l.id, &i.stamped(&run.id)).await.map(drop)
        }
        other => other.map(drop),
      }
    }
    Cover::Drawn(r) => cli
      .send_edit(&Op::Set(l.id, COVER, r.clone()).encode(lib.revision, now()?))
      .await
      .map(drop),
  };

  if let Err(e) = sent {
    run.finish(at, "failed, may or may not have been applied")?;
    return Err(e);
  }

  let mut wrong = Vec::new();

  for attempt in 0..5 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let lists = List::all(&cli.playlists().await?)?;
    wrong = differences(&lib.lists, &lists);
    let (token, recipe) = lists
      .iter()
      .find(|x| x.id == l.id)
      .map(|x| (x.get(TOKEN), x.get(COVER)))
      .unwrap_or_default();

    let taken = match &change.new {
      Cover::Photo(_) => is_photo(&token) && token != old_token,
      Cover::Drawn(r) => !is_photo(&token) && recipe == *r,
    };

    if !taken {
      wrong.push(format!("the cover is {}", worded(&token, &recipe)));
    }

    for (c, v) in run.entries[at].changes.iter_mut().zip([token, recipe]) {
      c.after = Some(v);
    }

    if wrong.is_empty() {
      run.finish(at, "confirmed")?;
      return Ok(());
    }
  }

  run.finish(at, &format!("sent, but {}", wrong.join("; ")))?;
  bail!(fault!(
    Unverified,
    "the playlists are not as this should leave them:\n  {}",
    wrong.join("\n  ")
  ))
}

/// Put the cover back that a PHOTO entry replaced.
fn photo_back(
  root: &Path,
  force: bool,
  lib: &Library,
  e: &Entry,
  of: String,
) -> Result<Option<PhotoChange>> {
  let l = lib.editable(e.song)?;
  let [token, old_recipe] = &e.changes[..] else {
    bail!(fault!(Storage, "write {of} is damaged"))
  };

  let (now, now_recipe) = (l.get(TOKEN), l.get(COVER));
  let ours = token.after.as_ref() == Some(&now);
  let already =
    now == token.old || (!is_photo(&token.old) && !is_photo(&now) && now_recipe == old_recipe.old);

  if already {
    return Ok(None);
  }

  ensure!(
    ours || force,
    fault!(
      Invalid,
      "the cover was changed after this write; force puts the old one back anyway"
    )
  );

  let new = if is_photo(&token.old) {
    let file = kept_photo(root, &token.old).ok_or_else(|| {
      fault!(
        Invalid,
        "there is no copy of the old photo, so it cannot be put back"
      )
    })?;
    Cover::Photo(Image::load(&file)?.for_playlist())
  } else {
    // A recipe without colors would leave the photo on, unless the playlist had no cover at all.
    let none = token.old.is_empty() && !old_recipe.old.is_empty();
    Cover::Drawn(if none || has_colors(&old_recipe.old) {
      old_recipe.old.clone()
    } else {
      recipe(&FRESH)?
    })
  };

  Ok(Some(PhotoChange {
    playlist: l.id,
    new,
    undoes: Some(of),
  }))
}

pub fn wrote(entries: &[Entry]) -> bool {
  entries.iter().any(|e| e.what.starts_with("playlist "))
}

/// Work out how to take back playlist writes. `entries` are the chosen ones of run `id`: all of
/// it, or one. `force` also undoes what was changed since. Offline; send with `apply`.
pub fn undo(
  history: &Path,
  lib: &Listing,
  lists: &[Node],
  id: &str,
  entries: &[Entry],
  force: bool,
) -> Result<Plan> {
  let lib = Library::new(lib, lists)?;

  if let [e] = entries
    && e.what == PHOTO
  {
    return match photo_back(history, force, &lib, e, format!("{id}:{}", e.n))? {
      Some(change) => photo_plan(history, lib, change),
      None => Ok(stepped(lib, vec![], vec![])),
    };
  }

  let mode = Mode { force, history };
  let (mut steps, mut notes) = (Vec::new(), Vec::new());

  match entries.iter().find(|e| e.what == CREATED) {
    // What the run did to the playlist after making it goes with it.
    Some(e) => {
      ensure!(
        e.song != 0,
        fault!(
          Invalid,
          "it is not known which playlist this made; look for {:?} in the list of playlists",
          e.title
        )
      );

      let Some(l) = lib.find(e.song) else {
        notes.push(format!("already gone: {} {:?}", e.song, e.title));
        return Ok(stepped(lib, vec![], notes));
      };

      steps.extend(hidden_first(l));
      let mut made = List {
        row: vec![],
        ..l.clone()
      };

      for c in entries
        .iter()
        .filter(|x| x.song == e.song)
        .flat_map(|x| &x.changes)
      {
        made.set(&c.code, c.new.as_deref().unwrap_or_default());
      }

      let since = differences(&[made], std::slice::from_ref(l));
      ensure!(
        since.is_empty() || force,
        fault!(
          Invalid,
          "changed after this write, so it was not deleted: {}. Force deletes it anyway",
          since.join("; ")
        )
      );

      // Other Genius playlists stay out of reach; this one was made from here.
      let (op, mut undone) = deletion(if l.kind == GENIUS {
        l
      } else {
        lib.deletable(e.song)?
      });
      undone.undoes = Some(format!("{id}:{}", e.n));
      steps.push((op, undone));
    }
    None => {
      for e in entries {
        let of = format!("{id}:{}", e.n);

        if e.changes.iter().any(|c| c.code == PUBLIC)
          && entries
            .iter()
            .any(|d| d.what == DELETED && d.song == e.song)
        {
          notes
            .push("it was public; it comes back private. Publish it again if you want that".into());
          continue;
        }

        if e.what == DELETED {
          steps.extend(rebuild(&mode, &lib, e, of, &mut notes)?);
        } else {
          steps.extend(set_back(&mode, &lib, e, of)?);
        }
      }
    }
  }

  Ok(stepped(lib, steps, notes))
}

/// How an undo treats what changed since.
struct Mode<'a> {
  force: bool,
  history: &'a Path,
}

/// Songs of an old list that can still be put in; a missing one is only left out with --force.
fn still_there(mode: &Mode<'_>, lib: &Library, songs: &[u8]) -> Result<Vec<u8>> {
  let (here, gone): (Vec<u32>, Vec<u32>) = ids(songs)
    .into_iter()
    .partition(|s| lib.titles.contains_key(s));
  ensure!(
    gone.is_empty() || mode.force,
    fault!(
      Invalid,
      "{} of the songs are no longer in the library: {gone:?}. force goes on without them",
      gone.len()
    )
  );
  ensure!(
    !here.is_empty(),
    fault!(
      Invalid,
      "none of the songs are left, and a playlist without songs was not recorded"
    )
  );

  Ok(pack(&here))
}

fn set_back(mode: &Mode<'_>, lib: &Library, e: &Entry, of: String) -> Result<Option<(Op, Entry)>> {
  let l = lib.editable(e.song)?;
  let mut old = match e.judge(&l.row, mode.force) {
    Verdict::Already => return Ok(None),
    Verdict::Changed(now) => {
      bail!(fault!(
        Invalid,
        "{now}, changed after this write; force puts the old value back anyway"
      ))
    }
    Verdict::Restore(back) => back.into_iter().next().expect("one change").1,
  };

  let code = all_fields()
    .map(|f| f.0)
    .find(|c| *c == e.changes[0].code)
    .ok_or_else(|| fault!(Storage, "write {of} is damaged"))?;

  match code {
    "mida" => old = still_there(mode, lib, &old)?,
    PUBLIC => ensure!(
      old.iter().all(|b| *b == 0),
      fault!(
        Invalid,
        "undoing this would make {:?} public again, which an undo never does. Publish it if you want that",
        l.name()
      )
    ),
    "mpco" => {
      // The field is missing at the top level.
      old.resize(4, 0);
      lib.check_folder(ids(&old)[0])?;
    }
    _ => {}
  }

  let (op, mut undone) = setting(l, code, old);
  undone.undoes = Some(of);

  Ok(Some((op, undone)))
}

/// Make a deleted playlist again. It is a new one to the server: another id, and a cover the server picks.
fn rebuild(
  mode: &Mode<'_>,
  lib: &Library,
  e: &Entry,
  of: String,
  notes: &mut Vec<String>,
) -> Result<Vec<(Op, Entry)>> {
  let old = |code: &str| {
    e.changes
      .iter()
      .find(|c| c.code == code)
      .map(|c| c.old.clone())
      .unwrap_or_default()
  };

  if lib.find(e.song).is_some() {
    notes.push(format!("still there: {} {:?}", e.song, e.title));
    return Ok(vec![]);
  }

  if let Some(l) = history::undone_by(mode.history, &of)
    .into_iter()
    .find_map(|id| lib.find(id))
  {
    notes.push(format!("already made again: {} {:?}", l.id, l.name()));

    // That run may have broken off before its last steps.
    for (code, name) in FIELDS {
      if !same(code, &l.get(code), &old(code)) {
        notes.push(format!(
          "but its {name} is {}, and was {}",
          lib.show(code, &l.get(code)),
          lib.show(code, &old(code))
        ));
      }
    }

    return Ok(vec![]);
  }

  let mut row: Vec<Node> = ["minm", "aePD", "mida"]
    .into_iter()
    .chain(FIXED)
    .map(|c| leaf(c, old(c)))
    .collect();

  if [ORDINARY, GENIUS].contains(&old("aePK").first().copied().unwrap_or(0)) {
    let songs = still_there(mode, lib, &old("mida"))?;
    row.retain(|n| !matches!(n, Node::Leaf { code, .. } if code == "mida"));
    row.push(leaf("mida", songs));
  }

  let mut made = whole(CREATED, 0, &e.title, &[], &row);
  made.undoes = Some(of);

  let new = List {
    id: 0,
    kind: 0,
    own: true,
    row: row.clone(),
  };

  let mut steps = vec![(Op::Create(row), made)];

  if !old("aepd").is_empty() {
    steps.push(setting(&new, "aepd", old("aepd")));
  }

  if let Some(folder) = ids(&old("mpco")).first().copied().filter(|f| *f != 0) {
    match lib.check_folder(folder) {
      Ok(()) => steps.push(setting(&new, "mpco", old("mpco"))),
      Err(_) if mode.force => notes.push("its folder is gone, so it goes to the top level".into()),
      Err(_) => bail!(fault!(
        Invalid,
        "its folder is no longer there; force makes it at the top level"
      )),
    }
  }

  notes.push("this makes a new playlist: it gets another id and an automatic cover".into());

  Ok(steps)
}

/// What differs between two listings, in words.
pub fn compare(old: &[Node], new: &[Node]) -> Result<Vec<String>> {
  let (a, b) = (List::all(old)?, List::all(new)?);
  let mut out = Vec::new();

  for l in &a {
    let Some(m) = b.iter().find(|m| m.id == l.id) else {
      out.push(format!("playlist gone: {} {:?}", l.id, l.name()));
      continue;
    };

    for (code, name) in FIELDS.into_iter().chain([(PUBLIC, "visibility")]) {
      let (x, y) = (l.get(code), m.get(code));

      if !same(code, &x, &y) {
        out.push(format!(
          "playlist {} {:?}: {name}: {} -> {}",
          l.id,
          l.name(),
          words(code, &x),
          words(code, &y)
        ));
      }
    }
  }

  out.extend(
    b.iter()
      .filter(|m| !a.iter().any(|l| l.id == m.id))
      .map(|m| format!("playlist new: {} {:?}", m.id, m.name())),
  );

  Ok(out)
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

/// The songs in the user's own ordinary playlists.
pub fn held(nodes: &[Node]) -> Result<BTreeSet<u32>> {
  let lists = List::all(nodes)?;
  let own = lists.iter().filter(|l| l.own && l.kind == ORDINARY);

  Ok(own.flat_map(List::songs).collect())
}

/// The songs of a playlist that songs can be put into.
pub fn songs_in(nodes: &[Node], id: u32) -> Result<Vec<u32>> {
  let lists = List::all(nodes)?;
  let list = lists
    .iter()
    .find(|l| l.id == id)
    .ok_or_else(|| fault!(NotFound, "there is no playlist {id}"))?;
  ensure!(
    list.own && list.kind == ORDINARY,
    fault!(
      Invalid,
      "{:?} is not an ordinary playlist of yours, so no songs can be put into it",
      list.name()
    )
  );

  Ok(list.songs())
}

/// How the playlists differ from the old ones.
pub fn changed(old: &[Node], new: &[Node]) -> Result<Vec<String>> {
  Ok(differences(&List::all(old)?, &List::all(new)?))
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
  use crate::smart::{NumberField, NumberMatch, Rule, TextField, TextMatch};

  // Bodies the Windows app sent, whole.
  const MADE: &str = "6d656261000000a16d737463000000046b2d5b916d6c696400000004000000006d7573720000000401312ddd6d696b6400000001016d6c636c0000006c6d6c6974000000646d696e6d000000065a5a204f6e65616a4152000000137b202276657273696f6e223a22302e3122207d6d656961000000046b2d5b636165504b00000001016165507300000001086165507200000001006d6964610000000c6d696964000000040ae68832";
  const FOLDER_MADE: &str = "6d656261000000756d737463000000046b2d5c5f6d6c696400000004000000006d7573720000000401312de56d696b6400000001016d6c636c000000406d6c6974000000386d696e6d000000095a5a20466f6c6465726d656961000000046b2d5c5f6165504b0000000104616550730000000108616550720000000100";
  const MOVED: &str = "6d656273000000556d737463000000046b2d5c806d6c696400000004000000006d7573720000000401312de66d696b6400000001016d6c636c000000206d6c6974000000186d696964000000040f4242056d70636f000000040f424209";
  const GONE: &str = "6d656272000000416d737463000000046b2d5cde6d6c696400000004000000006d7573720000000401312dea6d696b6400000001016d6964610000000c6d696964000000040f42420d";

  fn made(
    name: &str,
    kind: u8,
    added: u32,
    more: Option<Node>,
    revision: u32,
    time: u32,
  ) -> Vec<u8> {
    creation(name, kind, added, more)
      .unwrap()
      .0
      .encode(revision, time)
  }

  #[test]
  fn only_a_recipe_with_colors_draws_a_cover() {
    assert!(has_colors(&recipe(&FRESH).unwrap()));

    for asks in [AUTOMATIC, br#"{"version":"0.0"}"#, b""] {
      assert!(!has_colors(asks));
    }
  }

  #[test]
  fn requests_match_the_recording() {
    let song = Some(leaf("mida", pack(&[182880306])));
    assert_eq!(
      daap::hex(&made(
        "ZZ One", ORDINARY, 1798134627, song, 20000221, 1798134673
      )),
      MADE
    );
    assert_eq!(
      daap::hex(&made(
        "ZZ Folder",
        FOLDER,
        1798134879,
        None,
        20000229,
        1798134879
      )),
      FOLDER_MADE
    );
    assert_eq!(
      daap::hex(
        &Op::Set(256000517, "mpco", 256000521u32.to_be_bytes().into()).encode(20000230, 1798134912)
      ),
      MOVED
    );
    assert_eq!(
      daap::hex(&Op::Delete(256000525).encode(20000234, 1798135006)),
      GONE
    );
  }

  #[test]
  fn genius_is_written_as_apple_does() {
    // The hash of what the Mac wrote for a real one with this seed.
    let sha =
      daap::hex(ring::digest::digest(&ring::digest::SHA256, &genius_data(182882322)).as_ref());
    assert_eq!(
      sha,
      "e63dd5866edf54931351d140b242da9e1bd858f2966e52c567a854873a22b4c9"
    );
    let row = vec![
      leaf("minm", b"G".into()),
      leaf("aePK", vec![GENIUS]),
      leaf("mida", pack(&[7, 8])),
      leaf("aePD", genius_data(7)),
      leaf(SEED, pack(&[7])),
    ];
    let sent = daap::parse(&Op::Create(row).encode(1, 2));
    let mut rows = Vec::new();

    daap::collect(&sent, "mlit", &mut rows);

    let inside = |code: &str| {
      rows[0].iter().find_map(|n| match n {
        Node::Container { code: c, children } if c == code => Some(
          children
            .iter()
            .filter_map(|x| daap::find_u32(std::slice::from_ref(x), "miid"))
            .collect::<Vec<_>>(),
        ),
        _ => None,
      })
    };

    assert_eq!(
      (inside("mida"), inside(SEED)),
      (Some(vec![7, 8]), Some(vec![7]))
    );
  }

  #[test]
  fn rules_match_the_recording() {
    let sha = |b: &[u8]| daap::hex(ring::digest::digest(&ring::digest::SHA256, b).as_ref());
    let titled = |t: &str| {
      let rule = Rule::Text(TextField::Title, TextMatch::Contains(t.into()));
      SmartRules::all([rule])
    };
    let rules = |t: &str| rule_data(&titled(t)).unwrap();
    assert_eq!(
      sha(&rules("Test Tone 4")),
      "d78ef22f7d526592b2618c8b8217bcdd4e1709fdd13a700b74cbbf89e294b100"
    );
    assert_eq!(
      sha(&rules("Test Tone 6")),
      "b31b939c4a0dc3f46625a258e34cfc9da142dadeca0591b2f58fd3fcd1b9bdc0"
    );

    let whole = made(
      "Test Tone 4",
      SMART,
      1798134945,
      Some(leaf("aePD", rules("Test Tone 4"))),
      20000231,
      1798134945,
    );
    assert_eq!(
      sha(&whole),
      "11595be5dbe584eff7ad0da3ae8f2d15a295c95995152808805ffd84e6fa60b1"
    );

    for text in ["é", "노래 🎵", &"x".repeat(255)] {
      assert_eq!(rules_in(&rules(text)), Some(titled(text)));
    }

    let mut other = rules("abc");
    let at = other.windows(4).position(|w| w == b"SLst").unwrap() + 139;
    other[at] = 4; // the artist
    assert_eq!(show("aePD", &other).unwrap(), r#"artist contains "abc""#);
    other[at] = 0x99;
    assert_eq!(rules_in(&other), None);
    assert_eq!(show("aePD", &other).unwrap(), "427 bytes of rules");
  }

  fn listing(songs: &[u32]) -> Vec<Node> {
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
    let before = listing(&[1, 2, 1]);
    assert_eq!(places(1, &before).unwrap(), ["playlist 9 \"Mix\" at 1, 3"]);
    assert!(
      changed_without(1, &before, &listing(&[2]))
        .unwrap()
        .is_empty()
    );
    assert_eq!(changed_without(1, &before, &listing(&[])).unwrap().len(), 1);
  }

  fn library(songs: &[u32]) -> Library {
    let titles = [1, 2, 3]
      .map(|id| (id, format!("song {id}")))
      .into_iter()
      .collect();
    Library {
      revision: 4,
      lists: List::all(&listing(songs)).unwrap(),
      items: Arc::default(),
      titles,
      bare: [1].into(),
    }
  }

  #[test]
  fn song_actions_change_the_whole_list() {
    let sent = |action: Action| {
      let (op, _) = wanted(&action, &library(&[1, 2]), 0).unwrap();
      let Op::Set(9, "mida", v) = op else { panic!() };
      ids(&v)
    };

    assert_eq!(sent(Action::AddSongs(9, vec![3])), [1, 2, 3]);
    assert_eq!(
      sent(Action::MoveSong {
        playlist: 9,
        song: 2,
        place: 1
      }),
      [2, 1]
    );
    assert_eq!(sent(Action::RemoveSongs(9, vec![1])), [2]);
    assert!(wanted(&Action::AddSongs(9, vec![1]), &library(&[1, 2]), 0).is_err());
    assert!(wanted(&Action::RemoveSongs(9, vec![1, 2]), &library(&[1, 2]), 0).is_err());
  }

  #[test]
  fn songs_that_are_in_no_other_playlist_are_named() {
    // Song 1 was never put into the library.
    let loses = |action: Action, others: &[(u8, u32)]| {
      let mut lib = library(&[1, 2]);

      for (id, (kind, song)) in (20..).zip(others) {
        let mut other = lib.lists[0].clone();
        (other.id, other.kind) = (id, *kind);
        other.set("mida", &pack(&[*song]));
        lib.lists.push(other);
      }

      let steps = steps(&action, &lib, 0).unwrap();
      let plan = stepped(lib, steps, vec![]);
      assert_eq!(plan.loses_songs.is_empty(), plan.notes.is_empty());
      plan.loses_songs
    };

    assert_eq!(loses(Action::Delete(9), &[]), [1]);
    assert_eq!(loses(Action::RemoveSongs(9, vec![1]), &[]), [1]);
    assert_eq!(loses(Action::Delete(9), &[(SMART, 1), (ORDINARY, 2)]), [1]);
    assert!(loses(Action::Delete(9), &[(ORDINARY, 1)]).is_empty());
    assert!(loses(Action::Delete(9), &[(GENIUS, 1)]).is_empty());
    assert!(loses(Action::RemoveSongs(9, vec![2]), &[]).is_empty());
    assert!(loses(Action::AddSongs(9, vec![3]), &[]).is_empty());
  }

  #[test]
  fn rules_that_cannot_be_read_stay() {
    let rule = |year| Rule::Number(NumberField::Year, NumberMatch::Above(year));
    let mut data = rule_data(&SmartRules::all([rule(1990)])).unwrap();
    let mut lib = library(&[1]);
    lib.lists[0].kind = SMART;
    lib.lists[0].set("aePD", &data);

    let set = Action::SetRules(9, SmartRules::any([rule(2000), rule(2010)]));
    let (_, entry) = wanted(&set, &lib, 0).unwrap();
    assert_eq!(
      entry.words(),
      (
        "year is above 1990".into(),
        "year is above 2000 or year is above 2010".into()
      )
    );

    // A group of rules has something where a plain rule has zeros.
    let at = data.windows(4).position(|w| w == b"SLst").unwrap() + 150;
    data[at] = 1;
    lib.lists[0].set("aePD", &data);
    assert!(wanted(&set, &lib, 0).is_err());
  }

  #[test]
  fn publishing_is_marked_as_such() {
    let lib = library(&[1]);
    let steps = steps(&Action::Publish(9), &lib, 0).unwrap();
    assert!(stepped(lib, steps, vec![]).makes_public());
  }
}
