//! Themes: the built-in ones, `.toml` files, and Spicetify's `color.ini`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// An RGB colour, written as `#rrggbb` in files.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rgb(pub [u8; 3]);

impl Rgb {
    pub fn parse(text: &str) -> Option<Self> {
        let hex = text.trim().trim_start_matches('#');
        if hex.len() != 6 || !hex.is_ascii() {
            return None;
        }
        let part = |i| u8::from_str_radix(&hex[i..i + 2], 16).ok();
        Some(Self([part(0)?, part(2)?, part(4)?]))
    }

    /// Perceived brightness from 0 to 1.
    pub fn luminance(self) -> f32 {
        let [r, g, b] = self.0.map(|c| c as f32 / 255.0);
        0.299 * r + 0.587 * g + 0.114 * b
    }

    pub fn mix(self, other: Self, amount: f32) -> Self {
        Self(std::array::from_fn(|i| {
            let (a, b) = (self.0[i] as f32, other.0[i] as f32);
            (a + (b - a) * amount).round() as u8
        }))
    }

    /// Black or white with a hint of this colour, whichever reads better on top of it.
    pub fn readable_on_top(self) -> Self {
        if self.luminance() > 0.55 {
            Self([12, 10, 24]).mix(self, 0.08)
        } else {
            Self([255; 3])
        }
    }

    pub fn to_slint(self) -> slint::Color {
        slint::Color::from_rgb_u8(self.0[0], self.0[1], self.0[2])
    }
}

impl Serialize for Rgb {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let [r, g, b] = self.0;
        serializer.serialize_str(&format!("#{r:02x}{g:02x}{b:02x}"))
    }
}

impl<'de> Deserialize<'de> for Rgb {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("{text:?} is not a #rrggbb colour")))
    }
}

/// What the sliders control. All of it runs from 0 to 1.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Look {
    pub transparency: f32,
    pub glass_blur: f32,
    pub background_blur: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub rounding: f32,
    /// How much of the cover or picture shows over the theme's own colours.
    pub strength: f32,
    pub song_accent: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            transparency: 0.62,
            glass_blur: 0.5,
            background_blur: 0.6,
            brightness: 0.5,
            contrast: 0.5,
            saturation: 0.55,
            rounding: 0.6,
            strength: 0.6,
            song_accent: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Theme {
    pub name: String,
    #[serde(default)]
    pub author: String,
    /// The background gradient, from the top left to the bottom right.
    pub background: Vec<Rgb>,
    pub panel: Rgb,
    pub text: Rgb,
    pub accent: Rgb,
    /// Takes all its colours from the cover of the song that is playing.
    #[serde(default)]
    pub from_song: bool,
    #[serde(default)]
    pub look: Look,
}

impl Theme {
    /// The gradient's colour at `at`, from 0 to 1.
    pub fn gradient(&self, at: f32) -> Rgb {
        let last = self.background.len().saturating_sub(1);
        let place = at.clamp(0.0, 1.0) * last as f32;
        let index = place as usize;
        match (self.background.get(index), self.background.get(index + 1)) {
            (Some(&a), Some(&b)) => a.mix(b, place.fract()),
            (Some(&a), None) => a,
            _ => Rgb::default(),
        }
    }
}

