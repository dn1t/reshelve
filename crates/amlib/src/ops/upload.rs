//! Upload the user's own music files to their iCloud Music Library, the way Music.app
//! does it for manually added tracks:
//!   1. GET  account bag              where UCGovernor lives for this account
//!   2. POST cloud-library-update-request   announce an update of this library
//!   3. POST <url from 2>             describe every track, the new ones included (no audio yet)
//!   4. POST cloud-library-update-check     poll until the matching session opens
//!   5. POST downloadRequests / uploadResponses   do the work the server asks for: hashes,
//!      fingerprint, then PUTs of the audio, until all-work-completed

use crate::error::{ErrorKind, Fault, fault};
use crate::media::audio::{Converter, Song, Tags, decode};
use crate::media::shazam;
use crate::net::client::{StoreClient, listed};
use crate::net::courier::{Action, Courier, Identity, delay_ms, op_headers};
use crate::plan::Stage;
use crate::signer::blocking;
use crate::wire::codec;
use crate::wire::daap::{Node, find_bytes, find_str, find_u64};
use crate::wire::plist::{Value, dict, s};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

/// The account bag, at the URL the Windows client uses.
pub const DEFAULT_BAG: &str = "https://init.itunes.apple.com/bag.xml?ix=6&os=windows";
/// What each step is signed as, whatever address the server gives for it.
const REQUEST: Action = ("UCGovernor", "requestCloudLibraryUpdate");
const DESCRIBE: Action = ("UCChannel", "updateLibrary");
const CHECK: Action = ("UCGovernor", "checkCloudUpdateStatus");
const POLL: Action = ("SGCourier", "downloadRequests");
const RESPOND: Action = ("SGCourier", "uploadResponses");
/// `match-state` as the Windows client reports it: before the first ticket, while the server
/// identifies the song, and from the moment it asks for the file itself.
const WAITING: i64 = 12;
const MATCHING: i64 = 13;
const UPLOADING: i64 = 5;
/// A longer wait than this in the update request means "not now".
const GIVE_UP_MS: u64 = 30_000;
const POLL_MS: u64 = 5000;
const DEFAULT_KBPS: u32 = 256;

const FILE_PROBLEM: i64 = 100;
const ASSET_MISSING: i64 = 101;
const UPLOAD_FAILED: i64 = 104;
const NO_FINGERPRINT: i64 = 105;

fn b64(b: &[u8]) -> String {
  base64::engine::general_purpose::STANDARD.encode(b)
}

/// A stable 64-bit id derived from `parts`, so that re-running an upload names the same track.
fn stable_id(parts: &[&str]) -> u64 {
  let h = codec::sha256(parts.join("\0").as_bytes());
  u64::from_be_bytes(h[..8].try_into().unwrap()) | 1
}

fn int(v: &Value, key: &str) -> Option<i64> {
  v.get(key).and_then(Value::as_int)
}

fn is_true(v: &Value, key: &str) -> bool {
  v.get(key) == Some(&Value::Bool(true)) || int(v, key).is_some_and(|n| n != 0)
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
  v.get(key).and_then(Value::as_str).filter(|t| !t.is_empty())
}

/// UCGovernor's two addresses for this account.
pub struct Endpoints {
  pub request: String,
  pub check: String,
  /// Asked first: does the server want hashes along with the track description?
  pub hashes_first: Option<String>,
}

impl Endpoints {
  pub async fn from_bag(courier: &Courier, bag_url: &str) -> Result<Self> {
    let bag = courier
      .get(bag_url)
      .await
      .context("reading the account bag")?;
    // Some bag formats nest the real dictionary one level down.
    let find = |k: &str| text(&bag, k).or_else(|| bag.at(&["bag", k]).and_then(Value::as_str));
    let missing = |k: &str| {
      let keys: Vec<&str> = match bag.get("bag").unwrap_or(&bag) {
        Value::Dict(d) => d.keys().map(String::as_str).collect(),
        _ => vec![],
      };

      let near: Vec<&str> = keys
        .iter()
        .copied()
        .filter(|n| n.contains("cloud") || n.contains("library"))
        .collect();
      fault!(
        Rejected,
        "the account bag ({} keys) has no {k}. Either the bag came back signed out, \
                 or this account is not offered music upload.\nrelated keys it does have: {}",
        keys.len(),
        near.join(", ")
      )
    };

    let request = find("cloud-library-update-request")
      .ok_or_else(|| missing("cloud-library-update-request"))?;
    let check = find("cloud-library-update-check")
      .or_else(|| find("library-update-check"))
      .ok_or_else(|| missing("cloud-library-update-check"))?;
    let hashes_first = find("pre-fingerprinting-check-url").map(String::from);

    Ok(Self {
      request: request.into(),
      check: check.into(),
      hashes_first,
    })
  }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
  Waiting,
  Complete,
  /// The server turned this song down.
  Refused(Refusal),
}

/// Why the server turned a song down, or ended the session.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
  pub kind: ErrorKind,
  pub why: String,
}

impl Refusal {
  /// Apple's numbers for it. `most` is how many uploaded songs the library can hold, if the server
  /// said so. The limits are from Music's code [no server has sent one here].
  fn read(error: i64, most: Option<i64>) -> Self {
    let (kind, why) = match error {
      4011 => (
        ErrorKind::LimitReached,
        match most {
          Some(n) => {
            format!("the library is full: Apple allows {n} uploaded songs in it (4011)")
          }
          None => {
            "the library is full: it has as many uploaded songs as Apple allows (4011)".into()
          }
        },
      ),
      4018 | 4019 => (
        ErrorKind::LimitReached,
        format!(
          "the library has as many playlists, or one of them as many songs, as Apple allows ({error})"
        ),
      ),
      4020 => (
        ErrorKind::Rejected,
        "server could not match or accept this track (4020)".into(),
      ),
      4021 => (
        ErrorKind::Rejected,
        "server says this track is not eligible (4021)".into(),
      ),
      _ => (
        ErrorKind::Rejected,
        format!("server closed the track with error {error}"),
      ),
    };

    Self { kind, why }
  }
}

/// One file to upload, the id it is announced under, and how far it has come.
pub struct Item {
  path: PathBuf,
  pub song: Song,
  pid: String,
  pub cloud_id: Option<i64>,
  /// An earlier run announced this song and broke off before its audio was there.
  pub resumed: bool,
  /// A lossless song that went up earlier in another version: left out of this run, because
  /// its audio differs and it would come out as a second copy.
  pub already: bool,
  pub progress: Progress,
  /// The file as the server last asked for it, when that is not the clean original.
  prepared: Option<Song>,
  signature: Option<Vec<u8>>,
}

impl Item {
  /// The local id follows from the audio, so re-running an upload names the same track.
  fn new((path, song): (PathBuf, Song), ids: &Identity) -> Self {
    let pid = stable_id(&[
      "track",
      &ids.cuid,
      song.made_from.as_ref().unwrap_or(&song.audio_sha256()),
    ]);
    Self {
      path,
      song,
      pid: format!("{pid:016X}"),
      cloud_id: None,
      resumed: false,
      already: false,
      progress: Progress::Waiting,
      prepared: None,
      signature: None,
    }
  }

  /// Whether a library entry is this song, announced by an earlier run and still without audio.
  /// Such an entry shows exactly what was announced.
  fn left_over(&self, it: &[Node]) -> bool {
    find_u64(it, "aeCM") == 0
            && self.looks_like(it)
            // Another converter, or an earlier run that announced the lossless file, gives another size.
            && (self.song.made_from.is_some() || find_u64(it, "assz") == self.song.original_size)
  }

  /// The file's sort names by field. The server takes some of them from the description; the rest follow as an edit [live 2026-12-25].
  pub fn sort_names(&self) -> impl Iterator<Item = (&'static str, &str)> {
    [
      ("sortArtist", "artist"),
      ("sortAlbum", "album"),
      ("sortAlbumArtist", "album-artist"),
      ("sortComposer", "composer"),
    ]
    .into_iter()
    .filter_map(|(field, key)| Some((field, self.song.tags.more.get(key)?.as_str())))
  }

