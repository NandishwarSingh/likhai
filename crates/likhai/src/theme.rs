//! likhai's own look: quiet greys, one ink blue, flat.

use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::{App, Hsla, Rgba, SharedString, Window};
use likhai_term::{Colors, Rgb};

const DARK: &str = include_str!("../themes/dark.json");
const LIGHT: &str = include_str!("../themes/light.json");

/// The system's own monospaced font. It has the box-drawing characters that
/// terminals need, and it's on every Mac.
pub const MONO: &str = ".SF NS Mono";

fn config(json: &str) -> Rc<ThemeConfig> {
    Rc::new(serde_json::from_str(json).expect("the theme files are part of the app"))
}

pub fn install(mode: ThemeMode, cx: &mut App) {
    let (dark, light) = (config(DARK), config(LIGHT));
    let family: SharedString = if cx.text_system().all_font_names().iter().any(|n| n == MONO) {
        MONO.into()
    } else {
        "Menlo".into()
    };
    let theme = Theme::global_mut(cx);
    theme.dark_theme = dark;
    theme.light_theme = light;
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| theme.mono_font_family = family);
}

pub fn switch(window: &mut Window, cx: &mut App) {
    let mode = if Theme::global(cx).is_dark() {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    let family = Theme::global(cx).mono_font_family.clone();
    Theme::change(mode, Some(window), cx);
    Theme::update(cx, |theme| theme.mono_font_family = family);
}

fn rgb(color: Hsla) -> Rgb {
    let color = Rgba::from(color);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "between 0 and 255 after the clamp"
    )]
    let byte = |part: f32| (part.clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgb(byte(color.r), byte(color.g), byte(color.b))
}

/// The same colours for programs in the terminal.
pub fn terminal(theme: &Theme) -> Colors {
    let c = &theme.colors;
    let (black, white) = if theme.is_dark() {
        (c.secondary_active, c.foreground)
    } else {
        // Programs write with "white" too, and it has to be readable.
        (c.foreground, c.muted_foreground)
    };
    let plain = [
        black, c.red, c.green, c.yellow, c.blue, c.magenta, c.cyan, white,
    ];
    let mut named = [Rgb::default(); 16];
    for (i, color) in plain.into_iter().enumerate() {
        named[i] = rgb(color);
        named[i + 8] = rgb(color);
    }
    named[8] = rgb(c.muted_foreground);
    named[15] = rgb(c.foreground);
    Colors {
        foreground: rgb(c.foreground),
        background: rgb(c.background),
        cursor: rgb(c.caret),
        named,
        dark: theme.is_dark(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn light_of(hex: &str) -> f64 {
        let part = |at: usize| {
            let v = f64::from(u8::from_str_radix(&hex[at..at + 2], 16).unwrap()) / 255.0;
            if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * part(1) + 0.7152 * part(3) + 0.0722 * part(5)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (a, b) = (light_of(a), light_of(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn text_is_readable_in_both_themes() {
        for file in [DARK, LIGHT] {
            let theme: Value = serde_json::from_str(file).unwrap();
            let colors = &theme["colors"];
            let of = |key: &str| colors[key].as_str().unwrap().to_string();
            let mut pairs = vec![];
            for ground in [
                "background",
                "sidebar.background",
                "popover.background",
                "list.hover.background",
            ] {
                for text in [
                    "foreground",
                    "muted.foreground",
                    "link",
                    "danger.background",
                    "success.background",
                    "warning.background",
                ] {
                    pairs.push((text.to_string(), of(text), of(ground)));
                }
            }
            pairs.push((
                "button".into(),
                of("primary.foreground"),
                of("primary.background"),
            ));
            pairs.push((
                "chosen row".into(),
                of("foreground"),
                of("list.active.background"),
            ));
            let line = theme["highlight"]["editor.active_line.background"]
                .as_str()
                .unwrap();
            for (name, style) in theme["highlight"]["syntax"].as_object().unwrap() {
                if let Some(color) = style["color"].as_str() {
                    pairs.push((name.clone(), color.into(), line.into()));
                }
            }
            for (name, text, ground) in pairs {
                let ratio = contrast(&text, &ground);
                assert!(
                    ratio >= 4.5,
                    "{}: {name} {text} on {ground} is {ratio:.2}",
                    theme["name"]
                );
            }
        }
    }
}
