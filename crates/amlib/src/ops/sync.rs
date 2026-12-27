//! Reading the library: all of it, or only what changed since an earlier reading.
//!
//! ```text
//! GET update?revision-number=0                              -> mupd { mstt musr }: answers at once
//! GET databases/1/<list>&revision-number=<now>&delta=<had>  -> muty 1; mlcl: new and changed entries, whole;
//!                                                              mudl: the ids of what is gone
//! ```
//!
//! What it says nothing of [live 2026-12-28]: something added and removed again in between, and the
//! facts of its catalog that Apple changes without a new revision (`SILENT`). So everything has to
//! be read whole now and then. Pins are always read whole: asked for changes, the list is empty.

use crate::error::fault;
use crate::net::client::{List, StoreClient};
use crate::ops::marks::Marks;
use crate::wire::daap::{self, Node};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Facts about the catalog that change without a new revision: singing along, timed and other
/// lyrics, traits; and the authors of Favorite Songs, which only the whole listing has.
const SILENT: [&str; 5] = ["ajVA", "ajTS", "ajly", "ajIT", "ajAl"];

const PINS: &str = "pins.dmap";
/// The revision, and when everything was last read whole, in seconds. Older folders lack it.
const REVISION: &str = "revision";
/// There while files are being replaced.
const SAVING: &str = "saving";

/// Everything the server tells about a library, as it came.
#[derive(Clone)]
pub struct Lists {
  pub songs: Arc<Vec<Node>>,
  pub playlists: Arc<Vec<Node>>,
  /// None in a folder that was saved without them, such as those of the history.
  pub marks: Option<Marks>,
}

/// Where a reading stands.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stand {
  pub revision: u32,
  /// When everything was last read whole.
  pub whole: SystemTime,
}

/// The entries of a listing, without those inside them: a playlist lists its songs the same way.
pub fn entries(nodes: &[Node]) -> Vec<&[Node]> {
  let mut out: Vec<&[Node]> = Vec::new();

  for node in nodes {
    match node {
      Node::Container { code, children } if code == "mlit" => out.push(children),
      Node::Container { children, .. } => out.extend(entries(children)),
      Node::Leaf { .. } => {}
    }
  }

  out
}

/// The same, taken out.
fn into_entries(nodes: Vec<Node>, out: &mut Vec<Vec<Node>>) {
  for node in nodes {
    match node {
      Node::Container { code, children } if code == "mlit" => out.push(children),
      Node::Container { children, .. } => into_entries(children, out),
      Node::Leaf { .. } => {}
    }
  }
}

/// An entry's own field. A playlist also holds the ids of its songs, further in.
pub fn own<'a>(row: &'a [Node], want: &str) -> &'a [u8] {
  row
    .iter()
    .find_map(|n| match n {
      Node::Leaf { code, bytes } if code == want => Some(&bytes[..]),
      _ => None,
    })
    .unwrap_or_default()
}

/// A whole listing with these entries.
fn listing(rows: Vec<Vec<Node>>) -> Vec<Node> {
  let number = |code: &str, n: u32| Node::Leaf {
    code: code.into(),
    bytes: n.to_be_bytes().into(),
  };
  let count = rows.len() as u32;
  let rows = rows.into_iter().map(|children| Node::Container {
    code: "mlit".into(),
    children,
  });

  vec![Node::Container {
    code: "adbs".into(),
    children: vec![
      number("mstt", 200),
      number("mtco", count),
      Node::Container {
        code: "mlcl".into(),
        children: rows.collect(),
      },
    ],
  }]
}

/// The ids in `mudl`.
fn gone(nodes: &[Node], id: &str) -> HashSet<Vec<u8>> {
  let mut out = HashSet::new();

  for node in nodes {
    match node {
      Node::Container { code, children } if code == "mudl" => {
        out.extend(children.iter().filter_map(|n| match n {
          Node::Leaf { code, bytes } if code == id => Some(bytes.clone()),
          _ => None,
        }));
      }
      Node::Container { code, children } if code != "mlcl" => out.extend(gone(children, id)),
      _ => {}
    }
  }

  out
}

