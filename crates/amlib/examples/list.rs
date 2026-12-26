//! Print the library, album by album. This changes nothing.
//!
//! ```sh
//! cargo run --example list -- 127.0.0.1:8787 signer.key
//! ```

use amlib::{Client, SidecarSigner};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
  let mut args = std::env::args().skip(1);
  let (Some(signer), Some(key)) = (args.next(), args.next()) else {
    return Err("usage: list SIGNER KEY_FILE".into());
  };

  let client = Client::builder(SidecarSigner::new(signer, key)?).build()?;
  let library = client.library().await?;

  for album in library.albums() {
    println!("{} - {}", album.artist, album.title);

    for song in album.songs {
      println!("  {:>3}  {}  {}", song.track.0, song.id, song.title);
    }
  }

  println!(
    "{} songs, {} playlists",
    library.songs().len(),
    library.playlists().len()
  );

  Ok(())
}
