#![forbid(unsafe_code)]

use flate2::read::GzDecoder;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tar::Archive;
use walkdir::WalkDir;

const USER_AGENT: &str = "crate-mcp/0.1 (claude-mcp-tool)";
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

// Cache TTLs in seconds
const TTL_INFO: u64 = 3600; // 1 hour
const TTL_README: u64 = 86400; // 24 hours
const TTL_DOCS: u64 = 86400; // 24 hours
const TTL_LOCAL_INDEX: u64 = 300; // 5 minutes

const DOC_DIR_NAMES: &[&str] = &["docs", "doc", "documentation", "guide", "book"];

// ── Cache ───────────────────────────────────────────────────────────────────

fn cache_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".cache").join("crate-mcp")
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn cache_read(category: &str, key: &str, ttl: u64) -> Option<Value> {
    let path = cache_dir().join(category).join(format!("{key}.json"));
    let text = fs::read_to_string(path).ok()?;
    let wrapper: Value = serde_json::from_str(&text).ok()?;
    let cached_at = wrapper["cached_at"].as_u64()?;
    if now_secs().saturating_sub(cached_at) < ttl {
        Some(wrapper["data"].clone())
    } else {
        None
    }
}

fn cache_write(category: &str, key: &str, data: &Value) {
    let dir = cache_dir().join(category);
    let _ = fs::create_dir_all(&dir);
    let wrapper = json!({
        "cached_at": now_secs(),
        "data": data,
    });
    let path = dir.join(format!("{key}.json"));
    let _ = fs::write(path, serde_json::to_string(&wrapper).unwrap_or_default());
}

fn cache_list_category(category: &str) -> Vec<(String, Value)> {
    let dir = cache_dir().join(category);
    let mut results = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(key) = name.strip_suffix(".json") {
                if let Ok(text) = fs::read_to_string(entry.path()) {
                    if let Ok(wrapper) = serde_json::from_str::<Value>(&text) {
                        results.push((key.to_string(), wrapper["data"].clone()));
                    }
                }
            }
        }
    }
    results.sort_by(|a, b| a.0.cmp(&b.0));
    results
}

// ── HTTP helpers ────────────────────────────────────────────────────────────

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(HTTP_TIMEOUT)
        .timeout_write(Duration::from_secs(10))
        .user_agent(USER_AGENT)
        .build()
}

fn http_get_json(url: &str) -> Result<Value, String> {
    match agent().get(url).call() {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("JSON parse error: {e}")),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(format!("HTTP {code}: {body}"))
        }
        Err(e) => Err(format!("Request failed: {e}")),
    }
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    match agent().get(url).call() {
        Ok(resp) => {
            let mut bytes = Vec::new();
            resp.into_reader()
                .take(50 * 1024 * 1024) // 50MB max
                .read_to_end(&mut bytes)
                .map_err(|e| format!("Read error: {e}"))?;
            Ok(bytes)
        }
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(e) => Err(format!("Request failed: {e}")),
    }
}

fn http_get_text(url: &str) -> Result<String, String> {
    match agent().get(url).call() {
        Ok(resp) => resp.into_string().map_err(|e| format!("Read error: {e}")),
        Err(ureq::Error::Status(code, _)) => Err(format!("HTTP {code}")),
        Err(e) => Err(format!("Request failed: {e}")),
    }
}

// ── crates.io API ───────────────────────────────────────────────────────────

fn fetch_crate_info(name: &str) -> Result<Value, String> {
    if let Some(cached) = cache_read("info", name, TTL_INFO) {
        return Ok(cached);
    }
    let url = format!("https://crates.io/api/v1/crates/{name}");
    let data = http_get_json(&url)?;
    cache_write("info", name, &data);
    Ok(data)
}

fn get_latest_version(info: &Value) -> Option<String> {
    info["crate"]["newest_version"]
        .as_str()
        .map(|s| s.to_string())
        .or_else(|| {
            info["versions"]
                .as_array()?
                .iter()
                .find(|v| !v["yanked"].as_bool().unwrap_or(true))?["num"]
                .as_str()
                .map(|s| s.to_string())
        })
}

