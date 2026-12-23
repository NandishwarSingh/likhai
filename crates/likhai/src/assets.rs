//! The icons in the app: the kit's own and a few more from the same set.

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    More,
    [
        Bot,
        CircleStop,
        ClockArrowLeft,
        Code,
        Image,
        ListTodo,
        LogIn,
        Paperclip,
        Pause,
        Play,
    ]
);

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match More.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut names = Assets.list(path)?;
        names.extend(More.list(path)?);
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;
    use gpui_kit::assets::IconName;

    #[test]
    fn has_the_kits_icons_and_more() {
        for icon in [IconName::Paperclip, IconName::Plus] {
            let icon = super::Icons.load(&icon.path()).unwrap().unwrap();
            assert!(icon.starts_with(b"<svg"));
        }
    }
}
