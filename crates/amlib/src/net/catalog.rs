//! Original artwork from Apple's public catalog. These requests are unsigned and carry only
//! an album id: no account headers, cookies or tokens.

use crate::error::fault;
use anyhow::{Context, Result, anyhow, bail};
use reqwest::{Client, Url, redirect};
use std::time::Duration;

pub const DEFAULT_LOOKUP: &str = "https://itunes.apple.com";
/// Lengths of the same recording differ a little between releases and encoders.
const SAME_LENGTH_MS: u64 = 2000;
/// The size Apple's own cloud-artwork-info reply points clients at.
const SIZE: &str = "1200x1200bb.jpg";
const MAX_IMAGE: usize = 20 << 20;

/// What the public catalog says about a song.
pub struct CatalogSong {
  pub title: String,
  pub artist: String,
  pub album: String,
  pub duration: u64,
  /// "explicit", "cleaned" or "notExplicit".
  pub rating: String,
  /// Music videos have ids of the same sort.
  pub video: bool,
}

pub struct CatalogAlbum {
  pub title: String,
  pub artist: String,
  pub songs: u64,
  pub rating: String,
}

/// Lower case letters and digits of a title, without "(feat. …)", "[Remastered]" and the like.
fn plain(title: &str) -> String {
  let mut depth = 0;

  title
    .chars()
    .filter(|c| {
      match c {
        '(' | '[' => depth += 1,
        ')' | ']' => {
          depth -= 1;
          return false;
        }
        _ => {}
      }
      depth <= 0
    })
    .filter(|c| c.is_alphanumeric())
    .flat_map(char::to_lowercase)
    .collect()
}

impl CatalogSong {
  /// Why this may not be the song that the library calls `title` and that is `duration` ms long. The artist is
  /// not a reason: names change (Mos Def, Yasiin Bey), and the title and length say enough.
  pub fn doubts(&self, title: &str, duration: u64, rating: u64) -> Vec<String> {
    let mut why = Vec::new();

    let (ours, theirs) = (plain(title), plain(&self.title));
    // Titles that are all brackets or symbols say nothing.
    if !ours.is_empty() && !theirs.is_empty() && ours != theirs {
      why.push("another title".to_string());
    }

    if duration > 0 && self.duration > 0 && self.duration.abs_diff(duration) > SAME_LENGTH_MS {
      why.push(format!(
        "{:.1} s long instead of {:.1} s",
        self.duration as f64 / 1e3,
        duration as f64 / 1e3
      ));
    }

    let mix = |s: &str| s.to_lowercase().contains("[mixed]") || s.to_lowercase().contains("dj mix");
    if (mix(&self.title) || mix(&self.album)) && !mix(title) {
      why.push("part of a DJ mix".to_string());
    }

    // Clean and explicit versions sound alike to a fingerprint. An unrated song says nothing.
    match (rating, self.rating.as_str()) {
      (1, "cleaned" | "notExplicit") => why.push("not the explicit version".to_string()),
      (2, "explicit") => why.push("the explicit version".to_string()),
      _ => {}
    }

    why
  }
}

impl CatalogAlbum {
  fn read(a: &serde_json::Value) -> Self {
    let text = |k: &str| a[k].as_str().unwrap_or("?").to_string();

    CatalogAlbum {
      title: text("collectionName"),
      artist: text("artistName"),
      songs: a["trackCount"].as_u64().unwrap_or(0),
      rating: text("collectionExplicitness"),
    }
  }
}

#[derive(Clone)]
pub struct Catalog {
  http: Client,
  base: String,
  country: String,
}

impl Catalog {
  /// `country` is a two-letter store code such as `us`.
  pub fn new(base: &str, country: &str) -> Result<Self> {
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
      bail!(fault!(
        Invalid,
        "the country must be a two-letter code such as `us`"
      ));
    }

    let http = Client::builder()
      .user_agent("Music/1.7.3")
      .redirect(redirect::Policy::none())
      .timeout(Duration::from_secs(60))
      .build()?;