/// Put an answer into the listing there was. `muty` 0 is a whole listing, which replaces it.
fn merge(had: &Arc<Vec<Node>>, answer: Vec<Node>, list: &List) -> Result<Arc<Vec<Node>>> {
  let only_changes = daap::find_bytes(&answer, "muty") == Some(&[1]);
  let counted = daap::find_u64(&answer, "mtco");
  let gone = gone(&answer, list.gone);

  let mut fresh = Vec::new();
  into_entries(answer, &mut fresh);
  if !only_changes {
    ensure!(
      fresh.len() as u64 >= counted,
      "the server did not list all {counted} {}",
      list.name
    );
    return Ok(listing(fresh).into());
  }

  if fresh.is_empty() && gone.is_empty() {
    return Ok(had.clone());
  }

  ensure!(
    fresh.iter().all(|r| !own(r, list.key).is_empty()),
    "one of the {} was listed without its id",
    list.name
  );

  // What changed keeps its place, and what is new comes last.
  let mut order: Vec<Vec<u8>> = Vec::new();
  let mut changed: HashMap<Vec<u8>, Vec<Node>> = HashMap::new();

  for row in fresh {
    let key = own(&row, list.key).to_vec();
    order.push(key.clone());
    changed.insert(key, row);
  }

  let mut rows: Vec<Vec<Node>> = Vec::new();

  for row in entries(had) {
    let key = own(row, list.key);

    match changed.remove(key) {
      Some(new) => rows.push(new),
      None if gone.contains(key) => {}
      None => rows.push(row.to_vec()),
    }
  }

  rows.extend(order.iter().filter_map(|key| changed.remove(key)));

  Ok(listing(rows).into())
}

/// A library read earlier, to ask for what changed since.
pub struct Had<'a> {
  pub revision: u32,
  pub lists: &'a Lists,
}

/// Read everything; with `had` only what changed. The revision comes first: anything that changes
/// from there on makes it move, and comes again next time.
pub async fn read(cli: &StoreClient, revision: u32, had: Option<Had<'_>>) -> Result<Lists> {
  let had = had.and_then(|h| Some((h.revision, h.lists, h.lists.marks.as_ref()?)));
  let none = Arc::default();

  let get = async |list: &List, old: Option<&Arc<Vec<Node>>>| {
    let since = had.as_ref().map(|h| (h.0, revision));
    merge(old.unwrap_or(&none), cli.list(list, since).await?, list)
  };

  let songs = get(&List::SONGS, had.map(|h| &h.1.songs)).await?;
  let playlists = get(&List::PLAYLISTS, had.map(|h| &h.1.playlists)).await?;
  let marks = Marks {
    playlists: get(&List::PLAYLISTS_WHOLE, had.map(|h| &h.2.playlists)).await?,
    albums: get(&List::ALBUMS, had.map(|h| &h.2.albums)).await?,
    artists: get(&List::ARTISTS, had.map(|h| &h.2.artists)).await?,
    pins: cli.pins().await?.into(),
  };

  Ok(Lists {
    songs,
    playlists,
    marks: Some(marks),
  })
}

/// The entries by id with their fields sorted: the server lists both in another order each time.
/// Only a list inside an entry (`mlcl`) has an order of its own.
fn sorted(nodes: &[Node], key: &str, silent: bool) -> BTreeMap<Vec<u8>, Vec<Vec<u8>>> {
  fn plain(node: &Node) -> Vec<u8> {
    match node {
      Node::Leaf { code, bytes } => daap::tlv(code, bytes),
      Node::Container { code, children } => {
        let mut fields: Vec<Vec<u8>> = children.iter().map(plain).collect();

        if code != "mlcl" {
          fields.sort();
        }

        daap::container(code, &fields.concat())
      }
    }
  }

  let counts = |node: &&Node| {
    let (Node::Leaf { code, .. } | Node::Container { code, .. }) = node;
    silent || !SILENT.contains(&code.as_str())
  };

  entries(nodes)
    .into_iter()
    .map(|row| {
      let mut fields: Vec<Vec<u8>> = row.iter().filter(counts).map(plain).collect();
      fields.sort();

      (own(row, key).to_vec(), fields)
    })
    .collect()
}

impl Lists {
  /// Whether both say the same. Without `silent`, what Apple changes without telling is passed
  /// over.
  pub fn same(&self, other: &Lists, silent: bool) -> bool {
    let same = |a: &Arc<Vec<Node>>, b: &Arc<Vec<Node>>, key: &str| {
      Arc::ptr_eq(a, b) || sorted(a, key, silent) == sorted(b, key, silent)
    };
    let marks = match (&self.marks, &other.marks) {
      (Some(a), Some(b)) => {
        same(&a.playlists, &b.playlists, List::PLAYLISTS_WHOLE.key)
          && same(&a.albums, &b.albums, List::ALBUMS.key)
          && same(&a.artists, &b.artists, List::ARTISTS.key)
          && a.pinned() == b.pinned()
      }
      (None, None) => true,
      _ => false,
    };

    marks
      && same(&self.songs, &other.songs, List::SONGS.key)
      && same(&self.playlists, &other.playlists, List::PLAYLISTS.key)
  }

