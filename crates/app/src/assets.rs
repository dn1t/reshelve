use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};
use std::borrow::Cow;

icon_assets!(Icons, [ArrowUpDown, Disc, ListMusic, Music, UserRound]);

pub struct AppAssets;

impl AssetSource for AppAssets {
  fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
    match Icons.load(path)? {
      Some(icon) => Ok(Some(icon)),
      None => Assets.load(path),
    }
  }

  fn list(&self, path: &str) -> Result<Vec<SharedString>> {
    let mut paths = Icons.list(path)?;
    paths.extend(Assets.list(path)?);
    Ok(paths)
  }
}
