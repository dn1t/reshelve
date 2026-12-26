//! Love and pins, for songs, albums, artists and playlists, as AMPLibraryAgent builds them [binary, live 2026-12-25]:
//!
//! ```text
//! love    mebs { mstc; mlid=0; musr; mikd; mlcl { mlit { miid | arid | ajAi; aels; aelr } } }
//! pins    ajne { mstc; mlid=0; musr; mbcl { ajna | ajnm | ajpn | ajnd { miid | arid | ajAi; mikd; … } } }
//!         ajna add: ajlp place id, ajtp tap · ajnm move: ajlp new place id, ajpt 1 first, 2 last · ajpn change: ajtp · ajnd remove
//! ```
//!
//! `mikd` is 1 playlist, 2 song, 6 artist, 7 album. A place id is a new UUID each time; the server refuses one it has.

use crate::edit::Love;
use crate::error::fault;
use crate::library::{Item, PlaylistId, SongId};
use crate::net::client::{StoreClient, listed};
use crate::ops::history::{Change, Entry, Run, same};
use crate::ops::playlists::now;
use crate::wire::body;
use crate::wire::daap::{self, Node, tlv, u32_};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use std::path::Path;
use std::time::Duration;

/// Stands for the whole list of pins in the journal.
pub const PINS: &str = "pins";
const LOVE: &str = "love of";
const TAPS: [(&str, u8); 3] = [("open", 3), ("play", 1), ("shuffle", 2)];

/// What a tap on a pin does.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Tap {
  /// Show it.
  Open,
  /// Play it.
  Play,
  /// Play it in random order.
  Shuffle,
}

impl Tap {
  fn code(self) -> u8 {
    match self {
      Tap::Open => 3,
      Tap::Play => 1,
      Tap::Shuffle => 2,
    }
  }

  pub(crate) fn from_code(code: u8) -> Option<Self> {
    [Tap::Open, Tap::Play, Tap::Shuffle]
      .into_iter()
      .find(|t| t.code() == code)
  }
}

/// What to do about the pin of something.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PinAction {
  /// Pin it, at the end. If it is pinned already, it only gets the new tap; None leaves that as it
  /// is, or [`Tap::Open`] for a new pin.
  Pin(Option<Tap>),
  Unpin,
  /// Move its pin to the front.
  First,
  /// Move its pin to the end.
  Last,
}

impl PinAction {
  fn name(self) -> &'static str {
    match self {
      PinAction::Pin(_) => "pin",
      PinAction::Unpin => "unpin",
      PinAction::First => "pin-first",
      PinAction::Last => "pin-last",
    }
  }
}

/// An entry's own fields. A playlist also holds the ids of its songs.
fn own(row: &[Node], want: &str) -> Vec<u8> {
  row
    .iter()
    .find_map(|n| match n {
      Node::Leaf { code, bytes } if code == want => Some(bytes.clone()),
      _ => None,
    })
    .unwrap_or_default()
}

fn key_code(kind: u8) -> &'static str {
  match kind {
    6 => "arid",
    7 => "ajAi",
    _ => "miid",
  }
}

fn kind_name(kind: u8) -> &'static str {
  match kind {
    1 => "playlist",
    2 => "song",
    6 => "artist",
    7 => "album",
    _ => "thing",
  }
}

async fn listing(cli: &StoreClient, kind: u8) -> Result<Vec<Node>> {
  match kind {
    1 => cli.playlists_all().await,
    2 => cli.items().await,
    6 => cli.groups("artists").await,
    _ => cli.groups("albums").await,
  }
}

/// Something that can be loved or pinned: a song, album, artist or playlist.
#[derive(Clone, PartialEq, Debug)]
pub struct Thing {
  /// 1 playlist, 2 song, 6 artist, 7 album.
  pub kind: u8,
  /// The server's id: `miid` for songs and playlists, `arid` for artists, `ajAi` for albums.
  pub key: Vec<u8>,
}

impl Thing {
  /// `mikd` and the id go in this order in the pins, as Apple's app does it.
  fn id(&self) -> Vec<u8> {
    tlv(key_code(self.kind), &self.key)
  }

