//! A [`Signer`] that asks a signer process to sign each request.

use crate::error::{self, fault};
use crate::signer::{Headers, Signer};
use anyhow::Context;
use std::error::Error;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Generous: the first signature after a restart makes the sidecar set up its session online.
const REPLY_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug)]
enum Endpoint {
  #[cfg(unix)]
  Unix(String),
  Tcp(String),
}

/// Asks a signer process to sign each request, over TCP or a Unix socket.
///
/// The signer is a separate program that runs Apple's own libraries and holds the account. It is not
/// part of this crate. It has to speak this protocol, in lines:
///
/// ```text
/// first     KEY\t<shared secret>                      answered by `OK` or `ERR <message>`
/// request   SIGN\t<METHOD>\t<URL>\t<hex of the body>   or AUTH\t…, for a URL that Apple's client
///                                                     does not sign
/// reply     OK or ERR <message>, then lines of `Name: value`, then an empty line
/// ```
///
/// The secret keeps strangers out, but nothing is encrypted: between two machines, use an SSH tunnel.
pub struct SidecarSigner {
  endpoint: Endpoint,
  key: String,
}

impl std::fmt::Debug for SidecarSigner {
  /// Without the key.
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SidecarSigner")
      .field("endpoint", &self.endpoint)
      .finish_non_exhaustive()
  }
}

impl SidecarSigner {
  /// `target` is `host:port`, with `tcp:` in front if you like, or the path of a Unix socket; `key_file` holds the
  /// secret the signer expects. Nothing is contacted yet.
  pub fn new(target: impl Into<String>, key_file: impl AsRef<Path>) -> error::Result<Self> {
    Ok(Self::open(target.into(), key_file.as_ref())?)
  }

  fn open(target: String, key_file: &Path) -> anyhow::Result<Self> {
    let key = std::fs::read_to_string(key_file)
      .with_context(|| format!("reading the signer's key from {}", key_file.display()))?;
    let key = key.trim().to_string();

    if key.is_empty() || key.contains(['\n', '\r']) {
      return Err(fault!(
        Invalid,
        "{} must hold the signer's key on one line",
        key_file.display()
      ));
    }

    let bare = target.strip_prefix("tcp:").unwrap_or(&target);
    let is_tcp = target.starts_with("tcp:") || Self::looks_like_host_port(bare);

    let endpoint = if is_tcp {
      Endpoint::Tcp(bare.to_string())
    } else {
      Self::socket(target.clone())?
    };

    Ok(Self { endpoint, key })
  }

  #[cfg(unix)]
  fn socket(path: String) -> anyhow::Result<Endpoint> {
    Ok(Endpoint::Unix(path))
  }

  #[cfg(not(unix))]
  fn socket(path: String) -> anyhow::Result<Endpoint> {
    Err(fault!(
      Invalid,
      "{path:?} is not host:port, and there are no unix sockets on this system"
    ))
  }

  /// `<host>:<port>` with a numeric port and no path separator (so unix paths like
  /// `./signer.sock` or `/tmp/s` are not misread as TCP).
  fn looks_like_host_port(s: &str) -> bool {
    if s.contains('/') {
      return false;
    }

    match s.rsplit_once(':') {
      Some((host, port)) => {
        !host.is_empty() && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
      }
      None => false,
    }
  }

  fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
  }

  /// Read a status line: `OK`, or the signer's reason as an error.
  fn accepted(r: &mut impl BufRead) -> anyhow::Result<()> {
    let mut status = String::new();
    r.read_line(&mut status)
      .context("waiting for the signer sidecar")?;

    match status.trim_end() {
      "OK" => Ok(()),
      "" => Err(fault!(
        Signer,
        "signer sidecar closed the connection without answering"
      )),
      "ERR bad request (expected SIGN or AUTH)" => Err(fault!(
        Signer,
        "the running signer predates client keys; restart it"
      )),
      s => Err(fault!(
        Signer,
        "signer sidecar refused: {}",
        s.strip_prefix("ERR ").unwrap_or(s)
      )),
    }
  }

  /// Run one SIGN or AUTH exchange over an already-connected stream (unix or TCP). Uses shared
  /// references for the read and write halves, which both stream types implement.
  fn exchange<S>(
    &self,
    stream: S,
    verb: &str,
    method: &str,
    url: &str,
    body: &[u8],
  ) -> anyhow::Result<Headers>
  where
    for<'a> &'a S: Read + Write,
  {
    let mut w = &stream;
    let mut r = BufReader::new(&stream);
    writeln!(w, "KEY\t{}", self.key).context("sending the key to the signer sidecar")?;
    Self::accepted(&mut r)?;
    writeln!(w, "{verb}\t{method}\t{url}\t{}", Self::hex(body))
      .context("sending sign request to sidecar")?;
    w.flush()?;

    Self::accepted(&mut r)?;

    let mut headers = Headers::new();

    loop {
      let mut line = String::new();

      if r
        .read_line(&mut line)
        .context("reading the signer's headers")?
        == 0
      {
        // A blank line ends the reply; without it the header set may be incomplete.
        return Err(fault!(Signer, "signer sidecar's reply was cut off"));
      }

      let line = line.trim_end_matches(['\r', '\n']);

      if line.is_empty() {
        break;
      }

      if let Some((k, v)) = line.split_once(": ") {
        headers.insert(k.to_string(), v.to_string());
      }
    }

    if headers.is_empty() {
      return Err(fault!(Signer, "signer sidecar returned no headers"));
    }

    Ok(headers)
  }

  fn ask(&self, verb: &str, method: &str, url: &str, body: &[u8]) -> anyhow::Result<Headers> {
    match &self.endpoint {
      #[cfg(unix)]
      Endpoint::Unix(path) => {
        let s = UnixStream::connect(path)
          .with_context(|| format!("connecting to signer sidecar at unix:{path}"))?;
        s.set_read_timeout(Some(REPLY_TIMEOUT))?;
        self.exchange(s, verb, method, url, body)
      }
      Endpoint::Tcp(addr) => {
        let at = || format!("connecting to signer sidecar at tcp:{addr}");
        let ip = addr
          .to_socket_addrs()
          .with_context(at)?
          .next()
          .with_context(at)?;
        let s = TcpStream::connect_timeout(&ip, CONNECT_TIMEOUT).with_context(at)?;

        s.set_read_timeout(Some(REPLY_TIMEOUT))?;
        self.exchange(s, verb, method, url, body)
      }
    }
  }
}

impl Signer for SidecarSigner {
  fn sign(
    &self,
    method: &str,
    url: &str,
    body: &[u8],
  ) -> Result<Headers, Box<dyn Error + Send + Sync>> {
    Ok(
      self
        .ask("SIGN", method, url, body)
        .map_err(error::Error::from)?,
    )
  }

  fn identify(
    &self,
    method: &str,
    url: &str,
    body: &[u8],
  ) -> Result<Headers, Box<dyn Error + Send + Sync>> {
    Ok(
      self
        .ask("AUTH", method, url, body)
        .map_err(error::Error::from)?,
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::net::TcpListener;

  #[test]
  fn signs_through_a_tcp_signer() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap().to_string();
    let signer = std::thread::spawn(move || {
      let (s, _) = server.accept().unwrap();
      let mut lines = BufReader::new(&s).lines();
      let key = lines.next().unwrap().unwrap();

      writeln!(&s, "OK").unwrap();

      let request = lines.next().unwrap().unwrap();
      write!(&s, "OK\nDate: today\n\n").unwrap();
      (key, request)
    });
    let key_file = std::env::temp_dir().join(format!("amlib-sidecar-{}", std::process::id()));

    std::fs::write(&key_file, "secret\n").unwrap();

    let headers =
      SidecarSigner::new(addr, &key_file).map(|c| c.sign("GET", "https://x", &[1, 255]).unwrap());
    std::fs::remove_file(&key_file).unwrap();

    assert_eq!(headers.unwrap()["Date"], "today");
    assert_eq!(
      signer.join().unwrap(),
      ("KEY\tsecret".into(), "SIGN\tGET\thttps://x\t01ff".into())
    );
  }
}
