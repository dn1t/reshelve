//! The way in: a client for one account's library.

use crate::error::{Error, InRun, Result, fault};
use crate::history::{History, RunId, Undo};
use crate::library::{Item, Library, SongId};
use crate::net::catalog::{self, Catalog};
use crate::net::client::{self as store, StoreClient, Track, Watcher};
use crate::net::courier::{self, Courier, Identity, Image};
use crate::ops::edits::Sending;
use crate::ops::link::Linker;
use crate::ops::marks::{self, Tap};
use crate::ops::{artwork, import};
use crate::plan::{Outcome, Plan, Planner, Progress};
use crate::signer::{Signer, Signing};
use crate::upload::{MusicFiles, UploadOptions};
use anyhow::Context;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::Mutex;

/// The library of one account, at Apple.
///
/// Cloning it is cheap, and all clones are the same client. Read the [`Library`], have a
/// [`Planner`] work out what a change comes to, and apply that [`Plan`]:
///
/// ```no_run
/// use amlib::{Client, Edit, Field, SidecarSigner};
///
/// # async fn example() -> amlib::Result<()> {
/// let client = Client::builder(SidecarSigner::new("127.0.0.1:8787", "signer.key")?)
///   .history("history")
///   .build()?;
///
/// let library = client.library().await?;
/// let songs = library.songs().iter().filter(|s| s.album == "The Infamos");
///
/// let edit = Edit::new().set(Field::Album, "The Infamous");
/// let plan = client.plan(&library).edit(songs.map(|s| s.id), &edit)?;
/// println!("{plan}");
///
/// let outcome = client.apply(plan).await?;
/// if let Some(run) = outcome.run() {
///   let undo = client.undo(run).await?;
///   client.apply(undo).await?;
/// }
/// # Ok(())
/// # }
/// ```
///
/// It brings its own threads, so its futures run on any executor, that of a GUI included. What was
/// started goes on to its end even if the future is dropped: no write is cut off in the middle.
#[derive(Clone)]
pub struct Client {
  pub(crate) shared: Arc<Shared>,
}

/// What all clones of a client, and the work it has going, hold together.
pub(crate) struct Shared {
  /// None only while it is being dropped.
  runtime: Option<Runtime>,
  pub store: StoreClient,
  pub catalog: Catalog,
  pub endpoints: Endpoints,
  pub history: PathBuf,
  signing: Signing,
  identity: Option<Identity>,
  batch: usize,
  pause: Duration,
  /// Held while a plan is applied: two at once would each see the other's changes as a mistake.
  writing: Mutex<()>,
}

impl Drop for Shared {
  fn drop(&mut self) {
    // The last piece of work may be what drops it, and a runtime cannot wait for itself.
    if let Some(runtime) = self.runtime.take() {
      runtime.shutdown_background();
    }
  }
}

impl Shared {
  pub fn identity(&self) -> anyhow::Result<&Identity> {
    self.identity.as_ref().ok_or_else(|| {
      fault!(
        Invalid,
        "covers and uploads need an `Identity`; give the client one with `ClientBuilder::identity`"
      )
    })
  }

  fn courier(&self, patience: Duration) -> anyhow::Result<Courier> {
    let identity = self.identity()?.clone();

    Courier::new(
      &self.endpoints.courier,
      identity,
      self.signing.clone(),
      patience,
    )
  }

  /// What sends covers.
  pub fn covers(&self) -> anyhow::Result<Courier> {
    self.courier(artwork::PATIENCE)
  }

  /// What uploads this many songs.
  pub fn desktop(&self, songs: usize) -> anyhow::Result<Courier> {
    self.courier(import::patience(songs))?.into_desktop()
  }

  pub fn sending(&self, max_requests: Option<usize>, allow_link: bool) -> Sending {
    Sending {
      history: self.history.clone(),
      batch: self.batch,
      pause: self.pause,
      max_requests,
      allow_link,
    }
  }

  pub fn linker<'a>(
    &'a self,
    cli: &'a StoreClient,
    sending: &'a Sending,
    courier: Option<&'a Courier>,
  ) -> Linker<'a> {
    Linker {
      cli,
      sending,
      courier,
      catalog: &self.catalog,
    }
  }
}