  /// What the file says and the library's entry does not, as `name: file -> library`.
  pub fn lost(&self, it: &[Node]) -> Vec<String> {
    let t = &self.song.tags;
    let numbers = [
      ("rating", t.rating, "ascr"),
      ("year", t.year, "asyr"),
      ("track number", t.track.0, "astn"),
      ("track count", t.track.1, "astc"),
      ("disc number", t.disc.0, "asdn"),
      ("disc count", t.disc.1, "asdc"),
      ("compilation", t.compilation.into(), "asco"),
      ("bpm", t.bpm, "asbt"),
    ];
    let empty = String::new();
    let more = |key| t.more.get(key).unwrap_or(&empty);
    let texts = [
      ("album artist", &t.album_artist, "asaa"),
      ("genre", &t.genre, "asgn"),
      ("composer", &t.composer, "ascp"),
      ("comment", more("comment"), "ascm"),
      ("grouping", more("grouping"), "agrp"),
      ("copyright", more("copyright"), "aeCr"),
      ("sort title", more("sort-name"), "assn"),
    ];
    let day = |code| match find_u64(it, code) & 0xffff_ffff {
      0 => String::new(),
      t => codec::iso_date(SystemTime::UNIX_EPOCH + Duration::from_secs(t))[..10].to_string(),
    };

    let dates = [
      ("release date", t.released.clone(), day("asdr")),
      (
        "date added",
        t.added.chars().take(10).collect(),
        day("asda"),
      ),
    ]
    .into_iter()
    // Outside the library a song shows no date added; it gets it when it is put in.
    .filter(|x| !x.1.is_empty() && !(x.0 == "date added" && t.only_in_playlist));
    let numbers = numbers
      .into_iter()
      .filter(|x| x.1 > 0)
      .map(|(k, n, code)| (k, n.to_string(), find_u64(it, code).to_string()));
    let texts = texts
      .into_iter()
      .filter(|x| !x.1.is_empty())
      .map(|(k, v, code)| (k, v.clone(), find_str(it, code).unwrap_or_default()));

    numbers
      .chain(texts)
      .chain(dates)
      .filter(|(_, ours, theirs)| ours != theirs)
      .map(|(k, ours, theirs)| format!("{k}: {ours:?} -> {theirs:?}"))
      .collect()
  }

  /// Whether a library entry has this song's names and length, and is not from the store.
  fn looks_like(&self, it: &[Node]) -> bool {
    let same = |code: &str, ours: &str| find_str(it, code).unwrap_or_default() == ours;
    let t = &self.song.tags;

    let leeway = if self.song.made_from.is_some() {
      100
    } else {
      0
    };

    find_u64(it, "ajsa") == 0
      && find_u64(it, "miid") != 0
      && find_u64(it, "astm").abs_diff(self.song.duration_ms) <= leeway
      && same("minm", &t.title)
      && same("asar", &t.artist)
      && same("asal", &t.album)
  }

  fn upload_copy(&self) -> &Song {
    self.prepared.as_ref().unwrap_or(&self.song)
  }

  /// Make the version of the file the server wants, and describe it.
  fn prepare(&mut self, want: &Value) -> Result<Vec<(&'static str, Value)>> {
    let mut r = Vec::new();
    self.prepared = None;

    match text(want, "upload-type").unwrap_or("clean") {
      "clean" => r.push(("upload-type", s("clean"))),
      "transcode" => {
        let kbps = int(want, "bit-rate").and_then(|n| u32::try_from(n).ok());
        let kbps = kbps
          .filter(|n| (32..=320).contains(n))
          .unwrap_or(DEFAULT_KBPS);

        match Song::transcode(&self.path, kbps) {
          Ok(song) => self.prepared = Some(song),
          Err(e) => {
            log::info!("transcoding failed: {e:#}");
            return Ok(vec![("error", Value::Int(FILE_PROBLEM))]);
          }
        }

        r.extend([
          ("upload-type", s("transcode")),
          ("codec", s("aac")),
          ("bit-rate", Value::Int(kbps.into())),
        ]);
      }
      other => bail!("server asked for unknown upload type {other:?}"),
    }

    let song = self.upload_copy();
    let hash = |kind: &str| {
      Ok(s(match kind {
        "sha256" => song.audio_sha256(),
        "md5" => song.file_md5(),
        other => bail!("server asked for unknown file hash {other:?}"),
      }))
    };

    if let Some(Value::Array(kinds)) = want.get("hash-types") {
      let all: Vec<(&str, Value)> = kinds
        .iter()
        .filter_map(Value::as_str)
        .map(|k| Ok((k, hash(k)?)))
        .collect::<Result<_>>()?;
      r.push(("hash-values", map(all)));
    } else {
      let kind = text(want, "hash-type").unwrap_or("sha256");
      r.extend([("hash-value", hash(kind)?), ("hash-type", s(kind))]);
    }

    r.extend([
      ("file-size", Value::Int(song.clean.len() as i64)),
      ("status", Value::Int(0)),
    ]);

    Ok(r)
  }

  fn signature(&mut self) -> Result<Vec<u8>> {
    if self.signature.is_none() {
      let audio = decode(&self.path, shazam::RATE)?;
      self.signature = Some(shazam::signature(&audio, self.song.sample_rate));
    }

    Ok(self.signature.clone().unwrap_or_default())
  }
}

/// The library as it is now, plus the songs to add.
pub struct Plan {
  pub items: Vec<Item>,
  library: String,
  /// Descriptions of the tracks the cloud library already has.
  known: Vec<Value>,
  playlists: Vec<Value>,
  /// All entries in the library, described or not, plus the new songs; in a partial upload just those.
  total: i64,
  /// Tell the server of the new songs only, and nothing about the library or its playlists, as Apple's app does
  /// when it sends new songs by itself [capture genius.flows].
  partial: bool,
}

impl Plan {
  /// `listing` is the library as it is now.
  pub fn new(
    songs: Vec<(PathBuf, Song)>,
    ids: &Identity,
    listing: &[Node],
    playlists: &[Playlist],
    only_new: bool,
  ) -> Result<Self> {
    let mut items: Vec<Item> = songs.into_iter().map(|f| Item::new(f, ids)).collect();
    let mut others = listed(listing);
    let entries = others.len();

    for item in &mut items {
      let done = |it: &&&[Node]| find_u64(it, "aeCM") != 0 && item.looks_like(it);

      if let Some(it) = others
        .iter()
        .find(done)
        .filter(|_| item.song.made_from.is_some())
      {
        log::info!(
          "{} is already in the library at {} kbit/s; leaving it (to replace it, delete it there first)",
          item.song.tags.title,
          find_u64(it, "asbr")
        );
        (item.cloud_id, item.already) = (Some(find_u64(it, "miid") as i64), true);
        item.progress = Progress::Complete;
        continue;
      }

      // The Windows client describes such a song once, as its own file with a cloud-id.
      let Some(at) = others.iter().position(|it| item.left_over(it)) else {
        continue;
      };

      let id = find_u64(others.remove(at), "miid") as i64;
      item.cloud_id = Some(id);
      item.resumed = true;

      if playlists.iter().any(|p| p.songs.contains(&id)) {
        item.pid = format!("{:016X}", local_id("cloud", ids, id)); // what the playlist calls it
      }
    }

    let known: Vec<Value> = others
      .into_iter()
      .filter_map(|it| known_entry(it, ids))
      .collect();
    let resumed = items.iter().filter(|i| i.resumed);
    let described: Vec<i64> = known
      .iter()
      .filter_map(|t| int(t, "cloud-id"))
      .chain(resumed.clone().filter_map(|i| i.cloud_id))
      .collect();
    let resumed = resumed.count();
    let new = items.iter().filter(|i| !i.already).count();
    let all: Result<Vec<Value>> = playlists.iter().map(|p| p.entry(ids, &described)).collect();
    let partial = only_new || all.is_err();

    if partial {
      let why = all
        .as_ref()
        .err()
        .map_or("only new songs were asked for".into(), |e| format!("{e:#}"));
      ensure!(
        resumed == 0,
        fault!(
          Invalid,
          "a song is half uploaded, and finishing it needs a description of the whole library ({why}); nothing was sent. Delete that song first, then upload it again"
        )
      );
      log::info!("describing only the new songs to the server, not the library: {why}");
    }

    let total = if partial {
      new
    } else {
      entries + new - resumed
    } as i64;

    let (known, playlists) = if partial {
      (vec![], vec![])
    } else {
      (known, all?)
    };

    Ok(Self {
      partial,
      library: ids
        .library
        .clone()
        .unwrap_or_else(|| format!("{:016X}", stable_id(&["library", &ids.cuid]))),
      total,
      items,
      known,
      playlists,
    })
  }

