//! A record of every write, so that it can be undone.
//!
//! `<history>/<run>/` holds the library as it was before the run (a snapshot) and
//! `journal.jsonl`, to which a line is added before each write and again once its result is known;
//! for each number the last line counts. `<history>/covers/` keeps a copy of every image sent,
//! because the library has no known way to fetch a custom cover back. All of it is account data.

use crate::edit::{self, Field};
use crate::error::fault;
use crate::net::client::StoreClient;
use crate::ops::marks;
use crate::ops::playlists;
use crate::wire::body;
use crate::wire::daap::{self, Node};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const COVER: &str = "cover";
pub const UPLOAD: &str = "upload";
/// A cover, and the name and description of a playlist.
const TEXTS: [&str; 3] = ["aeCT", "minm", "aepd"];

/// One code of one song. Bytes as the library lists them; a code it does not list is empty.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
  pub code: String,
  pub old: Vec<u8>,
  /// None for a code we did not send, watched because the server might change it along.
  pub new: Option<Vec<u8>>,
  /// What the library showed after the write; None if it was never read back.
  pub after: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
  pub n: usize,
  /// A field's name, `cover`, `upload` or `playlist …`.
  pub what: String,
  /// The song's id, or the playlist's; 0 for one that got none.
  pub song: u32,
  pub title: String,
  pub revision: u32,
  pub time: u64,
  pub changes: Vec<Change>,
  /// waiting, planned, sent, confirmed, or what went wrong.
  pub state: String,
  /// `<run>:<n>` of the write this one takes back.
  pub undoes: Option<String>,
}

/// Empty text, a number 0 and a field that is not there all mean "not set".
pub fn same(a: &[u8], b: &[u8]) -> bool {
  let set = |v: &[u8]| v.iter().any(|b| *b != 0);
  a == b || (!set(a) && !set(b))
}

impl Change {
  /// `row` is the song's entry in a listing.
  pub fn of(row: &[Node], code: &str, new: Option<Vec<u8>>) -> Change {
    Change {
      code: code.into(),
      old: now(row, code),
      new,
      after: None,
    }
  }

  /// What we expect to find as long as nobody else touched it.
  fn expected(&self) -> &[u8] {
    self
      .after
      .as_ref()
      .or(self.new.as_ref())
      .unwrap_or(&self.old)
  }
}

pub fn now(row: &[Node], code: &str) -> Vec<u8> {
  daap::find_bytes(row, code).unwrap_or_default().to_vec()
}

/// What undoing an entry comes to, given the song's entry in a fresh listing.
#[derive(Debug, PartialEq)]
pub enum Verdict {
  /// These codes get their old values back.
  Restore(Vec<(String, Vec<u8>)>),
  Already,
  Changed(String),
}

impl Entry {
  pub fn new(what: &str, song: u32, title: &str, changes: Vec<Change>) -> Entry {
    Entry {
      n: 0,
      what: what.into(),
      song,
      title: title.into(),
      revision: 0,
      time: 0,
      changes,
      state: "planned".into(),
      undoes: None,
    }
  }

  /// Whether the entry would change anything.
  pub fn changes_something(&self) -> bool {
    self
      .changes
      .iter()
      .any(|c| c.new.as_ref().is_some_and(|n| !same(n, &c.old)))
  }

  /// Put down what the library shows now. Err says what is not as it should be.
  pub fn read_back(&mut self, row: &[Node]) -> std::result::Result<(), String> {
    let mut wrong = Vec::new();

    for (i, c) in self.changes.iter_mut().enumerate() {
      let seen = now(row, &c.code);

      match &c.new {
        Some(new) if !same(new, &seen) => {
          // The first code is the field itself, the second only its sort form.
          let what = if i == 0 {
            self.what.clone()
          } else {
            format!("sort form of {}", self.what)
          };

          wrong.push(format!(
            "{what} is {}, not {}",
            shown(&c.code, &seen),
            shown(&c.code, new)
          ));
        }
        None
          if !same(&c.old, &seen)
            && body::FIELDS
              .iter()
              .any(|f| f.code == c.code && !f.name.starts_with("sort")) =>
        {
          wrong.push(format!(
            "the server also changed {}: {} -> {}",
            name(&c.code),
            shown(&c.code, &c.old),
            shown(&c.code, &seen)
          ));
        }
        _ => {}
      }

      c.after = Some(seen);
    }

    if wrong.is_empty() {
      Ok(())
    } else {
      Err(wrong.join("; "))
    }
  }

