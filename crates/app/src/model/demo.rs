//! A made-up library, to try the app without an account.

use amlib::{PlaylistId, SongId};
use gpui_kit::{Image, ImageFormat};
use std::sync::Arc;

use crate::model::library::{Library, Playlist, Song};

/// artist, album and album artist of each song
const SONGS: [[&str; 3]; 6] = [
  ["Harbor Lights", "Salt & Sodium", "Harbor Lights"],
  ["Harbor Lights", "Salt & Sodium", "Harbor Lights"],
  ["Harbor Lights", "Salt & Sodium", "The Harbor Lights"],
  ["DJ Palisade", "Concrete Weather", "DJ Palisade"],
  ["DJ Palisade", "Concrete Weather", ""],
  ["서리", "밤의 지도", "서리"],
];

/// ids of songs
const EXPLICIT: [u32; 2] = [1, 4];
const FAVORITE_ALBUM: [u32; 2] = [4, 6];

/// ids of songs, and the color of their cover
const COVERS: [(u32, &str); 3] = [(1, "#3a6b7e"), (3, "#d98f5c"), (4, "#8a8f98")];

const PLAYLISTS: [&str; 4] = [
  "Favourite Songs",
  "Gangsta Rap Essentials",
  "Rap Life",
  "Replay 2026",
];

pub fn library() -> Library {
  let songs = SONGS.iter().zip(1..).map(|(song, id)| {
    let [artist, album, album_artist] = song.map(Into::into);

    Song {
      id: SongId(id),
      artist,
      album,
      album_artist,
      explicit: EXPLICIT.contains(&id),
      favorite_album: FAVORITE_ALBUM.contains(&id),
      cover: COVERS
        .iter()
        .find(|(song, _)| *song == id)
        .map(|(_, color)| cover(color)),
    }
  });

  let playlists = PLAYLISTS.iter().zip(1..).map(|(&name, id)| Playlist {
    id: PlaylistId(id),
    name: name.into(),
  });

  Library::new(songs.collect(), playlists.collect())
}

fn cover(color: &str) -> Arc<Image> {
  let svg = format!(
    r#"<svg xmlns="http://www.w3.org/2000/svg" width="384" height="384"><rect width="384" height="384" fill="{color}"/></svg>"#
  );

  Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}