impl Client {
  /// Set up a client whose requests are signed by `signer`. The signer decides whose library it is.
  pub fn builder(signer: impl Signer) -> ClientBuilder {
    ClientBuilder {
      signing: Signing(Arc::new(signer)),
      identity: None,
      history: "history".into(),
      country: "us".into(),
      batch: 25,
      pause: Duration::from_secs(2),
      endpoints: Endpoints::default(),
    }
  }

  /// Do something on the client's own threads. It goes on if the caller stops waiting.
  pub(crate) async fn task<T, F>(
    &self,
    work: impl FnOnce(Arc<Shared>) -> F + Send + 'static,
  ) -> Result<T>
  where
    T: Send + 'static,
    F: Future<Output = anyhow::Result<T>> + Send,
  {
    let shared = self.shared.clone();
    let runtime = self.shared.runtime.as_ref().expect("the client is alive");
    let done = runtime.spawn(async move { work(shared).await });

    match done.await {
      Ok(result) => result.map_err(Error::from),
      Err(e) => Err(fault!(Unexpected, "this is a bug in amlib: {e}").into()),
    }
  }

  /// Read all songs and playlists. With many thousand songs this takes some seconds.
  pub async fn library(&self) -> Result<Library> {
    self
      .task(|shared| async move { Library::read(&shared.store).await })
      .await
  }

  /// Work out changes to a library that was just read.
  pub fn plan<'a>(&'a self, library: &'a Library) -> Planner<'a> {
    Planner {
      client: self,
      library,
    }
  }

  /// Send a plan.
  ///
  /// Everything is written to the [`History`] first, sent, and then compared with what the library
  /// shows afterwards. Nothing is sent if the library was changed since the plan was made
  /// ([`ErrorKind::Changed`](crate::ErrorKind::Changed)), or if the plan has a
  /// [`Risk`](crate::Risk) that was not accepted
  /// ([`ErrorKind::Refused`](crate::ErrorKind::Refused)).
  ///
  /// If it fails later on, [`Error::run`] names the run, for [`undo`](Self::undo) or
  /// [`resume`](Self::resume).
  ///
  /// Plans are applied one at a time. Since each changes the library, read it again before planning
  /// the next.
  pub async fn apply(&self, plan: Plan) -> Result<Outcome> {
    self.send(plan, None).await
  }

  /// The same, telling `progress` how far it has come. That is called on another thread and must
  /// not take long.
  pub async fn apply_with(
    &self,
    plan: Plan,
    progress: impl Fn(Progress) + Send + Sync + 'static,
  ) -> Result<Outcome> {
    self.send(plan, Some(Arc::new(progress))).await
  }

  async fn send(&self, plan: Plan, watcher: Option<Watcher>) -> Result<Outcome> {
    let risks: Vec<String> = plan.risks().iter().map(|r| r.to_string()).collect();

    if !risks.is_empty() {
      return Err(
        fault!(
          Refused,
          "nothing was sent, because the plan has a risk that was not accepted: {}",
          risks.join("; ")
        )
        .into(),
      );
    }

    self
      .task(move |shared| async move {
        let _alone = shared.writing.lock().await;
        let cli = shared.store.task(watcher);
        let sent = plan.send(&shared, &cli).await;
        let runs = cli.runs();

        let remaining = match (sent, runs.last()) {
          (Ok(remaining), _) => remaining,
          (Err(e), Some(run)) => return Err(e.context(InRun(run.clone()))),
          (Err(e), None) => return Err(e),
        };

        Ok(Outcome {
          runs: runs.iter().map(|r| RunId::known(r)).collect(),
          remaining,
          warnings: cli.warnings(),
        })
      })
      .await
  }

  /// Get music files ready to upload. This contacts nobody yet.
  ///
  /// If the upload breaks off, do the same again with the same files: it goes on where it stopped.
  /// An upload cannot be undone, other than by deleting the songs.
  pub fn upload(&self, files: MusicFiles, options: UploadOptions) -> Result<Plan> {
    Plan::upload(&self.shared, files, options)
  }