  pub fn judge(&self, row: &[Node], force: bool) -> Verdict {
    let mut back = Vec::new();

    for c in &self.changes {
      let seen = now(row, &c.code);

      if same(&seen, &c.old) {
        continue;
      }

      // Where a cover was taken off, the server puts one of its own as soon as it finds the album.
      let automatic = c.code == "aeCT" && c.new.as_deref() == Some(b"") && !is_custom(&seen);
      let ours = automatic || same(&seen, c.expected());

      match (&c.new, ours || force) {
        (Some(_), false) => {
          return Verdict::Changed(format!(
            "{} is now {}",
            name(&c.code),
            shown(&c.code, &seen)
          ));
        }
        // Not ours to restore, unless the server changed it along with our write.
        (None, _) if !ours => {}
        _ => {
          let width = body::FIELDS
            .iter()
            .find(|f| f.code == c.code)
            .and_then(|f| f.form.width());

          // A number that was not listed goes back to 0, in its full width.
          back.push((
            c.code.clone(),
            if c.old.is_empty() {
              vec![0; width.unwrap_or(0)]
            } else {
              c.old.clone()
            },
          ))
        }
      }
    }

    if back.is_empty() {
      Verdict::Already
    } else {
      Verdict::Restore(back)
    }
  }

  /// The main change, before and after, as a person would read it. What is not set is empty.
  pub fn words(&self) -> (String, String) {
    let Some(c) = self.changes.first().filter(|c| c.new.is_some()) else {
      return Default::default();
    };

    let field = self.what.parse::<Field>().ok();
    let words = |bytes: &[u8]| match field {
      // Names and the like, which `shown` puts in quotes.
      None if TEXTS.contains(&c.code.as_str()) => String::from_utf8_lossy(bytes).into_owned(),
      Some(field) => edit::Value::decode(field, bytes).to_string(),
      // Elsewhere "not set" can have a name, such as "private".
      None => match shown(&c.code, bytes) {
        nothing if nothing == "(empty)" => String::new(),
        words => words,
      },
    };

    (words(&c.old), words(c.new.as_deref().unwrap_or_default()))
  }

  fn to_json(&self) -> Value {
    let hex = |b: &Option<Vec<u8>>| b.as_ref().map(|b| daap::hex(b));

    json!({
        "n": self.n, "what": self.what, "song": self.song, "title": self.title, "revision": self.revision,
        "time": self.time, "state": self.state, "undoes": self.undoes,
        "changes": self.changes.iter().map(|c| json!({
            "code": c.code, "old": daap::hex(&c.old), "new": hex(&c.new), "after": hex(&c.after),
            "from": shown(&c.code, &c.old), "to": c.new.as_ref().map(|n| shown(&c.code, n)),
        })).collect::<Vec<_>>(),
    })
  }

  fn from_json(v: &Value) -> Option<Entry> {
    let text = |v: &Value| v.as_str().map(str::to_string);
    let bytes = |v: &Value| -> Option<Option<Vec<u8>>> {
      if v.is_null() {
        Some(None)
      } else {
        unhex(v.as_str()?).map(Some)
      }
    };

    let changes = v["changes"].as_array()?.iter().map(|c| {
      Some(Change {
        code: text(&c["code"])?,
        old: unhex(c["old"].as_str()?)?,
        new: bytes(&c["new"])?,
        after: bytes(&c["after"])?,
      })
    });

    Some(Entry {
      n: v["n"].as_u64()? as usize,
      what: text(&v["what"])?,
      song: v["song"].as_u64()?.try_into().ok()?,
      title: text(&v["title"])?,
      revision: v["revision"].as_u64()? as u32,
      time: v["time"].as_u64()?,
      changes: changes.collect::<Option<_>>()?,
      state: text(&v["state"])?,
      undoes: text(&v["undoes"]),
    })
  }
}

/// A stored value as a person would read it, whether a song's or a playlist's.
fn shown(code: &str, bytes: &[u8]) -> String {
  if code == marks::PINS {
    return marks::show(bytes);
  }

  playlists::show(code, bytes).unwrap_or_else(|| body::show(code, bytes))
}

/// A code by its field's name.
fn name(code: &str) -> &str {
  match body::FIELDS.iter().find(|f| f.code == code) {
    Some(f) => f.name,
    None if code == "aeCT" => COVER,
    None => playlists::field_name(code).unwrap_or("the sort form"),
  }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
  if !s.len().is_multiple_of(2) || !s.is_ascii() {
    return None;
  }

  (0..s.len())
    .step_by(2)
    .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
    .collect()
}

