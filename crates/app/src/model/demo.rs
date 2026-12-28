//! A made-up library, to try the app without an account.

use amlib::{PlaylistId, SongId};
use gpui_kit::{Image, ImageFormat};
use std::sync::Arc;

use crate::model::library::{Library, Playlist, Song};

/// artist, title and number of songs
const ALBUMS: [(&str, &str, u32); 27] = [
  ("Harbor Lights", "Salt & Sodium", 6),
  ("DJ Palisade", "Concrete Weather", 5),
  ("서리", "밤의 지도", 4),
  ("青い電話", "海辺の部屋", 4),
  ("Ida Marsh", "Two Tape Decks", 4),
  ("Oren Vale", "Municipal Gardens", 4),
  ("Harbor Lights", "Low Tide Demos", 3),
  ("Ida Marsh", "Room Tone", 3),
  ("Oren Vale", "Vale at Night", 2),
  ("서리", "새벽 네 시", 2),
  ("The Paper Pilots", "Fold Here", 3),
  ("Marguerite Sol", "Orchard Songs", 3),
  ("Cold Ferrous", "Rust Belt Hymnal", 4),
  ("青い電話", "夜の番号", 2),
  ("DJ Palisade", "Turnpike Dub", 3),
  ("Teodora Quill", "Letters, Unsent", 2),
  ("Static Orchard", "Greenhouse", 3),
  ("The Understudies", "Curtain Call", 3),
  ("Nils Aberg", "Snow Load", 2),
  ("Copper Kettle Trio", "Slow Boil", 3),
  ("윤하나", "서랍", 3),
  ("Glass Hour", "Parallax", 2),
  ("Big Tangle", "Loud Yarn", 4),
  ("Lena Osei", "Third Season", 3),
  ("The Quiet Mile", "Mileposts", 3),
  ("Harbor Lights", "Lighthouse Keepers", 3),
  ("Harbor Lights", "Salt & Sodium (Anniversary Edition)", 7),
];

/// ids of songs
const EXPLICIT: [u32; 5] = [1, 7, 50, 71, 84];
const FAVORITE_ALBUM: [u32; 5] = [7, 12, 28, 66, 84];
const ALBUM_ARTISTS: [(u32, &str); 4] = [
  (2, "The Harbor Lights"),
  (4, "harbor lights"),
  (6, "The Harbor Lights"),
  (9, ""),
];

const COLORS: [&str; 10] = [
  "#b3402a", "#7f888d", "#d86a4c", "#2c4a5e", "#d8cba8", "#4b5b3f", "#d9a441", "#8f2f25",
  "#71807f", "#c9b8a8",
];

const PLAYLISTS: [&str; 4] = [
  "Favourite Songs",
  "Gangsta Rap Essentials",
  "Rap Life",
  "Replay 2026",
];

pub fn library() -> Library {
  let mut songs = Vec::new();

  for (i, (artist, title, count)) in ALBUMS.into_iter().enumerate() {
    let color = COLORS.get(i % (COLORS.len() + 1));
    let cover = color.map(|color| cover(color));

    for _ in 0..count {
      let id = songs.len() as u32 + 1;
      let album_artist = ALBUM_ARTISTS.iter().find(|(song, _)| *song == id);

      songs.push(Song {
        id: SongId(id),
        artist: artist.into(),
        album: title.into(),
        album_artist: album_artist.map_or(artist, |(_, name)| name).into(),
        explicit: EXPLICIT.contains(&id),
        favorite_album: FAVORITE_ALBUM.contains(&id),
        cover: cover.clone(),
      });
    }
  }

  let playlists = PLAYLISTS.iter().zip(1..).map(|(&name, id)| Playlist {
    id: PlaylistId(id),
    name: name.into(),
  });

  Library::new(songs, playlists.collect())
}

fn cover(color: &str) -> Arc<Image> {
  let svg = format!(
    r#"<svg xmlns="http://www.w3.org/2000/svg" width="384" height="384"><rect width="384" height="384" fill="{color}"/></svg>"#
  );

  Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()))
}
