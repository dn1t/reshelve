//! Custom artwork upload through SGCourier, as captured from Windows Apple Music
//! on the wire. One job per TRACK:
//!   1. POST updateAssets       announce the image hash for a cloud id (= DAAP `miid`)
//!   2. POST downloadRequests   poll until the server hands out a presigned PUT
//!   3. PUT  blobstore          raw image bytes, no Apple auth headers
//!   4. POST uploadResponses    report the PUT's status, success or not
//!   5. POST downloadRequests   poll until all-work-completed
//!
//! The control flow follows RunAssetUploadStateMachine in AMPLibraryAgent (states 5-9): any
//! reply may say all-work-completed early, and any may carry an `error`.

use crate::error::{self, fault};
use crate::net::client::check_url;
use crate::signer::Signing;
use crate::wire::codec;
use crate::wire::plist::{self, Value, dict, s};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, RequestBuilder, StatusCode, Url, redirect};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_BASE: &str = "https://genius-3.itunes.apple.com/SGCourier";
const USER_AGENT: &str = "Music/1.7.3";
/// Apple's delay between completion checks when the server names none.
const DEFAULT_RECHECK_MS: u64 = 5000;
const PUT_TIMEOUT: Duration = Duration::from_secs(600);

/// Long enough for a big file on a slow line: ten minutes, or 50 kB/s if that takes longer.
fn put_timeout(bytes: usize) -> Duration {
  PUT_TIMEOUT.max(Duration::from_secs(bytes as u64 / 50_000))
}

/// A JPEG or PNG picture to use as a cover, best a square one.
#[derive(Clone)]
pub struct Image {
  pub(crate) bytes: Vec<u8>,
  kind: &'static str,
  /// What it is for the server: "artwork" or "lyrics".
  asset: &'static str,
  /// What the server calls the job: "upload-track", or "upload-playlist" for a playlist's photo.
  action: &'static str,
  md5: [u8; 16],
  sha256: Vec<u8>,
}

impl std::fmt::Debug for Image {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "Image({}, {} bytes)", self.kind, self.bytes.len())
  }
}

impl Image {
  /// The picture in a file.
  pub fn open(path: impl AsRef<Path>) -> error::Result<Self> {
    Ok(Self::load(path.as_ref())?)
  }

  /// A picture that is in memory.
  pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> error::Result<Self> {
    Ok(Self::read(bytes.into())?)
  }

  /// The file's content.
  pub fn bytes(&self) -> &[u8] {
    &self.bytes
  }

  pub(crate) fn load(path: &Path) -> Result<Self> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Self::read(bytes)
  }

  pub(crate) fn read(bytes: Vec<u8>) -> Result<Self> {
    let kind = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
      "JPEG"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
      "PNG"
    } else {
      bail!(fault!(Media, "cover must be a JPEG or PNG file"));
    };

    Ok(Self::asset(bytes, kind, "artwork"))
  }

  fn asset(bytes: Vec<u8>, kind: &'static str, asset: &'static str) -> Self {
    let (md5, sha256) = (codec::md5(&bytes), codec::sha256(&bytes));
    Self {
      bytes,
      kind,
      asset,
      action: "upload-track",
      md5,
      sha256,
    }
  }

  /// The same picture with a comment in the file, so that the server takes it for a new one.
  pub(crate) fn stamped(&self, note: &str) -> Self {
    let mut bytes = self.bytes.clone();

    if self.kind == "PNG" {
      let body = [b"tEXtComment\0", note.as_bytes()].concat();
      let chunk = [
        &(body.len() as u32 - 4).to_be_bytes()[..],
        &body,
        &codec::crc32(&body).to_be_bytes(),
      ]
      .concat();
      bytes.splice(33..33, chunk); // after the signature and IHDR, which are always this long
    } else {
      let head = [
        &[0xff, 0xfe][..],
        &(note.len() as u16 + 2).to_be_bytes(),
        note.as_bytes(),
      ]
      .concat();
      bytes.splice(2..2, head);
    }

    Self {
      action: self.action,
      ..Self::asset(bytes, self.kind, self.asset)
    }
  }

  /// The same picture for a playlist [binary: AddPlaylistArtworkOperation on Android, CloudAssetUpload on the Mac].
  pub(crate) fn for_playlist(mut self) -> Self {
    self.action = "upload-playlist";
    self
  }

  pub(crate) fn md5_hex(&self) -> String {
    codec::hex_upper(&self.md5)
  }
  pub(crate) fn sha256_hex(&self) -> String {
    codec::hex_upper(&self.sha256)
  }
  fn md5_base64(&self) -> String {
    base64::engine::general_purpose::STANDARD.encode(self.md5)
  }
}