pub fn built_in() -> Vec<(String, Theme)> {
    let theme = |name: &str, background: [&str; 3], panel, text, accent, look| {
        let rgb = |hex: &str| Rgb::parse(hex).expect("built-in colours are valid");
        let theme = Theme {
            name: name.into(),
            author: String::new(),
            background: background.map(rgb).into(),
            panel: rgb(panel),
            text: rgb(text),
            accent: rgb(accent),
            from_song: false,
            look,
        };
        (name.to_lowercase(), theme)
    };
    let look = Look::default();
    // What shows before the first song, and the accent for covers without a colour.
    let (id, clear) = theme(
        "Clear glass",
        ["#33406b", "#6b4f86", "#8a5a66"],
        "#101018",
        "#ffffff",
        "#eceaf4",
        Look {
            transparency: 0.84,
            glass_blur: 0.75,
            background_blur: 0.5,
            brightness: 0.45,
            saturation: 0.72,
            strength: 1.0,
            rounding: 0.68,
            ..look
        },
    );
    let clear = Theme {
        from_song: true,
        ..clear
    };
    vec![
        theme(
            "Crystal",
            ["#2b2e6b", "#43307e", "#1b4a78"],
            "#0c0c24",
            "#f5f3ff",
            "#a9a4ff",
            look,
        ),
        (id, clear),
        theme(
            "Midnight",
            ["#0d0d14", "#12121c", "#08080c"],
            "#000000",
            "#f2f2f5",
            "#8ea2ff",
            Look {
                strength: 0.3,
                brightness: 0.42,
                ..look
            },
        ),
        theme(
            "Aurora",
            ["#0c3b45", "#12605a", "#1f2f63"],
            "#04161c",
            "#effffb",
            "#6ff0c4",
            look,
        ),
        theme(
            "Blossom",
            ["#6b2a5e", "#8a3b66", "#3c2a6e"],
            "#1f0b20",
            "#fff2f9",
            "#ff9fd2",
            look,
        ),
        theme(
            "Ember",
            ["#5a1f1c", "#7a3a1c", "#2e1430"],
            "#1a0909",
            "#fff5ee",
            "#ffb072",
            look,
        ),
        theme(
            "Ruby",
            ["#7a0f22", "#a3142e", "#3d0715"],
            "#1c0409",
            "#fff1f2",
            "#ff7f8b",
            Look {
                saturation: 0.6,
                strength: 0.12,
                song_accent: false,
                ..look
            },
        ),
        theme(
            "Garnet",
            ["#2b0a14", "#43101f", "#12050a"],
            "#080204",
            "#fbeff1",
            "#e58a98",
            Look {
                strength: 0.06,
                brightness: 0.45,
                song_accent: false,
                ..look
            },
        ),
        theme(
            "Ocean",
            ["#0b2f5c", "#0f4c81", "#08213f"],
            "#041226",
            "#eff7ff",
            "#6cc4ff",
            look,
        ),
        theme(
            "Forest",
            ["#1d3b2a", "#2c5238", "#13261f"],
            "#07140d",
            "#f3fff4",
            "#a5e07c",
            look,
        ),
        theme(
            "Graphite",
            ["#2a2a2e", "#36363b", "#1c1c1f"],
            "#0c0c0d",
            "#f4f4f4",
            "#e6e6e6",
            Look {
                strength: 0.25,
                saturation: 0.2,
                song_accent: false,
                ..look
            },
        ),
        theme(
            "Porcelain",
            ["#e4e6f7", "#f3e7f3", "#dcebf5"],
            "#ffffff",
            "#1b1a2e",
            "#5b55e0",
            Look {
                transparency: 0.4,
                strength: 0.25,
                brightness: 0.55,
                ..look
            },
        ),
    ]
}

/// Every usable theme file in `folder`, by file name.
pub fn installed(folder: &Path) -> Vec<(String, Theme)> {
    let mut themes: Vec<_> = std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        })
        .filter_map(|path| {
            let id = path.file_name()?.to_str()?.to_string();
            Some((id, load(&path).ok()?))
        })
        .collect();
    themes.sort_by_key(|(_, theme)| theme.name.to_lowercase());
    themes
}

pub fn load(path: &Path) -> Result<Theme> {
    let text = std::fs::read_to_string(path)?;
    if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ini"))
    {
        // Spicetify themes are named by their folder.
        let name = path.parent().and_then(Path::file_name).unwrap_or_default();
        return from_spicetify(&text, &name.to_string_lossy());
    }
    let theme: Theme = toml::from_str(&text)?;
    if theme.background.is_empty() {
        bail!("the theme has no background colours");
    }
    Ok(theme)
}