  fn files(&self) -> Vec<(&'static str, &[Node])> {
    let mut out: Vec<(&str, &[Node])> = vec![
      (List::SONGS.file, &self.songs),
      (List::PLAYLISTS.file, &self.playlists),
    ];

    if let Some(marks) = &self.marks {
      out.extend([
        (List::PLAYLISTS_WHOLE.file, &marks.playlists[..]),
        (List::ALBUMS.file, &marks.albums),
        (List::ARTISTS.file, &marks.artists),
        (PINS, &marks.pins),
      ]);
    }

    out
  }

  /// Save it into a new folder, or in place of what `save` has put into one. A save that breaks off
  /// leaves the old one as it was, or a folder that `open` refuses.
  pub fn save(&self, dir: &Path, stand: Option<Stand>) -> Result<()> {
    let known = |name: &str| {
      let name = name.strip_suffix(".new").unwrap_or(name);
      let lists = [
        List::SONGS,
        List::PLAYLISTS,
        List::PLAYLISTS_WHOLE,
        List::ALBUMS,
        List::ARTISTS,
      ];

      [PINS, REVISION, SAVING].contains(&name) || lists.iter().any(|l| l.file == name)
    };

    let mut there = Vec::new();

    if dir.exists() {
      for file in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let name = file?.file_name().to_string_lossy().into_owned();
        ensure!(
          known(&name),
          fault!(
            Storage,
            "{} holds {name:?}, which is not part of a saved library; choose a new folder",
            dir.display()
          )
        );
        there.push(name);
      }
    } else {
      std::fs::create_dir(dir)
        .with_context(|| format!("making the new folder {}", dir.display()))?;
    }

    let mut files: Vec<(&str, Vec<u8>)> = self
      .files()
      .into_iter()
      .map(|(name, nodes)| (name, daap::encode(nodes)))
      .collect();

    if let Some(stand) = stand {
      let whole = stand.whole.duration_since(UNIX_EPOCH).unwrap_or_default();
      let text = format!("{} {}\n", stand.revision, whole.as_secs());
      files.push((REVISION, text.into_bytes()));
    }

    let new = |name: &str| dir.join(format!("{name}.new"));

    for (name, bytes) in &files {
      std::fs::write(new(name), bytes)?;
    }

    std::fs::write(dir.join(SAVING), b"")?;

    for old in there.iter().filter(|n| *n != SAVING) {
      let replaced = old.ends_with(".new") || files.iter().any(|f| f.0 == old);

      if !replaced {
        std::fs::remove_file(dir.join(old))?;
      }
    }

    for (name, _) in &files {
      std::fs::rename(new(name), dir.join(name))?;
    }