  /// Do what can fail on this computer before the server hears about the songs: a song that is
  /// announced and then not delivered stays in the library without audio.
  pub fn prepare(&mut self) -> Result<()> {
    Converter::find()?;

    for i in self.items.iter_mut().filter(|i| !i.already) {
      i.signature()
        .with_context(|| format!("making the fingerprint of {}", i.path.display()))?;
    }

    Ok(())
  }

  /// The fields every UCGovernor/SGCourier upload request carries.
  fn envelope(&self, ids: &Identity) -> Value {
    dict([
      ("protocol-version", Value::Int(1)),
      ("min-compatible-version", Value::Int(1)),
      ("cuid", s(&ids.cuid)),
      ("troveid", s(&ids.troveid)),
      ("auto-update", Value::Bool(self.partial)),
      ("cloud-manual-update", Value::Bool(!self.partial)),
      ("incremental", Value::Bool(false)),
      // False: the body describes the whole library. The two above change with it: with true here alone
      // the server registered the song but never opened an upload session.
      ("cloud-incremental-update", Value::Bool(self.partial)),
      ("itunes-version", s(&ids.version)),
      ("itunes-platform", s(&ids.platform)),
      ("itunes-match-protocol-version", Value::Int(16)),
      ("min-itunes-match-compatible-version", Value::Int(4)),
      ("sims-are-optional", Value::Bool(true)),
      ("signature-generation-capable", Value::Bool(true)),
      // Music.app sends the computer's and the library's name. Generic ones do.
      ("machine-name", s("Music")),
      ("library-name", s("Library")),
    ])
  }

  fn with<const N: usize>(&self, ids: &Identity, more: [(&str, Value); N]) -> Value {
    let mut v = self.envelope(ids);
    if let Value::Dict(d) = &mut v {
      d.extend(more.into_iter().map(|(k, x)| (k.to_string(), x)));
    }

    v
  }

  pub fn request_body(&self, ids: &Identity, take_over: bool) -> Value {
    let mut v = self.with(ids, [("num-tracks", Value::Int(self.total))]);
    if let (true, Value::Dict(d)) = (take_over, &mut v) {
      d.insert("override-existing-session".into(), Value::Bool(true));
    }

    v
  }

  pub fn library_body(&self, ids: &Identity) -> Value {
    let mut v = self.with(
      ids,
      [
        ("persistent-library-id", s(&self.library)),
        ("itre", Value::Int(0)),
        (
          "tracks",
          Value::Array(
            self
              .known
              .iter()
              .cloned()
              .chain(self.items.iter().filter(|i| !i.already).map(Item::entry))
              .collect(),
          ),
        ),
      ],
    );
    if let (false, Value::Dict(d)) = (self.partial, &mut v) {
      d.insert("playlists".into(), Value::Array(self.playlists.clone()));
    }

    v
  }
}

/// The server keeps one sort name for all songs of an album artist: a new song's, or its lack of one, goes to all of them
/// [live 2026-12-25]. So a new song takes over what the library has. `ours` are the new songs with their real album artists,
/// `claimed` library entries that belong to them. With `spread` the file's sort name is sent as it is. Says what was left out.
pub fn settle_sort_names<'a>(
  ours: impl Iterator<Item = (&'a mut Tags, String)>,
  library: &[&[Node]],
  claimed: &[i64],
  spread: bool,
) -> Result<Vec<String>> {
  let mut said = Vec::new();

  for (t, name) in ours {
    let own = t.more.get(SORT_ALBUM_ARTIST).cloned().unwrap_or_default();
    if spread && !own.is_empty() {
      continue;
    }

    let group = library
      .iter()
      .filter(|it| !claimed.contains(&(find_u64(it, "miid") as i64)) && album_artist(it) == name);
    let have: std::collections::BTreeSet<String> = group
      .clone()
      .map(|it| find_str(it, "assl").unwrap_or_default())
      .collect();
    anyhow::ensure!(
      have.len() < 2,
      fault!(
        Invalid,
        "the songs by {name:?} in the library have different sort names for the album artist ({have:?}), and an upload would give all of them the same. \
            Set sortAlbumArtist first, or spread the file's sort name. Nothing was sent"
      )
    );

    let Some(has) = have.into_iter().next().filter(|has| *has != own) else {
      continue;
    };

    if !own.is_empty() {
      let line = format!(
        "left out: the file's sort name for the album artist {name:?}, {own:?}. It would change {} song(s) in the library, which have {has:?}; spread the sort name to send it",
        group.count()
      );
      if !said.contains(&line) {
        said.push(line);
      }
    }

    if has.is_empty() {
      t.more.remove(SORT_ALBUM_ARTIST)
    } else {
      t.more.insert(SORT_ALBUM_ARTIST, has)
    };
  }

  Ok(said)
}

/// What a song description calls the sort name of the album artist.
const SORT_ALBUM_ARTIST: &str = "album-artist";

/// Whom the library files a song under.
pub fn album_artist(it: &[Node]) -> String {
  find_str(it, "asaa")
    .filter(|a| !a.is_empty())
    .or_else(|| find_str(it, "asar"))
    .unwrap_or_default()
}

impl Item {
  fn entry(&self) -> Value {
    let (t, song) = (&self.song.tags, &self.song);

    let date = if t.added.is_empty() {
      codec::iso_date(SystemTime::now())
    } else if t.added.contains('T') {
      t.added.clone()
    } else {
      format!("{}T12:00:00Z", t.added)
    };

    let (codec, sub_type) = song.codec_ids();
    let mut v = dict([
      ("added-date", Value::Raw("date".into(), date)),
      ("persistent-id", s(&self.pid)),
      // No item-id, playlist-id or artist-id: those are iTunes Store ids. album-id is local.
      ("album-id", album_id(&t.artist, &t.album_artist, &t.album)),
      ("album-rating-status", Value::Int(32)),
      ("cddb-fingerprint-not-avail", Value::Bool(true)),
      ("item-name", s(&t.title)),
      ("item-checked", Value::Bool(true)),
      ("kind", s("song")),
      ("format", s(song.format())),
      ("duration", Value::Int(song.duration_ms as i64)),
      ("bit-rate", Value::Int(song.bit_rate.into())),
      ("size", Value::Int(song.original_size as i64)),
      ("audio-codec", Value::Int(codec)),
      ("audio-codec-sub-type", Value::Int(sub_type)),
      (
        "sample-rate",
        Value::Raw("real".into(), song.sample_rate.to_string()),
      ),
      // Covers go up separately.
      ("lacks-cover-art", Value::Bool(true)),
      ("valid-fields", Value::Int(255)),
    ]);
    let Value::Dict(d) = &mut v else {
      unreachable!()
    };

    d.extend(NOT_SET.iter().map(|k| (k.to_string(), Value::Bool(false))));
    d.insert("compilation".into(), Value::Bool(t.compilation));
    d.insert("is-playlist-only".into(), Value::Bool(t.only_in_playlist));
    d.extend(t.more.iter().map(|(k, x)| (k.to_string(), s(x))));

    if let (true, Some(id)) = (self.resumed, self.cloud_id) {
      d.insert("cloud-id".into(), Value::Int(id));
    }

    if let Ok(t) = self.path.metadata().and_then(|m| m.modified()) {
      d.insert(
        "modified-date".into(),
        Value::Raw("date".into(), codec::iso_date(t)),
      );
    }

    // Apple's app sent noon UTC of the day [capture].
    if !t.released.is_empty() {
      d.insert(
        "released-date".into(),
        Value::Raw("date".into(), format!("{}T12:00:00Z", t.released)),
      );
    }

    // This is what makes the server ask for the lyrics.
    if !t.lyrics.is_empty() {
      d.insert("has-lyrics".into(), Value::Bool(true));
    }

    if let Some(g) = song.gapless {
      // Zeros are left out, as both of Apple's clients do.
      for (k, n) in [("delay", g.delay), ("drain", g.drain)]
        .into_iter()
        .filter(|x| x.1 > 0)
      {
        d.insert(format!("gapless-encoding-{k}"), Value::Int(n.into()));
      }

      d.insert("gapless-duration".into(), Value::Int(g.samples as i64));
    }

    let filename = self
      .path
      .file_name()
      .map(|n| n.to_string_lossy().into_owned());

    for (k, x) in [
      ("filename", filename.as_deref().unwrap_or_default()),
      ("playlist-name", &t.album),
      ("playlist-artist-name", &t.album_artist),
      ("artist-name", &t.artist),
      ("composer-name", &t.composer),
      ("genre-name", &t.genre),
    ] {
      if !x.is_empty() {
        d.insert(k.into(), s(x));
      }
    }

    for (k, n) in [
      ("year", t.year),
      ("track-number", t.track.0),
      ("cddb-track-number", t.track.0),
      ("track-count", t.track.1),
      ("disc-number", t.disc.0),
      ("disc-count", t.disc.1),
      ("content-rating", t.rating),
      ("beats-per-minute", t.bpm),
    ] {
      if n > 0 {
        d.insert(k.into(), Value::Int(n.into()));
      }
    }

    v
  }
}

