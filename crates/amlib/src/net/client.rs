//! HTTP client for the store DAAP endpoints.
//!
//! CONFIRMED from the validated capture:
//!   * base   <https://librarydaap.itunes.apple.com/WebObjects/MZDaap.woa/daap>
//!   * edit   POST {base}/databases/{db}/edit        body = mebs { ... }
//!   * reply  mebp { mstt; musr=<rev+1>; mlcl{ mlit{ miid; mstt } } }
//!
//! Every request to this (music) host is mescal-signed — both the `/edit` POST and the
//! `/items` revision pull (the lib gate is `shouldMescalSignRequestsForMusicURL`). So we
//! sign each request through a `Signer`. The signature is
//! request- and time-bound, so it is produced per call, not reused.
//!
//! Reads use the Android client's shape (GET with a query string), confirmed live:
//!   * revision  GET {base}/update?revision-number=0
//!   * tracks    GET {base}/databases/{db}/items?meta=all[&dmap.paginationtoken=…]

use crate::error::fault;
use crate::plan::{Progress, Stage};
use crate::signer::Signing;
use crate::wire::body;
use crate::wire::daap::{self, Node};
use anyhow::{Context, anyhow};
use reqwest::{Client, Url, redirect};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const DEFAULT_BASE: &str = "https://librarydaap.itunes.apple.com/WebObjects/MZDaap.woa/daap";

/// Cloud statuses (`aeCM`) that come with audio. The others are rejected, error, duplicate and the like.
const PURCHASED: u64 = 1;
const MATCHED: u64 = 2;
pub const UPLOADED: u64 = 3;
pub const SUBSCRIPTION: u64 = 8;

#[derive(PartialEq, Clone, Copy)]
pub struct Match {
  /// The catalog song's id (`ajsa`).
  pub song: u64,
  /// Our entry's rating (`ascr`): 0 none, 1 explicit, 2 clean.
  pub rating: u64,
}

/// One library track. `miid` doubles as SGCourier's `cloud-id`; `artwork_token` is `aeCT`.
#[derive(PartialEq, Clone)]
pub struct Track {
  pub miid: u32,
  pub title: String,
  pub artist: String,
  pub album: String,
  pub album_artist: String,
  pub artwork_token: String,
  /// Catalog album id (`aePI`), when the track is an Apple Music one.
  pub catalog_album: Option<u64>,
  /// Whether Apple has audio behind the entry. A song that was announced but not delivered is
  /// listed like any other, only without a cloud status (`aeCM`); others say what went wrong.
  pub has_audio: bool,
  /// Length in milliseconds.
  pub duration: u32,
  pub video: bool,
  /// Set when Apple plays a catalog song instead of a file of ours (`aeCM` = matched).
  pub matched: Option<Match>,
  /// The song's stars and the album's, each with who gave them. Only to tell whether they changed.
  stars: [u64; 4],
}

impl Track {
  /// Every track in a library listing.
  pub fn list(nodes: &[Node]) -> Vec<Track> {
    listed(nodes).into_iter().filter_map(Track::read).collect()
  }

  /// One entry of a listing.
  pub fn read(it: &[Node]) -> Option<Track> {
    let text = |code| daap::find_str(it, code).unwrap_or_default();

    Some(Track {
      miid: daap::find_u32(it, "miid")?,
      title: text("minm"),
      artist: text("asar"),
      album: text("asal"),
      album_artist: text("asaa"),
      artwork_token: text("aeCT"),
      catalog_album: Some(daap::find_u64(it, "aePI")).filter(|id| *id != 0),
      has_audio: matches!(
        daap::find_u64(it, "aeCM"),
        PURCHASED | MATCHED | UPLOADED | SUBSCRIPTION
      ),
      duration: daap::find_u32(it, "astm").unwrap_or(0),
      video: is_video(it),
      matched: (daap::find_u64(it, "aeCM") == MATCHED).then(|| Match {
        song: daap::find_u64(it, "ajsa"),
        rating: daap::find_u64(it, "ascr"),
      }),
      stars: ["asur", body::SONG_STATUS, "aslr", body::ALBUM_STATUS].map(|c| daap::find_u64(it, c)),
    })
  }