/// Which registered library covers, photos and uploads come from.
///
/// Apple assigns this to a computer when Music or iTunes joins the account, so it has to be taken from
/// such an installation; making one up does not work. It is text with a `name=value` on each line:
/// `dsid`, `cuid`, `troveid`, `itunes-platform` and `itunes-version`. Uploads also need
/// `user-agent`, `storefront-client` and `x-apple-tz` of the Windows client, and use its
/// `persistent-library-id` if it is there. All of it is private to the account.
#[derive(Clone)]
pub struct Identity {
  dsid: i64,
  pub(crate) cuid: String,
  pub(crate) troveid: String,
  pub(crate) platform: String,
  pub(crate) version: String,
  /// The Windows library's own id, sent with an upload.
  pub(crate) library: Option<String>,
  /// The Windows client's own headers, which an upload has to carry.
  desktop: Option<Desktop>,
}

#[derive(Clone)]
pub(crate) struct Desktop {
  user_agent: String,
  /// What follows the country in X-Apple-Store-Front, e.g. `13,42`.
  storefront: String,
  timezone: String,
}

impl std::fmt::Debug for Identity {
  /// Without what is in it, which is private.
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Identity").finish_non_exhaustive()
  }
}

impl Identity {
  /// Read it from a file; see [`Identity`] for what is in there.
  pub fn open(path: impl AsRef<Path>) -> error::Result<Self> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path)
      .with_context(|| format!("reading the identity from {}", path.display()))?;

    Ok(Self::read(&text)?)
  }

  /// The same from text.
  pub fn parse(text: &str) -> error::Result<Self> {
    Ok(Self::read(text)?)
  }

  /// Fails if it lacks what only uploads need.
  pub(crate) fn for_uploads(&self) -> Result<&Desktop> {
    self.desktop.as_ref().ok_or_else(|| {
      fault!(
        Invalid,
        "the identity needs user-agent=, storefront-client= and x-apple-tz= for uploads"
      )
    })
  }

  fn read(text: &str) -> Result<Self> {
    let map: HashMap<&str, &str> = text.lines().filter_map(|l| l.split_once('=')).collect();
    let get = |k: &str| {
      map
        .get(k)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| fault!(Invalid, "the identity is missing {k}="))
    };

    Ok(Self {
      dsid: get("dsid")?
        .parse()
        .map_err(|_| fault!(Invalid, "dsid is not a number"))?,
      cuid: get("cuid")?,
      troveid: get("troveid")?,
      platform: get("itunes-platform")?,
      version: get("itunes-version")?,
      library: get("persistent-library-id").ok(),
      desktop: match (
        get("user-agent"),
        get("storefront-client"),
        get("x-apple-tz"),
      ) {
        (Ok(user_agent), Ok(storefront), Ok(timezone)) => Some(Desktop {
          user_agent,
          storefront,
          timezone,
        }),
        _ => None,
      },
    })
  }

  pub(crate) fn dsid(&self) -> i64 {
    self.dsid
  }

  fn envelope(&self, payload: Option<Value>) -> Value {
    let mut v = dict([
      ("cuid", s(&self.cuid)),
      ("dsid", Value::Int(self.dsid)),
      ("troveid", s(&self.troveid)),
      ("itunes-platform", s(&self.platform)),
      ("itunes-version", s(&self.version)),
      ("protocol-version", Value::Int(1)),
      ("min-compatible-version", Value::Int(1)),
    ]);
    if let (Value::Dict(d), Some(p)) = (&mut v, payload) {
      d.insert("payload".into(), p);
    }

    v
  }

  fn negotiate_body(&self, cloud_id: u32, img: &Image) -> Value {
    self.envelope(Some(dict([
      (
        img.asset,
        dict([
          ("file-size", Value::Int(img.bytes.len() as i64)),
          (
            "hash-values",
            dict([("md5", s(img.md5_hex())), ("sha256", s(img.sha256_hex()))]),
          ),
        ]),
      ),
      ("cloud-ids", Value::Array(vec![Value::Int(cloud_id.into())])),
    ])))
  }

  fn poll_body(&self) -> Value {
    self.envelope(None)
  }

  fn confirm_body(
    &self,
    cloud_id: u32,
    img: &Image,
    put_status: u16,
    response_data: &Value,
  ) -> Value {
    self.envelope(Some(Value::Array(vec![dict([
      ("cloud-id", Value::Int(cloud_id.into())),
      (
        "actions",
        Value::Array(vec![dict([
          ("action", s(img.action)),
          (
            "assets",
            dict([(
              img.asset,
              dict([("response-code", Value::Int(put_status.into()))]),
            )]),
          ),
          ("response-data", response_data.clone()),
        ])]),
      ),
    ])])))
  }
}

