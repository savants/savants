//! External documentation sources — per-project doc indexing.
//!
//! Reads `.savants/docs.toml` from the project root and indexes external
//! documentation alongside repo docs. Supports local paths and URLs.
//!
//! Config format:
//! ```toml
//! [[sources]]
//! name = "kubernetes"
//! url = "https://kubernetes.io/docs/concepts/workloads/pods/"
//!
//! [[sources]]
//! name = "internal-runbooks"
//! path = "~/company-docs/runbooks/"
//! glob = "*.md"
//!
//! [[sources]]
//! name = "anthropic-api"
//! url = "https://docs.anthropic.com/en/docs/build-with-claude/tool-use"
//! ```

use std::path::{Path, PathBuf};
use colored::*;
use serde::{Deserialize, Serialize};

/// A documentation source from .savants/docs.toml
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocSource {
    pub name: String,
    /// Local directory or file path (supports ~)
    #[serde(default)]
    pub path: Option<String>,
    /// Remote URL to fetch
    #[serde(default)]
    pub url: Option<String>,
    /// Glob pattern for filtering files (default: "*.md")
    #[serde(default)]
    pub glob: Option<String>,
    /// Max depth for URL crawling (default: 0 = single page)
    #[serde(default)]
    pub depth: Option<u32>,
}

/// The full docs.toml config
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocsConfig {
    #[serde(default, rename = "sources")]
    pub sources: Vec<DocSource>,
}

impl DocsConfig {
    /// Load from .savants/docs.toml in the given repo directory.
    pub fn load(repo_dir: &str) -> Option<Self> {
        let config_path = Path::new(repo_dir).join(".savants").join("docs.toml");
        if !config_path.exists() {
            return None;
        }

        let content = std::fs::read_to_string(&config_path).ok()?;
        match toml::from_str::<DocsConfig>(&content) {
            Ok(config) => Some(config),
            Err(e) => {
                eprintln!("  {}: parsing .savants/docs.toml: {}", "Warning".yellow(), e);
                None
            }
        }
    }

    /// Save to .savants/docs.toml in the given repo directory.
    pub fn save(&self, repo_dir: &str) -> Result<(), String> {
        let dir = Path::new(repo_dir).join(".savants");
        std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir: {}", e))?;

        let content = toml::to_string_pretty(self).map_err(|e| format!("serialize: {}", e))?;
        let path = dir.join("docs.toml");
        std::fs::write(&path, content).map_err(|e| format!("write: {}", e))?;
        Ok(())
    }

    /// Load or create empty config.
    pub fn load_or_default(repo_dir: &str) -> Self {
        Self::load(repo_dir).unwrap_or(DocsConfig { sources: Vec::new() })
    }
}

/// Resolve a source to local markdown files, fetching URLs if needed.
/// Returns Vec<(relative_path, content)>.
pub fn resolve_source(source: &DocSource, repo_dir: &str) -> Vec<(String, String)> {
    if let Some(ref path) = source.path {
        resolve_local_source(&source.name, path, source.glob.as_deref())
    } else if let Some(ref url) = source.url {
        resolve_url_source(&source.name, url, repo_dir)
    } else {
        eprintln!("  {}: source '{}' has no path or url", "Warning".yellow(), source.name);
        Vec::new()
    }
}