/// A run that is about to write, with the library saved.
pub struct Run {
  root: PathBuf,
  pub id: String,
  journal: std::fs::File,
  pub entries: Vec<Entry>,
  /// For an undo: which write each song's new cover takes back.
  pub cover_undoes: BTreeMap<u32, String>,
  /// A run that links on purpose: the server changes the library by itself between our writes.
  pub linking: bool,
}

fn private_dir(dir: &Path) -> Result<()> {
  std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;

  #[cfg(unix)]
  std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;

  Ok(())
}

fn seconds() -> Result<u64> {
  Ok(
    std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)?
      .as_secs(),
  )
}

/// `20261225-024512`, in UTC.
fn stamp(t: u64) -> String {
  // Days to a date in the Gregorian calendar, counting years from March.
  let z = t / 86400 + 719_468;
  let (era, doe) = (z / 146_097, z % 146_097);
  let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let (d, m) = (
    doy - (153 * mp + 2) / 5 + 1,
    if mp < 10 { mp + 3 } else { mp - 9 },
  );
  let y = yoe + era * 400 + u64::from(m <= 2);

  format!(
    "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
    t / 3600 % 24,
    t / 60 % 60,
    t % 60
  )
}

impl Run {
  /// Save the library first. No snapshot, no write.
  pub async fn begin(root: &Path, cli: &StoreClient, items: &[Node]) -> Result<Run> {
    private_dir(root)?;

    let base = stamp(seconds()?);

    let id = (1..100)
      .map(|n| {
        if n == 1 {
          base.clone()
        } else {
          format!("{base}-{n}")
        }
      })
      .find(|id| !root.join(id).exists())
      .ok_or_else(|| fault!(Storage, "no free name for this run in {}", root.display()))?;

    let dir = root.join(&id);
    cli
      .snapshot(&dir, items)
      .await
      .context("no snapshot could be saved, so nothing was sent")?;

    let journal = std::fs::File::options()
      .append(true)
      .create_new(true)
      .open(dir.join("journal.jsonl"))?;

    cli.began(&id);

    Ok(Run {
      root: root.into(),
      id,
      journal,
      entries: Vec::new(),
      cover_undoes: BTreeMap::new(),
      linking: false,
    })
  }

  /// Write an entry down before its request goes out. Returns its place in `entries`.
  pub fn plan(&mut self, e: Entry, revision: u32) -> Result<usize> {
    self.plan_all(vec![e], revision, "planned")?;

    Ok(self.entries.len() - 1)
  }

  pub fn plan_all(&mut self, entries: Vec<Entry>, revision: u32, state: &str) -> Result<()> {
    let (first, time) = (self.entries.len(), seconds()?);

    for mut e in entries {
      (e.n, e.revision, e.time, e.state) = (self.entries.len() + 1, revision, time, state.into());
      self.entries.push(e);
    }

    self.write(&(first..self.entries.len()).collect::<Vec<_>>())
  }

  /// Add these entries to the journal as they are now, and wait until they are on the disk.
  pub fn write(&mut self, places: &[usize]) -> Result<()> {
    let mut lines = String::new();

    for i in places {
      lines.push_str(&self.entries[*i].to_json().to_string());
      lines.push('\n');
    }

    self.journal.write_all(lines.as_bytes())?;
    self
      .journal
      .sync_all()
      .context("the journal could not be saved")
  }

  pub fn mark(&mut self, places: &[usize], state: &str) -> Result<()> {
    places
      .iter()
      .for_each(|i| self.entries[*i].state = state.into());
    self.write(places)
  }

  pub fn finish(&mut self, at: usize, state: &str) -> Result<()> {
    self.mark(&[at], state)
  }

  /// A run to go on with, and its entries as loaded.
  pub fn reopen(root: &Path, id: &str, entries: Vec<Entry>) -> Result<Run> {
    let path = root.join(id).join("journal.jsonl");
    let mut journal = std::fs::File::options().append(true).open(&path)?;

    // A crash can have cut the last line short: `load` passed over it, but it must not swallow the next.
    let text = std::fs::read(&path)?;
    if !text.is_empty() && !text.ends_with(b"\n") {
      let whole = text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
      journal.set_len(whole as u64)?;
      journal.flush()?;
    }

    Ok(Run {
      root: root.into(),
      id: id.into(),
      journal,
      entries,
      cover_undoes: BTreeMap::new(),
      linking: false,
    })
  }

