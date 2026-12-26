//! Set one field of all songs of an album. It shows the plan, and sends it only with `--send`.
//!
//! ```sh
//! cargo run --example edit -- 127.0.0.1:8787 signer.key "The Infamous" year 1995 --send
//! ```

use amlib::{Client, Edit, Field, SidecarSigner};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
  let args: Vec<String> = std::env::args().skip(1).collect();
  let [signer, key, album, field, value, rest @ ..] = &args[..] else {
    return Err("usage: edit SIGNER KEY_FILE ALBUM FIELD VALUE [--send]".into());
  };

  let client = Client::builder(SidecarSigner::new(signer, key)?)
    .history("history")
    .build()?;
  let library = client.library().await?;

  let songs = library.songs().iter().filter(|s| s.album == *album);
  let edit = Edit::new().set(field.parse::<Field>()?, value);
  let plan = client.plan(&library).edit(songs.map(|s| s.id), &edit)?;
  print!("{plan}");

  if !rest.iter().any(|a| a == "--send") {
    println!("Nothing was sent. Add --send to do it.");
    return Ok(());
  }

  let outcome = client
    .apply_with(plan, |p| println!("{} of {}", p.done, p.total))
    .await?;

  if let Some(run) = outcome.run() {
    println!("Done. The history has it as {run}.");
  }

  Ok(())
}