/// The server's instruction to upload one image.
#[derive(Debug)]
struct UploadJob {
  endpoint: String,
  headers: Vec<(String, String)>,
  response_data: Value,
}

/// Action dicts for `cloud_id` in a reply (an entry that names no track counts as ours).
fn actions(reply: &Value, cloud_id: u32) -> Vec<&Value> {
  let entries = reply.get("payload").map(Value::items).unwrap_or(&[]);
  entries
    .iter()
    .filter(|e| {
      e.get("cloud-id")
        .and_then(Value::as_int)
        .is_none_or(|c| c == i64::from(cloud_id))
    })
    .flat_map(|e| e.get("actions").map(Value::items).unwrap_or(&[]))
    .collect()
}

/// Whether the server says this job is over. Errors: an action's `error` (absent = 200 = fine),
/// or a top-level `error` next to all-work-completed (absent = 0 = fine).
fn finished(reply: &Value, cloud_id: u32) -> Result<bool> {
  let done = reply.get("all-work-completed") == Some(&Value::Bool(true));
  let int = |v: &Value| v.get("error").and_then(Value::as_int);
  let overall = if done { int(reply) } else { None };
  let own = actions(reply, cloud_id)
    .into_iter()
    .find_map(|a| int(a).filter(|e| *e != 200));

  match own.or(overall.filter(|e| *e != 0 && *e != 200)) {
    Some(e) => bail!(fault!(Rejected, "server reported error {e} for this")),
    None => Ok(done),
  }
}

/// The server's requested pause. `retry-in-ms` wins over `back-off-delay-in-ms`; 0 = none.
pub fn delay_ms(reply: &Value) -> Option<u64> {
  let key = if reply.get("retry-in-ms").is_some() {
    "retry-in-ms"
  } else {
    "back-off-delay-in-ms"
  };

  reply
    .get(key)
    .and_then(Value::as_int)
    .and_then(|ms| u64::try_from(ms).ok())
    .filter(|ms| *ms > 0)
}

fn action_name(a: &Value) -> &str {
  a.get("action").and_then(Value::as_str).unwrap_or("?")
}

/// The headers for one PUT operation, checked against the MD5 of the bytes it will carry.
pub fn op_headers(op: &Value, md5_base64: &str) -> Result<Vec<(String, String)>> {
  let mut headers = Vec::new();
  // A header without a value is one the client generates itself.
  let list = |k: &str| op.get(k).map(Value::items).unwrap_or(&[]);
  let wanted = list("requiredHeaders").iter().map(|h| (h, true));

  for (h, required) in wanted.chain(list("optionalHeaders").iter().map(|h| (h, false))) {
    let key = h
      .get("key")
      .and_then(Value::as_str)
      .unwrap_or_default()
      .to_string();

    let value = match h.get("value").and_then(Value::as_str) {
      Some(v) => v.to_string(),
      None if key.eq_ignore_ascii_case("date") => codec::http_date(SystemTime::now()),
      None if key.eq_ignore_ascii_case("user-agent") => USER_AGENT.to_string(),
      None if !required => continue,
      None => bail!("server requires header {key:?}, which I don't know how to fill"),
    };

    if key.eq_ignore_ascii_case("content-md5") && value != md5_base64 {
      bail!("server's Content-MD5 does not match the file; not uploading");
    }

    headers.push((key, value));
  }

  Ok(headers)
}

