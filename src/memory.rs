use anyhow::Result;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_INJECT_BYTES: usize = 24 * 1024;
const MAX_INJECT_LINES: usize = 250;

#[derive(Debug, Clone, Serialize)]
pub struct MemoryLintReport {
    pub memory_dir: String,
    pub total_files: usize,
    pub total_bytes: usize,
    pub total_lines: usize,
    pub over_budget: bool,
    pub broken_links: Vec<String>,
    pub files: Vec<String>,
}

/// Collects Markdown memory files from `memory_dir` (top-level `MEMORY.md` / `index.md` first)
/// bounded by `MAX_INJECT_BYTES` so prompt injection stays lean.
pub fn load_memory_context(memory_dir: &Path) -> String {
    if !memory_dir.is_dir() {
        return String::new();
    }
    let mut files = collect_markdown_files(memory_dir);
    files.sort_by(|a, b| {
        let a_pri = priority_name(a);
        let b_pri = priority_name(b);
        a_pri.cmp(&b_pri).then_with(|| a.cmp(b))
    });

    let mut out = String::new();
    let mut bytes = 0usize;
    let mut lines = 0usize;

    for f in files {
        let Ok(content) = fs::read_to_string(&f) else {
            continue;
        };
        if content.trim().is_empty() {
            continue;
        }
        let rel = f
            .strip_prefix(memory_dir)
            .unwrap_or(&f)
            .display()
            .to_string();
        let header = format!("\n--- memory/{rel} ---\n");
        let chunk_bytes = header.len() + content.len();
        let chunk_lines = content.lines().count() + 2;
        if bytes + chunk_bytes > MAX_INJECT_BYTES || lines + chunk_lines > MAX_INJECT_LINES {
            break;
        }
        out.push_str(&header);
        out.push_str(&content);
        bytes += chunk_bytes;
        lines += chunk_lines;
    }
    out
}

pub fn lint_memory(memory_dir: &Path) -> Result<MemoryLintReport> {
    if !memory_dir.is_dir() {
        return Ok(MemoryLintReport {
            memory_dir: memory_dir.display().to_string(),
            total_files: 0,
            total_bytes: 0,
            total_lines: 0,
            over_budget: false,
            broken_links: Vec::new(),
            files: Vec::new(),
        });
    }
    let files = collect_markdown_files(memory_dir);
    let mut total_bytes = 0usize;
    let mut total_lines = 0usize;
    let mut broken_links = Vec::new();
    let mut rel_files = Vec::new();

    for f in &files {
        let rel = f
            .strip_prefix(memory_dir)
            .unwrap_or(f)
            .display()
            .to_string();
        rel_files.push(rel.clone());
        let content = fs::read_to_string(f)?;
        total_bytes += content.len();
        total_lines += content.lines().count();

        // Check simple relative markdown links `[text](./foo.md)` or `[text](foo.md)`
        let parent = f.parent().unwrap_or(memory_dir);
        for seg in content.split("](").skip(1) {
            if let Some(target) = seg.split(')').next() {
                let clean = target.split('#').next().unwrap_or("").trim();
                if clean.is_empty()
                    || clean.starts_with("http://")
                    || clean.starts_with("https://")
                    || clean.starts_with("mailto:")
                    || clean.starts_with("file://")
                {
                    continue;
                }
                if !parent.join(clean).exists() {
                    broken_links.push(format!("{rel} -> {clean}"));
                }
            }
        }
    }

    Ok(MemoryLintReport {
        memory_dir: memory_dir.display().to_string(),
        total_files: files.len(),
        total_bytes,
        total_lines,
        over_budget: total_bytes > MAX_INJECT_BYTES || total_lines > MAX_INJECT_LINES,
        broken_links,
        files: rel_files,
    })
}

pub fn search_memory_files(memory_dir: &Path, query: &str, limit: usize) -> Vec<(String, String)> {
    if !memory_dir.is_dir() || query.trim().is_empty() {
        return Vec::new();
    }
    let q = query.to_lowercase();
    let mut hits = Vec::new();
    for f in collect_markdown_files(memory_dir) {
        if let Ok(content) = fs::read_to_string(&f) {
            let rel = f
                .strip_prefix(memory_dir)
                .unwrap_or(&f)
                .display()
                .to_string();
            for (idx, line) in content.lines().enumerate() {
                if line.to_lowercase().contains(&q) {
                    hits.push((format!("{rel}:{}", idx + 1), line.trim().to_string()));
                    if hits.len() >= limit {
                        return hits;
                    }
                }
            }
        }
    }
    hits
}

fn collect_markdown_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(root) else {
        return out;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(collect_markdown_files(&p));
        } else if p.extension().and_then(|s| s.to_str()) == Some("md") {
            out.push(p);
        }
    }
    out
}

fn priority_name(p: &Path) -> u8 {
    match p.file_name().and_then(|s| s.to_str()) {
        Some("MEMORY.md") | Some("index.md") | Some("README.md") => 0,
        _ => 1,
    }
}
