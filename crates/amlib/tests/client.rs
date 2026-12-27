//! The public API against a small server that behaves like Apple's, as far as edits of songs go.

use amlib::{
  Client, Edit, Endpoints, ErrorKind, Field, Headers, Library, Love, Progress, Risk, Signer,
  SongId, Stage, State, Undo, Value,
};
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
  edits: usize,
  /// How long to think about an edit.
  delay: Duration,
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
          ("aeCM".into(), vec![3]),
        ]
      })
      .collect();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let apple = Self {
      state: Arc::new(Mutex::new(Shelf {
        revision: 5,
        songs,
        edits: 0,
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
    assert!(signed, "every request has to be signed: {first}");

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

    if request.contains("/update") {
      return tlv("mupd", &[ok, number("musr", state.revision)].concat());
    }

    if request.contains("/items") {
      let rows = state.songs.iter().map(|song| {
        let fields: Vec<Vec<u8>> = song.iter().map(|(code, v)| tlv(code, v)).collect();
        tlv("mlit", &fields.concat())
      });
      let rows = tlv("mlcl", &rows.collect::<Vec<_>>().concat());

      return tlv("adbs", &[ok, rows].concat());
    }

    if request.contains("/containers") || request.contains("/groups") {
      return tlv("aply", &[ok, number("mtco", 0), tlv("mlcl", b"")].concat());
    }

    assert!(request.contains("/edit"), "unexpected request: {request}");
    let mut answers = Vec::new();
    let mut loved = false;

    for (code, list) in elements(&elements(body)[0].1) {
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

    tlv("mebp", &[ok, revision, tlv("mlcl", &answers)].concat())
  }

  fn client(&self) -> Client {
    let mut endpoints = Endpoints::default();
    endpoints.library = self.url.clone();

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
async fn a_plan_for_an_older_library_is_not_sent() {
  let apple = Apple::new(&["One"]);
  let client = apple.client();
  let library = client.library().await.unwrap();
  let edit = Edit::new().set(Field::Genre, "Rap");
  let plan = client.plan(&library).edit(ids(&library), &edit).unwrap();

  apple.state.lock().unwrap().revision += 1;
  let e = client.apply(plan).await.unwrap_err();

  assert_eq!(e.kind(), ErrorKind::Changed);
  assert!(e.run().is_none());
  assert_eq!(apple.edits(), 0);
  assert!(client.history().runs().is_empty());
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