  pub fn keep_cover(&self, sha256: &str, bytes: &[u8]) -> Result<()> {
    keep_cover(&self.root, sha256, bytes)
  }

  /// Put a file beside the journal.
  pub fn keep(&self, name: &str, what: &Value) -> Result<()> {
    let file = std::fs::File::create(self.root.join(&self.id).join(name))?;
    serde_json::to_writer(&file, what)?;

    file
      .sync_all()
      .with_context(|| format!("{name} could not be saved"))
  }
}

/// The token of a custom cover is its SHA-256; Apple's own are paths.
fn is_custom(token: &[u8]) -> bool {
  token.len() == 64 && token.iter().all(u8::is_ascii_hexdigit)
}

/// Keep an image by the name the library gives a custom cover: its SHA-256.
pub fn keep_cover(root: &Path, sha256: &str, bytes: &[u8]) -> Result<()> {
  private_dir(root)?;
  let dir = root.join("covers");
  private_dir(&dir)?;

  let (path, part) = (dir.join(sha256.to_lowercase()), dir.join("part"));

  if !path.exists() {
    std::fs::write(&part, bytes)?;
    std::fs::rename(part, path)?;
  }

  Ok(())
}

/// The kept image behind a custom cover.
pub fn cover(root: &Path, token: &[u8]) -> Option<PathBuf> {
  let token = std::str::from_utf8(token)
    .ok()
    .filter(|t| t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit()))?;

  Some(root.join("covers").join(token.to_lowercase())).filter(|p| p.is_file())
}

/// `<run>` or `<run>:<n>`: the run's name, and the entries meant.
pub fn load(root: &Path, spec: &str) -> Result<(String, Vec<Entry>)> {
  let (id, n) = match spec.split_once(':') {
    Some((id, n)) => (
      id,
      Some(
        n.parse::<usize>()
          .map_err(|_| fault!(Invalid, "{n:?} is not the number of a write"))?,
      ),
    ),
    None => (spec, None),
  };

  if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
    bail!(fault!(Invalid, "{id:?} is not the name of a run"));
  }

  let path = root.join(id).join("journal.jsonl");
  ensure!(
    path.is_file(),
    fault!(NotFound, "there is no run {id} in {}", root.display())
  );
  let text =
    std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;

  let mut entries: Vec<Entry> = Vec::new();
  let mut places: BTreeMap<usize, usize> = BTreeMap::new();
  let lines: Vec<&str> = text.lines().collect();

  for (i, line) in lines.iter().enumerate() {
    let Some(e) = serde_json::from_str(line)
      .ok()
      .as_ref()
      .and_then(Entry::from_json)
    else {
      // A crash can cut the last line short; the one before it still says what was planned.
      if i + 1 == lines.len() && !text.ends_with('\n') {
        continue;
      }
      bail!(fault!(
        Storage,
        "line {} of {} is damaged",
        i + 1,
        path.display()
      ));
    };

    match places.get(&e.n) {
      Some(i) => entries[*i] = e,
      None => {
        places.insert(e.n, entries.len());
        entries.push(e);
      }
    }
  }

  if let Some(n) = n {
    entries.retain(|e| e.n == n);
    if entries.is_empty() {
      bail!(fault!(NotFound, "run {id} has no write {n}"));
    }
  }

  Ok((id.into(), entries))
}

/// What was made in taking back write `of`: the ids of those songs or playlists.
pub fn undone_by(root: &Path, of: &str) -> Vec<u32> {
  let runs = std::fs::read_dir(root)
    .into_iter()
    .flatten()
    .filter_map(|d| d.ok()?.file_name().into_string().ok());

  runs
    .filter_map(|id| load(root, &id).ok())
    .flat_map(|(_, e)| e)
    .filter(|e| e.undoes.as_deref() == Some(of))
    .map(|e| e.song)
    .collect()
}