fn find_job(reply: &Value, cloud_id: u32, img: &Image) -> Result<Option<UploadJob>> {
  let found = actions(reply, cloud_id);
  let Some(action) = found.iter().find(|a| action_name(a) == img.action) else {
    if let Some(other) = found.first() {
      bail!(
        "server answered with unexpected action {:?}",
        action_name(other)
      );
    }

    return Ok(None);
  };

  let info = action
    .at(&["assets", img.asset, "upload-info"])
    .ok_or_else(|| anyhow!("{} action has no {} upload-info", img.action, img.asset))?;
  let hash = info
    .get("fileHash")
    .and_then(Value::as_str)
    .unwrap_or_default();

  if !hash.eq_ignore_ascii_case(&img.sha256_hex()) {
    bail!("server's upload job is for a different image (stale job?); not uploading");
  }

  let ops = info.get("operations").map(Value::items).unwrap_or(&[]);
  let [op] = ops else {
    bail!("expected 1 upload operation, server sent {}", ops.len())
  };

  let text = |path: &[&str]| op.at(path).and_then(Value::as_str);
  let int = |path: &[&str]| op.at(path).and_then(Value::as_int);

  if text(&["method"]) != Some("PUT")
    || int(&["content", "offset"]) != Some(0)
    || int(&["content", "length"]) != Some(img.bytes.len() as i64)
  {
    bail!("server asked for something other than one whole-file PUT; not supported");
  }

  let headers = op_headers(op, &img.md5_base64())?;

  Ok(Some(UploadJob {
    endpoint: text(&["endpoint"])
      .ok_or_else(|| anyhow!("no upload endpoint"))?
      .to_string(),
    headers,
    response_data: action
      .get("response-data")
      .cloned()
      .ok_or_else(|| anyhow!("{} action has no response-data", img.action))?,
  }))
}

/// A service and action from the bag's `sign-sap-request` list.
pub type Action = (&'static str, &'static str);

/// The address to have a POST signed under. Apple's Android library signs only URLs whose path
/// contains the service and ends in the action, while Music.app goes by the action alone, and
/// the server hands out addresses that need not end that way. For a POST the signature covers
/// just the body, so signing under the action's plain address on the same host is equivalent.
fn signing_url(url: &Url, service: &str, action: &str) -> Url {
  let path = url.path();
  let mut plain = url.clone();

  if !(path.contains(service) && path.trim_end_matches('/').rsplit('/').next() == Some(action)) {
    plain.set_path(&format!("/WebObjects/{service}.woa/wa/{action}"));
    plain.set_query(None);
  }

  plain
}

#[derive(Clone)]
pub struct Courier {
  http: Client,
  base: String,
  pub ids: Identity,
  signer: Signing,
  /// How long one track may take before giving up. Apple's client waits forever.
  patience: Duration,
  desktop: Option<Desktop>,
}

impl Courier {
  pub fn new(base: &str, ids: Identity, signer: Signing, patience: Duration) -> Result<Self> {
    let http = Client::builder()
      .user_agent(USER_AGENT)
      // Signed requests carry account tokens: never follow them somewhere else.
      .redirect(redirect::Policy::none())
      .timeout(Duration::from_secs(120))
      .build()?;
    Ok(Self {
      http,
      base: base.trim_end_matches('/').to_string(),
      ids,
      signer,
      patience,
      desktop: None,
    })
  }

  /// Send the Windows client's headers instead of the signer's. The signer is Apple's Android
  /// library, so its User-Agent and storefront say "Android phone", and the server opens no
  /// upload session for one. A POST signature covers the body only, so it stays valid.
  pub fn into_desktop(mut self) -> Result<Self> {
    self.desktop = Some(self.ids.for_uploads()?.clone());
    Ok(self)
  }