fn resolve_version(name: &str, explicit: Option<&str>) -> Result<String, String> {
    if let Some(v) = explicit {
        return Ok(v.to_string());
    }
    let info = fetch_crate_info(name)?;
    get_latest_version(&info).ok_or_else(|| format!("Could not determine latest version for {name}"))
}

fn fetch_readme(name: &str, version: &str) -> Result<String, String> {
    let cache_key = format!("{name}-{version}");
    if let Some(cached) = cache_read("readme", &cache_key, TTL_README) {
        return cached
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| "Cache format error".into());
    }

    // Download .crate tarball and extract README
    let url = format!("https://crates.io/api/v1/crates/{name}/{version}/download");
    let bytes = http_get_bytes(&url)?;

    let decoder = GzDecoder::new(&bytes[..]);
    let mut archive = Archive::new(decoder);
    let entries = archive.entries().map_err(|e| format!("Tar error: {e}"))?;

    for entry in entries {
        let mut entry = entry.map_err(|e| format!("Tar entry error: {e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("Path error: {e}"))?
            .to_path_buf();
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_uppercase();

        if filename.starts_with("README") {
            let mut content = String::new();
            entry
                .read_to_string(&mut content)
                .map_err(|e| format!("Read error: {e}"))?;
            cache_write("readme", &cache_key, &Value::String(content.clone()));
            return Ok(content);
        }
    }

    Err(format!("No README found in {name}-{version}"))
}

// ── docs.rs ─────────────────────────────────────────────────────────────────

/// Extract text between two markers in a string (case-insensitive search for start).
fn extract_between(html: &str, start_marker: &str, end_marker: &str) -> Option<String> {
    let lower = html.to_lowercase();
    let start_lower = start_marker.to_lowercase();
    let start = lower.find(&start_lower)?;
    // Find the closing > of the start tag
    let content_start = html[start..].find('>')? + start + 1;
    let rest = &html[content_start..];
    // Find the end marker
    let end = rest.to_lowercase().find(&end_marker.to_lowercase())?;
    Some(rest[..end].to_string())
}

fn strip_html(html: &str) -> String {
    // Try to extract just the main content from docs.rs pages
    let content = extract_between(html, "id=\"main-content\"", "</section>")
        .or_else(|| extract_between(html, "<main", "</main>"))
        .unwrap_or_else(|| html.to_string());

    let mut result = content;

    // Remove <script>…</script>, <style>…</style>, <nav>…</nav>
    for tag in &["script", "style", "nav", "rustdoc-toolbar", "button"] {
        loop {
            let open = format!("<{tag}");
            let close = format!("</{tag}>");
            let lower = result.to_lowercase();
            if let Some(start) = lower.find(&open) {
                if let Some(end_offset) = lower[start..].find(&close) {
                    let end = start + end_offset + close.len();
                    result = format!("{}{}", &result[..start], &result[end..]);
                    continue;
                }
            }
            break;
        }
    }

    // Also remove self-closing and void elements we don't want
    // Remove <details class="toggle"...>...<summary>...</summary> wrappers but keep inner content
    // Remove <summary class="hideme">...</summary>
    loop {
        let lower = result.to_lowercase();
        if let Some(start) = lower.find("<summary class=\"hideme\"") {
            if let Some(end_offset) = lower[start..].find("</summary>") {
                let end = start + end_offset + "</summary>".len();
                result = format!("{}{}", &result[..start], &result[end..]);
                continue;
            }
        }
        break;
    }

    // Convert <code> to backticks
    result = result.replace("<code>", "`").replace("</code>", "`");

    // Convert <a href="...">text</a> — keep just the text
    // (links aren't useful in plain text context)

    // Block-level elements → newlines
    for tag in &[
        "br", "p", "div", "li", "tr", "dt", "dd", "h1", "h2", "h3", "h4", "h5", "h6",
        "section", "article", "pre", "details", "summary",
    ] {
        result = result.replace(&format!("</{tag}>"), "\n");
        // Opening tags (with possible attributes)
        let open = format!("<{tag}");
        let mut out = String::with_capacity(result.len());
        let mut rest = result.as_str();
        while let Some(pos) = rest.find(&open) {
            out.push_str(&rest[..pos]);
            out.push('\n');
            rest = &rest[pos + open.len()..];
            if let Some(gt) = rest.find('>') {
                rest = &rest[gt + 1..];
            }
        }
        out.push_str(rest);
        result = out;
    }

    // Strip remaining tags
    let mut clean = String::with_capacity(result.len());
    let mut in_tag = false;
    for ch in result.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => clean.push(ch),
            _ => {}
        }
    }

    // Decode common HTML entities
    let clean = clean
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");

    // Collapse whitespace: trim lines, remove runs of blank lines
    let mut compressed = Vec::new();
    let mut prev_empty = false;
    for line in clean.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !prev_empty {
                compressed.push("");
            }
            prev_empty = true;
        } else {
            compressed.push(trimmed);
            prev_empty = false;
        }
    }

    compressed.join("\n").trim().to_string()
}

