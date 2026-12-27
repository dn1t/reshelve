//! The public API against a small server that behaves like Apple's, as far as it is needed here.

use amlib::{
  CatalogItem, Client, Cover, Edit, Endpoints, ErrorKind, Field, Headers, Item, Library, Love,
  NewPlaylist, NumberField, NumberMatch, Pick, PinAction, PlaylistId, Progress, Risk, Rule, Signer,
  SmartRules, SongId, Stage, State, Tap, Undo, Value,
};
use std::collections::HashMap;
use std::error::Error;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn tlv(code: &str, value: &[u8]) -> Vec<u8> {
  [code.as_bytes(), &(value.len() as u32).to_be_bytes(), value].concat()
}

fn number(code: &str, n: u32) -> Vec<u8> {
  tlv(code, &n.to_be_bytes())
}

/// The elements of a DAAP message, one level deep.
fn elements(mut bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
  let mut out = Vec::new();

  while let Some((head, rest)) = bytes.split_first_chunk::<8>() {
    let length = u32::from_be_bytes(head[4..].try_into().unwrap()) as usize;
    out.push((
      String::from_utf8(head[..4].into()).unwrap(),
      rest[..length].into(),
    ));
    bytes = &rest[length..];
  }

  out
}

type Song = Vec<(String, Vec<u8>)>;

struct Shelf {
  revision: u32,
  songs: Vec<Song>,
  /// The revision that a song was last changed at.
  changed: HashMap<Vec<u8>, u32>,
  /// The songs that are gone, and since when.
  gone: Vec<(Vec<u8>, u32)>,
  /// The one album there is: its love.
  album: u8,
  /// Album and artist pins: their kind and tap.
  pins: Vec<(u8, u8)>,
  /// The user's own files, by their SHA-256.
  files: HashMap<String, Vec<u8>>,
  /// The songs of the one playlist there is, "Mix". Without any, there is no playlist.
  mix: Vec<u8>,
  /// What the account does with songs of playlists: 2 keeps them out of the library.
  playlist_only: u8,
  /// Everything that was asked for, without edits.
  asked: Vec<String>,
  edits: usize,
  /// What someone else does after so many edits: to which song, and to which field of it.
  others: Vec<(usize, usize, &'static str, &'static [u8])>,
  /// How long to think about an edit.
  delay: Duration,
}

impl Shelf {
  fn set(&mut self, song: usize, code: &str, value: &[u8]) {
    self.revision += 1;
    let fields = &mut self.songs[song];
    fields.retain(|(c, _)| c != code);
    fields.push((code.into(), value.to_vec()));
    self.changed.insert(fields[0].1.clone(), self.revision);
  }

  /// Take songs out of the library, or put them into it.
  fn move_songs(&mut self, ids: Vec<(String, Vec<u8>)>, out: bool) -> Vec<u8> {
    let next = self.revision + 1;

    for (_, id) in ids {
      let song = self.songs.iter().position(|s| s[0].1 == id).unwrap();
      assert!(self.mix.contains(&id[3]), "Apple would delete the song");
      self.set(song, "ajpo", &[out.into()]);
    }

    self.revision = next;
    let changed = self.changed.values_mut().filter(|at| **at > next);
    changed.for_each(|at| *at = next);

    let reply = [number("mstt", 200), number("musr", next)].concat();
    tlv(if out { "mebp" } else { "ajCE" }, &reply)
  }
}

/// Apple, for one test.
#[derive(Clone)]
struct Apple {
  state: Arc<Mutex<Shelf>>,
  url: String,
  history: PathBuf,
}

impl Apple {
  /// It has uploads without covers, one for each of these titles, all on the album "Alb".
  fn new(titles: &[&str]) -> Self {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let n = COUNT.fetch_add(1, Ordering::Relaxed);

    let songs = titles
      .iter()
      .enumerate()
      .map(|(i, title)| {
        let id = 11 + i as u32;
        vec![
          ("miid".into(), id.to_be_bytes().to_vec()),
          ("minm".into(), title.as_bytes().to_vec()),
          ("asar".into(), b"A".to_vec()),
          ("asal".into(), b"Alb".to_vec()),
          ("ajAi".into(), b"l.1".to_vec()),
          ("arid".into(), b"r.1".to_vec()),
          ("aeCM".into(), vec![3]),
        ]
      })
      .collect();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let apple = Self {
      state: Arc::new(Mutex::new(Shelf {
        revision: 5,
        songs,
        changed: HashMap::new(),
        gone: Vec::new(),
        album: 0,
        pins: Vec::new(),
        files: HashMap::new(),
        mix: vec![],
        playlist_only: 2,
        asked: Vec::new(),
        edits: 0,
        others: vec![],
        delay: Duration::ZERO,
      })),
      url: format!("http://{}", listener.local_addr().unwrap()),
      history: std::env::temp_dir().join(format!("amlib-client-{}-{n}", std::process::id())),
    };
    let _ = std::fs::remove_dir_all(&apple.history);

    let server = apple.clone();
    std::thread::spawn(move || {
      for stream in listener.incoming() {
        let server = server.clone();
        std::thread::spawn(move || while server.answer(stream.as_ref().unwrap()).is_some() {});
      }
    });

    apple
  }