    Ok(Self {
      http,
      base: base.trim_end_matches('/').into(),
      country: country.to_lowercase(),
    })
  }

  /// A song by its catalog id.
  pub async fn song(&self, id: u64) -> Result<CatalogSong> {
    let json = self.lookup(id).await?;
    let song = json["results"]
      .as_array()
      .and_then(|r| r.iter().find(|r| r["trackId"].as_u64() == Some(id)))
      .ok_or_else(|| {
        fault!(
          NotFound,
          "song {id} is not in the {:?} catalog",
          self.country
        )
      })?;
    let text = |k: &str| song[k].as_str().unwrap_or("?").to_string();

    Ok(CatalogSong {
      title: text("trackName"),
      artist: text("artistName"),
      album: text("collectionName"),
      duration: song["trackTimeMillis"].as_u64().unwrap_or(0),
      rating: text("trackExplicitness"),
      video: song["kind"].as_str() == Some("music-video"),
    })
  }

  async fn lookup(&self, id: u64) -> Result<serde_json::Value> {
    let url = format!("{}/lookup?id={id}&country={}", self.base, self.country);
    let resp = self
      .http
      .get(url)
      .send()
      .await
      .context("catalog lookup failed")?;

    if !resp.status().is_success() {
      bail!(fault!(Rejected, "catalog lookup: HTTP {}", resp.status()));
    }

    Ok(serde_json::from_slice(&resp.bytes().await?)?)
  }

  /// An album by its catalog id; None if this country's catalog does not list it.
  pub async fn album(&self, id: u64) -> Result<Option<CatalogAlbum>> {
    let json = self.lookup(id).await?;
    let list = json["results"]
      .as_array()
      .ok_or_else(|| anyhow!("odd catalog reply"))?;

    Ok(
      list
        .iter()
        .find(|r| r["collectionId"].as_u64() == Some(id))
        .map(CatalogAlbum::read),
    )
  }

  /// The albums this country's store offers for a search, best first.
  pub async fn albums_like(&self, title: &str, artist: &str) -> Result<Vec<CatalogAlbum>> {
    let term = format!("{title} {artist}");
    let ask = [
      ("term", term.as_str()),
      ("entity", "album"),
      ("limit", "50"),
      ("country", &self.country),
    ];
    let resp = self
      .http
      .get(format!("{}/search", self.base))
      .query(&ask)
      .send()
      .await
      .context("catalog search failed")?;

    if !resp.status().is_success() {
      bail!(fault!(Rejected, "catalog search: HTTP {}", resp.status()));
    }

    let json: serde_json::Value = serde_json::from_slice(&resp.bytes().await?)?;
    let results = json["results"]
      .as_array()
      .ok_or_else(|| anyhow!("odd catalog reply"))?;

    Ok(results.iter().map(CatalogAlbum::read).collect())
  }

  /// The address of the full-size artwork of a catalog album or music video.
  pub async fn artwork(&self, id: u64) -> Result<Url> {
    let json = self.lookup(id).await?;
    let found = json["results"]
      .as_array()
      .and_then(|r| {
        r.iter().find(|r| {
          r["collectionId"].as_u64() == Some(id)
            || r["kind"].as_str() == Some("music-video") && r["trackId"].as_u64() == Some(id)
        })
      })
      .ok_or_else(|| {
        fault!(
          NotFound,
          "album {id} is not in the {:?} catalog",
          self.country
        )
      })?;

    let thumb = found["artworkUrl100"]
      .as_str()
      .ok_or_else(|| fault!(NotFound, "album has no artwork"))?;
    let (stem, _) = thumb
      .rsplit_once('/')
      .ok_or_else(|| anyhow!("odd artwork URL"))?;
    let url = Url::parse(&format!("{stem}/{SIZE}"))?;

    let host = url.host_str().unwrap_or_default();
    let mock = self.base.starts_with("http://127.0.0.1:") && host == "127.0.0.1";
    if !mock && !(url.scheme() == "https" && host.ends_with(".mzstatic.com")) {
      bail!("refusing artwork from unexpected host {host:?}");
    }

    Ok(url)
  }

  pub async fn download(&self, url: Url) -> Result<Vec<u8>> {
    let resp = self
      .http
      .get(url)
      .send()
      .await
      .context("artwork download failed")?;

    if !resp.status().is_success() {
      bail!(fault!(Rejected, "artwork download: HTTP {}", resp.status()));
    }
    if resp.content_length().is_some_and(|n| n > MAX_IMAGE as u64) {
      bail!("artwork is implausibly large");
    }

    let bytes = resp.bytes().await?;
    if bytes.len() > MAX_IMAGE {
      bail!("artwork is implausibly large");
    }

    Ok(bytes.to_vec())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn song(title: &str, album: &str, duration: u64) -> CatalogSong {
    CatalogSong {
      title: title.into(),
      artist: "x".into(),
      album: album.into(),
      duration,
      rating: "explicit".into(),
      video: false,
    }
  }

  #[test]
  fn doubts() {
    // The real wrong match.
    let id = song(
      "ID (from “TELEVISED RADIO”, EP. 1) [Mixed]",
      "“TELEVISED RADIO”, EP. 1 (DJ Mix)",
      97292,
    );
    assert_eq!(
      id.doubts("No Hay Nada Mas", 102237, 1),
      [
        "another title",
        "97.3 s long instead of 102.2 s",
        "part of a DJ mix"
      ]
    );

    // Good matches: spelling, features and remaster notes differ, lengths a little.
    assert!(
      song("Auditorium", "The Ecstatic", 274000)
        .doubts("Auditorium (feat. Slick Rick)", 275500, 1)
        .is_empty()
    );
    assert!(
      song("Workers Comp", "The Ecstatic", 121000)
        .doubts("Workers Comp.", 121300, 0)
        .is_empty()
    );
    assert!(
      song("Song (Remastered)", "A", 0)
        .doubts("Song", 1, 0)
        .is_empty()
    );

    // The same title at another length is another version.
    assert_eq!(
      song("Song", "A", 200_000).doubts("Song", 260_000, 0).len(),
      1
    );
    // Clean file, explicit match.
    assert_eq!(
      song("Song", "A", 200_000).doubts("Song", 200_000, 2),
      ["the explicit version"]
    );
  }
}