fn fetch_docs(name: &str, version: &str, path: Option<&str>) -> Result<String, String> {
    let doc_path = path.unwrap_or("");
    let cache_key = format!(
        "{name}-{version}-{}",
        if doc_path.is_empty() {
            "index"
        } else {
            doc_path
        }
    );

    if let Some(cached) = cache_read("docs", &cache_key, TTL_DOCS) {
        return cached
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| "Cache format error".into());
    }

    let crate_name = name.replace('-', "_");
    let url = if doc_path.is_empty() {
        format!("https://docs.rs/{name}/{version}/{crate_name}/")
    } else {
        format!("https://docs.rs/{name}/{version}/{crate_name}/{doc_path}")
    };

    let html = http_get_text(&url)?;
    let mut text = strip_html(&html);

    // Truncate if very large
    if text.len() > 50_000 {
        text.truncate(50_000);
        text.push_str(&format!("\n\n[Truncated — full docs at {url}]"));
    }

    cache_write("docs", &cache_key, &Value::String(text.clone()));
    Ok(text)
}

// ── Local repo scanning ─────────────────────────────────────────────────────

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn path_relative_to_home(path: &Path) -> String {
    let home = home_dir();
    path.strip_prefix(&home)
        .unwrap_or(path)
        .to_string_lossy()
        .to_string()
}

fn file_mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse Cargo.lock without a TOML library — the format is trivially regular.
fn parse_cargo_lock(content: &str) -> Vec<(String, String)> {
    let mut deps = Vec::new();
    let mut name: Option<String> = None;
    let mut version: Option<String> = None;

    for line in content.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            if let (Some(n), Some(v)) = (name.take(), version.take()) {
                deps.push((n, v));
            }
            name = None;
            version = None;
        } else if let Some(rest) = line.strip_prefix("name = \"") {
            name = rest.strip_suffix('"').map(|s| s.to_string());
        } else if let Some(rest) = line.strip_prefix("version = \"") {
            version = rest.strip_suffix('"').map(|s| s.to_string());
        }
    }
    // Flush last package
    if let (Some(n), Some(v)) = (name, version) {
        deps.push((n, v));
    }
    deps
}

/// Find documentation directories and root markdown files in a repo.
fn discover_docs(repo_root: &Path) -> (Vec<String>, Vec<String>) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    // Check common doc directory names
    for &name in DOC_DIR_NAMES {
        if repo_root.join(name).is_dir() {
            dirs.push(name.to_string());
        }
    }

    // Check for built rustdoc
    let target_doc = repo_root.join("target").join("doc");
    if target_doc.is_dir() {
        dirs.push("target/doc".to_string());
    }

    // Find markdown files in repo root
    if let Ok(entries) = fs::read_dir(repo_root) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                let lower = name.to_lowercase();
                if lower.ends_with(".md") || lower.ends_with(".txt") || lower.ends_with(".rst") {
                    // Skip changelogs — they're rarely useful for API understanding
                    if !lower.starts_with("changelog") && !lower.starts_with("changes") {
                        files.push(name.to_string());
                    }
                }
            }
        }
    }
    files.sort();
    (dirs, files)
}