/// Writes a theme into `folder` under a name not taken yet, and returns the file's name.
pub fn install(folder: &Path, theme: &Theme) -> Result<String> {
    std::fs::create_dir_all(folder)?;
    let safe: String = theme
        .name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let safe = match safe.trim() {
        "" => "theme",
        safe => safe,
    };
    let path = free_path(folder, safe);
    std::fs::write(&path, toml::to_string_pretty(theme)?)?;
    let name = path.file_name().context("theme file has no name")?;
    Ok(name.to_string_lossy().into_owned())
}

fn free_path(folder: &Path, name: &str) -> PathBuf {
    let mut path = folder.join(format!("{name}.toml"));
    let mut number = 2;
    while path.exists() {
        path = folder.join(format!("{name} {number}.toml"));
        number += 1;
    }
    path
}

/// Reads the first colour scheme of a Spicetify `color.ini`.
fn from_spicetify(text: &str, name: &str) -> Result<Theme> {
    let mut colours = HashMap::new();
    let mut scheme = None;
    for line in text.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            if scheme.is_some() && !colours.is_empty() {
                break;
            }
            scheme = Some(section.to_string());
        } else if let Some((key, value)) = line.split_once('=') {
            let value = value.split(';').next().unwrap_or_default();
            if let Some(colour) = Rgb::parse(value) {
                colours.insert(key.trim().to_lowercase(), colour);
            }
        }
    }
    let find = |keys: &[&str]| keys.iter().find_map(|key| colours.get(*key).copied());
    let main = find(&["main"]).context("this file has no \"main\" colour")?;
    let text = find(&["text"]).unwrap_or(Rgb([255; 3]));
    let accent = find(&["button", "button-active", "tab-active"]).unwrap_or(text);
    let side = find(&["sidebar", "player", "card"]).unwrap_or(main);
    let name = match (name, scheme.as_deref()) {
        ("", Some(scheme)) => scheme.to_string(),
        (name, Some(scheme)) if !scheme.eq_ignore_ascii_case(name) => format!("{name} {scheme}"),
        ("", None) => "Spicetify".into(),
        (name, _) => name.to_string(),
    };
    Ok(Theme {
        name,
        author: "Spicetify".into(),
        background: vec![main.mix(accent, 0.12), main, side.mix(accent, 0.06)],
        panel: side,
        text,
        accent,
        from_song: false,
        look: Look {
            strength: 0.2,
            song_accent: false,
            ..Look::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_survive_a_round_trip() -> Result<()> {
        let folder = tempfile::tempdir()?;
        for (_, theme) in built_in() {
            let file = install(folder.path(), &theme)?;
            assert_eq!(load(&folder.path().join(file))?, theme);
        }
        assert_eq!(installed(folder.path()).len(), built_in().len());

        // A second theme of the same name gets its own file.
        let (_, theme) = &built_in()[0];
        assert_eq!(install(folder.path(), theme)?, "Crystal 2.toml");
        Ok(())
    }

    #[test]
    fn names_cannot_escape_the_folder() -> Result<()> {
        let folder = tempfile::tempdir()?;
        let theme = Theme {
            from_song: true,
            name: r"..\..\evil/x".into(),
            ..built_in()[0].1.clone()
        };
        assert_eq!(install(folder.path(), &theme)?, "evil x.toml");
        Ok(())
    }

    #[test]
    fn reads_spicetify() -> Result<()> {
        let ini = "[Base]\ntext = FFFFFF\nmain = 1e1e2e ; dark\nsidebar=181825\nbutton = cba6f7\n[Other]\nmain = 000000";
        let theme = from_spicetify(ini, "Mocha")?;
        assert_eq!(theme.name, "Mocha Base");
        assert_eq!(theme.background[1], Rgb([0x1e, 0x1e, 0x2e]));
        assert_eq!(theme.accent, Rgb([0xcb, 0xa6, 0xf7]));
        assert!(from_spicetify("nothing here", "x").is_err());
        Ok(())
    }

    #[test]
    fn rejects_bad_colours() {
        for text in ["#12", "#12345g", "", "#ééé"] {
            assert_eq!(Rgb::parse(text), None, "{text}");
        }
    }
}
