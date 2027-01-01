//! Looks whether there is a newer Rustify. It only tells, installing is up to the user.

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::online;

const LATEST: &str = "https://api.github.com/repos/TheJinn2614/Rustify/releases/latest";
const PAGES: &str = "https://github.com/TheJinn2614/Rustify/releases/";

#[derive(Debug, PartialEq, Deserialize)]
pub struct Release {
    #[serde(rename = "tag_name")]
    pub version: String,
    /// Where to read about it and get it.
    #[serde(rename = "html_url")]
    pub page: String,
}

/// The newest release, if it is newer than this one.
pub fn newer() -> Result<Option<Release>> {
    read(&online::text(LATEST)?, env!("CARGO_PKG_VERSION"))
}

fn read(reply: &str, own: &str) -> Result<Option<Release>> {
    let mut release: Release = serde_json::from_str(reply)?;
    ensure!(release.page.starts_with(PAGES), "an unexpected address");
    release.version = release.version.trim_start_matches('v').into();
    let is_newer = parts(&release.version)? > parts(own)?;
    Ok(is_newer.then_some(release))
}

fn parts(version: &str) -> Result<Vec<u32>> {
    let parts = version.split('.').map(|part| part.parse().ok());
    parts.collect::<Option<_>>().context("an odd version")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_newer_from_older() -> Result<()> {
        let reply =
            |tag: &str, page: &str| format!(r#"{{"tag_name":"{tag}","html_url":"{page}"}}"#);
        let page = format!("{PAGES}tag/v0.10.0");
        let found = read(&reply("v0.10.0", &page), "0.9.1")?;
        assert_eq!(found.map(|release| release.version), Some("0.10.0".into()));
        assert!(read(&reply("v0.10.0", &page), "0.10.0")?.is_none());
        assert!(read(&reply("v0.10.0", &page), "1.0.0")?.is_none());
        assert!(read(&reply("v2.0.0", "https://example.com"), "1.0.0").is_err());
        assert!(read(&reply("nightly", &page), "1.0.0").is_err());
        Ok(())
    }
}
