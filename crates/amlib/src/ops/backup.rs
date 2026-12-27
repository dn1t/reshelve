//! The files of the user's own that the library gives back: covers and lyrics. Not the audio.
//!
//! ```text
//! POST extra_data/cloud-artwork-info   aeBA { mikd 2; mida { miid … } }  -> mlit { miid; mdcl { full-token, full-url } } …
//! POST extra_data/cloud-lyrics-info    ajLi { mikd 2; mida { miid … } }  -> mlit { miid; mdcl { text-url } } …
//! ```
//!
//! The addresses open the file for anyone, so they are never shown or kept [live 2026-12-28].

use crate::library::SongId;
use crate::net::client::StoreClient;
use crate::ops::sync::{entries, own};
use crate::wire::codec::sha256;
use crate::wire::daap::{self, Node, container, u8_, u32_};
use anyhow::{Context, Result, anyhow, ensure};
use std::collections::BTreeMap;
use std::path::Path;

/// What [`Client::backup`](crate::Client::backup) has saved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
#[must_use = "some files may be missing"]
pub struct Backup {
  /// How many covers.
  pub covers: usize,
  /// How many texts of lyrics.
  pub lyrics: usize,
  /// The files that could not be saved. Everything else is there.
  pub missing: Vec<MissingFile>,
}

/// A cover or lyrics that a backup lacks.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct MissingFile {
  /// A song that has it. Others may have the same.
  pub song: SongId,
  /// What it is, and what went wrong.
  pub why: String,
}

/// Songs asked about in one request.
const AT_ONCE: usize = 50;

/// One sort of file.
struct Asset {
  folder: &'static str,
  what: &'static str,
  /// The code of a song's token for it.
  token: &'static str,
  ask: &'static str,
  command: &'static str,
  address: &'static str,
}

const COVERS: Asset = Asset {
  folder: "covers",
  what: "its cover",
  token: "aeCT",
  ask: "extra_data/cloud-artwork-info",
  command: "aeBA",
  address: "full-url",
};

const LYRICS: Asset = Asset {
  folder: "lyrics",
  what: "its lyrics",
  token: LYRICS_TOKEN,
  ask: "extra_data/cloud-lyrics-info",
  command: "ajLi",
  address: "text-url",
};

/// The code of the token of a song's own lyrics.
pub const LYRICS_TOKEN: &str = "aeCt";

/// Whether a token is that of a file of the user's own: its SHA-256. Apple's are paths.
pub fn is_own(token: &[u8]) -> bool {
  token.len() == 64 && token.iter().all(u8::is_ascii_hexdigit)
}

/// The value with this name in an entry's `mdcl { mdky name; mdvl value } …`.
fn named(row: &[Node], name: &str) -> Option<String> {
  let mut key: &[u8] = &[];

  for part in row {
    let Node::Container { code, children } = part else {
      continue;
    };

    if code != "mdcl" {
      continue;
    }

    for node in children {
      match node {
        Node::Leaf { code, bytes } if code == "mdky" => key = bytes,
        Node::Leaf { code, bytes } if code == "mdvl" && key == name.as_bytes() => {
          return String::from_utf8(bytes.clone()).ok();
        }
        _ => {}
      }
    }
  }

  None
}

fn ending(asset: &Asset, bytes: &[u8]) -> &'static str {
  match bytes {
    _ if asset.folder == LYRICS.folder => "txt",
    [0xff, 0xd8, ..] => "jpg",
    [0x89, b'P', ..] => "png",
    _ => "bin",
  }
}

/// Save the own covers and lyrics of these songs into new folders in `dir`.
pub async fn files(cli: &StoreClient, songs: &[Node], dir: &Path) -> Result<Backup> {
  let mut out = Backup::default();

  out.covers = save(cli, songs, dir, &COVERS, &mut out.missing).await?;
  out.lyrics = save(cli, songs, dir, &LYRICS, &mut out.missing).await?;

  Ok(out)
}

/// Save every file of one sort once, by its SHA-256. Returns how many there are now.
async fn save(
  cli: &StoreClient,
  songs: &[Node],
  dir: &Path,
  asset: &Asset,
  missing: &mut Vec<MissingFile>,
) -> Result<usize> {
  // One song for each file.
  let mut wanted: BTreeMap<String, u32> = BTreeMap::new();

  for row in entries(songs) {
    let token = own(row, asset.token);

    if let (true, Some(id)) = (is_own(token), daap::find_u32(row, "miid")) {
      let token = String::from_utf8_lossy(token).to_lowercase();
      wanted.entry(token).or_insert(id);
    }
  }

  let folder = dir.join(asset.folder);
  std::fs::create_dir(&folder)?;

  let wanted: Vec<(String, u32)> = wanted.into_iter().collect();
  let mut saved = 0;

  for some in wanted.chunks(AT_ONCE) {
    let ids: Vec<u8> = some.iter().flat_map(|(_, id)| u32_("miid", *id)).collect();
    let ask = [u8_("mikd", 2), container("mida", &ids)].concat();
    let answer = cli
      .question(asset.ask, &container(asset.command, &ask))
      .await
      .with_context(|| format!("the backup in {} is not complete", dir.display()))?;
    let rows = entries(&answer);

    for (token, id) in some {
      let address = rows
        .iter()
        .find(|r| own(r, "miid") == id.to_be_bytes())
        .and_then(|r| named(r, asset.address));

      match fetch(cli, address, token).await {
        Ok(bytes) => {
          let name = format!("{token}.{}", ending(asset, &bytes));
          std::fs::write(folder.join(name), bytes)?;
          saved += 1;
        }
        Err(e) => missing.push(MissingFile {
          song: SongId(*id),
          why: format!("{}: {e:#}", asset.what),
        }),
      }
    }
  }

  Ok(saved)
}

async fn fetch(cli: &StoreClient, address: Option<String>, token: &str) -> Result<Vec<u8>> {
  let address = address.ok_or_else(|| anyhow!("the server names no file"))?;
  let bytes = cli.own_file(&address).await?;

  ensure!(
    daap::hex(&sha256(&bytes)).eq_ignore_ascii_case(token),
    "the server has another file than the one that was put there"
  );

  Ok(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wire::daap::tlv;

  #[test]
  fn an_address_is_found_by_its_name() {
    let pair = |k: &str, v: &str| [tlv("mdky", k.as_bytes()), tlv("mdvl", v.as_bytes())].concat();
    let pairs = [pair("full-token", "abc"), pair("full-url", "there")].concat();
    let row = daap::parse(&[u32_("miid", 1), container("mdcl", &pairs)].concat());

    assert_eq!(named(&row, "full-url").as_deref(), Some("there"));
    assert_eq!(named(&row, "text-url"), None);
  }

  #[test]
  fn only_a_sha_256_is_a_file_of_ones_own() {
    assert!(is_own("aB".repeat(32).as_bytes()));
    assert!(!is_own(b"Music122/v4/x.jpg") && !is_own(b""));
  }
}