  /// Work out how to take back a run, or one write of it. This reads the library anew.
  ///
  /// What was changed again since is left alone and listed in [`Plan::skipped`]. Uploads, deleted
  /// songs and links cannot be undone.
  pub async fn undo(&self, what: impl Into<Undo>) -> Result<Plan> {
    let what = what.into();

    self
      .task(|shared| async move { Plan::undo(&shared, what).await })
      .await
  }

  /// Work out what is left to do of a run that broke off or was stopped. This reads the library
  /// anew. It works for edits of fields and for linking; an upload goes on when the same files are
  /// uploaded again.
  pub async fn resume(&self, run: &RunId) -> Result<Plan> {
    let run = run.clone();

    self
      .task(|shared| async move { Plan::resume(&shared, run).await })
      .await
  }

  /// What was written so far.
  pub fn history(&self) -> History {
    History::open(&self.shared.history)
  }

  /// Apple's cover for an album of its catalog, such as [`Song::catalog_album`](crate::Song).
  pub async fn catalog_cover(&self, album: u64) -> Result<Image> {
    self
      .task(move |shared| async move {
        let url = shared.catalog.artwork(album).await?;

        Image::read(shared.catalog.download(url).await?)
      })
      .await
  }

  /// What is pinned to the top of the library, in order.
  pub async fn pins(&self, library: &Library) -> Result<Vec<Pin>> {
    let library = library.clone();

    self
      .task(|shared| async move {
        let (pins, _) = marks::pins(&shared.store).await?;

        Ok(
          pins
            .iter()
            .map(|p| Pin {
              item: marks::item(&p.thing, library.items()),
              tap: Tap::from_code(p.tap),
            })
            .collect(),
        )
      })
      .await
  }

  /// Compare a [matched](crate::Source::Matched) song with the one of Apple's catalog that plays
  /// in its place. None for any other song.
  pub async fn check_match(&self, library: &Library, song: SongId) -> Result<Option<MatchCheck>> {
    let library = library.clone();

    self
      .task(move |shared| async move {
        let tracks = Track::list(library.items());
        let track = artwork::pick(&tracks, &[song.0])?[0];

        Ok(import::check_match(&shared.catalog, track).await)
      })
      .await
  }
}

impl std::fmt::Debug for Client {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("Client")
      .field("history", &self.shared.history)
      .finish_non_exhaustive()
  }
}

/// Something pinned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pin {
  /// None if it is not in the library that was read.
  pub item: Option<Item>,
  /// What a tap on it does, if this crate knows it.
  pub tap: Option<Tap>,
}

/// What a matched song was matched to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MatchCheck {
  pub song: SongId,
  pub title: String,
  /// The song in Apple's catalog.
  pub catalog_song: u64,
  /// That song in words.
  pub description: String,
  /// Why it may be the wrong one. Empty if nothing looks wrong, but only listening makes sure.
  pub doubts: Vec<String>,
}

impl std::fmt::Debug for ClientBuilder {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("ClientBuilder")
      .field("history", &self.history)
      .field("country", &self.country)
      .field("endpoints", &self.endpoints)
      .finish_non_exhaustive()
  }
}

/// Sets up a [`Client`].
#[must_use]
pub struct ClientBuilder {
  signing: Signing,
  identity: Option<Identity>,
  history: PathBuf,
  country: String,
  batch: usize,
  pause: Duration,
  endpoints: Endpoints,
}

impl ClientBuilder {
  /// The library registration that covers, photos and uploads are sent under. Nothing else needs
  /// one.
  pub fn identity(mut self, identity: Identity) -> Self {
    self.identity = Some(identity);
    self
  }

  /// The folder that writes are recorded in; `history` in the working directory if not set. Use
  /// one for each account, and keep it: nothing can be undone without it.
  pub fn history(mut self, dir: impl Into<PathBuf>) -> Self {
    self.history = dir.into();
    self
  }

  /// The country of the account's store, such as `kr`, for looking things up in Apple's catalog.
  /// It is `us` if not set.
  pub fn country(mut self, code: impl Into<String>) -> Self {
    self.country = code.into();
    self
  }

  /// How many songs go into one request of an edit; 25 if not set.
  pub fn batch_size(mut self, songs: usize) -> Self {
    self.batch = songs;
    self
  }