  /// This track as it was before, except that its audio may have arrived meanwhile.
  pub fn is_still(&self, before: &Track) -> bool {
    self == before
      || (self.has_audio
        && !before.has_audio
        && Track {
          has_audio: false,
          matched: None,
          ..self.clone()
        } == *before)
  }

  /// Custom artwork's token is the image's SHA-256; catalog artwork uses a path instead.
  pub fn has_custom_artwork(&self) -> bool {
    self.artwork_token.len() == 64 && self.artwork_token.bytes().all(|b| b.is_ascii_hexdigit())
  }
}

/// Whether an entry of the song list is a music video: bit 5 of its media kind [live].
pub fn is_video(row: &[Node]) -> bool {
  daap::find_u64(row, "aeMk") & 0x20 != 0
}

/// Whether a song was put into a playlist and never into the library. The server lists it like any
/// other, and drops it for good when its last playlist goes [live].
pub fn only_in_playlists(row: &[Node]) -> bool {
  daap::find_u64(row, "ajpo") == 1
    || daap::find_bytes(row, "asda").is_some_and(|b| b.iter().all(|x| *x == 0))
}

/// Changing a music video was never tried, so it is not done.
pub fn no_video(title: &str) -> anyhow::Error {
  fault!(
    Invalid,
    "{title:?} is a music video, which can only be added, put into playlists and deleted"
  )
}

/// The entries of a listing, each as its list of fields.
pub fn listed(nodes: &[Node]) -> Vec<&[Node]> {
  let mut items = Vec::new();
  daap::collect(nodes, "mlit", &mut items);
  items
}

/// One of the library's lists, and how to ask for it.
pub struct List {
  /// What is in it, for messages.
  pub name: &'static str,
  /// The file it is saved as.
  pub file: &'static str,
  ask: &'static str,
  /// The code of an entry's id.
  pub key: &'static str,
  /// The code its id has among those that are gone.
  pub gone: &'static str,
}

impl List {
  /// The way the Android client asks for them.
  pub const SONGS: List = List {
    name: "songs",
    file: "items.dmap",
    ask: "items?meta=all",
    key: "miid",
    gone: "miid",
  };

  /// Songs as the Android client asks for them, plus what the Windows client also wants: the smart
  /// playlists' rules and the folder each one is in.
  pub const PLAYLISTS: List = List {
    name: "playlists",
    file: "playlists.dmap",
    ask: "containers?meta=daap.playlistsongs,dmap.parentcontainerid,com.apple.itunes.playlist-kind,com.apple.itunes.playlist-data&supportedFeatures=1",
    key: "miid",
    gone: "miid",
  };

  /// The playlists with every field.
  pub const PLAYLISTS_WHOLE: List = List {
    file: "playlists-all.dmap",
    ask: "containers?meta=all&supportedFeatures=1",
    ..List::PLAYLISTS
  };

  /// The albums as the server puts songs together.
  pub const ALBUMS: List = List {
    name: "albums",
    file: "albums.dmap",
    ask: "groups?groupType=albums&meta=all",
    key: "ajAi",
    gone: "ajCI",
  };

  pub const ARTISTS: List = List {
    name: "artists",
    file: "artists.dmap",
    ask: "groups?groupType=artists&meta=all",
    key: "arid",
    gone: "ajCI",
  };
}

/// Who gets to hear how far a run has come.
pub type Watcher = Arc<dyn Fn(Progress) + Send + Sync>;

/// The one library an account has.
const DATABASE: u32 = 1;

#[derive(Clone)]
pub struct StoreClient {
  http: Client,
  base: String,
  signer: Signing,
  watcher: Option<Watcher>,
  /// The names of the runs begun so far.
  runs: Arc<Mutex<Vec<String>>>,
  /// What a person should know afterwards.
  warnings: Arc<Mutex<Vec<String>>>,
}