  /// Sign the exact wire bytes as `sign_as`, or without one only identify the account, and
  /// return the full header set.
  fn headers(
    &self,
    method: &str,
    url: &Url,
    sign_as: Option<&Url>,
    wire: &[u8],
  ) -> Result<HeaderMap> {
    let signed = match sign_as {
      Some(u) => self.signer.sign(method, u.as_str(), wire)?,
      None => self.signer.identify(method, url.as_str(), wire)?,
    };

    let mut map = HeaderMap::new();

    for (k, v) in &signed {
      if k.eq_ignore_ascii_case("x-dsid") && *v != self.ids.dsid.to_string() {
        bail!(fault!(
          Invalid,
          "signer is logged into a different account than the courier ids file"
        ));
      }

      let mut val = HeaderValue::from_str(v).with_context(|| format!("header {k}"))?;
      val.set_sensitive(true);
      map.insert(HeaderName::from_bytes(k.as_bytes())?, val);
    }

    let cuid = HeaderName::from_static("x-apple-cuid");

    match map.get(&cuid) {
      Some(v) if v.as_bytes() != self.ids.cuid.as_bytes() => {
        log::warn!("the signer's X-Apple-Cuid differs from the courier ids file")
      }
      Some(_) => {}
      None => {
        map.insert(cuid, HeaderValue::from_str(&self.ids.cuid)?);
      }
    }

    if let Some(d) = &self.desktop {
      map.insert("user-agent", HeaderValue::from_str(&d.user_agent)?);
      map.insert("x-apple-tz", HeaderValue::from_str(&d.timezone)?);
      let front = map.get("x-apple-store-front").and_then(|v| v.to_str().ok());

      if let Some(front) = front {
        let country = front.split(['-', ',', ' ']).next().unwrap_or_default();
        let front = HeaderValue::from_str(&format!("{country}-{}", d.storefront))?;
        map.insert("x-apple-store-front", front);
      }
    }

    if method == "POST" {
      map.insert(
        "content-type",
        HeaderValue::from_static("application/x-apple-plist"),
      );
    }

    if method == "POST" {
      map.insert("content-encoding", HeaderValue::from_static("gzip"));
    }

    Ok(map)
  }

  /// Read-only GET of a property list as this account. Not signed: Apple's client does not
  /// sign its bag request, and the library refuses to.
  pub async fn get(&self, url: &str) -> Result<Value> {
    let url = check_url(url, &self.base, ".itunes.apple.com")?;
    let headers = self.headers("GET", &url, None, &[])?;
    Self::fetch("GET", self.http.get(url).headers(headers)).await
  }

  async fn fetch(leg: &str, req: RequestBuilder) -> Result<Value> {
    let resp = req
      .send()
      .await
      .map_err(|e| anyhow!(e.without_url()).context(format!("{leg} request failed")))?;
    let status = resp.status();
    let mut bytes = resp
      .bytes()
      .await
      .map_err(|e| anyhow!(e.without_url()))?
      .to_vec();

    if bytes.starts_with(&[0x1f, 0x8b]) {
      bytes = codec::gunzip(&bytes)?;
    }

    if !status.is_success() {
      let detail = plist::parse(&bytes)
        .map(|v| format!(": {}", v.shape()))
        .unwrap_or_default();
      bail!(fault!(
        Rejected,
        "{leg}: HTTP {status}, {} byte body{detail}",
        bytes.len()
      ));
    }

    plist::parse(&bytes).with_context(|| format!("{leg}: bad reply"))
  }

  pub async fn post(&self, url: &str, body: &Value) -> Result<Value> {
    let url = check_url(url, &self.base, ".itunes.apple.com")?;
    let leg = url
      .path()
      .trim_end_matches('/')
      .rsplit('/')
      .next()
      .unwrap_or("?")
      .to_string();
    self.send(Some(url.clone()), url, &leg, body).await
  }

  /// POST to an address the server handed out, signed as `service`/`action`.
  pub async fn post_as(&self, (service, action): Action, url: &str, body: &Value) -> Result<Value> {
    let url = check_url(url, &self.base, ".itunes.apple.com")?;
    self
      .send(Some(signing_url(&url, service, action)), url, action, body)
      .await
  }

  /// POST that Apple's client sends without a signature.
  pub async fn post_unsigned(&self, leg: &str, url: &str, body: &Value) -> Result<Value> {
    let url = check_url(url, &self.base, ".itunes.apple.com")?;
    self.send(None, url, leg, body).await
  }

  async fn send(&self, sign_as: Option<Url>, url: Url, leg: &str, body: &Value) -> Result<Value> {
    let wire = codec::gzip(&body.to_xml())?;
    let headers = self.headers("POST", &url, sign_as.as_ref(), &wire)?;
    let req = self.http.post(url).headers(headers).body(wire);
    let reply = Self::fetch(leg, req).await?;

    match reply.get("status").and_then(Value::as_int).unwrap_or(0) {
      0 => Ok(reply),
      other => bail!(fault!(
        Rejected,
        "{leg}: server status {other} (expected 0)"
      )),
    }
  }

  /// PUT bytes to the presigned storage URL, without any Apple account headers.
  pub async fn put(
    &self,
    url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
  ) -> Result<StatusCode> {
    let url = check_url(url, &self.base, ".blobstore.apple.com")?;
    let mut req = self
      .http
      .put(url)
      .timeout(put_timeout(body.len()))
      .body(body);

    for (k, v) in headers {
      req = req.header(k.as_str(), v.as_str());
    }

    Ok(
      req
        .send()
        .await
        .map_err(|e| anyhow!(e.without_url()))?
        .status(),
    )
  }