/// Flags the Windows client spells out as false on an ordinary song.
const NOT_SET: [&str; 7] = [
  "compilation",
  "bookmarkable",
  "is-ams-video",
  "is-playlist-only",
  "part-of-gapless-album",
  "show-composer-as-artist",
  "use-work-name-as-display-name",
];

/// The local id of an album: the same for all its tracks.
fn album_id(artist: &str, album_artist: &str, album: &str) -> Value {
  let artist = if album_artist.is_empty() {
    artist
  } else {
    album_artist
  };

  Value::Int((stable_id(&["album", artist, album]) >> 1) as i64)
}

/// The local id of something the cloud library has. 63 bits, because playlists name their songs
/// by it as a signed integer.
fn local_id(kind: &str, ids: &Identity, cloud_id: i64) -> i64 {
  (stable_id(&[kind, &ids.cuid, &cloud_id.to_string()]) >> 1) as i64
}

/// A playlist or playlist folder of the cloud library.
#[derive(PartialEq)]
pub struct Playlist {
  pub name: String,
  kind: i64,
  cloud_id: i64,
  /// Cloud id of the folder it is in; 0 at the top level.
  folder: i64,
  songs: Vec<i64>,
  /// The songs a Genius playlist was made from.
  seeds: Vec<i64>,
  /// A smart playlist's rules, passed on exactly as listed.
  rules: Vec<u8>,
  sort_order: i64,
  sort_reversed: bool,
  liked: i64,
  liked_date: i64,
  recipe: String,
  description: String,
  /// On the user's profile, and the id Apple gave it there, which stays when it is taken off again. An upload does not
  /// mention either: Apple's app describes a public playlist like any other [capture]. Kept to see that they stay.
  public: (bool, String),
  /// Why this tool cannot describe it. Then an upload names the new songs only.
  unknown: Option<String>,
}

#[derive(PartialEq)]
pub enum Change {
  None,
  /// An added playlist that its owner changed meanwhile.
  Owner,
  Hurt,
}

/// `kind` of a playlist. The others (subscribed, shared, …) are described with more than this
/// tool knows.
const ORDINARY: i64 = 1;
const SMART: i64 = 2;
const FOLDER: i64 = 4;
/// "Favorite Songs", which the server makes itself. Music.app describes it like a smart playlist
/// but for its kind (`sub_1003C0864`, and `sub_1017248B4` picks it for uploads).
const FAVORITES: i64 = 10;
/// Added from Apple Music. The library holds only a link: a catalog id, but no name and no songs [live 2026-12-25].
const ADDED: i64 = 7;
/// Made from a seed song. No recording shows Apple's app describing one (it left all playlists out), so uploads next to
/// one are partial.
const GENIUS: i64 = 3;

/// Every field such playlists had in the captures.
const PLAYLIST_FIELDS: [&str; 30] = [
  // Only once a playlist has been public: its id there, its address, a status.
  "ajPG", "ajSU",
  "ajPC", // The date of a love, and the mark of an editing session, which Apple's app does not describe [binary].
  "aelr", "ajES", "aePD", "mpco", "aepd", "minm", "ajCe", "aeTd", "ajLU", "aePs", "aePr", "ajPO",
  "ulid", "aeCT", "mikd", "aePK", "ajAl", "miid", "mper", "aepc", "meia", "aels", "asip", "ajAR",
  "ajiv", "ajSH", "ajPE",
];

impl Playlist {
  /// Read a playlist listing, and note what this tool could not describe faithfully:
  /// telling the server something untrue about a playlist might change it.
  pub fn list(nodes: &[Node]) -> Result<Vec<Playlist>> {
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

    if (rows.len() as u64) < find_u64(nodes, "mtco") {
      bail!("the server did not list all playlists; not uploading");
    }

    let all = rows
      .into_iter()
      .map(Self::read)
      .collect::<Result<Vec<_>>>()?;
    // Folders before what they hold, as the Windows client lists them.
    let (mut rest, mut sorted) = (all, Vec::<Playlist>::new());

    while !rest.is_empty() {
      let (ready, wait): (Vec<_>, Vec<_>) = rest.into_iter().partition(|p| {
        p.folder == 0
          || sorted
            .iter()
            .any(|f| f.kind == FOLDER && f.cloud_id == p.folder)
      });

      if ready.is_empty() {
        sorted.extend(wait.into_iter().map(|mut p| {
          p.unknown.get_or_insert(format!(
            "playlist {:?} is in a folder that was not listed",
            p.name
          ));
          p
        }));
        break;
      }

      sorted.extend(ready);
      rest = wait;
    }

    Ok(sorted)
  }

  fn read(row: &[Node]) -> Result<Playlist> {
    let own: Vec<Node> = row
      .iter()
      .filter(|n| matches!(n, Node::Leaf { .. }))
      .cloned()
      .collect();
    let n = |code: &str| find_u64(&own, code) as i64;
    let t = |code: &str| find_str(&own, code).unwrap_or_default();
    let name = t("minm");
    let odd: Vec<&str> = own
      .iter()
      .filter_map(|x| match x {
        Node::Leaf { code, bytes } if bytes.iter().any(|b| *b != 0) => Some(code.as_str()),
        _ => None,
      })
      .filter(|c| !PLAYLIST_FIELDS.contains(c))
      .collect();
    let kind = n("aePK");
    let mut unknown: Vec<String> = Vec::new();

    if kind == ADDED {
      unknown.push("a playlist added from Apple Music is in the library".into());
    } else if ![ORDINARY, SMART, FOLDER, FAVORITES, GENIUS].contains(&kind) || !odd.is_empty() {
      unknown.push(format!(
        "playlist {name:?} is of an unsupported sort (kind {kind}, extra fields: {})",
        odd.join(" ")
      ));
    }

    let public = (n("ajiv") != 0, t("ajPG"));

    if (public.0 || !public.1.is_empty()) && (kind != ORDINARY || n("ajPE") == 0) {
      unknown.push(format!(
        "playlist {name:?} is public, but not an ordinary one of the user's own (kind {kind})"
      ));
    }

    let (mut songs, mut seeds, mut count) = (Vec::new(), Vec::new(), 0);

    for list in row {
      if let Node::Container { code, children } = list {
        if PLAYLIST_FIELDS.contains(&code.as_str()) {
          continue; // e.g. aeTd: opaque data that happens to parse as fields
        }

        if code == "aeGS" && kind == GENIUS {
          seeds.extend(
            children
              .iter()
              .map(|c| find_u64(std::slice::from_ref(c), "miid") as i64),
          );
          continue;
        }

        if code != "apso" {
          unknown.push(format!("playlist {name:?} has an unknown part {code:?}"));
          continue;
        }

        count = find_u64(children, "mtco");
        songs.extend(listed(children).iter().map(|s| find_u64(s, "miid") as i64));
      }
    }

    let rules = find_bytes(&own, "aePD").unwrap_or_default().to_vec();

    if [SMART, FAVORITES, GENIUS].contains(&kind) == rules.is_empty() {
      unknown.push(format!(
        "playlist {name:?}: smart rules missing or unexpected"
      ));
    }

    if n("miid") == 0 || unknown.is_empty() && count != songs.len() as u64 {
      bail!("playlist {name:?} was listed incompletely; nothing was sent");
    }

    Ok(Playlist {
      name,
      kind,
      cloud_id: n("miid"),
      folder: n("mpco"),
      // What a smart playlist holds right now is not part of its description.
      songs: if [SMART, FAVORITES].contains(&kind) {
        vec![]
      } else {
        songs
      },
      seeds,
      rules,
      sort_order: n("aePs"),
      sort_reversed: n("aePr") != 0,
      liked: n("aels"),
      liked_date: Some(n("aelr")).filter(|d| *d > 0).unwrap_or(n("ajLU")),
      recipe: t("ajAR"),
      description: t("aepd"),
      public,
      unknown: unknown.into_iter().next(),
    })
  }