/// Scan ~/ for Rust projects. Returns a JSON index.
fn scan_local_repos() -> Value {
    let home = home_dir();
    let start = std::time::Instant::now();

    let mut repos = Vec::new();

    let walker = WalkDir::new(&home)
        .follow_links(false)
        .max_depth(8) // Don't descend forever
        .into_iter()
        .filter_entry(|e| {
            if !e.file_type().is_dir() {
                return true;
            }
            let name = e.file_name().to_str().unwrap_or("");
            // Skip hidden dirs, build outputs, package managers, caches
            !name.starts_with('.')
                && !matches!(
                    name,
                    "target"
                        | "node_modules"
                        | "__pycache__"
                        | ".git"
                        | "vendor"
                        | "dist"
                        | "build"
                )
        });

    for entry in walker.flatten() {
        if entry.file_name() != "Cargo.lock" {
            continue;
        }
        let lock_path = entry.path();
        let Some(parent) = lock_path.parent() else {
            continue;
        };
        // Must have a sibling Cargo.toml — confirms it's a real project root
        if !parent.join("Cargo.toml").exists() {
            continue;
        }

        let lock_mtime = file_mtime_secs(lock_path);
        let deps = fs::read_to_string(lock_path)
            .map(|c| parse_cargo_lock(&c))
            .unwrap_or_default();
        let (doc_dirs, doc_files) = discover_docs(parent);

        let dep_array: Vec<Value> = deps
            .iter()
            .map(|(n, v)| json!([n, v]))
            .collect();

        repos.push(json!({
            "path": parent.to_string_lossy(),
            "rel_path": path_relative_to_home(parent),
            "lock_mtime": lock_mtime,
            "deps": dep_array,
            "doc_dirs": doc_dirs,
            "doc_files": doc_files,
        }));
    }

    let elapsed_ms = start.elapsed().as_millis() as u64;

    let index = json!({
        "scanned_at": now_secs(),
        "scan_duration_ms": elapsed_ms,
        "repo_count": repos.len(),
        "repos": repos,
    });

    cache_write("local", "index", &index);
    index
}

/// Load index, but only re-scan repos whose Cargo.lock mtime changed.
fn load_local_index_incremental() -> Value {
    // Try loading existing (even expired) cache for incremental update
    let existing = cache_read("local", "index", u64::MAX); // ignore TTL for reading
    let scanned_at = existing
        .as_ref()
        .and_then(|v| v["scanned_at"].as_u64())
        .unwrap_or(0);

    // If recent enough, just return
    if now_secs().saturating_sub(scanned_at) < TTL_LOCAL_INDEX {
        if let Some(cached) = existing {
            return cached;
        }
    }

    // Otherwise do a full scan (incremental updates are complex with walkdir)
    scan_local_repos()
}

/// List files inside a doc directory, recursively up to depth 3.
fn list_doc_dir_contents(dir: &Path, prefix: &str) -> Vec<String> {
    let mut files = Vec::new();
    let walker = WalkDir::new(dir)
        .max_depth(3)
        .follow_links(false)
        .sort_by_file_name();

    for entry in walker.into_iter().flatten() {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_str().unwrap_or("");
            let lower = name.to_lowercase();
            // Only list documentation-ish files
            if lower.ends_with(".md")
                || lower.ends_with(".txt")
                || lower.ends_with(".rst")
                || lower.ends_with(".adoc")
                || lower.ends_with(".html")
                || lower.ends_with(".toml")
            {
                let rel = entry
                    .path()
                    .strip_prefix(dir)
                    .unwrap_or(entry.path())
                    .to_string_lossy();
                if prefix.is_empty() {
                    files.push(rel.to_string());
                } else {
                    files.push(format!("{prefix}/{rel}"));
                }
            }
        }
    }
    files
}

// ── MCP protocol ────────────────────────────────────────────────────────────

fn handle_initialize() -> Result<Value, String> {
    Ok(json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {
            "tools": {}
        },
        "serverInfo": {
            "name": "crate-mcp",
            "version": "0.1.0"
        }
    }))
}

