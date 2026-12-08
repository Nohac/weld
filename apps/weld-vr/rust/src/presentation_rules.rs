//! Explicit local presentation preferences, not peer identity or permissions.
//! The test launcher supplies bounded rules; no emulator names live here.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
    sync::Arc,
};
use weld_client::{Extent, PresentationGroupId, PresentationRole, SurfaceBitratePreference};

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RuleInput")]
pub(crate) struct WindowRule {
    pub app_id: String,
    pub title_suffix: String,
    pub stereo: bool,
    pub size: Extent,
    pub slot: u32,
    pub bitrate: Option<SurfaceBitratePreference>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct WindowRules {
    pub entries: Vec<Arc<WindowRule>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleDocument {
    rules: Vec<WindowRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleInput {
    app_id: String,
    title_suffix: String,
    stereo: bool,
    width: u32,
    height: u32,
    slot: u32,
    #[serde(default)]
    bitrate: Option<RuleBitrate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleBitrate {
    group: PresentationGroupId,
    role: RuleRole,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RuleRole {
    Primary,
    Companion,
    Utility,
}

impl TryFrom<RuleInput> for WindowRule {
    type Error = anyhow::Error;

    fn try_from(rule: RuleInput) -> Result<Self> {
        ensure!(
            !rule.app_id.is_empty() && rule.app_id.len() <= 1024 && rule.title_suffix.len() <= 1024,
            "invalid window selector"
        );
        ensure!(
            crate::presentation::supported_extent(rule.width, rule.height),
            "rule exceeds receive pixel budget"
        );
        ensure!(
            !rule.stereo || rule.width.is_multiple_of(2),
            "packed stereo width must be even"
        );
        ensure!(rule.slot < 8, "panel slot exceeds window budget");
        Ok(Self {
            app_id: rule.app_id,
            title_suffix: rule.title_suffix,
            stereo: rule.stereo,
            size: Extent::new(rule.width, rule.height),
            slot: rule.slot,
            bitrate: rule.bitrate.map(|bitrate| SurfaceBitratePreference {
                group: bitrate.group,
                role: match bitrate.role {
                    RuleRole::Primary => PresentationRole::Primary,
                    RuleRole::Companion => PresentationRole::Companion,
                    RuleRole::Utility => PresentationRole::Utility,
                },
            }),
        })
    }
}

impl WindowRules {
    pub fn parse(text: &str) -> Result<Self> {
        ensure!(text.len() <= 4096, "presentation rules exceed 4096 bytes");
        let document: RuleDocument =
            serde_json::from_str(text).context("parse presentation rules JSON")?;
        ensure!(
            (1..=8).contains(&document.rules.len()),
            "presentation rules must contain between one and eight entries"
        );
        Ok(Self {
            entries: document.rules.into_iter().map(Arc::new).collect(),
        })
    }

    /// A fresh launch without a file restores ordinary presentation behavior.
    pub fn consume(directory: &Path) -> Result<Self> {
        let path = directory.join("presentation.rules");
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).context("open presentation rules"),
        };
        let mut text = String::new();
        file.take(4097)
            .read_to_string(&mut text)
            .context("read presentation rules")?;
        let rules = Self::parse(&text)?;
        std::fs::remove_file(path).context("consume presentation rules")?;
        Ok(rules)
    }

    pub fn select(&self, app_id: &str, title: &str) -> Option<&Arc<WindowRule>> {
        self.entries
            .iter()
            .find(|rule| rule.app_id == app_id && title.ends_with(&rule.title_suffix))
    }

    pub fn filtered(&self) -> bool {
        !self.entries.is_empty()
    }
}