  /// How this playlist changed between two listings: not at all, only in what its owner decides, or in more.
  pub fn compared(&self, after: &[Playlist]) -> Change {
    let Some(now) = after.iter().find(|p| p.cloud_id == self.cloud_id) else {
      return Change::Hurt;
    };

    // Name, songs, cover and texts of an added playlist follow its owner, and no upload of ours can set them.
    let link = |p: &Playlist| {
      (
        p.kind,
        p.folder,
        p.liked,
        p.sort_order,
        p.sort_reversed,
        p.public.1.clone(),
      )
    };

    match self == now {
      true => Change::None,
      false if self.kind == ADDED && link(self) == link(now) => Change::Owner,
      false => Change::Hurt,
    }
  }

  /// `described` holds the cloud ids of the tracks in the same request.
  fn entry(&self, ids: &Identity, described: &[i64]) -> Result<Value> {
    if self.kind == GENIUS {
      bail!("playlist {:?} is a Genius playlist", self.name);
    }

    if let Some(why) = &self.unknown {
      bail!("{why}");
    }

    if self.songs.iter().any(|id| !described.contains(id)) {
      bail!(
        "playlist {:?} has a song this tool cannot describe",
        self.name
      );
    }

    let songs = self
      .songs
      .iter()
      .map(|id| dict([("persistent-id", Value::Int(local_id("cloud", ids, *id)))]));
    let mut v = dict([
      (
        "persistent-id",
        Value::Int(local_id("playlist", ids, self.cloud_id)),
      ),
      ("cloud-id", Value::Int(self.cloud_id)),
      ("item-name", s(&self.name)),
      ("kind", Value::Int(self.kind)),
      ("playlist-sort-order", Value::Int(self.sort_order)),
      ("playlist-sort-reversed", Value::Bool(self.sort_reversed)),
    ]);
    let Value::Dict(d) = &mut v else {
      unreachable!()
    };

    match self.kind {
      ORDINARY => drop(d.insert("items".into(), Value::Array(songs.collect()))),
      SMART | FAVORITES => {
        drop(d.insert("data".into(), Value::Raw("data".into(), b64(&self.rules))))
      }
      _ => {}
    }

    if self.folder != 0 {
      d.insert(
        "parent-id".into(),
        Value::Int(local_id("playlist", ids, self.folder)),
      );
    }

    if self.liked != 0 {
      d.insert("liked-status".into(), Value::Int(self.liked));
    }

    if self.liked_date > 0 {
      let when = SystemTime::UNIX_EPOCH + Duration::from_secs(self.liked_date as u64);
      d.insert(
        "liked-status-last-updated-date".into(),
        Value::Raw("date".into(), codec::iso_date(when)),
      );
    }

    if !self.description.is_empty() {
      d.insert("description".into(), s(&self.description));
    }

    if !self.recipe.is_empty() {
      d.insert("cover-art-recipe".into(), s(&self.recipe));
    }

    Ok(v)
  }
}

/// How the Windows client describes a track the cloud library already has, from its listing.
/// `None` for what that client leaves out too: videos, and entries without a known codec.
fn known_entry(it: &[Node], ids: &Identity) -> Option<Value> {
  let n = |code: &str| find_u64(it, code) as i64;
  let t = |code: &str| find_str(it, code).unwrap_or_default();
  let cloud_id = n("miid");

  if cloud_id == 0 || n("ascd") == 0 || n("aeMk") > 1 {
    return None;
  }

  let pid = local_id("cloud", ids, cloud_id);
  let mut v = dict([
    ("persistent-id", s(format!("{pid:016X}"))),
    ("album-id", album_id(&t("asar"), &t("asaa"), &t("asal"))),
    ("album-rating-status", Value::Int(32)),
    ("cloud-only", Value::Bool(true)),
    ("item-checked", Value::Bool(n("asdb") == 0)),
    ("kind", s("song")),
    (
      "sample-rate",
      Value::Raw("real".into(), n("assr").to_string()),
    ),
    ("valid-fields", Value::Int(255)),
  ]);
  let Value::Dict(d) = &mut v else {
    unreachable!()
  };

  d.extend(NOT_SET.iter().map(|k| (k.to_string(), Value::Bool(false))));

  for (key, code) in [
    ("compilation", "asco"),
    ("part-of-gapless-album", "asgp"),
    ("bookmarkable", "asbk"),
    ("show-composer-as-artist", "ajcA"),
    ("use-work-name-as-display-name", "ajuw"),
  ] {
    d.insert(key.into(), Value::Bool(n(code) != 0));
  }

  if t("aeCT").is_empty() {
    d.insert("lacks-cover-art".into(), Value::Bool(true));
  }

  // Not on matched songs, which have a catalog id too: Apple's app does not mark those.
  if n("ajsa") != 0 && n("aeCM") as u64 == crate::net::client::SUBSCRIPTION {
    d.insert("has-subscription-drm".into(), Value::Bool(true));
  }

  for (key, code) in [
    ("cloud-id", "miid"),
    ("item-id", "ajsa"),
    ("playlist-id", "aePI"),
    ("artist-id", "aeAI"),
    ("composer-id", "aeCI"),
    ("genre-id", "aeGI"),
    ("audio-codec", "ascd"),
    ("audio-codec-sub-type", "ascs"),
    ("bit-rate", "asbr"),
    ("duration", "astm"),
    ("size", "assz"),
    ("year", "asyr"),
    ("track-number", "astn"),
    ("cddb-track-number", "astn"),
    ("track-count", "astc"),
    ("disc-number", "asdn"),
    ("disc-count", "asdc"),
    ("content-rating", "ascr"),
    ("liked-status", "aels"),
    ("album-liked-status", "ajal"),
    ("skip-count", "askp"),
  ] {
    if n(code) != 0 {
      d.insert(key.into(), Value::Int(n(code)));
    }
  }

  for (key, code) in [
    ("added-date", "asda"),
    ("modified-date", "asdm"),
    ("released-date", "asdr"),
    ("liked-status-last-updated-date", "aelr"),
    ("album-liked-status-last-updated-date", "aelr"),
    ("last-skipped-date", "askd"),
  ] {
    if n(code) != 0 {
      let when = SystemTime::UNIX_EPOCH + Duration::from_secs(find_u64(it, code) & 0xffff_ffff);
      d.insert(key.into(), Value::Raw("date".into(), codec::iso_date(when)));
    }
  }

  for (key, code) in [
    ("item-name", "minm"),
    ("artist-name", "asar"),
    ("playlist-name", "asal"),
    ("playlist-artist-name", "asaa"),
    ("genre-name", "asgn"),
    ("composer-name", "ascp"),
    ("copyright", "aeCr"),
    ("format", "asfm"),
    ("sort-name", "assn"),
    ("album", "assu"),
    ("artist", "assa"),
  ] {
    if !t(code).is_empty() {
      d.insert(key.into(), s(t(code)));
    }
  }

  Some(v)
}

/// The matching session UCGovernor handed out.
struct Session {
  poll_url: String,
  respond_url: String,
  /// `session-id` and `match-session`, echoed back exactly as received.
  echo: Vec<(&'static str, Value)>,
  /// How many songs one message of ours may have answers about.
  batch: usize,
}

/// What Apple's code takes for `batch` when the server does not say.
const BATCH: usize = 100;

pub struct Uploader<'a> {
  /// Hears how far it has come.
  cli: &'a StoreClient,
  pub courier: &'a Courier,
  pub plan: Plan,
  match_state: i64,
  /// How many uploaded songs the library can hold, once the server has said so.
  most: Option<i64>,
  started: Instant,
  /// Tell the server that no fingerprint could be made, so that it cannot match by sound.
  pub no_match: bool,
}

impl<'a> Uploader<'a> {
  pub fn new(cli: &'a StoreClient, courier: &'a Courier, plan: Plan) -> Self {
    Self {
      cli,
      courier,
      plan,
      match_state: WAITING,
      most: None,
      started: Instant::now(),
      no_match: false,
    }
  }

  fn report(&self) {
    let items = &self.plan.items;
    let done = items.iter().filter(|i| i.progress != Progress::Waiting);
    self
      .cli
      .progress(Stage::Uploading, done.count(), items.len());
  }

