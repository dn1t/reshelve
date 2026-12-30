use amlib::{PlaylistId, SongId};
use gpui_kit::{Image, SharedString};
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct Song {
  pub id: SongId,
  pub artist: SharedString,
  pub album: SharedString,
  pub album_artist: SharedString,
  pub explicit: bool,
  pub favorite_album: bool,
  pub cover: Option<Arc<Image>>,
}

impl Song {
  fn filed_under(&self) -> &SharedString {
    match self.album_artist.is_empty() {
      true => &self.artist,
      false => &self.album_artist,
    }
  }
}

#[derive(Clone)]
pub struct Album {
  pub title: SharedString,
  pub artist: SharedString,
  pub explicit: bool,
  pub favorite: bool,
  pub cover: Option<Arc<Image>>,
  pub songs: Vec<SongId>,
}

impl Album {
  pub fn matches(&self, text: &str) -> bool {
    let text = text.trim().to_lowercase();

    [&self.title, &self.artist]
      .iter()
      .any(|tag| tag.to_lowercase().contains(&text))
  }

  pub fn sort_key(&self, sort: Sort) -> (String, String) {
    let artist = self.artist.to_lowercase();
    let title = self.title.to_lowercase();

    match sort {
      Sort::Artist => (artist, title),
      Sort::Title => (title, artist),
    }
  }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sort {
  Artist,
  Title,
}

impl Sort {
  pub const ALL: [Self; 2] = [Self::Artist, Self::Title];

  pub fn label(self) -> &'static str {
    match self {
      Self::Artist => "Artist",
      Self::Title => "Title",
    }
  }
}

#[derive(Clone)]
pub struct Playlist {
  pub id: PlaylistId,
  pub name: SharedString,
}

pub struct Library {
  songs: Vec<Song>,
  albums: Vec<Album>,
  playlists: Vec<Playlist>,
}

impl Library {
  /// group songs together by album artist and album title
  pub fn new(songs: Vec<Song>, playlists: Vec<Playlist>) -> Self {
    let mut albums: BTreeMap<_, Vec<&Song>> = BTreeMap::new();

    for song in &songs {
      if !song.album.is_empty() {
        let key = (song.filed_under(), &song.album);
        albums.entry(key).or_default().push(song);
      }
    }

    let albums = albums
      .into_iter()
      .map(|((artist, title), songs)| Album {
        title: title.clone(),
        artist: artist.clone(),
        explicit: songs.iter().any(|song| song.explicit),
        favorite: songs.iter().any(|song| song.favorite_album),
        cover: songs.iter().find_map(|song| song.cover.clone()),
        songs: songs.iter().map(|song| song.id).collect(),
      })
      .collect();

    Self {
      songs,
      albums,
      playlists,
    }
  }

  pub fn songs(&self) -> &[Song] {
    &self.songs
  }

  pub fn albums(&self) -> &[Album] {
    &self.albums
  }

  pub fn playlists(&self) -> &[Playlist] {
    &self.playlists
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use gpui_kit::ImageFormat;

  fn song(id: u32, tags: [&'static str; 3]) -> Song {
    let [artist, album, album_artist] = tags.map(Into::into);

    Song {
      id: SongId(id),
      artist,
      album,
      album_artist,
      explicit: false,
      favorite_album: false,
      cover: None,
    }
  }

  fn albums(songs: &[[&'static str; 3]]) -> Vec<Vec<u32>> {
    let songs = songs.iter().zip(1..).map(|(tags, id)| song(id, *tags));
    let library = Library::new(songs.collect(), Vec::new());

    library
      .albums()
      .iter()
      .map(|album| album.songs.iter().map(|id| id.0).collect())
      .collect()
  }

  #[test]
  fn an_album_is_its_title_and_its_album_artist() {
    let albums = albums(&[
      ["One", "Greatest Hits", "One"],
      ["Two", "Greatest Hits", "Two"],
      ["One", "Greatest Hits", "The One"],
      ["One", "Other", "One"],
      ["Guest", "Greatest Hits", "One"],
    ]);

    assert_eq!(albums, [vec![1, 5], vec![4], vec![3], vec![2]]);
  }

  #[test]
  fn tags_can_be_missing() {
    let albums = albums(&[
      ["One", "Greatest Hits", "One"],
      // artist counts instead of the album artist
      ["One", "Greatest Hits", ""],
      // not on an album
      ["One", "", "One"],
    ]);

    assert_eq!(albums, [vec![1, 2]]);
  }

  #[test]
  fn one_song_marks_its_album() {
    let mut songs = [1, 2].map(|id| song(id, ["One", "Greatest Hits", "One"]));
    songs[0].explicit = true;
    songs[1].favorite_album = true;

    let library = Library::new(songs.into(), Vec::new());
    let album = &library.albums()[0];

    assert!(album.explicit && album.favorite);
  }

  #[test]
  fn an_album_has_the_first_cover_of_its_songs() {
    let mut songs = [1, 2, 3].map(|id| song(id, ["One", "Greatest Hits", "One"]));
    let [second, third] = [2, 3].map(|byte| {
      let image = Image::from_bytes(ImageFormat::Png, vec![byte]);
      Some(Arc::new(image))
    });
    songs[1].cover = second.clone();
    songs[2].cover = third;

    let library = Library::new(songs.into(), Vec::new());

    assert_eq!(library.albums()[0].cover, second);
  }

  #[test]
  fn albums_are_found_by_title_and_artist() {
    let songs = [
      song(1, ["Harbor Lights", "Salt & Sodium", ""]),
      song(2, ["서리", "밤의 지도", ""]),
    ];
    let library = Library::new(songs.into(), Vec::new());
    let found = |text| {
      let albums = library.albums().iter();
      albums.filter(|album| album.matches(text)).count()
    };

    assert_eq!(found(""), 2);
    assert_eq!(found(" sodium "), 1);
    assert_eq!(found("HARBOR"), 1);
    assert_eq!(found("지도"), 1);
    assert_eq!(found("palisade"), 0);
  }

  #[test]
  fn albums_are_sorted_by_artist_or_title() {
    let songs = [
      song(1, ["Zebra", "apple", ""]),
      song(2, ["ant", "Pear", ""]),
      song(3, ["Ant", "banana", ""]),
      song(4, ["서리", "Apple", ""]),
    ];
    let library = Library::new(songs.into(), Vec::new());
    let sorted = |sort| {
      let mut albums = library.albums().to_vec();
      albums.sort_by_cached_key(|album| album.sort_key(sort));
      albums
        .iter()
        .map(|album| album.songs[0].0)
        .collect::<Vec<_>>()
    };

    assert_eq!(sorted(Sort::Artist), [3, 2, 1, 4]);
    assert_eq!(sorted(Sort::Title), [1, 4, 3, 2]);
  }
}