/// Signed requests carry account tokens, so they may only go to `https://*<suffix>`, or to
/// 127.0.0.1 when the configured `base` is itself a local mock.
pub fn check_url(url: &str, base: &str, suffix: &str) -> anyhow::Result<Url> {
  let u = Url::parse(url).with_context(|| "unparsable URL")?;
  let loopback = |u: &Url| u.host_str() == Some("127.0.0.1");
  let host = u.host_str().unwrap_or_default();

  if (loopback(&u) && loopback(&Url::parse(base)?))
    || (u.scheme() == "https" && host.ends_with(suffix))
  {
    Ok(u)
  } else {
    Err(anyhow!("refusing to contact unexpected host {host:?}"))
  }
}

/// Render a non-2xx response body for diagnostics. These error bodies are DAAP trees or
/// plain text from Apple's server (status codes, messages) — not credentials — so showing
/// them is safe and is the only way to tell a bad request from a rejected signature.
fn describe_error_body(bytes: &[u8]) -> String {
  if bytes.is_empty() {
    return "(empty body)".into();
  }

  // DAAP starts with a 4-char ASCII code + 4-byte length.
  let looks_daap = bytes.len() >= 8 && bytes[..4].iter().all(|b| b.is_ascii_alphabetic());
  if looks_daap {
    let mut tree = String::new();
    daap::dump(&daap::parse(bytes), 0, &mut tree);
    format!("[DAAP]\n{tree}")
  } else {
    let text: String = String::from_utf8_lossy(bytes).chars().take(600).collect();
    format!("[text, {} bytes]\n{text}", bytes.len())
  }
}

impl StoreClient {
  pub fn new(base: String, signer: Signing) -> anyhow::Result<Self> {
    check_url(&base, &base, ".itunes.apple.com").context("base URL")?;
    let http = Client::builder()
      .user_agent("Music/1.7.3") // generic client label; no personal data
      // reqwest strips Cookie on a cross-host redirect but not X-Token: never follow one.
      .redirect(redirect::Policy::none())
      .timeout(Duration::from_secs(60))
      .build()?;

    Ok(Self {
      http,
      base,
      signer,
      watcher: None,
      runs: Arc::default(),
      warnings: Arc::default(),
    })
  }

  /// The same client for one more task, which counts its own runs.
  pub fn task(&self, watcher: Option<Watcher>) -> Self {
    Self {
      watcher,
      runs: Arc::default(),
      warnings: Arc::default(),
      ..self.clone()
    }
  }

  /// Note that a run was begun or gone on with.
  pub fn began(&self, run: &str) {
    self.runs.lock().expect("no panic in here").push(run.into());
  }

  pub fn runs(&self) -> Vec<String> {
    self.runs.lock().expect("no panic in here").clone()
  }

  /// Something a person should know, although it went on.
  pub fn warn(&self, what: String) {
    log::warn!("{what}");
    self.warnings.lock().expect("no panic in here").push(what);
  }

  pub fn warnings(&self) -> Vec<String> {
    self.warnings.lock().expect("no panic in here").clone()
  }

  /// Say how far a run has come.
  pub fn progress(&self, stage: Stage, done: usize, total: usize) {
    if let Some(watcher) = &self.watcher {
      watcher(Progress { stage, done, total });
    }
  }

  /// The DAAP client-identity headers the real Android Music client sends on every
  /// librarydaap request (captured live). The server
  /// hard-requires Client-DAAP-Version — without it any DAAP request is rejected
  /// `merr{ mstt=400 }`. These are set by the APK's DAAP layer, not the native signer
  /// libs, so the sidecar does not produce them; we attach them here. (X-Guid — the
  /// device GUID the signature is bound to — is added by the signer when available.)
  fn daap_common(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req
      .header("Accept", "*/*")
      .header("Client-DAAP-Version", "3.9")
      .header("Client-Cloud-DAAP-Version", "1.6/UnknownAndroid")
      .header("X-DAAP-Supported-Features", "11")
      .header("X-Apple-Private-Listening", "false")
  }