/// Resolve a local directory/file source.
fn resolve_local_source(name: &str, path: &str, glob_pattern: Option<&str>) -> Vec<(String, String)> {
    let expanded = shellexpand::tilde(path).to_string();
    let base = Path::new(&expanded);

    if !base.exists() {
        eprintln!("  {}: source '{}' path not found: {}", "Warning".yellow(), name, path);
        return Vec::new();
    }

    let mut results = Vec::new();
    let pattern = glob_pattern.unwrap_or("*.md");

    if base.is_file() {
        // Single file
        if let Ok(content) = std::fs::read_to_string(base) {
            let rel = format!("{}/{}", name, base.file_name().unwrap_or_default().to_string_lossy());
            results.push((rel, content));
        }
    } else {
        // Directory — walk and filter by glob
        for entry in walkdir::WalkDir::new(base)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !["node_modules", ".git", "target", "__pycache__", ".venv"].iter().any(|d| n == *d)
            })
            .filter_map(|e| e.ok())
        {
            if !entry.file_type().is_file() {
                continue;
            }

            let file_path = entry.path();
            let file_name = file_path.file_name().unwrap_or_default().to_string_lossy();

            // Simple glob matching
            if !matches_glob(&file_name, pattern) {
                continue;
            }

            if let Ok(content) = std::fs::read_to_string(file_path) {
                let rel = file_path.strip_prefix(base)
                    .unwrap_or(file_path)
                    .to_string_lossy()
                    .to_string();
                results.push((format!("{}/{}", name, rel), content));
            }
        }
    }

    results
}

/// Simple glob matching (supports *.ext and * patterns).
fn matches_glob(filename: &str, pattern: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    // Single-extension fast path only applies when there's no comma list —
    // otherwise "*.md,*.txt" gets treated as one literal extension
    // ("md,*.txt") and never falls through to the comma-splitting loop
    // below, so it always returns false. This was the actual bug behind
    // test_matches_glob failing (and, unnoticed, breaking multi-extension
    // doc filters at runtime).
    if !pattern.contains(',') {
        if let Some(ext) = pattern.strip_prefix("*.") {
            return filename.ends_with(&format!(".{}", ext));
        }
    }
    // Comma-separated extensions: "*.md,*.txt,*.rst"
    for part in pattern.split(',') {
        let part = part.trim();
        if let Some(ext) = part.strip_prefix("*.") {
            if filename.ends_with(&format!(".{}", ext)) {
                return true;
            }
        } else if filename == part {
            return true;
        }
    }
    false
}

/// Fetch a URL, convert HTML to markdown-like text, and cache locally.
fn resolve_url_source(name: &str, url: &str, repo_dir: &str) -> Vec<(String, String)> {
    let cache_dir = cache_dir_for_source(name, repo_dir);
    let cache_file = cache_dir.join("content.md");
    let meta_file = cache_dir.join("meta.json");

    // Check cache freshness (24h default)
    if cache_file.exists() && meta_file.exists() {
        if let Ok(meta_str) = std::fs::read_to_string(&meta_file) {
            if let Ok(meta) = serde_json::from_str::<serde_json::Value>(&meta_str) {
                if let Some(fetched_at) = meta.get("fetched_at").and_then(|v| v.as_str()) {
                    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(fetched_at) {
                        let age = chrono::Utc::now().signed_duration_since(dt);
                        if age.num_hours() < 24 {
                            // Cache is fresh
                            if let Ok(content) = std::fs::read_to_string(&cache_file) {
                                let rel = format!("{}/cached.md", name);
                                return vec![(rel, content)];
                            }
                        }
                    }
                }
            }
        }
    }

    // Fetch the URL — use a separate thread to avoid tokio runtime conflict
    // (reqwest::blocking creates its own runtime, which panics inside async context)
    println!("    Fetching {}...", url.cyan());

    let url_owned = url.to_string();
    let name_owned = name.to_string();
    let cache_file_clone = cache_file.clone();

    let fetch_result = std::thread::spawn(move || -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .user_agent("savants-cli/2.0")
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| format!("HTTP client: {}", e))?;

        let response = client.get(&url_owned).send()
            .map_err(|e| format!("fetching '{}': {}", name_owned, e))?;

        if !response.status().is_success() {
            return Err(format!("'{}' returned HTTP {}", name_owned, response.status()));
        }

        response.text().map_err(|e| format!("reading response: {}", e))
    }).join();

    let body = match fetch_result {
        Ok(Ok(body)) => body,
        Ok(Err(e)) => {
            eprintln!("  {}: {}", "Warning".yellow(), e);
            if cache_file.exists() {
                if let Ok(content) = std::fs::read_to_string(&cache_file) {
                    return vec![(format!("{}/cached.md", name), content)];
                }
            }
            return Vec::new();
        }
        Err(_) => {
            eprintln!("  {}: fetch thread panicked for '{}'", "Warning".yellow(), name);
            if cache_file.exists() {
                if let Ok(content) = std::fs::read_to_string(&cache_file) {
                    return vec![(format!("{}/cached.md", name), content)];
                }
            }
            return Vec::new();
        }
    };

    // Convert HTML to markdown-like text
    let content = if body.trim_start().starts_with('<') || body.contains("<!DOCTYPE") || body.contains("<html") {
        html_to_markdown(&body)
    } else {
        // Already markdown or plain text
        body
    };

    // Cache it
    std::fs::create_dir_all(&cache_dir).ok();
    std::fs::write(&cache_file, &content).ok();
    let meta = serde_json::json!({
        "url": url,
        "fetched_at": chrono::Utc::now().to_rfc3339(),
        "size_bytes": content.len(),
    });
    std::fs::write(&meta_file, serde_json::to_string_pretty(&meta).unwrap_or_default()).ok();

    let rel = format!("{}/fetched.md", name);
    vec![(rel, content)]
}