  fn row<'a>(&self, nodes: &'a [Node]) -> Option<&'a [Node]> {
    listed(nodes)
      .into_iter()
      .find(|r| own(r, key_code(self.kind)) == self.key)
  }

  pub fn show(&self) -> String {
    let id = match self.key[..] {
      [a, b, c, d] if self.kind < 3 => u32::from_be_bytes([a, b, c, d]).to_string(),
      _ => String::from_utf8_lossy(&self.key).into_owned(),
    };

    format!("{} {id}", kind_name(self.kind))
  }
}

/// A thing found in the library.
struct Target {
  thing: Thing,
  id: u32,
  name: String,
  row: Vec<Node>,
}

async fn find(cli: &StoreClient, item: Item, items: &[Node]) -> Result<Target> {
  let (kind, id) = match item {
    Item::Playlist(id) => (1, id.0),
    Item::Song(id) => (2, id.0),
    Item::Artist(song) => (6, song.0),
    Item::Album(song) => (7, song.0),
  };
  let word = kind_name(kind);
  let mut thing = Thing {
    kind,
    key: id.to_be_bytes().into(),
  };

  if kind > 2 {
    let song = listed(items)
      .into_iter()
      .find(|r| own(r, "miid") == thing.key)
      .ok_or_else(|| fault!(NotFound, "song {id} is not in this library"))?;
    thing.key = own(song, key_code(kind));
    ensure!(
      !thing.key.is_empty(),
      fault!(Invalid, "song {id} is on no {word}")
    );
  }

  let nodes = listing(cli, kind).await?;
  let row = thing
    .row(&nodes)
    .ok_or_else(|| fault!(NotFound, "there is no {word} {id} in this library"))?;
  ensure!(
    kind != 1 || own(row, "aePK") != [4],
    fault!(Invalid, "{id} is a folder, which cannot be loved or pinned")
  );

  let name = own(
    row,
    match kind {
      6 => "asar",
      7 => "asal",
      _ => "minm",
    },
  );

  Ok(Target {
    thing,
    id,
    name: String::from_utf8_lossy(&name).into_owned(),
    row: row.to_vec(),
  })
}

/// What a pinned thing is in this library; None if it is not there.
pub fn item(thing: &Thing, items: &[Node]) -> Option<Item> {
  if let (1 | 2, Ok(id)) = (thing.kind, <[u8; 4]>::try_from(&thing.key[..])) {
    let id = u32::from_be_bytes(id);

    return Some(match thing.kind {
      1 => Item::Playlist(PlaylistId(id)),
      _ => Item::Song(SongId(id)),
    });
  }

  let song = listed(items)
    .into_iter()
    .find(|r| own(r, key_code(thing.kind)) == thing.key)?;
  let id = SongId(daap::find_u32(song, "miid")?);

  match thing.kind {
    6 => Some(Item::Artist(id)),
    7 => Some(Item::Album(id)),
    _ => None,
  }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Pin {
  pub thing: Thing,
  pub tap: u8,
}

/// The pins in their order, and how many there can be.
pub async fn pins(cli: &StoreClient) -> Result<(Vec<Pin>, usize)> {
  let nodes = cli.pins().await?;
  let rows = listed(&nodes);
  ensure!(
    rows.len() as u64 >= daap::find_u64(&nodes, "mtco"),
    "the server did not list all pins; nothing was sent"
  );
  let read = |r: &[Node]| {
    let kind = *own(r, "mikd").first()?;
    let key = own(r, key_code(kind));
    (!key.is_empty()).then(|| Pin {
      thing: Thing { kind, key },
      tap: own(r, "ajtp").last().copied().unwrap_or(0),
    })
  };

  let all: Option<Vec<Pin>> = rows.into_iter().map(read).collect();

  Ok((
    all.context("a pin was listed in a way this tool does not know; nothing was sent")?,
    daap::find_u64(&nodes, "mmtc") as usize,
  ))
}

/// For the journal: `kind tap key` in lines, the key in hex.
fn pack(pins: &[Pin]) -> Vec<u8> {
  pins
    .iter()
    .map(|p| format!("{} {} {}\n", p.thing.kind, p.tap, daap::hex(&p.thing.key)))
    .collect::<String>()
    .into_bytes()
}

fn unpack(bytes: &[u8]) -> Option<Vec<Pin>> {
  let line = |l: &str| {
    let mut part = l.split(' ');
    let (kind, tap, hex) = (
      part.next()?.parse().ok()?,
      part.next()?.parse().ok()?,
      part.next()?,
    );
    let key = (0..hex.len())
      .step_by(2)
      .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
      .collect::<Option<Vec<u8>>>()?;

    Some(Pin {
      thing: Thing { kind, key },
      tap,
    })
  };

  std::str::from_utf8(bytes).ok()?.lines().map(line).collect()
}

pub fn tap_name(tap: u8) -> &'static str {
  TAPS.iter().find(|t| t.1 == tap).map_or("unknown", |t| t.0)
}