  /// Sleep `ms`, unless that would overrun this track's time budget.
  pub async fn pause(&self, ms: u64, started: Instant) -> Result<()> {
    let wait = Duration::from_millis(ms);
    if started.elapsed() + wait > self.patience {
      bail!(fault!(
        Rejected,
        "not finished within {} s and the server wants another {} s; \
                 give the courier more patience to wait longer",
        self.patience.as_secs(),
        wait.as_secs().max(1)
      ));
    }

    if wait > Duration::from_secs(10) {
      log::info!("server asked to wait {} s", wait.as_secs());
    }

    tokio::time::sleep(wait).await;

    Ok(())
  }

  /// Run one job. False if the server had the image already.
  pub async fn upload(&self, cloud_id: u32, img: &Image) -> Result<bool> {
    let started = Instant::now();
    let mut reply = self
      .post(
        &format!("{}/updateAssets/", self.base),
        &self.ids.negotiate_body(cloud_id, img),
      )
      .await?;

    if finished(&reply, cloud_id)? {
      log::info!("server already has this image; nothing to upload");
      return Ok(false);
    }

    let url_of = |k: &str| {
      reply
        .get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow!("updateAssets reply has no {k}"))
    };

    let (poll_url, confirm_url) = (
      url_of("download-requests-url")?,
      url_of("upload-responses-url")?,
    );
    log::info!("negotiated");
    self.pause(delay_ms(&reply).unwrap_or(0), started).await?;

    let job = loop {
      reply = self.post(&poll_url, &self.ids.poll_body()).await?;

      if finished(&reply, cloud_id)? {
        log::info!("server needs no upload for this");
        return Ok(false);
      }

      if let Some(job) = find_job(&reply, cloud_id, img)? {
        break job;
      }

      let ms = delay_ms(&reply)
        .ok_or_else(|| anyhow!("server sent neither an upload job nor a time to retry"))?;
      self
        .pause(ms, started)
        .await
        .context("waiting for the upload job")?;
    };

    log::info!("upload job issued");
    let put = self
      .put(&job.endpoint, &job.headers, img.bytes.clone())
      .await
      .context("image PUT failed")?;
    // Apple reports a refused PUT too, so the server can close the job.
    let body = self
      .ids
      .confirm_body(cloud_id, img, put.as_u16(), &job.response_data);
    let reported = self.post(&confirm_url, &body).await;

    if !put.is_success() {
      reported.with_context(|| format!("image PUT: HTTP {put}, and reporting that failed"))?;
      bail!(fault!(
        Rejected,
        "image PUT: HTTP {put}; the failure was reported to the server"
      ));
    }

    log::info!("image uploaded ({} bytes)", img.bytes.len());
    reply = reported?;

    if actions(&reply, cloud_id)
      .iter()
      .any(|a| action_name(a) == "complete")
    {
      log::info!("server says complete");
    }

    while !finished(&reply, cloud_id)? {
      let ms = delay_ms(&reply).unwrap_or(DEFAULT_RECHECK_MS);
      self
        .pause(ms, started)
        .await
        .context("image uploaded, waiting for the server to finish")?;
      reply = self.post(&poll_url, &self.ids.poll_body()).await?;
    }

    log::info!("session finished");

    Ok(true)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  macro_rules! fixture {
    ($n:literal) => {
      include_bytes!(concat!("../../tests/fixtures/", $n, ".plist")).as_slice()
    };
  }

  const TRACK: u32 = 182857262;

  fn ids() -> Identity {
    Identity {
      dsid: 10000000001,
      cuid: "c".repeat(32),
      troveid: "7".repeat(32),
      platform: "Windows".into(),
      version: "1.7.3.57".into(),
      library: None,
      desktop: None,
    }
  }

