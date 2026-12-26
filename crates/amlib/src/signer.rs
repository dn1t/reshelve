//! The seam to whatever signs requests for the account.

use crate::error::fault;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

/// The headers to attach to one request.
pub type Headers = BTreeMap<String, String>;

/// Signs requests to Apple as the account.
///
/// Apple wants a signature on every request (`X-Apple-ActionSignature`), bound to its content and
/// the time, so a signer is asked anew each time. This crate holds no credentials and cannot sign by
/// itself: use [`SidecarSigner`](crate::SidecarSigner) to ask a signer process, or implement this
/// trait.
///
/// Both methods may block; they are never called on the caller's thread. Nothing here logs, prints
/// or keeps what they return.
pub trait Signer: Send + Sync + 'static {
  /// The headers for exactly this request: the signature, `Date`, the anisette `X-Apple-I-MD*` set,
  /// and who it is from (`cookie`, `x-dsid`, `x-guid`, `x-token`, `x-apple-cuid`). `method` is in
  /// upper case, `url` is absolute, and `body` holds the bytes that will be sent.
  fn sign(
    &self,
    method: &str,
    url: &str,
    body: &[u8],
  ) -> Result<Headers, Box<dyn Error + Send + Sync>>;

  /// The account's headers for a request that Apple's own client sends unsigned. Signing it as well
  /// does no harm, which is the default.
  fn identify(
    &self,
    method: &str,
    url: &str,
    body: &[u8],
  ) -> Result<Headers, Box<dyn Error + Send + Sync>> {
    self.sign(method, url, body)
  }
}

/// How this crate calls a signer: off the async threads, with errors of the right kind.
#[derive(Clone)]
pub(crate) struct Signing(pub Arc<dyn Signer>);

impl Signing {
  pub fn sign(&self, method: &str, url: &str, body: &[u8]) -> anyhow::Result<Headers> {
    blocking(|| self.0.sign(method, url, body))
      .map_err(|e| fault!(Signer, "signing {method} {url}: {e}"))
  }

  pub fn identify(&self, method: &str, url: &str, body: &[u8]) -> anyhow::Result<Headers> {
    blocking(|| self.0.identify(method, url, body))
      .map_err(|e| fault!(Signer, "getting account headers for {url}: {e}"))
  }
}

/// Run something slow without holding up other tasks. Only a runtime with several threads can do
/// that; the one a `Client` brings along is.
pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
  use tokio::runtime::{Handle, RuntimeFlavor};

  match Handle::try_current().map(|h| h.runtime_flavor()) {
    Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(work),
    _ => work(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Answers with the method it was asked to sign.
  struct Echo;

  impl Signer for Echo {
    fn sign(
      &self,
      method: &str,
      _url: &str,
      _body: &[u8],
    ) -> Result<Headers, Box<dyn Error + Send + Sync>> {
      Ok(Headers::from([("method".into(), method.into())]))
    }
  }

  #[test]
  fn identify_signs_unless_overridden() {
    let headers = Echo
      .identify("GET", "https://example.com/bag", b"")
      .unwrap();
    assert_eq!(headers["method"], "GET");
  }
}
