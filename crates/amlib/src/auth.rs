//! Per-request signing seam.
//!
//! The store gate (`X-Apple-ActionSignature`) is a FairPlay SAP signature over each
//! request, and the anisette headers carry a one-time code. Both are bound to the request
//! and the time, so auth is produced per request, not once per session: a `RequestSigner`
//! is called for every store call (the revision pull and the edit alike).
//!
//! Secrets live in memory only. Nothing here logs, prints or persists values.

use std::collections::BTreeMap;

/// The auth/identity headers to attach to ONE store request.
pub type SignedHeaders = BTreeMap<String, String>;

/// Signs an individual store request.
pub trait RequestSigner {
  /// Short name for logs.
  fn name(&self) -> &'static str;

  /// Produce the headers for this exact request: `X-Apple-ActionSignature`, the
  /// anisette `X-Apple-I-MD*` set, `Date`, and identity (`cookie`/`x-dsid`/`x-guid`/
  /// `x-token`/`x-apple-cuid`). `method` is upper-case; `url` is the absolute URL;
  /// `body` is the exact request body bytes being signed.
  fn sign(&self, method: &str, url: &str, body: &[u8]) -> anyhow::Result<SignedHeaders>;

  /// Account headers for a request that Apple's client sends unsigned, such as the URL bag.
  fn identify(&self, method: &str, url: &str, body: &[u8]) -> anyhow::Result<SignedHeaders> {
    self.sign(method, url, body)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Answers with the method it was asked to sign.
  struct Echo;

  impl RequestSigner for Echo {
    fn name(&self) -> &'static str {
      "echo"
    }

    fn sign(&self, method: &str, _url: &str, _body: &[u8]) -> anyhow::Result<SignedHeaders> {
      Ok(SignedHeaders::from([("method".into(), method.into())]))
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