/// Every run and what it wrote, oldest first. Offline.
pub fn runs(root: &Path) -> Vec<(String, Result<Vec<Entry>>)> {
  let mut ids: Vec<String> = match std::fs::read_dir(root) {
    Ok(dir) => dir
      .filter_map(|d| d.ok()?.file_name().into_string().ok())
      .filter(|n| n != "covers")
      .collect(),
    Err(_) => vec![],
  };

  ids.sort();

  ids
    .into_iter()
    .map(|id| {
      let entries = load(root, &id).map(|(_, entries)| entries);
      (id, entries)
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(fields: &[(&str, &[u8])]) -> Vec<Node> {
    fields
      .iter()
      .map(|(c, b)| Node::Leaf {
        code: c.to_string(),
        bytes: b.to_vec(),
      })
      .collect()
  }

  fn track_3_of_5_to_9() -> Entry {
    let before = row(&[("astn", &[0, 3]), ("astc", &[0, 5])]);
    Entry::new(
      "trackNumber",
      7,
      "Song",
      vec![
        Change::of(&before, "astn", Some(vec![0, 9])),
        Change::of(&before, "astc", None),
      ],
    )
  }

  #[test]
  fn undo_only_touches_what_is_still_ours() {
    let mut e = track_3_of_5_to_9();
    assert_eq!(
      e.read_back(&row(&[("astn", &[0, 9]), ("astc", &[0, 5])])),
      Ok(())
    );
    let ours =
      |n: u8, count: u8, force| e.judge(&row(&[("astn", &[0, n]), ("astc", &[0, count])]), force);
    let back = || Verdict::Restore(vec![("astn".into(), vec![0, 3])]);

    assert_eq!(ours(9, 5, false), back());
    assert_eq!(ours(9, 6, false), back(), "a count someone else set stays");
    assert_eq!(ours(3, 5, false), Verdict::Already);
    assert_eq!(
      ours(4, 5, false),
      Verdict::Changed("trackNumber is now 4".into())
    );
    assert_eq!(ours(4, 5, true), back());
  }

  #[test]
  fn a_partner_the_server_changed_is_reported_and_restored() {
    let mut e = track_3_of_5_to_9();
    let after = row(&[("astn", &[0, 9]), ("astc", &[0, 0])]);

    assert!(
      e.read_back(&after)
        .unwrap_err()
        .contains("also changed trackCount: 5 -> (empty)")
    );
    assert_eq!(
      e.judge(&after, false),
      Verdict::Restore(vec![
        ("astn".into(), vec![0, 3]),
        ("astc".into(), vec![0, 5])
      ])
    );
  }

  #[test]
  fn journal_lines_survive_the_trip() {
    let mut e = track_3_of_5_to_9();
    e.undoes = Some("20261225-000000:2".into());
    e.changes[0].after = Some(vec![]);

    assert_eq!(Entry::from_json(&e.to_json()), Some(e));
  }

  #[test]
  fn stamps() {
    assert_eq!(stamp(1_797_405_026), "20261216-071026");
    assert_eq!(stamp(951_782_400), "20000229-000000");
  }

  /// A fresh folder for one test, removed afterwards.
  struct Temp(PathBuf);

  impl Temp {
    fn new(name: &str) -> Temp {
      let dir = std::env::temp_dir().join(format!("amlib-{name}-{}", std::process::id()));
      let _ = std::fs::remove_dir_all(&dir);
      std::fs::create_dir_all(&dir).unwrap();

      Temp(dir)
    }
  }

  impl Drop for Temp {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn a_journal_cut_short_by_a_crash_can_be_read_and_continued() {
    let root = Temp::new("journal");
    let id = "20261225-000000";
    std::fs::create_dir(root.0.join(id)).unwrap();
    let journal = root.0.join(id).join("journal.jsonl");
    std::fs::write(&journal, "").unwrap();

    let mut run = Run::reopen(&root.0, id, Vec::new()).unwrap();
    let at = run.plan(track_3_of_5_to_9(), 4).unwrap();
    run.finish(at, "confirmed").unwrap();

    let mut file = std::fs::File::options()
      .append(true)
      .open(&journal)
      .unwrap();
    file.write_all(b"{\"n\":2,\"wha").unwrap();

    let (_, entries) = load(&root.0, id).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].state, "confirmed");

    let mut run = Run::reopen(&root.0, id, entries).unwrap();
    run.plan(track_3_of_5_to_9(), 5).unwrap();

    let listed = runs(&root.0);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].1.as_ref().unwrap().len(), 2);
  }

  #[test]
  fn refuses_names_that_are_not_runs() {
    for bad in ["", "../x", "20261225-000000:x"] {
      assert!(load(Path::new("."), bad).is_err(), "{bad}");
    }
  }

  #[test]
  fn covers_are_kept_and_found_by_their_hash() {
    let root = Temp::new("covers");
    let token = "AB".repeat(32);
    keep_cover(&root.0, &token, b"image").unwrap();

    let path = cover(&root.0, token.as_bytes()).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"image");
    assert!(cover(&root.0, b"/us/r30/apple.jpg").is_none());
  }
}