  /// Which song a line of output is about, when there are several.
  fn label(&self, i: usize) -> String {
    match self.plan.items.len() {
      1 => String::new(),
      n => format!("[{}/{n}] {}: ", i + 1, self.plan.items[i].song.tags.title),
    }
  }

  async fn pause(&self, ms: u64, what: &str) -> Result<()> {
    self
      .courier
      .pause(ms, self.started)
      .await
      .with_context(|| what.to_string())
  }

  /// Run the whole upload; `plan.items` then says what became of each song.
  pub async fn run(&mut self, at: &Endpoints, take_over: bool) -> Result<()> {
    if self.plan.items.iter().all(|i| i.already) {
      return Ok(());
    }

    if let Some(url) = &at.hashes_first {
      let url = format!("{url}?dsid={}", self.courier.ids.dsid());
      let r = self
        .courier
        .post_unsigned("shouldPreFingerprint", &url, &dict([]))
        .await?;

      if is_true(&r, "should-pre-fingerprint") {
        bail!("server wants hashes in the track description, which this tool does not send yet");
      }
    }

    let (update, url) = self.announce(at, take_over).await?;
    log::info!("update session opened");

    let body = self.plan.library_body(&self.courier.ids);
    // Sent once. A `retry-in-ms` in the reply is how long to wait before the first check.
    let r = self.courier.post_as(DESCRIBE, &url, &body).await?;
    log::info!(
      "{} described; waiting for the matching session",
      count(self.plan.items.iter().filter(|i| !i.already).count())
    );

    if let Some(ms) = delay_ms(&r) {
      self.pause(ms, "waiting for the matching session").await?;
    }

    let session = self.session(at, update).await?;
    log::info!("matching session opened");
    self.report();
    self.work(&session).await
  }

  async fn announce(&self, at: &Endpoints, take_over: bool) -> Result<(Value, String)> {
    let body = self.plan.request_body(&self.courier.ids, take_over);

    loop {
      let r = self.courier.post_as(REQUEST, &at.request, &body).await?;
      if is_true(&r, "session-in-progress") {
        bail!(fault!(
          Rejected,
          "another client of this library is in the middle of an update. Wait for it, \
                     or take over to replace that session (an earlier run that broke off also counts)"
        ));
      }

      if let (Some(id), Some(url)) = (r.get("update-id"), text(&r, "url")) {
        return Ok((id.clone(), url.to_string()));
      }

      match delay_ms(&r) {
        Some(ms) if ms <= GIVE_UP_MS => self.pause(ms, "opening an update session").await?,
        Some(ms) => bail!(fault!(
          Rejected,
          "server is busy: it says to come back in {} s",
          ms / 1000
        )),
        None => bail!("server gave neither an update session nor a time to retry"),
      }
    }
  }

  /// Check until the server is ready to match, then fetch the additional fields, which is
  /// the order Music.app goes in before its first downloadRequests.
  async fn session(&mut self, at: &Endpoints, mut update: Value) -> Result<Session> {
    let (mut poll_url, mut respond_url, mut batch) = (None, None, BATCH);

    let (ready, fields_url) = loop {
      let body = self
        .plan
        .with(&self.courier.ids, [("update-id", update.clone())]);
      let r = self.courier.post_as(CHECK, &at.check, &body).await?;

      if is_true(&r, "opt-in-done") {
        bail!(fault!(
          Rejected,
          "server closed the update without asking for the file"
        ));
      }

      if let Some(id) = r.get("update-id") {
        update = id.clone();
      }

      // These can come early, while the server still says to check again.
      poll_url = text(&r, "download-requests-url")
        .map(String::from)
        .or(poll_url);
      respond_url = text(&r, "upload-responses-url")
        .map(String::from)
        .or(respond_url);

      let limit = |key| int(&r, key).filter(|n| *n > 0);

      if let Some(n) = limit("upload-responses-limit") {
        log::info!("the server takes answers about {n} songs at a time");
        batch = n as usize;
      }

      if let Some(n) = limit("max-non-purchases-limit-for-match") {
        log::info!("this library can hold {n} uploaded songs");
        self.most = Some(n);
      }

      if r.get("need-fingerprints-url").is_some() {
        bail!("server wants Genius fingerprints before matching, which this tool cannot make");
      }

      // `sim-url` is Genius data for the local library; it is optional and not needed here.
      let delay = int(&r, "retrieve-sim-delay-in-ms").is_some_and(|n| n != 0);

      if r.get("sim-url").is_some() || delay {
        let url =
          text(&r, "additional-fields-url").context("server sent no additional-fields-url")?;
        let url = url.to_string();
        break (r, url);
      }

      let ms =
        delay_ms(&r).context("server gave neither a matching session nor a time to retry")?;
      self.pause(ms, "waiting for the matching session").await?;
    };

    let envelope = self.plan.with(&self.courier.ids, []);
    let r = self
      .courier
      .post_unsigned("additionalFields", &fields_url, &envelope)
      .await?;

    for t in r.get("tracks").map(Value::items).unwrap_or(&[]) {
      if let (Some(i), Some(id)) = (self.owner(t), int(t, "cloud-id")) {
        self.plan.items[i].cloud_id = Some(id);
        log::info!("{}Apple's id for this song: {id}", self.label(i));
      }
    }

    let (Some(poll_url), Some(respond_url)) = (poll_url, respond_url) else {
      bail!(fault!(
        Rejected,
        "server registered the song but opened no upload session, so no audio was sent"
      ));
    };

    Ok(Session {
      poll_url,
      respond_url,
      echo: ["session-id", "match-session"]
        .into_iter()
        .filter_map(|k| Some((k, ready.get(k)?.clone())))
        .collect(),
      batch,
    })
  }

  fn courier_body(
    &self,
    session: &Session,
    sequence: Option<i64>,
    payload: Option<Value>,
  ) -> Value {
    let mut v = self.plan.with(
      &self.courier.ids,
      [
        ("match-state", Value::Int(self.match_state)),
        ("work-in-progress", Value::Bool(false)),
      ],
    );
    let Value::Dict(d) = &mut v else {
      unreachable!()
    };

    d.extend(session.echo.iter().map(|(k, x)| (k.to_string(), x.clone())));

    // Left out while it is still zero, as Music.app does.
    if let Some(n) = sequence.filter(|n| *n != 0) {
      d.insert("sequence-id".into(), Value::Int(n));
    }

    if let Some(p) = payload {
      d.insert("payload".into(), p);
    }

    v
  }

  /// Poll for tickets and answer them until the server says everything is done. One reply can
  /// hold tickets for several songs, and one message of ours the answers to several tickets.
  async fn work(&mut self, session: &Session) -> Result<()> {
    let mut sequence = 0;

    loop {
      let (mut answered, mut finished) = (false, false);
      let (mut todo, mut results) = (VecDeque::new(), Vec::new());
      let body = self.courier_body(session, Some(sequence), None);
      let mut reply = self.courier.post_as(POLL, &session.poll_url, &body).await?;

      sequence = int(&reply, "sequence-id").unwrap_or(sequence);

      // A reply to uploadResponses can carry the next tickets directly.
      loop {
        if int(&reply, "request-reset").is_some_and(|n| n != 0) {
          bail!(fault!(
            Rejected,
            "server reset the session; run the upload again"
          ));
        }

        if let Some(e) = int(&reply, "error").filter(|e| *e != 0 && *e != 200)
          && is_true(&reply, "all-work-completed")
        {
          let Refusal { kind, why } = Refusal::read(e, self.most);
          bail!(Fault {
            kind,
            message: format!("the server ended the session: {why}"),
          });
        }

        finished |= is_true(&reply, "all-work-completed");
        todo.extend(
          reply
            .get("payload")
            .map(Value::items)
            .unwrap_or(&[])
            .iter()
            .cloned(),
        );

        while let Some(ticket) = todo.pop_front() {
          let id = int(&ticket, "cloud-id");

          let Some(i) = self.owner(&ticket) else {
            log::info!("ignoring work for another track ({})", id.unwrap_or(0));
            continue;
          };

          let item = &mut self.plan.items[i];

          item.cloud_id = id.or(item.cloud_id);

          let answers = self.answer(i, &ticket).await?;

          if answers.is_empty() {
            continue;
          }

          // A PUT takes a while, so report it before starting on the next song.
          let report = answers
            .iter()
            .any(|a| text(a, "action") == Some("upload-track"));
          let id = ticket
            .get("cloud-id")
            .cloned()
            .context("ticket has no cloud-id")?;
          results.push(dict([("cloud-id", id), ("actions", Value::Array(answers))]));

          if report || results.len() >= session.batch {
            break;
          }
        }

        if finished && todo.is_empty() {
          return Ok(());
        }

        if results.is_empty() {
          break;
        }

        answered = true;

        let payload = Value::Array(std::mem::take(&mut results));
        let body = self.courier_body(session, None, Some(payload));
        reply = self
          .courier
          .post_as(RESPOND, &session.respond_url, &body)
          .await?;

        // `retry-in-ms` here means "send the same responses again".
        // Such a reply can still carry tickets, so keep them.
        while let Some(ms) = int(&reply, "retry-in-ms").filter(|n| *n > 0) {
          todo.extend(
            reply
              .get("payload")
              .map(Value::items)
              .unwrap_or(&[])
              .iter()
              .cloned(),
          );
          self.pause(ms as u64, "reporting results").await?;
          reply = self
            .courier
            .post_as(RESPOND, &session.respond_url, &body)
            .await?;
        }
      }

      // Like Music.app, ask again right away after handing in results.
      let ms = delay_ms(&reply).unwrap_or(if answered { 0 } else { POLL_MS });

      if let Err(e) = self
        .pause(ms, "waiting for the server's next request")
        .await
      {
        if self
          .plan
          .items
          .iter()
          .all(|i| i.progress != Progress::Waiting)
        {
          log::info!("every song is dealt with; not waiting for the session to close");
          return Ok(());
        }

        return Err(e);
      }
    }
  }