/// Get the cache directory for a source.
fn cache_dir_for_source(name: &str, repo_dir: &str) -> PathBuf {
    // Use repo-specific cache to avoid conflicts
    let repo_name = Path::new(repo_dir)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    dirs::home_dir()
        .unwrap_or_default()
        .join(".savants")
        .join("doc-cache")
        .join(&repo_name)
        .join(name)
}

/// Convert HTML to readable markdown-like text.
/// Extracts headings, paragraphs, lists, and code blocks.
fn html_to_markdown(html: &str) -> String {
    let mut result = String::new();
    let mut in_tag = false;
    let mut tag_name = String::new();
    let mut collecting_tag = false;
    let mut in_pre = false;
    let mut in_code = false;
    let mut in_script = false;
    let mut in_style = false;
    let mut in_nav = false;
    let mut last_was_newline = false;

    let chars: Vec<char> = html.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        let ch = chars[i];

        if ch == '<' {
            in_tag = true;
            collecting_tag = true;
            tag_name.clear();
            i += 1;
            continue;
        }

        if ch == '>' && in_tag {
            in_tag = false;
            collecting_tag = false;

            let tag_lower = tag_name.to_lowercase();
            let is_closing = tag_lower.starts_with('/');
            let clean_tag = tag_lower.trim_start_matches('/');
            // Strip attributes
            let clean_tag = clean_tag.split_whitespace().next().unwrap_or("");

            match clean_tag {
                "script" => in_script = !is_closing,
                "style" => in_style = !is_closing,
                "nav" | "header" | "footer" => in_nav = !is_closing,
                "pre" => {
                    if !is_closing {
                        in_pre = true;
                        result.push_str("\n```\n");
                    } else {
                        in_pre = false;
                        result.push_str("\n```\n");
                    }
                }
                "code" => {
                    if !in_pre {
                        in_code = !is_closing;
                        result.push('`');
                    }
                }
                "h1" if !is_closing => result.push_str("\n# "),
                "h2" if !is_closing => result.push_str("\n## "),
                "h3" if !is_closing => result.push_str("\n### "),
                "h4" if !is_closing => result.push_str("\n#### "),
                "h5" if !is_closing => result.push_str("\n##### "),
                "h6" if !is_closing => result.push_str("\n###### "),
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if is_closing => result.push('\n'),
                "p" | "div" | "section" | "article" if is_closing => {
                    if !last_was_newline {
                        result.push_str("\n\n");
                        last_was_newline = true;
                    }
                }
                "br" => result.push('\n'),
                "li" if !is_closing => result.push_str("\n- "),
                "li" if is_closing => {} // handled by the prefix
                "tr" if is_closing => result.push('\n'),
                "td" | "th" if is_closing => result.push_str(" | "),
                _ => {}
            }

            i += 1;
            continue;
        }

        if in_tag && collecting_tag {
            tag_name.push(ch);
            i += 1;
            continue;
        }

        // Skip script/style/nav content
        if in_script || in_style || in_nav {
            i += 1;
            continue;
        }

        // Handle HTML entities
        if ch == '&' {
            let rest: String = chars[i..std::cmp::min(i + 10, len)].iter().collect();
            if rest.starts_with("&amp;") {
                result.push('&');
                i += 5;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&lt;") {
                result.push('<');
                i += 4;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&gt;") {
                result.push('>');
                i += 4;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&quot;") {
                result.push('"');
                i += 6;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&#39;") || rest.starts_with("&apos;") {
                result.push('\'');
                i += if rest.starts_with("&#39;") { 5 } else { 6 };
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&nbsp;") {
                result.push(' ');
                i += 6;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&mdash;") {
                result.push_str("--");
                i += 7;
                last_was_newline = false;
                continue;
            } else if rest.starts_with("&ndash;") {
                result.push('-');
                i += 7;
                last_was_newline = false;
                continue;
            }
        }

        // Regular character
        if ch == '\n' || ch == '\r' {
            if in_pre {
                result.push(ch);
            } else if !last_was_newline {
                result.push(' ');
            }
        } else {
            result.push(ch);
            last_was_newline = false;
        }

        i += 1;
    }

    // Clean up: collapse multiple blank lines
    let mut cleaned = String::new();
    let mut consecutive_blanks = 0;
    for line in result.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            consecutive_blanks += 1;
            if consecutive_blanks <= 2 {
                cleaned.push('\n');
            }
        } else {
            consecutive_blanks = 0;
            cleaned.push_str(trimmed);
            cleaned.push('\n');
        }
    }

    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_matches_glob() {
        assert!(matches_glob("readme.md", "*.md"));
        assert!(matches_glob("guide.txt", "*.txt"));
        assert!(!matches_glob("readme.md", "*.txt"));
        assert!(matches_glob("anything", "*"));
        assert!(matches_glob("readme.md", "*.md,*.txt"));
        assert!(matches_glob("notes.txt", "*.md,*.txt"));
        assert!(!matches_glob("image.png", "*.md,*.txt"));
    }

    #[test]
    fn test_html_to_markdown() {
        let html = "<h1>Title</h1><p>Some paragraph text.</p><ul><li>Item 1</li><li>Item 2</li></ul>";
        let md = html_to_markdown(html);
        assert!(md.contains("# Title"));
        assert!(md.contains("Some paragraph text"));
        assert!(md.contains("- Item 1"));
        assert!(md.contains("- Item 2"));
    }

    #[test]
    fn test_html_strips_scripts() {
        let html = "<p>Real content</p><script>alert('xss')</script><p>More content</p>";
        let md = html_to_markdown(html);
        assert!(md.contains("Real content"));
        assert!(md.contains("More content"));
        assert!(!md.contains("alert"));
    }

    #[test]
    fn test_html_code_blocks() {
        let html = "<pre><code>fn main() {\n  println!(\"hello\");\n}</code></pre>";
        let md = html_to_markdown(html);
        assert!(md.contains("```"));
        assert!(md.contains("fn main()"));
    }

    #[test]
    fn test_docs_config_parse() {
        let toml_str = r#"
[[sources]]
name = "kubernetes"
url = "https://kubernetes.io/docs/"

[[sources]]
name = "runbooks"
path = "~/docs/runbooks"
glob = "*.md,*.txt"
"#;
        let config: DocsConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.sources.len(), 2);
        assert_eq!(config.sources[0].name, "kubernetes");
        assert!(config.sources[0].url.is_some());
        assert_eq!(config.sources[1].name, "runbooks");
        assert!(config.sources[1].path.is_some());
        assert_eq!(config.sources[1].glob.as_deref(), Some("*.md,*.txt"));
    }
}