fn handle_tools_list() -> Result<Value, String> {
    Ok(json!({
        "tools": [
            {
                "name": "cargo_crate_info",
                "description": "Get the latest version, metadata, and feature flags for a Rust crate from crates.io. Returns version, description, repository URL, documentation URL, download count, license, features, and recent versions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Crate name (e.g. 'serde', 'tokio', 'archmage')"
                        }
                    },
                    "required": ["name"]
                }
            },
            {
                "name": "cargo_crate_readme",
                "description": "Get the full README content for a Rust crate. Extracts the README from the published crate package. Essential for understanding a crate's API patterns and usage before using it.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Crate name"
                        },
                        "version": {
                            "type": "string",
                            "description": "Specific version (omit for latest)"
                        }
                    },
                    "required": ["name"]
                }
            },
            {
                "name": "cargo_crate_docs",
                "description": "Fetch rendered documentation from docs.rs for a Rust crate. Returns the crate-level docs by default, or docs for a specific item if path is given.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Crate name"
                        },
                        "version": {
                            "type": "string",
                            "description": "Specific version (omit for latest)"
                        },
                        "path": {
                            "type": "string",
                            "description": "Path to specific docs page (e.g. 'struct.Vec.html', 'trait.Iterator.html', 'index.html')"
                        }
                    },
                    "required": ["name"]
                }
            },
            {
                "name": "cargo_list_cached",
                "description": "List all previously looked-up crates with their latest cached versions and descriptions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            },
            {
                "name": "cargo_local_versions",
                "description": "Find which local Rust projects (under ~/) use a given crate and what version they have locked. Compares with the latest version on crates.io to flag outdated dependencies. Scans Cargo.lock files across all local repos.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Crate name to search for in local projects"
                        }
                    },
                    "required": ["name"]
                }
            },
            {
                "name": "cargo_local_docs",
                "description": "Discover and read documentation from a local Rust project. Without a file parameter, lists all available documentation (doc directories, markdown files). With a file parameter, reads and returns the content of that specific doc file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the repo root (absolute or relative to ~/). Use cargo_local_versions to find repo paths."
                        },
                        "file": {
                            "type": "string",
                            "description": "Relative path to a specific doc file to read (e.g. 'README.md', 'docs/guide.md')"
                        }
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "cargo_scan_repos",
                "description": "Force a fresh scan of all Rust projects under ~/. Returns summary statistics: number of repos found, total unique dependencies, scan duration. The scan results are cached for 5 minutes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        ]
    }))
}

fn make_text_result(text: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": text
        }]
    })
}

fn make_error_result(text: &str) -> Value {
    json!({
        "content": [{
            "type": "text",
            "text": text
        }],
        "isError": true
    })
}

fn handle_tools_call(params: &Value) -> Result<Value, String> {
    let tool_name = params["name"].as_str().ok_or("Missing tool name")?;
    let args = &params["arguments"];

    let result = match tool_name {
        "cargo_crate_info" => tool_crate_info(args),
        "cargo_crate_readme" => tool_crate_readme(args),
        "cargo_crate_docs" => tool_crate_docs(args),
        "cargo_list_cached" => tool_list_cached(),
        "cargo_local_versions" => tool_local_crate_versions(args),
        "cargo_local_docs" => tool_local_docs(args),
        "cargo_scan_repos" => tool_scan_local_repos(),
        _ => return Err(format!("Unknown tool: {tool_name}")),
    };

    // Tool-level errors go in isError, not JSON-RPC error
    Ok(result)
}

// ── Tool implementations ────────────────────────────────────────────────────