pub fn show(bytes: &[u8]) -> String {
  match unpack(bytes) {
    Some(p) if p.is_empty() => "none".into(),
    Some(p) => p
      .iter()
      .map(|p| format!("{} ({})", p.thing.show(), tap_name(p.tap)))
      .collect::<Vec<_>>()
      .join(", "),
    None => "damaged".into(),
  }
}

fn uuid() -> Result<String> {
  let mut b = [0u8; 16];
  SystemRandom::new()
    .fill(&mut b)
    .map_err(|_| anyhow!("no random numbers from the system"))?;
  (b[6], b[8]) = (b[6] & 15 | 64, b[8] & 63 | 128);
  let h = daap::hex(&b).to_uppercase();

  Ok(format!(
    "{}-{}-{}-{}-{}",
    &h[..8],
    &h[8..12],
    &h[12..16],
    &h[16..20],
    &h[20..]
  ))
}

/// One request each: `(command, thing, tap or end)`.
type Step = (&'static str, Thing, u8);

/// What turns one list of pins into another.
fn steps(from: &[Pin], to: &[Pin]) -> Vec<Step> {
  let mut out = Vec::new();
  let mut is: Vec<Pin> = from.to_vec();
  is.retain(|p| {
    let stays = to.iter().any(|t| t.thing == p.thing);
    if !stays {
      out.push(("ajnd", p.thing.clone(), 0));
    }

    stays
  });

  for t in to {
    match is.iter_mut().find(|p| p.thing == t.thing) {
      None => {
        out.push(("ajna", t.thing.clone(), t.tap));
        is.push(t.clone());
      }
      Some(p) if p.tap != t.tap => {
        out.push(("ajpn", t.thing.clone(), t.tap));
        p.tap = t.tap;
      }
      _ => {}
    }
  }

  if is != to {
    // One to the front, or else keep the longest start that is in order, and all others go to the end.
    if is.iter().filter(|p| **p != to[0]).eq(&to[1..]) {
      out.push(("ajnm", to[0].thing.clone(), 1));
    } else {
      let place = |p: &Pin| is.iter().position(|x| x == p);
      let at = (1..to.len())
        .find(|i| place(&to[*i]) < place(&to[i - 1]))
        .unwrap_or(to.len());
      out.extend(to[at..].iter().map(|p| ("ajnm", p.thing.clone(), 2)));
    }
  }

  out
}

fn encode(step: &Step, revision: u32, time: u32) -> Result<Vec<u8>> {
  let (command, thing, n) = step;
  let place = || Ok::<_, anyhow::Error>(tlv("ajlp", uuid()?.as_bytes()));

  let fields = match *command {
    "ajna" => [place()?, u32_("ajtp", u32::from(*n))].concat(),
    "ajnm" => [place()?, u32_("ajpt", u32::from(*n))].concat(),
    "ajpn" => u32_("ajtp", u32::from(*n)),
    _ => vec![],
  };

  Ok(body::any_edit(
    revision,
    time,
    command,
    thing.kind,
    &thing.id(),
    &fields,
  ))
}

fn love_name(v: &[u8]) -> &'static str {
  match v.last() {
    Some(2) => "loved",
    Some(3) => "disliked",
    _ => "neither",
  }
}

/// 0 and 1 both mean neither.
fn same_love(a: &[u8], b: &[u8]) -> bool {
  love_name(a) == love_name(b)
}

/// A change of love or pins, worked out and not sent.
pub struct Plan {
  pub entry: Entry,
  work: Work,
}