  /// How long to wait between the requests of an edit; two seconds if not set.
  pub fn pause(mut self, pause: Duration) -> Self {
    self.pause = pause;
    self
  }

  /// Talk to other servers than Apple's, for a test.
  pub fn endpoints(mut self, endpoints: Endpoints) -> Self {
    self.endpoints = endpoints;
    self
  }

  /// The client. This contacts nobody.
  pub fn build(self) -> Result<Client> {
    if self.batch == 0 {
      return Err(fault!(Invalid, "a request needs at least one song").into());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
      .worker_threads(1)
      .thread_name("amlib")
      .enable_all()
      .build()
      .context("starting the client's threads")?;
    let store = StoreClient::new(self.endpoints.library.clone(), self.signing.clone())?;
    let catalog = Catalog::new(&self.endpoints.catalog, &self.country)?;

    Ok(Client {
      shared: Arc::new(Shared {
        runtime: Some(runtime),
        store,
        catalog,
        endpoints: self.endpoints,
        history: self.history,
        signing: self.signing,
        identity: self.identity,
        batch: self.batch,
        pause: self.pause,
        writing: Mutex::new(()),
      }),
    })
  }
}

/// The servers to talk to. The default is Apple's; a test puts its own there, on 127.0.0.1.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Endpoints {
  /// The library itself.
  pub library: String,
  /// Where covers go.
  pub courier: String,
  /// The public catalog.
  pub catalog: String,
  /// The document that says where uploads go; None for Apple's.
  pub bag: Option<String>,
}

impl Default for Endpoints {
  fn default() -> Self {
    Self {
      library: store::DEFAULT_BASE.into(),
      courier: courier::DEFAULT_BASE.into(),
      catalog: catalog::DEFAULT_LOOKUP.into(),
      bag: None,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::error::ErrorKind;
  use crate::signer::Headers;

  struct NoSigner;

  impl Signer for NoSigner {
    fn sign(
      &self,
      _method: &str,
      _url: &str,
      _body: &[u8],
    ) -> Result<Headers, Box<dyn std::error::Error + Send + Sync>> {
      Err("this signer never signs".into())
    }
  }

  /// Wait for a future without any runtime, as a program that uses none would.
  fn wait<T>(future: impl Future<Output = T>) -> T {
    use std::task::{Context, Poll, Wake, Waker};

    struct Unpark(std::thread::Thread);

    impl Wake for Unpark {
      fn wake(self: Arc<Self>) {
        self.0.unpark();
      }
    }

    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut future = std::pin::pin!(future);

    loop {
      match future.as_mut().poll(&mut Context::from_waker(&waker)) {
        Poll::Ready(out) => return out,
        Poll::Pending => std::thread::park(),
      }
    }
  }

  #[test]
  fn it_runs_without_a_runtime_and_passes_the_signer_s_error_on() {
    let client = Client::builder(NoSigner).build().unwrap();
    let e = wait(client.library()).unwrap_err();

    assert_eq!(e.kind(), ErrorKind::Signer);
    assert!(e.to_string().contains("this signer never signs"), "{e}");
    assert!(e.run().is_none());
  }

  #[test]
  fn a_client_and_its_futures_can_move_between_threads() {
    fn check<T: Send + Sync + Clone + 'static>(_: &T) {}
    fn movable<T: Send>(_: T) {}

    let client = Client::builder(NoSigner).build().unwrap();
    check(&client);
    movable(client.library());
    movable(client.undo("20261225-024512".parse::<RunId>().unwrap()));
  }

  #[test]
  fn bad_settings_are_refused_at_once() {
    let bad = |b: ClientBuilder| b.build().unwrap_err().kind();
    let there = |library: &str| Endpoints {
      library: library.into(),
      ..Endpoints::default()
    };

    assert_eq!(
      bad(Client::builder(NoSigner).country("USA")),
      ErrorKind::Invalid
    );
    assert_eq!(
      bad(Client::builder(NoSigner).batch_size(0)),
      ErrorKind::Invalid
    );
    assert!(
      Client::builder(NoSigner)
        .endpoints(there("https://example.com"))
        .build()
        .is_err()
    );
  }
}