fn tool_crate_info(args: &Value) -> Value {
    let Some(name) = args["name"].as_str() else {
        return make_error_result("Missing required argument: name");
    };

    let info = match fetch_crate_info(name) {
        Ok(v) => v,
        Err(e) => return make_error_result(&format!("Failed to fetch crate info: {e}")),
    };

    let krate = &info["crate"];
    let latest = get_latest_version(&info).unwrap_or_else(|| "unknown".into());

    // Extract features from the latest version
    let features: BTreeMap<String, Value> = info["versions"]
        .as_array()
        .and_then(|versions| {
            versions
                .iter()
                .find(|v| v["num"].as_str() == Some(&latest))
                .and_then(|v| v["features"].as_object())
                .map(|f| f.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        })
        .unwrap_or_default();

    let mut out = format!(
        "# {name} v{latest}\n\n\
         {}\n\n\
         - Repository: {}\n\
         - Documentation: {}\n\
         - Downloads: {}\n\
         - License: {}\n",
        krate["description"].as_str().unwrap_or("No description"),
        krate["repository"].as_str().unwrap_or("N/A"),
        krate["documentation"]
            .as_str()
            .unwrap_or(&format!("https://docs.rs/{name}")),
        krate["downloads"].as_u64().unwrap_or(0),
        krate["max_stable_version"]
            .as_str()
            .map(|_| krate["license"].as_str().unwrap_or("N/A"))
            .unwrap_or(krate["license"].as_str().unwrap_or("N/A")),
    );

    if !features.is_empty() {
        out.push_str("\n## Features\n");
        for (feat, deps) in &features {
            let deps_str = deps
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|d| d.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if deps_str.is_empty() {
                out.push_str(&format!("- `{feat}`\n"));
            } else {
                out.push_str(&format!("- `{feat}` → [{deps_str}]\n"));
            }
        }
    }

    if let Some(versions) = info["versions"].as_array() {
        out.push_str("\n## Recent Versions\n");
        for v in versions.iter().take(10) {
            let num = v["num"].as_str().unwrap_or("?");
            let yanked = v["yanked"].as_bool().unwrap_or(false);
            if yanked {
                out.push_str(&format!("- {num} (yanked)\n"));
            } else {
                out.push_str(&format!("- {num}\n"));
            }
        }
    }

    make_text_result(&out)
}

fn tool_crate_readme(args: &Value) -> Value {
    let Some(name) = args["name"].as_str() else {
        return make_error_result("Missing required argument: name");
    };

    let version = match resolve_version(name, args["version"].as_str()) {
        Ok(v) => v,
        Err(e) => return make_error_result(&e),
    };

    match fetch_readme(name, &version) {
        Ok(readme) => make_text_result(&format!("# README for {name} v{version}\n\n{readme}")),
        Err(e) => make_error_result(&e),
    }
}

fn tool_crate_docs(args: &Value) -> Value {
    let Some(name) = args["name"].as_str() else {
        return make_error_result("Missing required argument: name");
    };

    let version = match resolve_version(name, args["version"].as_str()) {
        Ok(v) => v,
        Err(e) => return make_error_result(&e),
    };

    let path = args["path"].as_str();

    match fetch_docs(name, &version, path) {
        Ok(docs) => {
            let header = if let Some(p) = path {
                format!("# docs.rs: {name} v{version} — {p}\n\n")
            } else {
                format!("# docs.rs: {name} v{version}\n\n")
            };
            make_text_result(&format!("{header}{docs}"))
        }
        Err(e) => make_error_result(&e),
    }
}

fn tool_list_cached() -> Value {
    let entries = cache_list_category("info");

    if entries.is_empty() {
        return make_text_result(
            "No cached crates. Use `cargo_crate_info` to look up a crate first.",
        );
    }

    let mut out = String::from("# Cached Crates\n\n");
    for (name, info) in &entries {
        let version = get_latest_version(info).unwrap_or_else(|| "?".into());
        let desc = info["crate"]["description"]
            .as_str()
            .unwrap_or("No description");
        out.push_str(&format!("- **{name}** v{version} — {desc}\n"));
    }

    make_text_result(&out)
}

// ── Local tool implementations ──────────────────────────────────────────────

fn tool_local_crate_versions(args: &Value) -> Value {
    let Some(name) = args["name"].as_str() else {
        return make_error_result("Missing required argument: name");
    };

    let index = load_local_index_incremental();
    let repos = index["repos"].as_array();

    // Find all repos that use this crate
    let mut usages: Vec<(String, String)> = Vec::new(); // (rel_path, version)
    if let Some(repos) = repos {
        for repo in repos {
            if let Some(deps) = repo["deps"].as_array() {
                for dep in deps {
                    if let Some(arr) = dep.as_array() {
                        if arr.first().and_then(|v| v.as_str()) == Some(name) {
                            if let Some(ver) = arr.get(1).and_then(|v| v.as_str()) {
                                let rel = repo["rel_path"]
                                    .as_str()
                                    .unwrap_or("?")
                                    .to_string();
                                usages.push((rel, ver.to_string()));
                            }
                        }
                    }
                }
            }
        }
    }

    if usages.is_empty() {
        return make_text_result(&format!(
            "No local projects found using `{name}`.\n\n\
             ({} repos scanned in {}ms)",
            index["repo_count"].as_u64().unwrap_or(0),
            index["scan_duration_ms"].as_u64().unwrap_or(0),
        ));
    }

    // Try to get latest version from crates.io for comparison
    let latest = fetch_crate_info(name)
        .ok()
        .and_then(|info| get_latest_version(&info));

    let mut out = format!("# Local usage of `{name}`\n\n");
    if let Some(ref latest) = latest {
        out.push_str(&format!("Latest on crates.io: **{latest}**\n\n"));
    }

    // Sort by version then path
    usages.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

    out.push_str("| Project | Locked Version | Status |\n");
    out.push_str("|---------|---------------|--------|\n");
    for (rel_path, ver) in &usages {
        let status = match &latest {
            Some(l) if l == ver => "current",
            Some(_) => "outdated",
            None => "",
        };
        out.push_str(&format!("| {rel_path} | {ver} | {status} |\n"));
    }

    out.push_str(&format!(
        "\n{} project(s), {} repos scanned in {}ms",
        usages.len(),
        index["repo_count"].as_u64().unwrap_or(0),
        index["scan_duration_ms"].as_u64().unwrap_or(0),
    ));

    make_text_result(&out)
}

fn tool_local_docs(args: &Value) -> Value {
    let Some(path_str) = args["path"].as_str() else {
        return make_error_result("Missing required argument: path");
    };
    let file = args["file"].as_str();

    // Resolve path — allow both absolute and relative-to-home
    let repo_root = if Path::new(path_str).is_absolute() {
        PathBuf::from(path_str)
    } else {
        home_dir().join(path_str)
    };

    if !repo_root.is_dir() {
        return make_error_result(&format!("Directory not found: {}", repo_root.display()));
    }

    // If a specific file is requested, read it
    if let Some(file_path) = file {
        let full_path = repo_root.join(file_path);
        if !full_path.is_file() {
            return make_error_result(&format!(
                "File not found: {file_path} in {}",
                path_relative_to_home(&repo_root)
            ));
        }
        // Security: ensure the file is under the repo root
        match full_path.canonicalize() {
            Ok(canonical) => {
                if let Ok(root_canonical) = repo_root.canonicalize() {
                    if !canonical.starts_with(&root_canonical) {
                        return make_error_result("Path traversal not allowed");
                    }
                }
            }
            Err(e) => return make_error_result(&format!("Cannot resolve path: {e}")),
        }

        return match fs::read_to_string(&full_path) {
            Ok(content) => {
                let header = format!(
                    "# {}/{}\n\n",
                    path_relative_to_home(&repo_root),
                    file_path
                );
                // Truncate very large files
                if content.len() > 100_000 {
                    make_text_result(&format!(
                        "{header}{}...\n\n[Truncated at 100KB]",
                        &content[..100_000]
                    ))
                } else {
                    make_text_result(&format!("{header}{content}"))
                }
            }
            Err(e) => make_error_result(&format!("Failed to read {file_path}: {e}")),
        };
    }

    // No file specified — list available documentation
    let (doc_dirs, doc_files) = discover_docs(&repo_root);
    let rel = path_relative_to_home(&repo_root);

    let mut out = format!("# Documentation in {rel}\n\n");

    if doc_dirs.is_empty() && doc_files.is_empty() {
        out.push_str("No documentation found in this repo.\n");
        return make_text_result(&out);
    }

    // List doc directories with their contents
    for dir_name in &doc_dirs {
        let dir_path = repo_root.join(dir_name);
        let files = list_doc_dir_contents(&dir_path, dir_name);
        out.push_str(&format!("## {dir_name}/\n"));
        if files.is_empty() {
            out.push_str("  (no doc files found)\n");
        } else {
            for f in &files {
                out.push_str(&format!("- `{f}`\n"));
            }
        }
        out.push('\n');
    }

    // List root documentation files
    if !doc_files.is_empty() {
        out.push_str("## Root files\n");
        for f in &doc_files {
            out.push_str(&format!("- `{f}`\n"));
        }
        out.push('\n');
    }

    out.push_str(&format!(
        "Use the `file` parameter to read a specific file, e.g. file=\"{}\"\n",
        doc_files
            .first()
            .cloned()
            .or_else(|| doc_dirs.first().map(|d| format!("{d}/...")))
            .unwrap_or_else(|| "README.md".into())
    ));

    make_text_result(&out)
}

fn tool_scan_local_repos() -> Value {
    let index = scan_local_repos();

    let repo_count = index["repo_count"].as_u64().unwrap_or(0);
    let duration = index["scan_duration_ms"].as_u64().unwrap_or(0);

    // Count unique deps across all repos
    let mut all_deps = std::collections::BTreeSet::new();
    let mut repos_with_docs = 0u64;

    if let Some(repos) = index["repos"].as_array() {
        for repo in repos {
            if let Some(deps) = repo["deps"].as_array() {
                for dep in deps {
                    if let Some(name) = dep.as_array().and_then(|a| a.first()).and_then(|v| v.as_str()) {
                        all_deps.insert(name.to_string());
                    }
                }
            }
            let has_docs = repo["doc_dirs"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
                || repo["doc_files"]
                    .as_array()
                    .is_some_and(|a| !a.is_empty());
            if has_docs {
                repos_with_docs += 1;
            }
        }
    }

    let mut out = format!(
        "# Local Repo Scan Complete\n\n\
         - **{repo_count}** Rust projects found\n\
         - **{}** unique crate dependencies\n\
         - **{repos_with_docs}** repos with documentation\n\
         - Scanned in **{duration}ms**\n",
        all_deps.len()
    );

    // Show repos with docs
    if let Some(repos) = index["repos"].as_array() {
        out.push_str("\n## Projects with documentation\n");
        for repo in repos {
            let doc_dirs = repo["doc_dirs"].as_array();
            let doc_files = repo["doc_files"].as_array();
            let has_dirs = doc_dirs.is_some_and(|a| !a.is_empty());
            let has_files = doc_files.is_some_and(|a| !a.is_empty());
            if has_dirs || has_files {
                let rel = repo["rel_path"].as_str().unwrap_or("?");
                let mut sources = Vec::new();
                if let Some(dirs) = doc_dirs {
                    for d in dirs.iter().filter_map(|v| v.as_str()) {
                        sources.push(format!("{d}/"));
                    }
                }
                if let Some(files) = doc_files {
                    let count = files.len();
                    if count > 0 {
                        sources.push(format!("{count} root md"));
                    }
                }
                out.push_str(&format!("- **{rel}** — {}\n", sources.join(", ")));
            }
        }
    }

    make_text_result(&out)
}

// ── Main loop ───────────────────────────────────────────────────────────────

fn main() {
    let _ = fs::create_dir_all(cache_dir());

    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };

        if line.trim().is_empty() {
            continue;
        }

        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("crate-mcp: JSON parse error: {e}");
                continue;
            }
        };

        // Notifications (no id) get no response
        let Some(id) = msg.get("id") else {
            continue;
        };
        let id = id.clone();

        let method = msg["method"].as_str().unwrap_or("");
        let params = &msg["params"];

        let response = match method {
            "initialize" => match handle_initialize() {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
            },
            "tools/list" => match handle_tools_list() {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
            },
            "tools/call" => match handle_tools_call(params) {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e}}),
            },
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            _ => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("Unknown method: {method}")}
            }),
        };

        let out = serde_json::to_string(&response).unwrap_or_default();
        let _ = writeln!(stdout, "{out}");
        let _ = stdout.flush();
    }
}