enum Work {
  Love(Thing),
  Pins { old: Vec<Pin>, want: Vec<Pin> },
}

/// Send a plan as a run of its own. `items` is the library as it is.
pub async fn apply(cli: &StoreClient, history: &Path, items: &[Node], plan: Plan) -> Result<()> {
  match plan.work {
    Work::Love(thing) => send_love(cli, history, items, &thing, plan.entry).await,
    Work::Pins { old, want } => send_pins(cli, history, items, &old, &want, plan.entry).await,
  }
}

/// The love of one thing, unless it is so already.
fn love_plan(thing: Thing, entry: Entry) -> Option<Plan> {
  let change = &entry.changes[0];
  let same = same_love(&change.old, change.new.as_deref().unwrap_or_default());

  (!same).then_some(Plan {
    entry,
    work: Work::Love(thing),
  })
}

/// Another list of pins, unless it is the same one.
fn pins_plan(old: Vec<Pin>, want: Vec<Pin>, mut entry: Entry) -> Option<Plan> {
  if steps(&old, &want).is_empty() {
    return None;
  }

  entry.changes = vec![Change {
    code: PINS.into(),
    old: pack(&old),
    new: Some(pack(&want)),
    after: None,
  }];

  Some(Plan {
    entry,
    work: Work::Pins { old, want },
  })
}

/// Send the love of one thing, and read it back.
async fn send_love(
  cli: &StoreClient,
  history: &Path,
  items: &[Node],
  thing: &Thing,
  e: Entry,
) -> Result<()> {
  let change = &e.changes[0];
  let new = change.new.clone().unwrap_or_default();

  log::info!(
    "{} {:?}: {} -> {}",
    kind_name(thing.kind),
    e.title,
    love_name(&change.old),
    love_name(&new)
  );

  let mut run = Run::begin(history, cli, items).await?;
  let revision = cli.current_revision(0).await?;
  let at = run.plan(e, revision)?;
  let time = now()?;
  let fields = [tlv("aels", &new), u32_("aelr", time)].concat();

  if let Err(e) = cli
    .send_edit(&body::any_edit(
      revision,
      time,
      "mlcl",
      thing.kind,
      &thing.id(),
      &fields,
    ))
    .await
  {
    run.finish(at, "failed, may or may not have been applied")?;
    return Err(e);
  }

  let mut seen = Vec::new();

  for attempt in 0..3 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let nodes = listing(cli, thing.kind).await?;
    seen = thing
      .row(&nodes)
      .map(|r| own(r, "aels"))
      .unwrap_or_default();

    if same_love(&seen, &new) {
      run.entries[at].changes[0].after = Some(seen);
      run.finish(at, "confirmed")?;
      return Ok(());
    }
  }

  run.finish(at, &format!("sent, but it is {}", love_name(&seen)))?;
  bail!(fault!(
    Unverified,
    "the server said yes, but it is {}, not {}",
    love_name(&seen),
    love_name(&new)
  ))
}

/// Turn the pins into `want`, one request at a time, and read them back.
async fn send_pins(
  cli: &StoreClient,
  history: &Path,
  items: &[Node],
  old: &[Pin],
  want: &[Pin],
  e: Entry,
) -> Result<()> {
  let todo = steps(old, want);
  log::info!("pins: {} -> {}", show(&pack(old)), show(&pack(want)));

  let mut run = Run::begin(history, cli, items).await?;
  let mut revision = cli.current_revision(0).await?;
  ensure!(
    pins(cli).await?.0 == old,
    fault!(
      Changed,
      "the pins were changed elsewhere meanwhile; nothing was sent. Run it again"
    )
  );

  let at = run.plan(e, revision)?;

  for step in &todo {
    let time = now()?;
    match cli.send_edit(&encode(step, revision, time)?).await {
      Ok(reply) => revision = daap::find_u32(&reply, "musr").unwrap_or(revision),
      Err(e) => {
        run.finish(
          at,
          "failed, may or may not have been applied; a forced undo puts the old pins back",
        )?;
        return Err(e);
      }
    }
  }

  let mut seen = Vec::new();

  for attempt in 0..3 {
    if attempt > 0 {
      tokio::time::sleep(Duration::from_secs(2)).await;
    }

    seen = pins(cli).await?.0;

    if seen == want {
      break;
    }
  }

  run.entries[at].changes[0].after = Some(pack(&seen));

  if seen != want {
    run.finish(at, "sent, but the pins are not as they should be")?;
    bail!(fault!(
      Unverified,
      "the pins are {}, not {}",
      show(&pack(&seen)),
      show(&pack(want))
    ));
  }

  run.finish(at, "confirmed")?;

  Ok(())
}