    Ok(std::fs::remove_file(dir.join(SAVING))?)
  }

  /// What `save` or a run of the history has put into a folder.
  pub fn open(dir: &Path) -> Result<(Self, Option<Stand>)> {
    ensure!(
      !dir.join(SAVING).exists(),
      fault!(
        Storage,
        "the library in {} was not saved to the end",
        dir.display()
      )
    );

    let read = |file: &str| -> Result<Arc<Vec<Node>>> {
      let path = dir.join(file);
      let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
      let nodes = daap::parse(&bytes);
      let (rows, counted) = (entries(&nodes).len(), daap::find_u32(&nodes, "mtco"));

      ensure!(
        rows > 0 || counted == Some(0),
        fault!(Storage, "{} is not a listing", path.display())
      );
      ensure!(
        rows >= counted.unwrap_or(0) as usize,
        fault!(Storage, "{} is cut short", path.display())
      );

      Ok(nodes.into())
    };

    let marks = [
      List::PLAYLISTS_WHOLE.file,
      List::ALBUMS.file,
      List::ARTISTS.file,
      PINS,
    ];
    let marks = if marks.iter().all(|f| dir.join(f).exists()) {
      Some(Marks {
        playlists: read(marks[0])?,
        albums: read(marks[1])?,
        artists: read(marks[2])?,
        pins: read(marks[3])?,
      })
    } else {
      None
    };

    let stand = match std::fs::read_to_string(dir.join(REVISION)) {
      Ok(text) => {
        let mut numbers = text.split_whitespace().map(|n| n.parse::<u64>().ok());
        let revision = numbers.next().flatten().and_then(|n| n.try_into().ok());
        let whole = numbers.next().flatten().unwrap_or(0);

        Some(Stand {
          revision: revision
            .ok_or_else(|| fault!(Storage, "{} holds no revision", dir.display()))?,
          whole: UNIX_EPOCH + Duration::from_secs(whole),
        })
      }
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
      Err(e) => return Err(e.into()),
    };

    let lists = Self {
      songs: read(List::SONGS.file)?,
      playlists: read(List::PLAYLISTS.file)?,
      marks,
    };

    Ok((lists, stand))
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wire::daap::{container, tlv, u8_, u32_};

  fn answer(kind: u8, rows: &[(u32, &str)], gone: &[u32]) -> Vec<Node> {
    let row = |(id, title): &(u32, &str)| {
      container(
        "mlit",
        &[u32_("miid", *id), tlv("minm", title.as_bytes())].concat(),
      )
    };
    let ids: Vec<u8> = gone.iter().flat_map(|id| u32_("miid", *id)).collect();
    let rows: Vec<Vec<u8>> = rows.iter().map(row).collect();

    daap::parse(&container(
      "adbs",
      &[
        u32_("mstt", 200),
        u8_("muty", kind),
        u32_("mtco", rows.len() as u32),
        container("mudl", &ids),
        container("mlcl", &rows.concat()),
      ]
      .concat(),
    ))
  }

  fn titles(nodes: &[Node]) -> Vec<String> {
    let rows = entries(nodes);
    rows
      .iter()
      .map(|r| String::from_utf8(own(r, "minm").into()).unwrap())
      .collect()
  }

  fn after(had: &[Node], answer: Vec<Node>) -> Vec<Node> {
    merge(&had.to_vec().into(), answer, &List::SONGS)
      .unwrap()
      .to_vec()
  }

  #[test]
  fn changes_go_into_what_there_was() {
    let had = answer(0, &[(1, "a"), (2, "b"), (3, "c")], &[]);
    let now = after(&had, answer(1, &[(4, "d"), (2, "B")], &[3, 9]));

    assert_eq!(titles(&now), ["a", "B", "d"]);
    assert_eq!(daap::find_u32(&now, "mtco"), Some(3));
    assert_eq!(titles(&after(&now, answer(1, &[], &[]))), ["a", "B", "d"]);

    // Everything instead of the changes.
    assert_eq!(titles(&after(&now, answer(0, &[(7, "x")], &[]))), ["x"]);
  }

  #[test]
  fn an_answer_that_makes_no_sense_is_refused() {
    let had = Arc::new(answer(0, &[(1, "a")], &[]));
    assert!(merge(&had, answer(1, &[(5, "x")], &[]), &List::ARTISTS).is_err());

    let short = daap::parse(&[u32_("mtco", 2), container("mlit", &u32_("miid", 1))].concat());
    assert!(merge(&had, short, &List::SONGS).is_err());
  }

  #[test]
  fn the_songs_of_a_playlist_are_no_entries() {
    let songs = container("mlcl", &container("mlit", &u32_("miid", 2)));
    let list = [u32_("miid", 2), container("apso", &songs)].concat();
    let changes = [u8_("muty", 1), container("mlcl", &container("mlit", &list))];
    let had = answer(0, &[(1, "p")], &[]);
    let now = after(&had, daap::parse(&container("aply", &changes.concat())));

    assert_eq!(entries(&now).len(), 2);
  }

  #[test]
  fn order_means_nothing_and_silent_facts_can_be_passed_over() {
    let lists = |fields: &[Vec<u8>]| Lists {
      songs: daap::parse(&container("mlit", &fields.concat())).into(),
      playlists: Arc::default(),
      marks: None,
    };
    let (id, name) = (u32_("miid", 1), tlv("minm", b"a"));
    let one = lists(&[id.clone(), name.clone()]);
    let turned = lists(&[name.clone(), id.clone()]);
    let timed = lists(&[id.clone(), name, u8_("ajTS", 1)]);
    let other = lists(&[id, tlv("minm", b"b")]);

    assert!(one.same(&turned, true));
    assert!(one.same(&timed, false) && !one.same(&timed, true));
    assert!(!one.same(&other, false));
  }
}