  /// Which of our songs a ticket is about.
  fn owner(&self, ticket: &Value) -> Option<usize> {
    let id = int(ticket, "cloud-id");
    let pid = match ticket.get("persistent-id") {
      Some(Value::Str(p)) => Some(p.trim_start_matches("0x").to_uppercase()),
      Some(Value::Int(p)) => Some(format!("{:016X}", *p as u64)),
      _ => None,
    };

    self.plan.items.iter().position(|i| match &pid {
      Some(p) => *p == i.pid,
      None => id.is_some() && id == i.cloud_id,
    })
  }

  /// Do what one ticket asks of song `i`, and return the results to report.
  async fn answer(&mut self, i: usize, ticket: &Value) -> Result<Vec<Value>> {
    let mut out = Vec::new();

    for action in ticket.get("actions").map(Value::items).unwrap_or(&[]) {
      let name = text(action, "action").unwrap_or("?").to_string();
      log::info!("{}server asks: {name}", self.label(i));
      // Catalog ids Apple has in mind for this song, before it asks for the audio. When they are final is not known.
      let ids = [
        "matchAdamId",
        "subscriptionMatchAdamId",
        "subscriptionAudioMatchAdamId",
      ];
      let hint = ids
        .iter()
        .filter_map(|k| Some(format!("{k}={}", int(action.get("response-data")?, k)?)));
      let hint = hint.collect::<Vec<_>>().join(" ");

      if !hint.is_empty() {
        log::info!("{}{hint}", self.label(i));
      }

      if name == "complete" {
        let refused = int(action, "error")
          .filter(|e| *e != 0 && *e != 200)
          .map(|e| Refusal::read(e, self.most));

        let item = &mut self.plan.items[i];
        item.prepared = None;
        item.progress = refused.map_or(Progress::Complete, Progress::Refused);
        self.report();
        continue;
      }

      self.match_state = match name.as_str() {
        "prepare-track" | "upload-track" => UPLOADING,
        _ if self.match_state == UPLOADING => UPLOADING,
        _ => MATCHING,
      };

      let mut result = vec![("action", s(&name))];
      // Anything the server attaches for itself goes back unchanged.
      result.extend(
        action
          .get("response-data")
          .map(|d| ("response-data", d.clone())),
      );

      match name.as_str() {
        "hash-track" | "prepare-track" | "upload-track" => {
          let mut assets = Vec::new();

          for kind in ["audio", "artwork", "lyrics"] {
            let Some(want) = action.at(&["assets", kind]) else {
              continue;
            };

            let mut r = match (kind, name.as_str()) {
              ("audio", "hash-track") => hash(&self.plan.items[i].song, want)?,
              ("audio", "prepare-track") => blocking(|| self.plan.items[i].prepare(want))?,
              ("audio", _) => self.send(i, want).await?,
              ("lyrics", step) if !self.plan.items[i].song.tags.lyrics.is_empty() => {
                self.lyrics(i, step, want).await?
              }
              // The track was announced without a cover, or has no lyrics.
              _ => vec![("error", Value::Int(ASSET_MISSING))],
            };

            r.extend(
              want
                .get("response-data")
                .map(|d| ("response-data", d.clone())),
            );
            assets.push((kind, map(r)));
          }

          result.push(("assets", map(assets)));
        }
        "reporting-hash" => result.extend([
          ("hash-type", s("sha256")),
          ("hash-value", s(&self.plan.items[i].song.reporting_hash)),
          ("status", Value::Int(0)),
        ]),
        "get-fingerprint" | "signature" => {
          let kind = action
            .get("fingerprint-type")
            .cloned()
            .unwrap_or_else(|| s("signature"));
          let ours =
            !self.no_match && (kind.as_str() == Some("signature") || kind.as_int() == Some(5));
          result.push(("fingerprint-type", kind));

          match if ours {
            self.plan.items[i].signature()
          } else {
            Err(anyhow!("not implemented"))
          } {
            Ok(v) => result.extend([
              ("fingerprint-value", Value::Raw("data".into(), b64(&v))),
              ("status", Value::Int(0)),
            ]),
            Err(e) => {
              log::info!("no fingerprint of this kind: {e:#}");
              result.push(("error", Value::Int(NO_FINGERPRINT)));
            }
          }
        }
        // The same signature as a small file of its own, stored next to the audio.
        "prepare-fingerprint" | "upload-fingerprint" => {
          let kind = text(action, "fingerprint-type").unwrap_or("signature");
          if kind != "signature" {
            bail!("server wants a {kind:?} fingerprint file, which this tool cannot make");
          }

          result.push(("fingerprint-type", s(kind)));

          if self.no_match {
            result.push(("error", Value::Int(NO_FINGERPRINT)));
            out.push(map(result));
            continue;
          }

          let file = self.plan.items[i].signature()?;

          if name == "prepare-fingerprint" {
            let hash_type = text(action, "hash-type").unwrap_or("md5");
            let hash = match hash_type {
              "md5" => codec::hex_upper(&codec::md5(&file)),
              "sha256" => codec::hex_upper(&codec::sha256(&file)),
              other => bail!("server asked for unknown fingerprint hash {other:?}"),
            };

            result.extend([
              ("upload-type", s("clean")),
              ("hash-type", s(hash_type)),
              ("hash-value", s(hash)),
              ("file-size", Value::Int(file.len() as i64)),
              ("status", Value::Int(0)),
            ]);
          } else {
            let info = action
              .get("upload-info")
              .context("upload-fingerprint has no upload-info")?;
            // Here fileHash names the song the fingerprint belongs to.
            self.check_job(info, &[self.plan.items[i].song.audio_sha256()])?;
            let status = self.put(info, &file, "fingerprint").await?;
            result.push(("response-code", Value::Int(status.as_u16().into())));

            if !status.is_success() {
              result.push(("error", Value::Int(UPLOAD_FAILED)));
            }
          }
        }
        "gapless" => {
          if let Some(g) = self.plan.items[i].song.gapless {
            result.extend([
              ("gapless-encoding-delay", Value::Int(g.delay.into())),
              ("gapless-encoding-drain", Value::Int(g.drain.into())),
              ("gapless-duration", Value::Int(g.samples as i64)),
            ]);
          }

          result.push(("status", Value::Int(0)));
        }
        // Without a volume analysis Music.app also answers with no `norm-energy`.
        "soundcheck" => {}
        other => bail!("server asked for {other:?}, which this tool cannot do; stopping"),
      }

      out.push(map(result));
    }

    Ok(out)
  }

