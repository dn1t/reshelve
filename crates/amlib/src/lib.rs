#![doc = include_str!("../README.md")]
#![forbid(unsafe_op_in_unsafe_fn)]
#![warn(missing_debug_implementations)]

mod client;
mod edit;
mod error;
mod history;
mod library;
mod media;
mod net;
mod ops;
mod plan;
mod playlist;
mod sidecar;
mod signer;
mod smart;
mod upload;
mod wire;

pub use client::{Client, ClientBuilder, Endpoints, MatchCheck, Watch};
pub use edit::{Edit, Field, FieldKind, Love, Rating, Stars, Value};
pub use error::{Error, ErrorKind, Result};
pub use history::{Change, History, Run, RunId, State, Undo, Write};
pub use library::{
  Album, Cover, Duplicates, Item, Library, Likeness, Pin, PlaylistId, Song, SongId, Source,
};
pub use net::courier::{Identity, Image};
pub use ops::add::CatalogItem;
pub use ops::backup::{Backup, MissingFile};
pub use ops::marks::{PinAction, Tap};
pub use plan::{LinkTo, Outcome, Plan, Planner, Progress, Risk, Skipped, Stage};
pub use playlist::{Color, DrawnCover, NewPlaylist, Playlist, PlaylistEdit, PlaylistKind};
pub use sidecar::SidecarSigner;
pub use signer::{Headers, Signer};
pub use smart::{
  DateField, DateMatch, NumberField, NumberMatch, Pick, Rule, SmartRules, TextField, TextMatch,
};
pub use upload::{MusicFile, MusicFiles, UploadOptions};
