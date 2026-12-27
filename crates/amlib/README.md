# amlib

Manage an Apple Music / iCloud Music Library from Rust: edit tags, set covers, upload music, and work
with playlists. Not affiliated with Apple.

```rust,no_run
use amlib::{Client, Edit, Field, SidecarSigner};

# async fn example() -> amlib::Result<()> {
let client = Client::builder(SidecarSigner::new("127.0.0.1:8787", "signer.key")?)
  .history("history")
  .build()?;

// Read everything once. From here on, looking around is offline.
let library = client.library().await?;
let songs = library.songs().iter().filter(|s| s.album == "The Infamos");

// Work out what would change. Nothing is sent yet.
let edit = Edit::new().set(Field::Album, "The Infamous").set(Field::Year, 1995);
let plan = client.plan(&library).edit(songs.map(|s| s.id), &edit)?;
println!("{plan}");

// Send it, and take it back.
let outcome = client.apply(plan).await?;
if let Some(run) = outcome.run() {
  let undo = client.undo(run).await?;
  client.apply(undo).await?;
}
# Ok(())
# }
```

## How it works

1. **`Library`** is a copy of all songs, albums, playlists and pins at one moment. It is plain data:
   cheap to clone, and safe to hand to a UI. `library.save(folder)` keeps it on disk, and
   `client.refresh(&library)` asks Apple only for what changed since.
2. **`Plan`** is a change that has been worked out and not sent. It lists every old and new value, and
   the risks you have to accept first, such as deleting something for good. A `Planner` makes plans,
   from `client.plan(&library)`.
3. **`client.apply(plan)`** records the change, sends it, reads the library again, and fails if it is
   not as it should be. If somebody else changed the same thing in the meantime, theirs stays, and
   the outcome says so.
4. **`History`** has every write, with the library as it was before. `client.undo(run)` and
   `client.resume(run)` give you a plan like any other.

| To | Use |
| --- | --- |
| edit fields of one song or thousands | `planner.edit` |
| set, remove or restore covers | `planner.set_cover`, `remove_cover`, `restore_cover` |
| make, change and delete playlists | `planner.create_playlist`, `edit_playlist`, `delete_playlist` |
| choose the songs of a smart playlist by rules | `SmartRules`, `library.matching`, `matching_on_iphone` |
| love, dislike and pin | `planner.love`, `planner.pin` |
| put loves and pins back as they once were | `planner.restore_marks` |
| keep songs in playlists and out of the library, and put them back | `planner.take_out_of_library`, `put_into_library`, `UploadOptions::only_in_playlist` |
| add songs, albums, playlists and music videos from Apple Music, delete a song | `planner.add`, `planner.delete_song` |
| link uploads to an album of the catalog | `planner.link` |
| upload MP3 and M4A files | `MusicFiles::read`, `client.upload` |
| find duplicates, compare with an older copy | `library.duplicates`, `library.differences` |
| keep up with changes made elsewhere | `client.refresh`, `client.watch` |
| save the library with your own covers and lyrics | `client.backup` |

## What you need

- **A signer.** Apple wants every request signed by its own code, which is not in this crate, and neither
  is a way to sign in. `SidecarSigner` asks a separate signer process; its documentation has the
  protocol. For anything else, implement the `Signer` trait.
- **An `Identity`**, for covers and uploads only: the registration of a computer that has joined the
  account.
- **`afconvert`** (on every Mac) or **`ffmpeg`**, for uploads only.

The client brings its own threads, so its futures work on any executor: tokio, a GUI framework's, or a
simple `block_on`. Errors have a `kind()` to act on, and print as one readable message.

## Be careful

Apple does not document any of this, and may change it at any time. The history folder holds private
data of the account, and without it nothing can be undone.

## License

MIT or Apache-2.0, at your option.