/// Work out what loving, disliking or neither would change; None if it is so already. Read-only.
pub async fn plan_love(
  cli: &StoreClient,
  items: &[Node],
  item: Item,
  love: Love,
) -> Result<Option<Plan>> {
  let t = find(cli, item, items).await?;
  let changes = love_changes(&t.thing, own(&t.row, "aels"), vec![love.code()]);
  let entry = Entry::new(
    &format!("{LOVE} {}", kind_name(t.thing.kind)),
    t.id,
    &t.name,
    changes,
  );

  Ok(love_plan(t.thing, entry))
}

/// The pins as they would be after `action` on `thing`. `name` is what it is called.
fn arrange(
  old: &[Pin],
  most: usize,
  thing: &Thing,
  name: &str,
  action: PinAction,
) -> Result<Vec<Pin>> {
  let mut want = old.to_vec();

  match (action, old.iter().position(|p| p.thing == *thing)) {
    (PinAction::Pin(tap), Some(at)) => want[at].tap = tap.map_or(want[at].tap, Tap::code),
    (PinAction::Pin(tap), None) => {
      ensure!(
        old.len() < most,
        fault!(
          Invalid,
          "there are {most} pins already, which is as many as Apple allows; unpin one first"
        )
      );
      want.push(Pin {
        thing: thing.clone(),
        tap: tap.unwrap_or(Tap::Open).code(),
      });
    }
    (_, None) => bail!(fault!(Invalid, "{name:?} is not pinned")),
    (PinAction::Unpin, Some(at)) => drop(want.remove(at)),
    (PinAction::First, Some(at)) => want[..=at].rotate_right(1),
    (PinAction::Last, Some(at)) => want[at..].rotate_left(1),
  }

  Ok(want)
}

/// Work out what pinning, unpinning or moving a pin would change; None if nothing. Read-only.
pub async fn plan_pin(
  cli: &StoreClient,
  items: &[Node],
  item: Item,
  action: PinAction,
) -> Result<Option<Plan>> {
  let t = find(cli, item, items).await?;
  let (old, most) = pins(cli).await?;
  let want = arrange(&old, most, &t.thing, &t.name, action)?;
  let entry = Entry::new(&format!("pins: {}", action.name()), t.id, &t.name, vec![]);

  Ok(pins_plan(old, want, entry))
}

/// The love, and the server's id of the thing, which stays as it is.
fn love_changes(thing: &Thing, old: Vec<u8>, new: Vec<u8>) -> Vec<Change> {
  let id = Change {
    code: key_code(thing.kind).into(),
    old: thing.key.clone(),
    new: None,
    after: None,
  };

  vec![
    Change {
      code: "aels".into(),
      old,
      new: Some(new),
      after: None,
    },
    id,
  ]
}

pub fn wrote(entries: &[Entry]) -> bool {
  entries
    .iter()
    .any(|e| e.what.starts_with(LOVE) || e.what.starts_with(PINS))
}