  /// Answer one request; None once the connection is closed.
  fn answer(&self, mut stream: &TcpStream) -> Option<()> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first).ok().filter(|n| *n > 0)?;
    let (mut length, mut signed) = (0, false);

    loop {
      let mut line = String::new();
      reader.read_line(&mut line).ok()?;
      let line = line.trim_end().to_lowercase();

      if line.is_empty() {
        break;
      }

      signed |= line == "x-apple-actionsignature: signed";
      if let Some(n) = line.strip_prefix("content-length: ") {
        length = n.parse().ok()?;
      }
    }

    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let public = first.starts_with("GET /blob/") || first.starts_with("GET /lookup?");
    assert_eq!(
      signed, !public,
      "only the library gets a signature: {first}"
    );

    let reply = self.reply(&first, &body);
    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", reply.len());
    stream.write_all(&[head.as_bytes(), &reply].concat()).ok()
  }

  fn reply(&self, request: &str, body: &[u8]) -> Vec<u8> {
    let ok = number("mstt", 200);

    if request.contains("/edit") {
      let delay = self.state.lock().unwrap().delay;
      std::thread::sleep(delay);
    }

    let mut state = self.state.lock().unwrap();
    let asked = request.split(' ').nth(1).unwrap();

    if !request.contains("/edit") {
      state.asked.push(asked.rsplit('/').next().unwrap().into());
    }

    if request.contains("/update") {
      let setting = tlv("ajFA", &[state.playlist_only]);
      return tlv(
        "mupd",
        &[ok, number("musr", state.revision), setting].concat(),
      );
    }

    let since = asked.split_once("&delta=").map(|(_, n)| n.parse().unwrap());
    let list = |rows: Vec<Vec<u8>>, gone: Vec<Vec<u8>>| {
      let parts = [
        ok.clone(),
        tlv("muty", &[since.is_some().into()]),
        number("mtco", rows.len() as u32),
        tlv("mudl", &gone.concat()),
        tlv("mlcl", &rows.concat()),
      ];

      tlv("adbs", &parts.concat())
    };

    if request.contains("/items") {
      let new = |id: &Vec<u8>| {
        since.is_none_or(|had: u32| state.changed.get(id).is_some_and(|at| *at > had))
      };
      let rows = state.songs.iter().filter(|s| new(&s[0].1)).map(|song| {
        let fields: Vec<Vec<u8>> = song.iter().map(|(code, v)| tlv(code, v)).collect();
        tlv("mlit", &fields.concat())
      });
      let gone = state.gone.iter();
      let gone = gone.filter(|(_, at)| since.is_some_and(|had| *at > had));

      return list(
        rows.collect(),
        gone.map(|(id, _)| tlv("miid", id)).collect(),
      );
    }

    if request.contains("groupType=albums") {
      let album = [
        tlv("ajAi", b"l.1"),
        tlv("asal", b"Alb"),
        tlv("aels", &[state.album]),
      ];

      return list(vec![tlv("mlit", &album.concat())], vec![]);
    }

    if request.contains("groupType=artists") {
      let artist = [tlv("arid", b"r.1"), tlv("asar", b"A")];
      return list(vec![tlv("mlit", &artist.concat())], vec![]);
    }

    if request.contains("/containers") {
      if state.mix.is_empty() {
        return list(vec![], vec![]);
      }

      let songs = state.mix.iter().map(|id| {
        let id = number("miid", (*id).into());
        tlv("mlit", &id)
      });
      let songs = [
        number("mtco", state.mix.len() as u32),
        tlv("mlcl", &songs.collect::<Vec<_>>().concat()),
      ];
      let fields = [
        number("miid", 100),
        tlv("minm", b"Mix"),
        tlv("aePK", &[1]),
        tlv("ajPE", &[1]),
        tlv("apso", &songs.concat()),
      ];

      return list(vec![tlv("mlit", &fields.concat())], vec![]);
    }

    if request.contains("/pins") {
      let pins = state.pins.iter().map(|(kind, tap)| {
        let id = match kind {
          7 => tlv("ajAi", b"l.1"),
          _ => tlv("arid", b"r.1"),
        };
        tlv(
          "mlit",
          &[id, tlv("mikd", &[*kind]), number("ajtp", (*tap).into())].concat(),
        )
      });
      let count = number("mtco", state.pins.len() as u32);
      let pins = tlv("mbcl", &pins.collect::<Vec<_>>().concat());

      return tlv("ajnr", &[ok, count, number("mmtc", 6), pins].concat());
    }

    if let Some(ask) = asked.split_once("/extra_data/").map(|(_, ask)| ask) {
      let (code, name) = match ask {
        "cloud-artwork-info" => ("aeCT", "full-url"),
        _ => ("aeCt", "text-url"),
      };
      let wanted = elements(&elements(body)[0].1);
      let rows = elements(&wanted[1].1).into_iter().filter_map(|(_, id)| {
        let song = state.songs.iter().find(|s| s[0].1 == id).unwrap();
        let (_, token) = song.iter().find(|(c, _)| c == code).unwrap();
        let token = String::from_utf8(token.clone()).unwrap();
        state.files.get(&token)?;
        let address = format!("{}/blob/{token}?SECRET", self.url);
        let named = [
          tlv("mdky", name.as_bytes()),
          tlv("mdvl", address.as_bytes()),
        ];
        let fields = [tlv("miid", &id), tlv("mdcl", &named.concat())];

        Some(tlv("mlit", &fields.concat()))
      });

      return list(rows.collect(), vec![]);
    }

    if let Some(file) = asked.strip_prefix("/blob/") {
      return state.files[file.trim_end_matches("?SECRET")].clone();
    }

    // The catalog has a music video 700 and a song 701.
    if let Some(ask) = asked.strip_prefix("/lookup?id=") {
      let kind = if ask.starts_with("700") {
        "music-video"
      } else {
        "song"
      };
      let id = &ask[..3];

      return format!(r#"{{"results":[{{"kind":"{kind}","trackId":{id},"trackName":"Clip"}}]}}"#)
        .into();
    }

    if request.contains("/cloud-add") {
      let wanted = elements(&elements(body)[0].1);
      let (_, wanted) = wanted.iter().find(|(code, _)| code == "mida").unwrap();

      if elements(wanted)[0].0 == "miid" {
        return state.move_songs(elements(wanted), false);
      }

      let id: u64 = String::from_utf8(elements(wanted)[0].1.clone())
        .unwrap()
        .parse()
        .unwrap();

      state.revision += 1;
      let (new, revision) = (900u32.to_be_bytes().to_vec(), state.revision);
      state.changed.insert(new.clone(), revision);
      state.songs.push(vec![
        ("miid".into(), new),
        ("minm".into(), b"Clip".to_vec()),
        ("asar".into(), b"A".to_vec()),
        ("arid".into(), b"r.1".to_vec()),
        ("ajAi".into(), b"l.z-900".to_vec()),
        ("aeCM".into(), vec![8]),
        ("ajsa".into(), id.to_be_bytes().to_vec()),
        (
          "aeMk".into(),
          if id == 700 { 32u32 } else { 1 }.to_be_bytes().to_vec(),
        ),
      ]);

      return tlv("ajCA", &[ok, number("musr", revision)].concat());
    }

    assert!(request.contains("/edit"), "unexpected request: {request}");
    let mut answers = Vec::new();
    let mut loved = false;
    let next = state.revision + 1;
    let parts = elements(&elements(body)[0].1);

    if let Some((_, pin)) = parts.iter().find(|(code, _)| code == "mbcl") {
      let (command, fields) = elements(pin).remove(0);
      let fields: HashMap<String, Vec<u8>> = elements(&fields).into_iter().collect();
      let kind = fields["mikd"][0];
      let tap = fields.get("ajtp").map_or(0, |t| t[3]);

      match command.as_str() {
        "ajna" => state.pins.push((kind, tap)),
        "ajnd" => state.pins.retain(|p| p.0 != kind),
        other => panic!("{other}"),
      }

      answers = tlv("mlit", &ok);
    }

    let kind = parts.iter().find(|(code, _)| code == "mikd");

    if let Some((_, item)) = parts.iter().find(|(code, _)| code == "mlcl")
      && kind.is_some_and(|(_, kind)| kind[..] == [7])
    {
      state.album = elements(&elements(item)[0].1)[1].1[0];
      state.revision = next;
      let revision = number("musr", next);

      return tlv("mebp", &[ok, revision].concat());
    }

    if let Some((_, ids)) = parts.iter().find(|(code, _)| code == "mida") {
      // 0 would delete them wherever they are.
      if parts.contains(&("ajDM".into(), vec![0, 0, 0, 1])) {
        return state.move_songs(elements(ids), true);
      }

      for (_, id) in elements(ids) {
        state.songs.retain(|s| s[0].1 != id);
        state.gone.push((id, next));
      }
    }

    for (code, list) in parts {
      for (_, item) in elements(&list).iter().filter(|_| code == "mlcl") {
        let fields = elements(item);
        let song = state
          .songs
          .iter_mut()
          .find(|s| s[0].1 == fields[0].1)
          .unwrap();

        for (code, value) in &fields[1..] {
          let mut value = value.clone();

          if code == "aels" {
            loved = true;
            // Neither loved nor disliked is a 1, whatever was sent.
            value[0] = value[0].max(1);
          }

          song.retain(|(c, _)| c != code);
          song.push((code.clone(), value));
        }

        state.changed.insert(fields[0].1.clone(), next);

        answers.extend(tlv(
          "mlit",
          &[tlv("miid", &fields[0].1), ok.clone()].concat(),
        ));
      }
    }

    // As the real server counts an edit of love.
    state.revision += if loved { 3 } else { 1 };
    state.edits += 1;
    let revision = number("musr", state.revision);

    let edits = state.edits;
    for (_, song, code, value) in state.others.clone().iter().filter(|o| o.0 == edits) {
      state.set(*song, code, value);
    }

    tlv("mebp", &[ok, revision, tlv("mlcl", &answers)].concat())
  }

  fn client(&self) -> Client {
    let mut endpoints = Endpoints::default();
    endpoints.library = self.url.clone();
    endpoints.catalog = self.url.clone();

    Client::builder(Stamp)
      .history(&self.history)
      .pause(Duration::ZERO)
      .batch_size(1)
      .endpoints(endpoints)
      .build()
      .unwrap()
  }

  fn edits(&self) -> usize {
    self.state.lock().unwrap().edits
  }

  /// What was asked for since the last time.
  fn asked(&self) -> Vec<String> {
    std::mem::take(&mut self.state.lock().unwrap().asked)
  }

  /// Set a field of a song as another device would.
  fn set(&self, song: usize, code: &str, value: &[u8]) {
    self.state.lock().unwrap().set(song, code, value);
  }

  fn delete(&self, song: usize) {
    let mut state = self.state.lock().unwrap();
    state.revision += 1;
    let id = state.songs.remove(song)[0].1.clone();
    let revision = state.revision;
    state.gone.push((id, revision));
  }

  /// A folder for this test that is not there yet.
  fn folder(&self, name: &str) -> PathBuf {
    let dir = self.history.with_file_name(format!(
      "{}-{name}",
      self.history.file_name().unwrap().display()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
  }
}

/// Signs everything the same way.
struct Stamp;

impl Signer for Stamp {
  fn sign(
    &self,
    _method: &str,
    _url: &str,
    _body: &[u8],
  ) -> Result<Headers, Box<dyn Error + Send + Sync>> {
    Ok(Headers::from([(
      "X-Apple-ActionSignature".into(),
      "signed".into(),
    )]))
  }
}

fn years(library: &Library) -> Vec<Value> {
  library.songs().iter().map(|s| s.get(Field::Year)).collect()
}

fn ids(library: &Library) -> Vec<SongId> {
  library.songs().iter().map(|s| s.id).collect()
}

#[tokio::test]
async fn an_edit_is_planned_sent_and_taken_back() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let library = client.library().await.unwrap();

  let edit = Edit::new().set(Field::Year, 1995);
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();
  assert_eq!(plan.changes().len(), 2);
  assert_eq!(plan.changes()[0].to_string(), r#"One: year "" -> "1995""#);
  assert_eq!(apple.edits(), 0, "a plan sends nothing");

  let seen = Arc::new(Mutex::new(Vec::new()));
  let watch = seen.clone();
  let outcome = client
    .apply_with(plan, move |p: Progress| {
      watch.lock().unwrap().push((p.stage, p.done))
    })
    .await
    .unwrap();
  let run = outcome.run().unwrap();

  let edited = client.library().await.unwrap();
  assert_eq!(years(&edited), [Value::Number(1995), Value::Number(1995)]);
  assert_eq!(
    seen.lock().unwrap()[..],
    [0, 1, 2].map(|n| (Stage::Editing, n))
  );
  assert_eq!(library.differences(&edited).unwrap().len(), 2);

  let record = client.history().run(run).unwrap();
  assert!(record.can_undo() && !record.can_resume());
  assert!(record.writes.iter().all(|w| w.state == State::Confirmed));
  let before = client.history().before(run).unwrap();
  assert_eq!(before.songs(), library.songs());

  // One write, then the rest of the run.
  let undo = client.undo(Undo::run(run).only(2)).await.unwrap();
  assert_eq!(undo.changes().len(), 1);
  client.apply(undo).await.unwrap();
  let undo = client.undo(run).await.unwrap();
  assert_eq!(undo.changes().len(), 1);
  client.apply(undo).await.unwrap();

  let back = client.library().await.unwrap();
  assert_eq!(years(&back), [Value::Empty, Value::Empty]);
  assert!(!client.history().run(run).unwrap().can_undo());
  assert!(client.undo(run).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_edit_goes_on_around_what_others_change() {
  let apple = Apple::new(&["One", "Two", "Three", "Four"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new()
    .set(Field::Genre, "Rap")
    .set(Field::Year, "2009");
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();

  // Before the first request, and between the second and the third.
  apple.set(0, "asgn", b"Theirs");
  apple.set(1, "ascm", b"theirs");
  apple.state.lock().unwrap().others = vec![(2, 2, "asgn", b"Rock"), (2, 3, "ascm", b"theirs")];

  let outcome = client.apply(plan).await.unwrap();
  let skipped: Vec<_> = outcome.skipped.iter().collect();
  assert_eq!(skipped.len(), 2, "{skipped:?}");
  assert_eq!(
    (&*skipped[0].change.title, &*skipped[0].change.what),
    ("One", "genre")
  );
  assert_eq!(
    (&*skipped[1].change.title, &*skipped[1].change.what),
    ("Three", "genre")
  );
  assert_eq!(
    skipped[1].why,
    r#"someone else has just changed it to "Rock""#
  );

  let now = client.library().await.unwrap();
  let genres = |library: &Library| -> Vec<String> {
    library.songs().iter().map(|s| s.genre.clone()).collect()
  };
  assert_eq!(genres(&now), ["Theirs", "Rap", "Rock", "Rap"]);
  assert_eq!(years(&now), vec![Value::Number(2009); 4]);

  // The one that was found out before the run is no part of it.
  let run = outcome.run().unwrap();
  let record = client.history().run(run).unwrap();
  assert_eq!(record.writes.len(), 7);
  assert_eq!(record.writes[3].state, State::LeftAlone);
  assert!(record.can_undo() && !record.can_resume());

  let undo = client.undo(run).await.unwrap();
  assert_eq!((undo.changes().len(), undo.skipped().len()), (6, 0));
  client.apply(undo).await.unwrap();
  let back = client.library().await.unwrap();
  assert_eq!(genres(&back), ["Theirs", "", "Rock", ""]);
}

#[tokio::test]
async fn a_love_goes_on_around_what_others_change() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let love = |song: usize| {
    let item = Item::Song(library.songs()[song].id);
    client.plan(&library).love(item, Love::Loved).unwrap()
  };
  let (one, two) = (love(0), love(1));
  apple.set(0, "aels", &[3]);

  let outcome = client.apply(one).await.unwrap();
  assert_eq!((outcome.skipped.len(), outcome.runs.len()), (1, 0));
  let outcome = client.apply(two).await.unwrap();
  assert_eq!((outcome.skipped.len(), outcome.runs.len()), (0, 1));

  let now = client.library().await.unwrap();
  let loves: Vec<Love> = now.songs().iter().map(|s| s.love).collect();
  assert_eq!(loves, [Love::Disliked, Love::Loved]);
}

#[tokio::test]
async fn new_names_stop_when_others_change_something() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Artist, "Me");
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();
  apple.state.lock().unwrap().others = vec![(1, 1, "ascm", b"theirs")];

  let e = client.apply(plan.accept(Risk::MayLink)).await.unwrap_err();

  assert_eq!((e.kind(), apple.edits()), (ErrorKind::Changed, 1));
  assert!(client.history().run(e.run().unwrap()).unwrap().can_resume());
}

#[tokio::test]
async fn a_plan_for_an_older_library_is_not_sent() {
  let apple = Apple::new(&["One"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let id = library.songs()[0].id;
  let plan = client.plan(&library).delete_song(id).unwrap();
  let plan = plan.accept(Risk::Permanent);

  apple.set(0, "ascm", b"theirs");
  let e = client.apply(plan).await.unwrap_err();

  assert_eq!(e.kind(), ErrorKind::Changed);
  assert!(e.run().is_none());
  assert_eq!(apple.edits(), 0);
  assert!(client.history().runs().is_empty());
}

#[tokio::test]
async fn a_new_revision_with_the_same_content_does_not_matter() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let (one, two) = (library.songs()[0].id, library.songs()[1].id);
  let edit = Edit::new().set(Field::Genre, "Rap");
  let plan = client.plan(&library).edit([one], &edit).unwrap();

  apple.state.lock().unwrap().revision += 1;
  client.apply(plan).await.unwrap();

  let library = client.refresh(&library).await.unwrap();
  assert_eq!(library.song(one).unwrap().genre, "Rap");
  let plan = client.plan(&library).delete_song(two).unwrap();

  apple.state.lock().unwrap().revision += 1;
  client.apply(plan.accept(Risk::Permanent)).await.unwrap();

  let library = client.refresh(&library).await.unwrap();
  assert_eq!(ids(&library), [one]);
}

#[tokio::test]
async fn a_risk_has_to_be_accepted() {
  let apple = Apple::new(&["One"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Album, "Other");
  let plan = || client.plan(&library).edit(ids(&library), &edit).unwrap();

  assert_eq!(plan().risks(), [Risk::MayLink]);
  let e = client.apply(plan()).await.unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Refused);
  let e = client.apply(plan().accept(Risk::Public)).await.unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Refused);
  assert_eq!(apple.edits(), 0);

  client.apply(plan().accept(Risk::MayLink)).await.unwrap();
  assert_eq!(apple.edits(), 1);
}

#[tokio::test]
async fn a_run_that_was_stopped_goes_on() {
  let apple = Apple::new(&["One", "Two", "Three"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Year, "2009");
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();

  let outcome = client.apply(plan.max_requests(1)).await.unwrap();
  let run = outcome.run().unwrap();
  assert_eq!((outcome.remaining, apple.edits()), (2, 1));
  let record = client.history().run(run).unwrap();
  assert!(record.can_resume());
  assert_eq!(record.writes[2].state, State::Waiting);

  let rest = client.resume(run).await.unwrap();
  assert_eq!(rest.changes().len(), 2);
  let outcome = client.apply(rest).await.unwrap();

  assert_eq!((outcome.run(), outcome.remaining), (Some(run), 0));
  assert!(!client.history().run(run).unwrap().can_resume());
  assert_eq!(
    years(&client.library().await.unwrap()),
    vec![Value::Number(2009); 3]
  );
}

#[tokio::test]
async fn loving_songs_counts_as_more_than_one_change() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Love, Love::Loved);
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();

  let outcome = client.apply(plan).await.unwrap();
  let loved = client.library().await.unwrap();
  assert!(loved.songs().iter().all(|s| s.love == Love::Loved));

  let undo = client.undo(outcome.run().unwrap()).await.unwrap();
  client.apply(undo).await.unwrap();
  let back = client.library().await.unwrap();
  assert!(back.songs().iter().all(|s| s.love == Love::Neither));
  assert!(library.differences(&back).unwrap().is_empty());

  let none = Edit::new().set(Field::Love, Love::Neither);
  let plan = client.plan(&back).edit(ids(&back), &none).unwrap();
  assert!(plan.is_empty());
}

#[tokio::test]
async fn a_write_ends_well_although_nobody_waits_for_it() {
  let apple = Apple::new(&["One"]);
  apple.state.lock().unwrap().delay = Duration::from_millis(300);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Year, 1995);
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();

  let waited = tokio::time::timeout(Duration::from_millis(150), client.apply(plan)).await;
  assert!(waited.is_err(), "it should still be going");
  let history = client.history();
  drop(client);

  for _ in 0..50 {
    tokio::time::sleep(Duration::from_millis(100)).await;

    if history.runs()[0].writes[0].state == State::Confirmed {
      return;
    }
  }

  panic!("{:?}", history.runs());
}

#[tokio::test]
async fn what_makes_no_sense_is_refused_before_anything_is_sent() {
  let apple = Apple::new(&["One"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let plan = |song: u32, edit: Edit| {
    let plan = client.plan(&library).edit([SongId(song)], &edit);
    plan.unwrap_err().kind()
  };

  assert_eq!(plan(11, Edit::new()), ErrorKind::Invalid);
  assert_eq!(
    plan(11, Edit::new().set(Field::Year, "soon")),
    ErrorKind::Invalid
  );
  assert_eq!(
    plan(11, Edit::new().clear(Field::Title)),
    ErrorKind::Invalid
  );
  assert_eq!(
    plan(99, Edit::new().set(Field::Year, 1)),
    ErrorKind::NotFound
  );

  let missing = client.undo("20200101-000000".parse::<amlib::RunId>().unwrap());
  assert_eq!(missing.await.unwrap_err().kind(), ErrorKind::NotFound);

  // Covers need an identity, which this client has none of.
  let png = amlib::Image::from_bytes(*b"\x89PNG\r\n\x1a\n").unwrap();
  let cover = client.plan(&library).set_cover([SongId(11)], &png);
  assert_eq!(cover.unwrap_err().kind(), ErrorKind::Invalid);
}

#[tokio::test]
async fn only_what_changed_is_read_again() {
  let apple = Apple::new(&["One", "Two", "Three"]);
  let client = apple.client();
  let copy = apple.folder("copy");
  let library = client.library().await.unwrap();
  library.save(&copy).unwrap();
  assert_eq!(apple.asked().len(), 7);

  let same = client.refresh(&library).await.unwrap();
  assert_eq!(apple.asked().len(), 1, "one question if nothing changed");
  assert_eq!(same.revision(), library.revision());

  apple.set(1, "minm", b"New");
  apple.delete(0);
  let now = client.refresh(&library).await.unwrap();
  let asked = apple.asked();
  assert!(
    asked[1].ends_with("&revision-number=7&delta=5"),
    "{asked:?}"
  );
  assert_eq!(
    library.differences(&now).unwrap(),
    ["gone: 11 One — A", r#"12 Two — A: title: "Two" -> "New""#]
  );
  assert_eq!(now.songs(), client.library().await.unwrap().songs());
  assert_eq!(now.read_whole(), library.read_whole());

  // The same from a copy on disk, which nothing can be planned from before.
  let edit = Edit::new().set(Field::Year, 1995);
  let saved = Library::open(&copy).unwrap();
  let e = client.plan(&saved).edit([SongId(12)], &edit).unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Invalid);
  let fresh = client.refresh(&saved).await.unwrap();
  assert_eq!(fresh.songs(), now.songs());
  assert!(client.plan(&fresh).edit([SongId(12)], &edit).is_ok());

  // In place of the old copy, and not over anything else.
  fresh.save(&copy).unwrap();
  assert_eq!(Library::open(&copy).unwrap().songs(), now.songs());
  std::fs::write(copy.join("mine.txt"), "x").unwrap();
  assert_eq!(fresh.save(&copy).unwrap_err().kind(), ErrorKind::Storage);

  apple.state.lock().unwrap().revision = 2;
  let e = client.refresh(&fresh).await.unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Invalid, "that is another account");
}

#[tokio::test]
async fn a_save_that_broke_off_is_noticed() {
  let apple = Apple::new(&["One"]);
  let library = apple.client().library().await.unwrap();
  let copy = apple.folder("copy");
  library.save(&copy).unwrap();
  std::fs::write(copy.join("saving"), "").unwrap();

  assert_eq!(Library::open(&copy).unwrap_err().kind(), ErrorKind::Storage);
  library.save(&copy).unwrap();
  assert!(Library::open(&copy).is_ok());
}

#[tokio::test]
async fn a_watch_tells_of_changes() {
  let apple = Apple::new(&["One"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let mut watch = client
    .watch(library)
    .every(Duration::from_millis(20))
    .whole_every(Duration::from_secs(3600));

  let nothing = tokio::time::timeout(Duration::from_millis(200), watch.next()).await;
  assert!(nothing.is_err());

  apple.set(0, "minm", b"New");
  assert_eq!(watch.next().await.unwrap().songs()[0].title, "New");

  // Without a new revision only a look at everything finds it.
  let timed = ("ajTS".into(), vec![1]);
  apple.state.lock().unwrap().songs[0].push(timed);
  let nothing = tokio::time::timeout(Duration::from_millis(200), watch.next()).await;
  assert!(nothing.is_err());

  let old = watch.library().clone();
  let mut watch = watch.whole_every(Duration::ZERO);
  let now = watch.next().await.unwrap();
  assert_eq!(old.differences(&now).unwrap().len(), 1);
  assert!(now.read_whole() > old.read_whole());
}

#[tokio::test]
async fn loves_and_pins_go_back_to_what_was_saved() {
  let apple = Apple::new(&["One", "Two"]);
  let client = apple.client();
  let song = SongId(11);
  let (album, artist) = (Item::Album(song), Item::Artist(song));

  let library = client.library().await.unwrap();
  let pin = PinAction::Pin(Some(Tap::Play));
  let plan = client.plan(&library).pin(album, pin).unwrap();
  client.apply(plan).await.unwrap();
  let library = client.refresh(&library).await.unwrap();
  assert_eq!(library.love(album), Some(Love::Neither));
  let copy = apple.folder("copy");
  library.save(&copy).unwrap();

  let mut now = library.clone();
  for (item, love) in [(album, Love::Loved), (Item::Song(song), Love::Disliked)] {
    let plan = client.plan(&now).love(item, love).unwrap();
    assert_eq!(plan.changes()[0].item, Some(item));
    client.apply(plan).await.unwrap();
    now = client.refresh(&now).await.unwrap();
    assert_eq!(now.love(item), Some(love));
  }
  for (item, action) in [(album, PinAction::Unpin), (artist, PinAction::Pin(None))] {
    let plan = client.plan(&now).pin(item, action).unwrap();
    client.apply(plan).await.unwrap();
    now = client.refresh(&now).await.unwrap();
  }
  assert_eq!(now.pins().unwrap()[0].item, Some(artist));
  // When a song was loved is a field of its own, which cannot be put back.
  let differences = |a: &Library, b: &Library| -> Vec<String> {
    let all = a.differences(b).unwrap().into_iter();
    all.filter(|d| !d.contains("date loved")).collect()
  };
  let changed = differences(&library, &now);
  assert!(changed.contains(&r#"album "Alb": neither -> loved"#.into()));
  assert_eq!(changed.len(), 3, "{changed:?}");

  let saved = Library::open(&copy).unwrap();
  let plan = client.plan(&now).restore_marks(&saved).unwrap();
  assert_eq!(plan.changes().len(), 3, "{plan}");
  let outcome = client.apply(plan).await.unwrap();
  let back = client.refresh(&now).await.unwrap();
  assert_eq!(differences(&saved, &back), [""; 0]);
  assert!(client.plan(&back).restore_marks(&saved).unwrap().is_empty());

  // It was one run, and one undo takes it back.
  assert_eq!(outcome.runs.len(), 1);
  let undo = client.undo(outcome.run().unwrap()).await.unwrap();
  assert_eq!(undo.changes().len(), 3);
  client.apply(undo).await.unwrap();
  let again = client.refresh(&back).await.unwrap();
  assert_eq!(differences(&now, &again), [""; 0]);

  // What was changed since stays, and what is gone is named.
  let plan = client.plan(&again).love(album, Love::Disliked).unwrap();
  client.apply(plan).await.unwrap();
  let undo = client.undo(outcome.run().unwrap()).await.unwrap();
  assert_eq!((undo.changes().len(), undo.skipped().len()), (0, 1));

  apple.delete(0);
  let now = client.refresh(&again).await.unwrap();
  let plan = client.plan(&now).restore_marks(&again).unwrap();
  assert_eq!(plan.skipped()[0].change.title, "One");

  // The library before a run has no loves of albums.
  let before = client.history().before(outcome.run().unwrap()).unwrap();
  assert_eq!((before.love(album), before.pins()), (None, None));
  let e = client.plan(&now).restore_marks(&before).unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Invalid);
}

#[tokio::test]
async fn a_backup_has_the_files_of_ones_own() {
  let apple = Apple::new(&["One", "Two", "Three"]);
  let client = apple.client();
  let (cover, words) = (b"\xff\xd8\xff cover".to_vec(), b"One line\n".to_vec());
  let hash = |bytes: &[u8]| {
    let sum = ring::digest::digest(&ring::digest::SHA256, bytes);
    let hex: Vec<String> = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    hex.concat()
  };
  let (jpg, txt, lost) = (hash(&cover), hash(&words), "ab".repeat(32));

  apple.set(0, "aeCT", jpg.as_bytes());
  apple.set(1, "aeCT", jpg.as_bytes());
  apple.set(1, "aeCt", txt.as_bytes());
  apple.set(2, "aeCT", b"Music122/v4/x.jpg");
  let put = |name: &str, file: &[u8]| {
    let mut state = apple.state.lock().unwrap();
    state.files.insert(name.into(), file.into());
  };
  put(&jpg, &cover);
  put(&txt, &words);

  let library = client.library().await.unwrap();
  let song = library.song(SongId(12)).unwrap();
  assert_eq!(song.cover, Cover::Own(jpg.clone()));
  assert_eq!(song.lyrics.as_ref(), Some(&txt));

  let dir = apple.folder("backup");
  let backup = client.backup(&library, &dir).await.unwrap();
  assert_eq!((backup.covers, backup.lyrics), (1, 1));
  assert!(backup.missing.is_empty());
  let read = |name: String| std::fs::read(dir.join(name)).unwrap();
  assert_eq!(read(format!("covers/{jpg}.jpg")), cover);
  assert_eq!(read(format!("lyrics/{txt}.txt")), words);
  assert_eq!(Library::open(&dir).unwrap().songs(), library.songs());

  let e = client.backup(&library, &dir).await.unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Storage, "only into a new folder");

  // A file that is not what was sent, and one that Apple does not give.
  put(&jpg, b"other");
  apple.set(2, "aeCt", lost.as_bytes());
  let library = client.refresh(&library).await.unwrap();
  let backup = client.backup(&library, apple.folder("second")).await;
  let backup = backup.unwrap();
  let missing: Vec<u32> = backup.missing.iter().map(|m| m.song.0).collect();
  assert_eq!(
    (backup.covers, backup.lyrics, &missing[..]),
    (0, 1, &[11, 13][..])
  );
  assert!(!format!("{backup:?}").contains("SECRET"));
}

#[tokio::test]
async fn a_smart_playlist_says_what_fits() {
  let apple = Apple::new(&["One", "Two"]);
  apple.set(1, "asyr", &1995u16.to_be_bytes());
  let client = apple.client();
  let library = client.library().await.unwrap();
  let year = |from, to| Rule::Number(NumberField::Year, NumberMatch::Between(from, to));
  let rules = SmartRules::all([year(1990, 1999)]).limit(5, Pick::Random);

  let songs = library.matching(&rules).unwrap();
  assert_eq!(songs.iter().map(|s| s.id.0).collect::<Vec<_>>(), [12]);

  let new = NewPlaylist::smart("Nineties", rules);
  let plan = client.plan(&library).create_playlist(new).unwrap();
  assert_eq!(
    plan.notes(),
    ["1 of 2 songs fit these rules now, and each device picks up to 5 of them by itself"]
  );

  let bad = SmartRules::all([year(9, 5)]);
  let e = library.matching(&bad).unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Invalid);
}

#[tokio::test]
async fn a_music_video_comes_and_goes_and_is_not_changed() {
  let apple = Apple::new(&["Clip"]);
  let client = apple.client();
  let before = client.library().await.unwrap();

  for wrong in [CatalogItem::Song(700), CatalogItem::MusicVideo(701)] {
    let e = client.plan(&before).add(wrong).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Invalid, "{e}");
  }

  let plan = client
    .plan(&before)
    .add(CatalogItem::MusicVideo(700))
    .await
    .unwrap();
  let added = client.apply(plan).await.unwrap();
  let library = client.refresh(&before).await.unwrap();
  let video = library.songs().iter().find(|s| s.music_video).unwrap();

  assert_eq!((library.songs().len(), video.catalog_song), (2, Some(700)));
  assert!(library.duplicates().is_empty());

  let planner = client.plan(&library);
  let year = Edit::new().set(Field::Year, 1999);
  let song = Item::Song(video.id);

  for refused in [
    planner.edit(ids(&library), &year),
    planner.remove_cover([video.id]),
    planner.love(song, Love::Loved),
    planner.pin(song, PinAction::Pin(None)),
  ] {
    let e = refused.unwrap_err();
    assert!(e.to_string().contains("is a music video"), "{e}");
  }
  assert_eq!(apple.edits(), 0);

  let undo = client.undo(added.run().unwrap()).await.unwrap();
  client.apply(undo).await.unwrap();
  let after = client.refresh(&library).await.unwrap();

  assert_eq!(ids(&after), ids(&before));
}

#[tokio::test]
async fn songs_leave_the_library_and_come_back() {
  let apple = Apple::new(&["One", "Two"]);
  apple.state.lock().unwrap().mix = vec![11];
  let client = apple.client();
  let library = client.library().await.unwrap();
  let planner = client.plan(&library);
  let one = SongId(11);
  let only = |library: &Library| library.song(one).unwrap().only_in_playlists;

  // Apple deletes a song that no playlist has.
  let e = planner.take_out_of_library([SongId(12)]).await.unwrap_err();
  assert_eq!(e.kind(), ErrorKind::Invalid, "{e}");

  apple.state.lock().unwrap().playlist_only = 1;
  let e = planner.take_out_of_library([one]).await.unwrap_err();
  assert!(e.to_string().contains("setting in Music"), "{e}");
  apple.state.lock().unwrap().playlist_only = 2;

  let plan = planner.take_out_of_library([one]).await.unwrap();
  assert_eq!((plan.changes().len(), plan.notes().len()), (1, 1));
  let moved = client.apply(plan).await.unwrap();
  let out = client.refresh(&library).await.unwrap();
  assert!(only(&out));

  let planner = client.plan(&out);
  assert!(planner.take_out_of_library([one]).await.unwrap().is_empty());
  let risky = planner.delete_playlist(PlaylistId(100)).unwrap();
  assert!(risky.risks().contains(&Risk::LosesSongs));

  let undo = client.undo(moved.run().unwrap()).await.unwrap();
  let undone = client.apply(undo).await.unwrap();
  assert!(!only(&client.library().await.unwrap()));

  let again = client.undo(undone.run().unwrap()).await.unwrap();
  client.apply(again).await.unwrap();
  let out = client.library().await.unwrap();
  assert!(only(&out));

  let back = client.plan(&out).put_into_library([one]).unwrap();
  assert!(back.notes().is_empty());
  client.apply(back).await.unwrap();
  assert!(!only(&client.library().await.unwrap()));
}