  /// Sign `method url body` and attach the resulting auth headers to `req`.
  fn signed(
    &self,
    method: &str,
    url: &str,
    body: &[u8],
    mut req: reqwest::RequestBuilder,
  ) -> anyhow::Result<reqwest::RequestBuilder> {
    let headers = self.signer.sign(method, url, body)?;

    for (k, v) in &headers {
      req = req.header(k.as_str(), v.as_str());
    }

    Ok(req)
  }

  /// One signed, read-only GET, checked for both HTTP and DAAP (`mstt`) errors.
  async fn read(&self, what: &str, url: &str, extra: &[(&str, &str)]) -> anyhow::Result<Vec<Node>> {
    let mut req = self.daap_common(self.http.get(url));
    for (k, v) in extra {
      req = req.header(*k, *v);
    }

    let resp = self
      .signed("GET", url, &[], req)?
      .send()
      .await
      .with_context(|| format!("{what} pull failed"))?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    let nodes = daap::parse(&bytes);
    let daap_status = daap::find_u32(&nodes, "mstt").unwrap_or(200);

    if !status.is_success() || daap_status != 200 {
      return Err(fault!(
        Rejected,
        "{what} pull: HTTP {status}, DAAP status {daap_status}\nserver said: {}",
        describe_error_body(&bytes)
      ));
    }

    Ok(nodes)
  }

  /// Pull the current server revision (`musr`) the way the ANDROID Apple Music client does
  /// (captured live): `GET /daap/update?revision-number=0`.
  /// The server replies `mupd { mstt; musr }`. (The Windows AMPLibraryAgent uses a different
  /// POST /items shape, but our signer is the Android client, so we match it.)
  /// The number is the revision the client knows; 0 asks for the current one immediately.
  pub async fn current_revision(&self) -> anyhow::Result<u32> {
    Ok(self.current_state().await?.0)
  }

  /// The revision, and what the account does with songs that are put into a playlist (`ajFA`), if
  /// the server says.
  pub async fn current_state(&self) -> anyhow::Result<(u32, Option<u64>)> {
    let url = format!("{}/update?revision-number=0", self.base);
    // /update-specific headers from the live capture
    let extra = [
      ("Client-Cloud-DAAP-Request-Reason", "7"),
      ("X-DAAP-Client-Features-Versions", "1,3,0,2,0,0,0,0,0,0,0,0"),
    ];
    let nodes = self.read("revision", &url, &extra).await?;

    let revision = daap::find_u32(&nodes, "musr").ok_or_else(|| {
      let mut tree = String::new();
      daap::dump(&nodes, 0, &mut tree);
      anyhow!("no musr in /update response; body was:\n{tree}")
    })?;
    let setting = daap::find_bytes(&nodes, "ajFA").map(|_| daap::find_u64(&nodes, "ajFA"));

    Ok((revision, setting))
  }

  /// Read a whole listing. A large library comes in pages: a reply carrying a token (`mptk`)
  /// is continued by repeating the request with `dmap.paginationtoken=<token>`, as both the
  /// macOS and Android clients do, until no token (or the same one again) comes back.
  async fn read_pages(&self, what: &str, url: &str) -> anyhow::Result<Vec<Node>> {
    let mut all = Vec::new();
    let mut token = String::new();

    loop {
      let mut page_url = Url::parse(url)?;
      if !token.is_empty() {
        page_url
          .query_pairs_mut()
          .append_pair("dmap.paginationtoken", &token);
      }

      let page = self.read(what, page_url.as_str(), &[]).await?;
      let next = daap::find_str(&page, "mptk").unwrap_or_default();
      let total = daap::find_u32(&page, "mtco");
      all.extend(page);

      if !next.is_empty() && next != token {
        token = next;
        continue;
      }
      let mut items = Vec::new();
      daap::collect(&all, "mlit", &mut items);

      if let Some(total) = total.filter(|t| *t as usize > items.len()) {
        log::warn!(
          "the server counts {total} {what}, but only {} were returned",
          items.len()
        );
      }

      return Ok(all);
    }
  }

