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
use crate::net::client::{List, StoreClient, is_video, no_video};
use crate::ops::edits::Left;
use crate::ops::history::{Change, Entry, Run, same};
use crate::ops::playlists::now;
use crate::ops::sync::{entries, own};
use crate::plan::Stage;
use crate::wire::body;
use crate::wire::daap::{self, Node, tlv, u32_};
use anyhow::{Context, Result, anyhow, bail, ensure};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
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

/// Playlist, song, artist and album, as `mikd`.
const PLAYLIST: u8 = 1;
const SONG: u8 = 2;
const ARTIST: u8 = 6;
const ALBUM: u8 = 7;

fn key_code(kind: u8) -> &'static str {
  match kind {
    ARTIST => "arid",
    ALBUM => "ajAi",
    _ => "miid",
  }
}

fn kind_name(kind: u8) -> &'static str {
  match kind {
    PLAYLIST => "playlist",
    SONG => "song",
    ARTIST => "artist",
    ALBUM => "album",
    _ => "thing",
  }
}

fn list_of(kind: u8) -> &'static List {
  match kind {
    PLAYLIST => &List::PLAYLISTS_WHOLE,
    SONG => &List::SONGS,
    ARTIST => &List::ARTISTS,
    _ => &List::ALBUMS,
  }
}

/// What a thing is called, from its entry.
fn title(row: &[Node], kind: u8) -> String {
  let code = match kind {
    ARTIST => "asar",
    ALBUM => "asal",
    _ => "minm",
  };

  String::from_utf8_lossy(own(row, code)).into_owned()
}

fn is_folder(row: &[Node], kind: u8) -> bool {
  kind == PLAYLIST && own(row, "aePK") == [4]
}

/// The lists that know of love and pins, besides the songs.
#[derive(Clone)]
pub struct Marks {
  /// With every field.
  pub playlists: Arc<Vec<Node>>,
  pub albums: Arc<Vec<Node>>,
  pub artists: Arc<Vec<Node>>,
  pub pins: Arc<Vec<Node>>,
}

impl Marks {
  /// The pins in their order; None if one is listed in a way that is not known here.
  pub fn pinned(&self) -> Option<Vec<Pin>> {
    read_pins(&self.pins)
  }
}

/// A library, as far as love and pins go.
#[derive(Clone, Copy)]
pub struct Shelf<'a> {
  pub songs: &'a [Node],
  pub marks: &'a Marks,
}

impl<'a> Shelf<'a> {
  fn list(self, kind: u8) -> &'a [Node] {
    match kind {
      PLAYLIST => &self.marks.playlists,
      SONG => self.songs,
      ARTIST => &self.marks.artists,
      _ => &self.marks.albums,
    }
  }

  /// The entries of a kind by their ids.
  fn rows(self, kind: u8) -> HashMap<&'a [u8], &'a [Node]> {
    entries(self.list(kind))
      .into_iter()
      .map(|r| (own(r, key_code(kind)), r))
      .collect()
  }

  /// The pins as they are, and how many there can be.
  fn pins(self) -> Result<(Vec<Pin>, usize)> {
    let pins = &self.marks.pins;

    Ok((
      self.marks.pinned().context(UNKNOWN_PIN)?,
      daap::find_u64(pins, "mmtc") as usize,
    ))
  }
}

const UNKNOWN_PIN: &str =
  "a pin was listed in a way that is not known here, so the pins are left alone";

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
    entries(nodes)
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
struct Target<'a> {
  thing: Thing,
  id: u32,
  name: String,
  row: &'a [Node],
}