  /// An image with the captured size and hashes (the pixels are not kept as a fixture).
  fn captured() -> Image {
    let unhex = |h: &str| -> Vec<u8> {
      (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
        .collect()
    };

    Image {
      bytes: vec![0; 847056],
      kind: "JPEG",
      asset: "artwork",
      action: "upload-track",
      md5: unhex("ADB6297FEE60D9B3EBC11F8A334C1815")
        .try_into()
        .unwrap(),
      sha256: unhex("AD1BC6031D38146DDF9043E1BCE5A292AD131373FB02568F9B903AD42F01ED3E"),
    }
  }

  #[test]
  fn a_comment_makes_it_another_file() {
    assert_eq!(codec::crc32(b"IEND"), 0xae42_6082);
    let png = Image::asset(
      [&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &[7; 17], b"rest"].concat(),
      "PNG",
      "artwork",
    )
    .for_playlist()
    .stamped("ab");
    assert_eq!(
      (&png.bytes[..33], &png.bytes[33..47], &png.bytes[55..]),
      (
        &[&b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"[..], &[7; 17]].concat()[..],
        &b"\0\0\0\x0atEXtCommen"[..],
        &b"rest"[..]
      )
    );
    assert_eq!(png.action, "upload-playlist");
    assert_eq!(
      Image::asset(vec![0xff, 0xd8, 9], "JPEG", "artwork")
        .stamped("ab")
        .bytes,
      [0xff, 0xd8, 0xff, 0xfe, 0, 4, b'a', b'b', 9]
    );
  }

  #[test]
  fn request_bodies_match_capture_byte_for_byte() {
    let img = captured();
    let job = find_job(
      &plist::parse(fixture!("poll_work.rsp")).unwrap(),
      TRACK,
      &img,
    )
    .unwrap()
    .unwrap();
    let same = |v: Value, f: &[u8]| {
      assert_eq!(
        String::from_utf8(v.to_xml()).unwrap(),
        std::str::from_utf8(f).unwrap()
      )
    };

    same(ids().negotiate_body(TRACK, &img), fixture!("negotiate.req"));
    same(ids().poll_body(), fixture!("poll_work.req"));
    same(ids().poll_body(), fixture!("poll_done.req"));
    same(
      ids().confirm_body(TRACK, &img, 200, &job.response_data),
      fixture!("confirm.req"),
    );
  }

  #[test]
  fn captured_replies_parse() {
    let done = plist::parse(fixture!("confirm.rsp")).unwrap();
    assert_eq!(action_name(actions(&done, TRACK)[0]), "complete");
    assert!(actions(&done, TRACK + 1).is_empty());
    let end = plist::parse(fixture!("poll_done.rsp")).unwrap();
    assert_eq!(end.get("all-work-completed"), Some(&Value::Bool(true)));
  }

  #[test]
  fn errors_and_delays_are_read_like_apple_does() {
    let act = |a: Value| {
      dict([(
        "payload",
        Value::Array(vec![dict([("actions", Value::Array(vec![a]))])]),
      )])
    };

    let done = |e: i64| {
      dict([
        ("all-work-completed", Value::Bool(true)),
        ("error", Value::Int(e)),
      ])
    };

    assert!(!finished(&act(dict([("error", Value::Int(200))])), TRACK).unwrap());
    assert!(finished(&act(dict([("error", Value::Int(500))])), TRACK).is_err());
    assert!(finished(&done(0), TRACK).unwrap());
    assert!(finished(&done(404), TRACK).is_err());

    let both = dict([
      ("retry-in-ms", Value::Int(7)),
      ("back-off-delay-in-ms", Value::Int(9)),
    ]);
    assert_eq!(delay_ms(&both), Some(7));
    assert_eq!(delay_ms(&dict([("back-off-delay-in-ms", s("9"))])), Some(9));
    assert_eq!(delay_ms(&dict([])), None);
  }

  #[test]
  fn signing_address() {
    let at = |u: &str| Url::parse(u).unwrap();
    let odd = at("https://g.itunes.apple.com/x/UCChannel/0a1b2c3d?token=SECRET9");
    let plain = "https://g.itunes.apple.com/WebObjects/UCChannel.woa/wa/updateLibrary";

    assert_eq!(
      signing_url(&odd, "UCChannel", "updateLibrary").as_str(),
      plain
    );

    let fine = at("https://g.itunes.apple.com/SGCourier/downloadRequests/?a=1");
    assert_eq!(signing_url(&fine, "SGCourier", "downloadRequests"), fine);
  }

  #[test]
  fn job_for_another_image_is_refused() {
    let other = Image::from_bytes(b"\xff\xd8\xff something else".to_vec()).unwrap();
    let err = find_job(
      &plist::parse(fixture!("poll_work.rsp")).unwrap(),
      TRACK,
      &other,
    );
    assert!(err.unwrap_err().to_string().contains("different image"));
  }
}