  /// One of the library's lists. With `(had, now)` only what changed between these revisions, if the
  /// server goes along. Read-only.
  pub async fn list(&self, list: &List, since: Option<(u32, u32)>) -> anyhow::Result<Vec<Node>> {
    let changes = since
      .map(|(had, now)| format!("&revision-number={now}&delta={had}"))
      .unwrap_or_default();
    let url = format!("{}/databases/{}/{}{changes}", self.base, DATABASE, list.ask);

    self.read_pages(list.name, &url).await
  }

  pub async fn items(&self) -> anyhow::Result<Vec<Node>> {
    self.list(&List::SONGS, None).await
  }

  pub async fn playlists(&self) -> anyhow::Result<Vec<Node>> {
    self.list(&List::PLAYLISTS, None).await
  }

  /// The playlists with every field.
  pub async fn playlists_all(&self) -> anyhow::Result<Vec<Node>> {
    self.list(&List::PLAYLISTS_WHOLE, None).await
  }

  /// Everything the server tells about the songs and playlists, to compare with or restore from
  /// later: `<dir>/items.dmap`, `playlists.dmap` (as `playlists` asks) and `playlists-all.dmap`
  /// (every field). `items` is a listing just read. Read-only.
  pub async fn snapshot(&self, dir: &std::path::Path, items: &[Node]) -> anyhow::Result<()> {
    let counted = daap::find_u64(items, "mtco");
    anyhow::ensure!(
      listed(items).len() as u64 >= counted,
      "the server did not list all {counted} songs, so this is no full snapshot"
    );
    let (lists, full) = (self.playlists().await?, self.playlists_all().await?);
    std::fs::create_dir(dir).with_context(|| format!("making the new folder {}", dir.display()))?;

    for (name, nodes) in [
      (List::SONGS.file, items),
      (List::PLAYLISTS.file, &lists),
      (List::PLAYLISTS_WHOLE.file, &full),
    ] {
      std::fs::write(dir.join(name), daap::encode(nodes))?;
    }
    Ok(())
  }

  pub async fn tracks(&self) -> anyhow::Result<Vec<Track>> {
    Ok(Track::list(&self.items().await?))
  }

  /// The pinned items. The Windows client asks with POST; the parameters are its own.
  pub async fn pins(&self) -> anyhow::Result<Vec<Node>> {
    let url = format!(
      "{}/databases/{}/pins?type=music&meta=all",
      self.base, DATABASE
    );
    self.read("pins", &url, &[]).await
  }

  /// A question that Apple's apps send as a POST with a body. It changes nothing.
  pub async fn question(&self, ask: &str, body: &[u8]) -> anyhow::Result<Vec<Node>> {
    let url = format!("{}/databases/{}/{ask}", self.base, DATABASE);

    let req = self.daap_common(self.http.post(&url));
    let req = self
      .signed("POST", &url, body, req)?
      .header("Content-Type", "application/x-dmap-tagged")
      .body(body.to_vec());
    let resp = req.send().await.with_context(|| format!("{ask} failed"))?;
    let http = resp.status();
    let nodes = daap::parse(&resp.bytes().await?);
    let status = daap::find_u32(&nodes, "mstt").unwrap_or(0);

    // The answer can hold addresses that open files, so an error does not show it.
    if !http.is_success() || status != 200 {
      return Err(fault!(Rejected, "{ask}: HTTP {http}, DAAP status {status}"));
    }

    Ok(nodes)
  }