fn find(shelf: Shelf<'_>, item: Item) -> Result<Target<'_>> {
  let (kind, id) = match item {
    Item::Playlist(id) => (PLAYLIST, id.0),
    Item::Song(id) => (SONG, id.0),
    Item::Artist(song) => (ARTIST, song.0),
    Item::Album(song) => (ALBUM, song.0),
  };
  let word = kind_name(kind);
  let mut thing = Thing {
    kind,
    key: id.to_be_bytes().into(),
  };

  if kind > SONG {
    let song = entries(shelf.songs)
      .into_iter()
      .find(|r| own(r, "miid") == thing.key)
      .ok_or_else(|| fault!(NotFound, "song {id} is not in this library"))?;
    thing.key = own(song, key_code(kind)).to_vec();
    ensure!(
      !thing.key.is_empty(),
      fault!(Invalid, "song {id} is on no {word}")
    );
  }

  let row = thing
    .row(shelf.list(kind))
    .ok_or_else(|| fault!(NotFound, "there is no {word} {id} in this library"))?;
  ensure!(
    !is_folder(row, kind),
    fault!(Invalid, "{id} is a folder, which cannot be loved or pinned")
  );

  Ok(Target {
    thing,
    id,
    name: title(row, kind),
    row,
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

  let song = entries(items)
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

fn read_pins(nodes: &[Node]) -> Option<Vec<Pin>> {
  let read = |r: &[Node]| {
    let kind = *own(r, "mikd").first()?;
    let key = own(r, key_code(kind)).to_vec();

    (!key.is_empty()).then(|| Pin {
      thing: Thing { kind, key },
      tap: own(r, "ajtp").last().copied().unwrap_or(0),
    })
  };
  let rows = entries(nodes);

  if (rows.len() as u64) < daap::find_u64(nodes, "mtco") {
    return None;
  }

  rows.into_iter().map(read).collect()
}

async fn pins(cli: &StoreClient) -> Result<Vec<Pin>> {
  read_pins(&cli.pins().await?).context(UNKNOWN_PIN)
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

/// Changes of love and pins, worked out and not sent.
#[derive(Default)]
pub struct Plan {
  loves: Vec<(Thing, Entry)>,
  pins: Option<Pins>,
  /// What stays as it is, and why.
  pub left: Vec<Left>,
}

/// One list of pins that becomes another.
struct Pins {
  old: Vec<Pin>,
  want: Vec<Pin>,
  entry: Entry,
}

impl Plan {
  /// Every write, in the order they are sent.
  pub fn entries(&self) -> impl Iterator<Item = &Entry> {
    let loves = self.loves.iter().map(|(_, e)| e);
    loves.chain(self.pins.as_ref().map(|p| &p.entry))
  }

  /// The love of one thing, unless it is so already.
  fn love(&mut self, thing: Thing, entry: Entry) {
    let change = &entry.changes[0];
    let new = change.new.as_deref().unwrap_or_default();

    if !same("aels", &change.old, new) {
      self.loves.push((thing, entry));
    }
  }

  /// Another list of pins, unless it is the same one.
  fn arrange(&mut self, old: Vec<Pin>, want: Vec<Pin>, mut entry: Entry) {
    if steps(&old, &want).is_empty() {
      return;
    }

    entry.changes = vec![Change {
      code: PINS.into(),
      old: pack(&old),
      new: Some(pack(&want)),
      after: None,
    }];
    self.pins = Some(Pins { old, want, entry });
  }

  fn leave(&mut self, entry: Entry, why: impl Into<String>) {
    self.left.push(Left {
      entry,
      why: why.into(),
    });
  }
}

/// Send a plan as one run. `shelf` is the library as it is, which can be newer than what the plan was
/// made from: a love that someone else has changed since stays. Changed pins stop everything, as
/// they are one list. Returns what was left alone.
pub async fn apply(
  cli: &StoreClient,
  history: &Path,
  shelf: Shelf<'_>,
  mut plan: Plan,
) -> Result<Vec<Left>> {
  let mut left = Vec::new();

  for (thing, entry) in std::mem::take(&mut plan.loves) {
    let why = match thing.row(shelf.list(thing.kind)) {
      Some(row) if same("aels", own(row, "aels"), &entry.changes[0].old) => {
        plan.loves.push((thing, entry));
        continue;
      }
      Some(row) => format!(
        "someone else has just changed it to {}",
        love_name(own(row, "aels"))
      ),
      None => "it is no longer in the library".into(),
    };
    left.push(Left { entry, why });
  }

  let total = plan.entries().count();

  if total == 0 {
    return Ok(left);
  }

  let mut run = Run::begin(history, cli, shelf.songs).await?;

  if let Some(p) = &plan.pins {
    ensure!(
      pins(cli).await? == p.old,
      fault!(
        Changed,
        "the pins were changed elsewhere meanwhile; nothing was sent. Run it again"
      )
    );
  }

  let (mut sent, mut done) = (Vec::new(), Ok(()));

  for (thing, entry) in plan.loves {
    cli.progress(Stage::Marks, sent.len(), total);

    match send_love(cli, &mut run, &thing, entry).await {
      Ok(at) => sent.push((thing, at)),
      Err(e) => {
        done = Err(e);
        break;
      }
    }
  }

  // Look at what went out even if the next one failed.
  let shown = confirm(cli, &mut run, &sent).await;
  done.and(shown)?;

  if let Some(p) = plan.pins {
    cli.progress(Stage::Marks, sent.len(), total);
    send_pins(cli, &mut run, p).await?;
  }

  cli.progress(Stage::Marks, total, total);

  Ok(left)
}

/// Send the love of one thing. Returns its place in the run.
async fn send_love(cli: &StoreClient, run: &mut Run, thing: &Thing, e: Entry) -> Result<usize> {
  let new = e.changes[0].new.clone().unwrap_or_default();

  log::info!(
    "{} {:?}: {} -> {}",
    kind_name(thing.kind),
    e.title,
    love_name(&e.changes[0].old),
    love_name(&new)
  );

  // Not counted on from the last one: loving something can count as several changes.
  let revision = cli.current_revision().await?;
  let at = run.plan(e, revision)?;
  let time = now()?;
  let fields = [tlv("aels", &new), u32_("aelr", time)].concat();
  let body = body::any_edit(revision, time, "mlcl", thing.kind, &thing.id(), &fields);

  if let Err(e) = cli.send_edit(&body).await {
    run.finish(at, "failed, may or may not have been applied")?;
    return Err(e);
  }

  run.finish(at, "sent")?;

  Ok(at)
}

/// Read back the loves that were sent, each list once for all of its things.
async fn confirm(cli: &StoreClient, run: &mut Run, sent: &[(Thing, usize)]) -> Result<()> {
  let mut wrong = Vec::new();

  for kind in [ALBUM, ARTIST, PLAYLIST, SONG] {
    let mut open: Vec<_> = sent.iter().filter(|(t, _)| t.kind == kind).collect();
    let mut seen = HashMap::new();

    for attempt in 0..3 {
      if open.is_empty() {
        break;
      }

      if attempt > 0 {
        tokio::time::sleep(Duration::from_secs(2)).await;
      }

      let nodes = cli.list(list_of(kind), None).await?;
      seen = entries(&nodes)
        .into_iter()
        .map(|r| (own(r, key_code(kind)).to_vec(), own(r, "aels").to_vec()))
        .collect::<HashMap<_, _>>();
      let mut missing = Vec::new();

      for one in open {
        let (thing, at) = one;
        let is = seen.get(&thing.key).cloned().unwrap_or_default();
        let change = &mut run.entries[*at].changes[0];

        if same("aels", &is, change.new.as_deref().unwrap_or_default()) {
          change.after = Some(is);
          run.finish(*at, "confirmed")?;
        } else {
          missing.push(one);
        }
      }

      open = missing;
    }

    for (thing, at) in open {
      let is = love_name(seen.get(&thing.key).map_or(&[], Vec::as_slice));
      let e = &run.entries[*at];
      let want = love_name(e.changes[0].new.as_deref().unwrap_or_default());
      wrong.push(format!(
        "{} {:?} is {is}, not {want}",
        kind_name(kind),
        e.title
      ));
      run.finish(*at, &format!("sent, but it is {is}"))?;
    }
  }

  ensure!(
    wrong.is_empty(),
    fault!(
      Unverified,
      "the server said yes, but {}",
      wrong.join(", and ")
    )
  );

  Ok(())
}

/// Turn one list of pins into the other, one request at a time, and read them back.
async fn send_pins(cli: &StoreClient, run: &mut Run, change: Pins) -> Result<()> {
  let Pins { old, want, entry } = change;
  log::info!("pins: {} -> {}", show(&pack(&old)), show(&pack(&want)));

  let mut revision = cli.current_revision().await?;
  let at = run.plan(entry, revision)?;

  for step in &steps(&old, &want) {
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

    seen = pins(cli).await?;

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
      show(&pack(&want))
    ));
  }

  run.finish(at, "confirmed")
}

/// Work out what loving, disliking or neither would change.
pub fn plan_love(shelf: Shelf<'_>, item: Item, love: Love) -> Result<Plan> {
  let t = find(shelf, item)?;
  ensure!(!is_video(t.row), no_video(&t.name));

  let mut plan = Plan::default();
  plan.love(
    t.thing.clone(),
    love_entry(&t.thing, t.id, &t.name, own(t.row, "aels"), &[love.code()]),
  );

  Ok(plan)
}

fn love_entry(thing: &Thing, id: u32, name: &str, old: &[u8], new: &[u8]) -> Entry {
  Entry::new(
    &format!("{LOVE} {}", kind_name(thing.kind)),
    id,
    name,
    love_changes(thing, old.to_vec(), new.to_vec()),
  )
}

/// What the love of something is; None if it is not in the library.
pub fn love_of(shelf: Shelf<'_>, item: Item) -> Option<Love> {
  let row = find(shelf, item).ok()?.row;

  Some(Love::from_code(
    own(row, "aels").last().copied().unwrap_or(0).into(),
  ))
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

/// The pins as others may see them. One that cannot be read is among them, without its item.
pub fn shown(shelf: Shelf<'_>) -> Vec<crate::Pin> {
  entries(&shelf.marks.pins)
    .into_iter()
    .map(|r| {
      let kind = own(r, "mikd").first().copied().unwrap_or(0);
      let thing = Thing {
        kind,
        key: own(r, key_code(kind)).to_vec(),
      };

      crate::Pin {
        item: item(&thing, shelf.songs),
        tap: own(r, "ajtp").last().and_then(|t| Tap::from_code(*t)),
      }
    })
    .collect()
}

/// Work out what pinning, unpinning or moving a pin would change.
pub fn plan_pin(shelf: Shelf<'_>, item: Item, action: PinAction) -> Result<Plan> {
  let t = find(shelf, item)?;
  ensure!(!is_video(t.row), no_video(&t.name));

  let (old, most) = shelf.pins()?;
  let want = arrange(&old, most, &t.thing, &t.name, action)?;
  let entry = Entry::new(&format!("{PINS}: {}", action.name()), t.id, &t.name, vec![]);

  let mut plan = Plan::default();
  plan.arrange(old, want, entry);

  Ok(plan)
}

/// Work out how to give everything the love, and the library the pins, that it had in `then`. What
/// is no longer in the library is left out, and what is new since is left alone.
pub fn restore(shelf: Shelf<'_>, then: Shelf<'_>) -> Result<Plan> {
  let mut plan = Plan::default();
  let was = then.pins()?.0;
  let (is, _) = shelf.pins()?;
  let rows = [ALBUM, ARTIST, PLAYLIST, SONG].map(|kind| (kind, shelf.rows(kind)));

  for (kind, now) in &rows {
    let kind = *kind;
    // Albums and artists are known by one of their songs.
    let songs: HashMap<&[u8], &[u8]> = match kind {
      ALBUM | ARTIST => entries(shelf.songs)
        .into_iter()
        .map(|r| (own(r, key_code(kind)), own(r, "miid")))
        .collect(),
      _ => HashMap::new(),
    };

    for row in entries(then.list(kind)) {
      let key = own(row, key_code(kind));
      let thing = Thing {
        kind,
        key: key.to_vec(),
      };
      let id = match kind {
        ALBUM | ARTIST => songs.get(key).copied().unwrap_or_default(),
        _ => key,
      };
      let id = id.try_into().map_or(0, u32::from_be_bytes);
      let was = Love::from_code(own(row, "aels").last().copied().unwrap_or(0).into());
      let entry = |is: &[u8]| love_entry(&thing, id, &title(row, kind), is, &[was.code()]);

      match now.get(key) {
        Some(is) if is_video(is) => {}
        Some(is) if !is_folder(is, kind) => plan.love(thing.clone(), entry(own(is, "aels"))),
        None if was != Love::Neither => {
          plan.leave(entry(&[]), "it is no longer in the library");
        }
        _ => {}
      }
    }
  }

  let there = |p: &Pin| {
    let rows = rows.iter().find(|(kind, _)| *kind == p.thing.kind);
    match rows {
      Some((_, rows)) => rows.contains_key(&p.thing.key[..]),
      // Of a kind that cannot be looked up: it stays if it is there.
      None => is.iter().any(|x| x.thing == p.thing),
    }
  };
  let (want, lost): (Vec<Pin>, Vec<Pin>) = was.into_iter().partition(there);

  for pin in lost {
    let name = pin
      .thing
      .row(then.list(pin.thing.kind))
      .map(|r| title(r, pin.thing.kind))
      .unwrap_or_else(|| pin.thing.show());
    let what = format!("{PINS}: {}", kind_name(pin.thing.kind));
    plan.leave(
      Entry::new(&what, 0, &name, vec![]),
      "it is no longer in the library",
    );
  }

  plan.arrange(
    is,
    want,
    Entry::new(&format!("{PINS}: restore"), 0, "Pins", vec![]),
  );

  Ok(plan)
}

/// Where the loves of albums, artists and playlists, and the pins, differ. Those of songs are among
/// their fields.
pub fn compare(old: &Marks, new: &Marks) -> Vec<String> {
  let mut out = Vec::new();

  for (kind, a, b) in [
    (ALBUM, &old.albums, &new.albums),
    (ARTIST, &old.artists, &new.artists),
    (PLAYLIST, &old.playlists, &new.playlists),
  ] {
    let now: HashMap<&[u8], &[Node]> = entries(b)
      .into_iter()
      .map(|r| (own(r, key_code(kind)), r))
      .collect();

    for row in entries(a) {
      let Some(then) = now.get(own(row, key_code(kind))) else {
        continue;
      };
      let (x, y) = (own(row, "aels"), own(then, "aels"));

      if !same("aels", x, y) {
        out.push(format!(
          "{} {:?}: {} -> {}",
          kind_name(kind),
          title(row, kind),
          love_name(x),
          love_name(y)
        ));
      }
    }
  }

  let (a, b) = (old.pinned(), new.pinned());

  if a != b {
    let words = |pins: Option<Vec<Pin>>| pins.map_or("unknown".into(), |p| show(&pack(&p)));
    out.push(format!("pins: {} -> {}", words(a), words(b)));
  }

  out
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

/// Work out how to take back writes of run `id`. What was changed since is left alone, unless
/// forced.
pub fn undo(shelf: Shelf<'_>, id: &str, entries: &[Entry], force: bool) -> Result<Plan> {
  let damaged = || fault!(Storage, "run {id} is damaged");
  let mut plan = Plan::default();

  for e in entries.iter().rev() {
    let mut undone = Entry::new(&e.what, e.song, &e.title, vec![]);
    undone.undoes = Some(format!("{id}:{}", e.n));

    let change = e.changes.first().ok_or_else(damaged)?;
    let new = change.new.as_deref().unwrap_or_default();

    if e.what.starts_with(PINS) {
      let was = unpack(&change.old).ok_or_else(damaged)?;
      let meant = unpack(new).ok_or_else(damaged)?;
      let (is, _) = shelf.pins()?;

      if is == meant || is == was || force {
        plan.arrange(is, was, undone);
      } else {
        undone.changes = vec![change.clone()];
        let is = show(&pack(&is));
        plan.leave(
          undone,
          format!("the pins were changed after this write: they are {is}"),
        );
      }

      continue;
    }

    let kind = [PLAYLIST, SONG, ARTIST, ALBUM]
      .into_iter()
      .find(|k| e.what.ends_with(kind_name(*k)))
      .ok_or_else(damaged)?;
    let thing = Thing {
      kind,
      key: e.changes.get(1).ok_or_else(damaged)?.old.clone(),
    };
    let old = if same("aels", &change.old, &[]) {
      vec![0]
    } else {
      change.old.clone()
    };

    let Some(row) = thing.row(shelf.list(kind)) else {
      undone.changes = love_changes(&thing, new.to_vec(), old);
      plan.leave(undone, "it is no longer in the library");
      continue;
    };

    let is = own(row, "aels").to_vec();
    let ours = same("aels", &is, new) || same("aels", &is, &change.old);
    let word = love_name(&is);
    undone.changes = love_changes(&thing, is, old);

    if ours || force {
      plan.love(thing, undone);
    } else {
      plan.leave(
        undone,
        format!("it is now {word}, changed after this write"),
      );
    }
  }

  Ok(plan)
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
