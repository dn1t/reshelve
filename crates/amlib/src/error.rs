//! What can go wrong, sorted by what the caller can do about it.

use std::fmt;

/// The result of everything in this crate that can fail.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What sort of failure an [`Error`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
  /// What was asked for makes no sense, or is not possible for this song or playlist. Nothing was
  /// sent.
  Invalid,
  /// The song, playlist, album or run is not there.
  NotFound,
  /// The plan has a [`Risk`](crate::Risk) that was not accepted. Nothing was sent.
  Refused,
  /// The library was changed elsewhere since it was read, in a way that this plan cannot go on with.
  /// Read it again and make a new plan.
  Changed,
  /// The signer failed, or signs for another account.
  Signer,
  /// Apple could not be reached.
  Network,
  /// Apple answered with an error.
  Rejected,
  /// One of Apple's limits is reached: for uploaded songs, for playlists, or for the songs in one.
  /// Trying again helps only once something is deleted.
  LimitReached,
  /// Something was sent, but the library does not show what it should. Look at the
  /// [`History`](crate::History) before going on.
  Unverified,
  /// An audio file or picture that cannot be used, or no program to convert it.
  Media,
  /// Reading or writing a local file failed.
  Storage,
  /// Apple answered in a way this crate does not know.
  Unexpected,
}

/// Why something failed. Printing it gives the whole story in one text.
///
/// ```
/// # fn show(result: amlib::Result<()>) {
/// match result {
///   Err(e) if e.kind() == amlib::ErrorKind::Changed => println!("read the library again"),
///   Err(e) => println!("{e}"),
///   Ok(()) => {}
/// }
/// # }
/// ```
pub struct Error {
  kind: ErrorKind,
  run: Option<crate::RunId>,
  cause: anyhow::Error,
}

impl Error {
  /// What sort of failure this is.
  pub fn kind(&self) -> ErrorKind {
    self.kind
  }

  /// The run that was being recorded when it failed. Some of it may have been applied; the
  /// [`History`](crate::History) knows, and it can be undone or resumed.
  pub fn run(&self) -> Option<&crate::RunId> {
    self.run.as_ref()
  }
}

impl fmt::Display for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "{:#}", self.cause)
  }
}

impl fmt::Debug for Error {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Error")
      .field("kind", &self.kind)
      .field("run", &self.run)
      .field("message", &self.to_string())
      .finish()
  }
}

impl std::error::Error for Error {}

/// A failure that knows its kind, on its way up through `anyhow`.
#[derive(Debug)]
pub(crate) struct Fault {
  pub kind: ErrorKind,
  pub message: String,
}

impl fmt::Display for Fault {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.message)
  }
}

impl std::error::Error for Fault {}

/// `fault!(Changed, "…")`: an `anyhow` error of that kind.
macro_rules! fault {
  ($kind:ident, $($message:tt)*) => {
    anyhow::Error::new($crate::error::Fault {
      kind: $crate::ErrorKind::$kind,
      message: format!($($message)*),
    })
  };
}

pub(crate) use fault;

/// The name of the run that failed, as context on an error.
#[derive(Debug)]
pub(crate) struct InRun(pub String);

impl fmt::Display for InRun {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "run {}", self.0)
  }
}

impl From<anyhow::Error> for Error {
  fn from(cause: anyhow::Error) -> Self {
    let kind = cause
      .chain()
      .find_map(|e| {
        if let Some(fault) = e.downcast_ref::<Fault>() {
          Some(fault.kind)
        } else if e.is::<reqwest::Error>() {
          Some(ErrorKind::Network)
        } else if e.is::<std::io::Error>() {
          Some(ErrorKind::Storage)
        } else {
          None
        }
      })
      .unwrap_or(ErrorKind::Unexpected);
    let run = cause
      .downcast_ref::<InRun>()
      .map(|r| crate::RunId::known(&r.0));

    Self { kind, run, cause }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use anyhow::Context;

  #[test]
  fn the_kind_and_the_run_survive_context() {
    let failed: anyhow::Result<()> = Err(fault!(Changed, "revision {} -> {}", 4, 5));
    let e = failed
      .context("request 1 of 2 failed")
      .context(InRun("20261226-120000".into()))
      .context("and more")
      .unwrap_err();
    let e = Error::from(e);

    assert_eq!(e.kind(), ErrorKind::Changed);
    assert_eq!(e.run().unwrap().as_str(), "20261226-120000");
    assert_eq!(
      e.to_string(),
      "and more: run 20261226-120000: request 1 of 2 failed: revision 4 -> 5"
    );
  }

  #[test]
  fn a_missing_file_is_storage() {
    let e = std::fs::read("/nowhere/at/all")
      .context("reading")
      .unwrap_err();
    assert_eq!(Error::from(e).kind(), ErrorKind::Storage);
  }
}
