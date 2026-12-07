//! Data model and `.zip` archive reader for LNReader backups (format v2).

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use zip::ZipArchive;

/// Top-level decoded LNReader backup.
#[derive(Debug, Default, Clone)]
pub struct LnBackup {
    pub version: Option<LnVersion>,
    pub categories: Vec<LnCategory>,
    pub plugins: Vec<LnPlugin>,
    pub novels: Vec<LnNovel>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LnVersion {
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub format_version: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LnCategory {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub sort: i64,
    #[serde(default)]
    pub novel_ids: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LnPlugin {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub site: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LnNovel {
    pub id: i64,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub plugin_id: String,
    pub name: String,
    #[serde(default)]
    pub cover: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub genres: Option<String>,
    #[serde(default)]
    pub in_library: bool,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub last_read_at: Option<String>,
    #[serde(default)]
    pub chapters: Vec<LnChapter>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LnChapter {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub novel_id: i64,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub release_time: Option<String>,
    #[serde(default)]
    pub bookmark: bool,
    #[serde(default = "default_true")]
    pub unread: bool,
    #[serde(default)]
    pub read_time: Option<String>,
    #[serde(default)]
    pub is_downloaded: bool,
    #[serde(default)]
    pub updated_time: Option<String>,
    #[serde(default)]
    pub chapter_number: Option<f64>,
    #[serde(default)]
    pub progress: Option<i64>,
    #[serde(default)]
    pub position: Option<i64>,
    #[serde(default)]
    pub scanlator: Option<String>,
}

fn default_true() -> bool {
    true
}

impl LnBackup {
    /// Reads and decodes an LNReader `.zip` backup from disk.
    pub fn from_file(path: &Path) -> Result<Self> {
        let file = File::open(path)
            .with_context(|| format!("failed to open LNReader backup {}", path.display()))?;
        Self::from_reader(file)
            .with_context(|| format!("failed to parse LNReader backup {}", path.display()))
    }

    /// Reads and decodes an LNReader `.zip` backup from any seekable reader.
    pub fn from_reader<R: Read + Seek>(reader: R) -> Result<Self> {
        let mut archive = ZipArchive::new(reader).context("not a valid .zip archive")?;

        let mut backup = LnBackup::default();
        let mut novel_entries: Vec<String> = Vec::new();

        for idx in 0..archive.len() {
            let entry = archive.by_index(idx)?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name()?.to_string();
            if name.starts_with("NovelAndChapters/") && name.ends_with(".json") {
                novel_entries.push(name);
            }
        }

        // Stable order so planning is deterministic regardless of zip entry order.
        novel_entries.sort();

        if let Some(raw) = read_optional_entry(&mut archive, "Version.json")? {
            backup.version = Some(
                serde_json::from_str(&raw).context("failed to decode Version.json in backup")?,
            );
        }

        if let Some(raw) = read_optional_entry(&mut archive, "Category.json")? {
            backup.categories =
                serde_json::from_str(&raw).context("failed to decode Category.json in backup")?;
        }

        if let Some(raw) = read_optional_entry(&mut archive, "Plugins.json")? {
            backup.plugins =
                serde_json::from_str(&raw).context("failed to decode Plugins.json in backup")?;
        }

        if novel_entries.is_empty() && backup.version.is_none() {
            bail!("archive does not look like an LNReader backup (missing Version.json and NovelAndChapters/*.json)");
        }

        for name in novel_entries {
            let mut entry = archive.by_name(&name)?;
            let mut raw = String::new();
            entry.read_to_string(&mut raw)?;
            let novel: LnNovel = serde_json::from_str(&raw)
                .with_context(|| format!("failed to decode {name} in LNReader backup"))?;
            backup.novels.push(novel);
        }

        Ok(backup)
    }

    /// Maps each novel ID to the category names it belongs to, in category sort order.
    pub fn categories_by_novel(&self) -> HashMap<i64, Vec<String>> {
        let mut cats: Vec<&LnCategory> = self.categories.iter().collect();
        cats.sort_by_key(|c| (c.sort, c.id));

        let mut map: HashMap<i64, Vec<String>> = HashMap::new();
        for cat in cats {
            for &novel_id in &cat.novel_ids {
                map.entry(novel_id).or_default().push(cat.name.clone());
            }
        }
        map
    }
}

fn read_optional_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Option<String>> {
    match archive.by_name(name) {
        Ok(mut entry) => {
            let mut buf = String::new();
            entry.read_to_string(&mut buf)?;
            Ok(Some(buf))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(err) => Err(err.into()),
    }
}