  /// A file of the user's own, from the address the library gave for it. Whoever has the address can
  /// open the file: so it goes out without any account data, and stays out of every message.
  pub async fn own_file(&self, url: &str) -> anyhow::Result<Vec<u8>> {
    let url = check_url(url, &self.base, ".blobstore.apple.com")
      .map_err(|_| anyhow!("the file is at an address that is not known here"))?;
    let resp = self.http.get(url).send().await;
    let resp = resp.map_err(reqwest::Error::without_url)?;
    let status = resp.status();
    anyhow::ensure!(status.is_success(), fault!(Rejected, "HTTP {status}"));

    Ok(
      resp
        .bytes()
        .await
        .map_err(reqwest::Error::without_url)?
        .to_vec(),
    )
  }

  /// Send an edit body. Fails unless the server reports success for the edit AND for every item.
  pub async fn send_edit(&self, body: &[u8]) -> anyhow::Result<Vec<Node>> {
    self.send("edit", body).await
  }

  /// The same for another of the library's commands, such as `cloud-add`.
  pub async fn send(&self, action: &str, body: &[u8]) -> anyhow::Result<Vec<Node>> {
    let url = format!("{}/databases/{}/{action}", self.base, DATABASE);

    let req = self.daap_common(self.http.post(&url));
    let req = self
      .signed("POST", &url, body, req)?
      .header("Content-Type", "application/x-dmap-tagged")
      .body(body.to_vec());
    let resp = req.send().await.context("edit POST failed")?;
    let status = resp.status();
    let bytes = resp.bytes().await?;
    if !status.is_success() {
      return Err(fault!(
        Rejected,
        "edit HTTP {status}\nserver said: {}",
        describe_error_body(&bytes)
      ));
    }

    let nodes = daap::parse(&bytes);
    let mut statuses = Vec::new();
    daap::statuses(&nodes, &mut statuses);

    if statuses.is_empty() || statuses.iter().any(|s| *s != 200) {
      return Err(fault!(
        Rejected,
        "server did not accept the edit cleanly; reply was:\n{}",
        describe_error_body(&bytes)
      ));
    }
    Ok(nodes)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wire::daap::{container, tlv, u32_};

  fn listing(fields: &[u8]) -> Vec<Node> {
    daap::parse(&container("mlcl", &container("mlit", fields)))
  }

  #[test]
  fn signed_requests_only_go_to_apple_or_a_local_mock() {
    let ok = |url, base| check_url(url, base, ".itunes.apple.com").is_ok();
    assert!(ok("https://librarydaap.itunes.apple.com/x", DEFAULT_BASE));
    assert!(ok("http://127.0.0.1:8000/x", "http://127.0.0.1:8000"));

    for bad in [
      "http://librarydaap.itunes.apple.com/x",
      "https://itunes.apple.com.example.com/x",
      "https://evilitunes.apple.com/x",
      "http://127.0.0.1:8000/x",
      "not a url",
    ] {
      assert!(!ok(bad, DEFAULT_BASE), "{bad}");
    }
  }

  #[test]
  fn reads_tracks_from_a_listing() {
    let fields = [
      u32_("miid", 7),
      tlv("minm", b"Song"),
      tlv("asar", b"Artist"),
      tlv("aeCM", &[3]),
      tlv("asur", &[90]),
    ]
    .concat();
    let tracks = Track::list(&listing(&fields));
    assert_eq!(tracks.len(), 1);
    let t = &tracks[0];
    assert_eq!(
      (t.miid, t.title.as_str(), t.artist.as_str()),
      (7, "Song", "Artist")
    );
    assert!(t.has_audio && t.matched.is_none() && !t.has_custom_artwork());
    assert_eq!(t.stars, [90, 0, 0, 0]);
  }

  #[test]
  fn audio_arriving_later_is_still_the_same_track() {
    let before = Track::list(&listing(&u32_("miid", 7))).remove(0);
    let mut after = before.clone();
    after.has_audio = true;
    assert!(after.is_still(&before));
    assert!(!before.is_still(&after));
  }
}
