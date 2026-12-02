//! The small amount of state `savants up` needs so `savants down` can undo it.
//!
//! The file records existence, not contents: restoring full settings at down
//! time would clobber edits the user made after `up`. `down` removes only the
//! Savants-owned keys and uses these flags to decide whether a file that is
//! empty afterwards should be deleted or kept.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const MANIFEST_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpManifest {
    pub version: u32,
    pub started_at: String,
    pub repo: Option<String>,
    pub settings_existed: bool,
    pub mcp_json_existed: bool,
    pub cursor_mcp_existed: bool,
    pub claude_md_existed: bool,
    #[serde(default)]
    pub claude_md_had_block_before: bool,
    pub local_mode: bool,
}

pub fn path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("up-manifest.json")
}

fn exists(path: &Path) -> bool {
    path.exists()
}

impl UpManifest {
    pub fn capture(repo: Option<String>, local_mode: bool) -> Self {
        Self {
            version: MANIFEST_VERSION,
            started_at: chrono::Utc::now().to_rfc3339(),
            repo,
            settings_existed: exists(
                &dirs::home_dir()
                    .unwrap_or_default()
                    .join(".claude")
                    .join("settings.json"),
            ),
            mcp_json_existed: exists(Path::new(".mcp.json")),
            cursor_mcp_existed: exists(Path::new(".cursor/mcp.json")),
            claude_md_existed: exists(Path::new("CLAUDE.md")),
            claude_md_had_block_before: std::fs::read_to_string("CLAUDE.md")
                .map(|c| c.contains(super::mcp::SAVANTS_CLAUDE_BLOCK))
                .unwrap_or(false),
            local_mode,
        }
    }

    /// Record the beginning of an up run. Re-running `up` while an earlier
    /// run is still active must not overwrite the original existence flags:
    /// those flags describe the state before Savants touched anything.
    pub fn begin(repo: Option<String>, local_mode: bool) -> Result<Self, String> {
        if let Some(mut existing) = Self::load() {
            if existing.version != MANIFEST_VERSION {
                existing = Self::capture(repo, local_mode);
            } else {
                existing.repo = repo.or(existing.repo);
                existing.local_mode |= local_mode;
            }
            existing.save()?;
            return Ok(existing);
        }
        let manifest = Self::capture(repo, local_mode);
        manifest.save()?;
        Ok(manifest)
    }

    pub fn load() -> Option<Self> {
        let raw = std::fs::read_to_string(path()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let raw = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, raw).map_err(|e| e.to_string())
    }

    pub fn remove() {
        let _ = std::fs::remove_file(path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_records_existence_not_contents() {
        let m = UpManifest::capture(Some("repo".to_string()), true);
        assert_eq!(m.version, MANIFEST_VERSION);
        assert!(m.local_mode);
        // The fields are booleans by design: no settings body is stored.
        let raw = serde_json::to_string(&m).unwrap();
        assert!(!raw.contains("ANTHROPIC_BASE_URL"));
        assert!(!raw.contains("hooks"));
    }
}