  /// The lyrics go up as a plain text file of their own, in the same three steps as the audio.
  async fn lyrics(&self, i: usize, step: &str, want: &Value) -> Result<Vec<(&'static str, Value)>> {
    let file = self.plan.items[i].song.tags.lyrics.as_bytes();
    let sha256 = codec::hex_upper(&codec::sha256(file));

    if step == "upload-track" {
      let info = want
        .get("upload-info")
        .context("the lyrics have no upload-info")?;
      self.check_job(info, &[sha256])?;
      let status = self.put(info, file, "lyrics").await?;
      let mut r = vec![("response-code", Value::Int(status.as_u16().into()))];

      if !status.is_success() {
        r.push(("error", Value::Int(UPLOAD_FAILED)));
      }

      return Ok(r);
    }

    let first = step == "hash-track";
    let kind = text(want, "hash-type").unwrap_or(if first { "sha256" } else { "md5" });

    let hash = match kind {
      "sha256" => sha256,
      "md5" => codec::hex_upper(&codec::md5(file)),
      other => bail!("server asked for an unknown lyrics hash {other:?}"),
    };

    let mut r = vec![
      ("hash-type", s(kind)),
      ("hash-value", s(hash)),
      ("status", Value::Int(0)),
    ];

    if !first {
      r.push(("file-size", Value::Int(file.len() as i64)));
    }

    Ok(r)
  }

  /// PUT the audio, in as many slices as the server asked for.
  async fn send(&mut self, i: usize, want: &Value) -> Result<Vec<(&'static str, Value)>> {
    // After a broken run the server may remember what that run prepared and ask for the audio
    // right away. The MD5 check below makes sure that this is still the same file.
    if self.plan.items[i].resumed
      && self.plan.items[i].prepared.is_none()
      && text(want, "upload-type") == Some("transcode")
    {
      blocking(|| self.plan.items[i].prepare(want))?;
    }

    let item = &self.plan.items[i];
    let song = item.upload_copy();

    if (text(want, "upload-type") == Some("transcode")) != item.prepared.is_some() {
      bail!("server wants a version of the file that was not prepared in this run");
    }

    let info = want
      .get("upload-info")
      .ok_or_else(|| anyhow!("upload-track has no upload-info"))?;
    // For a transcode too, fileHash names the original song. The MD5 the server wants on each
    // slice is then what ties the job to the converted file, so insist on it.
    self.check_job(
      info,
      &[
        item.song.audio_sha256(),
        song.audio_sha256(),
        song.file_sha256(),
        song.file_md5(),
      ],
    )?;

    let has_md5 = |op: &Value| {
      op.get("requiredHeaders")
        .map(Value::items)
        .unwrap_or(&[])
        .iter()
        .any(|h| {
          text(h, "key").is_some_and(|k| k.eq_ignore_ascii_case("content-md5"))
            && text(h, "value").is_some()
        })
    };

    let ops = info.get("operations").map(Value::items).unwrap_or(&[]);

    if item.prepared.is_some() && !ops.iter().all(has_md5) {
      bail!("server's job for the converted file has no Content-MD5 to check it by; not uploading");
    }

    let began = Instant::now();
    let status = self.put(info, &song.clean, "audio").await?;
    let mut r = vec![
      ("response-code", Value::Int(status.as_u16().into())),
      (
        "upload-seconds",
        Value::Int(began.elapsed().as_secs().max(1) as i64),
      ),
    ];

    if !status.is_success() {
      r.push(("error", Value::Int(UPLOAD_FAILED)));
    }

    Ok(r)
  }

  fn check_job(&self, info: &Value, ours: &[String]) -> Result<()> {
    match text(info, "fileHash") {
      Some(hash) if !ours.iter().any(|h| h.eq_ignore_ascii_case(hash)) => {
        bail!("server's upload job is for a different file; not uploading")
      }
      _ => Ok(()),
    }
  }

  /// PUT `file` in the slices `info` lists, stopping at the first one refused.
  async fn put(&self, info: &Value, file: &[u8], what: &str) -> Result<reqwest::StatusCode> {
    let ops = info.get("operations").map(Value::items).unwrap_or(&[]);
    // Check every slice before sending the first one.
    let (mut plan, mut covered) = (Vec::new(), 0);

    for op in ops {
      let n = |k: &str| {
        op.at(&["content", k])
          .and_then(Value::as_int)
          .and_then(|v| usize::try_from(v).ok())
      };

      let range = n("offset")
        .zip(n("length"))
        .and_then(|(o, l)| Some(o..o.checked_add(l)?));
      let bytes = range.clone().and_then(|r| file.get(r));
      let (Some("PUT"), Some(range), Some(bytes)) = (text(op, "method"), range, bytes) else {
        bail!("server sent an upload step this tool does not understand");
      };

      if range.start != covered {
        bail!("server's upload steps leave a gap at byte {covered}");
      }

      covered = range.end;

      let url = text(op, "endpoint").ok_or_else(|| anyhow!("no upload endpoint"))?;
      plan.push((url, op_headers(op, &b64(&codec::md5(bytes)))?, bytes));
    }

    if covered != file.len() || plan.is_empty() {
      bail!(
        "server's upload steps cover {covered} of {} bytes",
        file.len()
      );
    }

    let steps = plan.len();

    for (n, (url, headers, bytes)) in plan.into_iter().enumerate() {
      if file.len() > 20_000_000 {
        log::info!(
          "sending {what}, step {} of {steps}: {:.1} MB",
          n + 1,
          bytes.len() as f64 / 1e6
        );
      }

      let status = self.courier.put(url, &headers, bytes.to_vec()).await;
      let status = status.with_context(|| format!("{what} PUT failed"))?;

      if !status.is_success() {
        log::info!("{what} PUT refused: HTTP {status}; telling the server");
        return Ok(status);
      }
    }

    log::info!("{what} uploaded ({covered} bytes, {} step(s))", ops.len());

    Ok(reqwest::StatusCode::OK)
  }
}

/// The hash of the song as it is on disk.
fn hash(song: &Song, want: &Value) -> Result<Vec<(&'static str, Value)>> {
  let kind = text(want, "hash-type").unwrap_or("sha256");
  if kind != "sha256" {
    bail!("server asked for an unknown audio hash {kind:?}");
  }

  Ok(vec![
    ("hash-type", s(kind)),
    ("hash-value", s(song.audio_sha256())),
    ("status", Value::Int(0)),
  ])
}

fn map(items: Vec<(&str, Value)>) -> Value {
  Value::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// "1 song", "12 songs"
pub fn count(n: usize) -> String {
  format!("{n} song{}", if n == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wire::daap::{parse, tlv, u8_, u32_};

  /// A Genius playlist as the cloud lists it (seen 2026-12-25), with made-up ids.
  fn genius() -> Vec<Node> {
    let song = |id: u32| tlv("mlit", &u32_("miid", id));
    let songs = [
      u32_("mstt", 200),
      u32_("mtco", 3),
      tlv("mlcl", &[song(12), song(11), song(13)].concat()),
    ]
    .concat();
    let row = [
      tlv("minm", b"Seed"),
      tlv("aePD", b"bplist00 rules"),
      u8_("aePs", 8),
      u8_("aePK", GENIUS as u8),
      tlv("apso", &songs),
      u32_("miid", 900),
      tlv("aeGS", &u32_("miid", 12)),
      u8_("aels", 1),
      u8_("ajPE", 1),
      tlv("ajPG", b""),
    ];

    parse(&tlv(
      "aply",
      &[u32_("mtco", 1), tlv("mlcl", &tlv("mlit", &row.concat()))].concat(),
    ))
  }

  fn ids() -> Identity {
    Identity::parse("dsid=1\ncuid=a\ntroveid=b\nitunes-platform=Windows\nitunes-version=1").unwrap()
  }

  #[test]
  fn limits_are_told_from_refusals() {
    let full = Refusal::read(4011, Some(100_000));

    assert_eq!(full.kind, ErrorKind::LimitReached);
    assert!(full.why.contains("100000 uploaded songs"), "{}", full.why);
    assert_eq!(Refusal::read(4019, None).kind, ErrorKind::LimitReached);
    assert_eq!(Refusal::read(4021, None).kind, ErrorKind::Rejected);
  }

  #[test]
  fn next_to_a_genius_playlist_only_new_songs_are_described() {
    let lists = Playlist::list(&genius()).unwrap();
    let plan = Plan::new(vec![], &ids(), &[], &lists, false).unwrap();
    assert!(
      plan.partial
        && plan.playlists.is_empty()
        && !Plan::new(vec![], &ids(), &[], &[], false).unwrap().partial
    );
  }
}