/// Work out how to take back a run of this module; each has one write. None if it is taken back
/// already. Read-only.
pub async fn undo(
  cli: &StoreClient,
  id: &str,
  entries: &[Entry],
  force: bool,
) -> Result<Option<Plan>> {
  ensure!(
    wrote(entries),
    fault!(Invalid, "run {id} changed no love or pins")
  );
  let damaged = || fault!(Storage, "run {id} is damaged");
  let e = entries.first().ok_or_else(damaged)?;
  let mut undone = Entry::new(&e.what, e.song, &e.title, vec![]);

  undone.undoes = Some(format!("{id}:{}", e.n));

  let change = e.changes.first().ok_or_else(damaged)?;
  let new = change.new.as_deref().unwrap_or_default();

  if e.what.starts_with(PINS) {
    let (was, meant) = (
      unpack(&change.old).ok_or_else(damaged)?,
      unpack(new).ok_or_else(damaged)?,
    );
    let (is, _) = pins(cli).await?;
    ensure!(
      is == meant || is == was || force,
      fault!(
        Invalid,
        "the pins were changed after this write: they are {}. Force it to put the old ones back anyway",
        show(&pack(&is))
      )
    );
    return Ok(pins_plan(is, was, undone));
  }

  let kind = [1, 2, 6, 7]
    .into_iter()
    .find(|k| e.what.ends_with(kind_name(*k)))
    .ok_or_else(damaged)?;
  let thing = Thing {
    kind,
    key: e.changes.get(1).ok_or_else(damaged)?.old.clone(),
  };

  let nodes = listing(cli, kind).await?;
  let row = thing
    .row(&nodes)
    .ok_or_else(|| fault!(NotFound, "{:?} is no longer in the library", e.title))?;
  let is = own(row, "aels");

  ensure!(
    same_love(&is, new) || same_love(&is, &change.old) || force,
    fault!(
      Invalid,
      "{:?} is now {}, changed after this write; forcing puts the old value back anyway",
      e.title,
      love_name(&is)
    )
  );

  let old = if same(&change.old, &[]) {
    vec![0]
  } else {
    change.old.clone()
  };

  undone.changes = love_changes(&thing, is, old);
  Ok(love_plan(thing, undone))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn list(s: &str) -> Vec<Pin> {
    s.chars()
      .map(|c| Pin {
        thing: Thing {
          kind: 7,
          key: vec![c.to_ascii_lowercase() as u8],
        },
        tap: if c.is_uppercase() { 1 } else { 3 },
      })
      .collect()
  }

  /// Play the steps the way the server was seen doing it.
  fn play(from: &str, to: &str) -> usize {
    let mut l = list(from);
    let todo = steps(&l, &list(to));

    for (command, thing, n) in &todo {
      let at = l.iter().position(|p| p.thing == *thing);
      match (*command, at) {
        ("ajna", None) => l.push(Pin {
          thing: thing.clone(),
          tap: *n,
        }),
        ("ajnd", Some(at)) => drop(l.remove(at)),
        ("ajpn", Some(at)) => l[at].tap = *n,
        ("ajnm", Some(at)) => {
          let p = l.remove(at);
          l.insert(if *n == 1 { 0 } else { l.len() }, p);
        }
        other => panic!("{other:?}"),
      }
    }

    assert_eq!(l, list(to), "{from} -> {to}");
    todo.len()
  }

  #[test]
  fn any_list_becomes_any_other() {
    for (from, to, n) in [
      ("", "a", 1),
      ("a", "", 1),
      ("abc", "cab", 1),
      ("abc", "bca", 1),
      ("abc", "aBc", 1),
      ("abc", "abc", 0),
      ("ab", "abc", 1),
      ("ac", "abc", 2),
      ("abcdef", "fedcba", 5),
      ("acdb", "abcd", 2),
      ("ab", "ba", 1),
      ("abc", "xAz", 6),
    ] {
      assert_eq!(play(from, to), n, "{from} -> {to}");
    }

    assert_eq!(unpack(&pack(&list("aBc"))), Some(list("aBc")));
    assert_eq!(
      (show(b""), show(b"x"), show(&pack(&list("A")))),
      ("none".into(), "damaged".into(), "album a (play)".into())
    );
  }

  #[test]
  fn a_pin_request() {
    let b = encode(
      &(
        "ajpn",
        Thing {
          kind: 2,
          key: vec![0, 0, 0, 9],
        },
        2,
      ),
      5,
      7,
    )
    .unwrap();
    let want =
            b"ajne\0\0\0\x55mstc\0\0\0\x04\0\0\0\x07mlid\0\0\0\x04\0\0\0\0musr\0\0\0\x04\0\0\0\x05mbcl\0\0\0\x29ajpn\0\0\0\x21miid\0\0\0\x04\0\0\0\x09mikd\0\0\0\x01\x02ajtp\0\0\0\x04\0\0\0\x02";
    assert_eq!(b, want);
    assert_eq!(uuid().unwrap().len(), 36);
  }
}
