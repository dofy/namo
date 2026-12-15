use serde_json::{Value, json};

use crate::config::CardConfig;
use crate::engine::ToolStepInfo;

pub const BODY_ELEMENT_ID: &str = "namo_body";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardPhase {
    Working,
    Done,
    Error,
}

#[derive(Debug, Clone)]
pub struct CardRenderState {
    pub display_name: String,
    pub engine_name: String,
    pub model_name: Option<String>,
    pub phase: CardPhase,
    pub body_markdown: String,
    pub thinking_preview: Option<String>,
    pub steps: Vec<ToolStepInfo>,
    pub elapsed_ms: u64,
    pub tokens: Option<u64>,
}

/// Builds a Feishu Card JSON 2.0 payload that natively adapts to Feishu Light & Dark mode!
///
/// Key design principles:
/// - Never hardcodes black/dark card backgrounds; relies on Feishu's native adaptive surface.
/// - Defines semantic dual-mode `config.style.color` tokens (`{ light_mode, dark_mode }`)
///   customizable via `[feishu.card]` and `[feishu.card.colors]` in `agent.toml`.
/// - Supports `header_style`: `"banner"` | `"compact"` | `"minimal"` | `"none"`.
pub fn build_card_json(cfg: &CardConfig, st: &CardRenderState, streaming_mode: bool) -> Value {
    let color_tokens = build_adaptive_color_tokens(cfg);
    let mut elements: Vec<Value> = Vec::new();

    // 1. Top status area (for "compact" or "minimal"; "banner" uses top-level `header`)
    match cfg.header_style.as_str() {
        "compact" => {
            elements.push(build_compact_header_block(cfg, st));
            elements.push(json!({ "tag": "hr", "margin": "4px 0px 8px 0px" }));
        }
        "minimal" => {
            elements.push(build_minimal_header_block(cfg, st));
        }
        _ => {}
    }

    // 2. Optional thinking preview while working
    if cfg.show_thinking
        && st.phase == CardPhase::Working
        && let Some(think) = &st.thinking_preview
        && !think.trim().is_empty()
    {
        let preview = truncate_md(think.trim(), 160);
        elements.push(json!({
            "tag": "markdown",
            "content": format!("<font color='namo-muted'>💭 {preview}</font>"),
            "text_size": "caption",
            "margin": "0px 0px 6px 0px"
        }));
    }

    // 3. Main streaming markdown body (stable element_id for CardKit 2.0 streaming)
    let body_text = if st.body_markdown.trim().is_empty() {
        match st.phase {
            CardPhase::Working => "<font color='namo-muted'>正在思考与执行中…</font>".to_string(),
            CardPhase::Done => "<font color='namo-muted'>（已完成）</font>".to_string(),
            CardPhase::Error => "<font color='namo-err'>执行失败，请查看详情。</font>".to_string(),
        }
    } else {
        st.body_markdown.clone()
    };

    elements.push(json!({
        "tag": "markdown",
        "element_id": BODY_ELEMENT_ID,
        "content": body_text,
        "text_size": "body"
    }));

    // 4. Optional collapsible execution steps panel
    if cfg.show_tool_steps && !st.steps.is_empty() {
        elements.push(build_steps_panel(cfg, st));
    }

    // 5. Optional footer stats / custom note
    if let Some(footer) = build_footer(cfg, st) {
        elements.push(footer);
    }

    let summary_text = match st.phase {
        CardPhase::Working => format!("{} 正在处理…", st.display_name),
        CardPhase::Done => {
            let cleaned = strip_markdown_for_summary(&st.body_markdown);
            let plain = truncate_md(&cleaned, 60);
            if plain.is_empty() {
                format!("{} 已回复", st.display_name)
            } else {
                plain
            }
        }
        CardPhase::Error => format!("{} 执行出错", st.display_name),
    };

    let mut config_obj = json!({
        "update_multi": true,
        "width_mode": normalize_width_mode(&cfg.width_mode),
        "enable_forward": true,
        "streaming_mode": streaming_mode,
        "summary": { "content": summary_text },
        "style": {
            "text_size": {
                "title":   { "default": "heading-3", "pc": "heading-3", "mobile": "heading-4" },
                "body":    { "default": "normal",    "pc": "normal",    "mobile": "normal" },
                "caption": { "default": "notation",  "pc": "notation",  "mobile": "notation" }
            },
            "color": color_tokens
        }
    });

    if streaming_mode {
        config_obj["streaming_config"] = json!({
            "print_frequency_ms": { "default": 50, "android": 50, "ios": 50, "pc": 50 },
            "print_step": { "default": 2, "android": 2, "ios": 2, "pc": 2 },
            "print_strategy": "fast"
        });
    }

    let mut root = json!({
        "schema": "2.0",
        "config": config_obj,
        "body": {
            "direction": "vertical",
            "padding": "12px 14px 14px 14px",
            "vertical_spacing": "small",
            "elements": elements
        }
    });

    if cfg.header_style == "banner" {
        root["header"] = build_banner_header(cfg, st);
    }

    root
}

fn build_banner_header(cfg: &CardConfig, st: &CardRenderState) -> Value {
    let template = match st.phase {
        CardPhase::Working => cfg
            .header_template_working
            .as_deref()
            .unwrap_or(&cfg.accent),
        CardPhase::Done => cfg.header_template_done.as_deref().unwrap_or("green"),
        CardPhase::Error => cfg.header_template_error.as_deref().unwrap_or("red"),
    };
    let (status_label, tag_color) = status_badge(st);
    let mut subtitle = String::new();
    if cfg.show_engine_badge {
        subtitle.push_str(st.model_name.as_deref().unwrap_or(&st.engine_name));
    }
    if cfg.show_stats && st.elapsed_ms > 0 {
        if !subtitle.is_empty() {
            subtitle.push_str(" · ");
        }
        subtitle.push_str(&format_duration(st.elapsed_ms));
    }
    let mut hdr = json!({
        "title": { "tag": "plain_text", "content": st.display_name },
        "template": normalize_template(template),
        "text_tag_list": [
            {
                "tag": "text_tag",
                "text": { "tag": "plain_text", "content": status_label },
                "color": tag_color
            }
        ]
    });
    if !subtitle.is_empty() {
        hdr["subtitle"] = json!({ "tag": "plain_text", "content": subtitle });
    }
    if let Some(img_key) = resolve_avatar_key(cfg, st.phase) {
        hdr["icon"] = json!({
            "tag": "custom_icon",
            "img_key": img_key
        });
    }
    hdr
}

fn non_empty_opt(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

fn resolve_avatar_key(cfg: &CardConfig, phase: CardPhase) -> Option<&str> {
    let working = non_empty_opt(cfg.avatar_working.as_deref());
    let done = non_empty_opt(cfg.avatar_done.as_deref());
    let stopped = non_empty_opt(cfg.avatar_stopped.as_deref());
    let error = non_empty_opt(cfg.avatar_error.as_deref());
    match phase {
        CardPhase::Working => working.or(done),
        CardPhase::Done => done.or(working),
        CardPhase::Error => error.or(stopped).or(done).or(working),
    }
}

fn build_compact_header_block(cfg: &CardConfig, st: &CardRenderState) -> Value {
    let avatar_key = resolve_avatar_key(cfg, st.phase);

    let (status_label, _) = status_badge(st);
    let status_color = match st.phase {
        CardPhase::Working => "namo-accent",
        CardPhase::Done => "namo-ok",
        CardPhase::Error => "namo-err",
    };

    let mut meta_parts = Vec::new();
    if cfg.show_engine_badge {
        meta_parts.push(
            st.model_name
                .clone()
                .unwrap_or_else(|| st.engine_name.clone()),
        );
    }
    if cfg.show_stats && st.elapsed_ms > 0 {
        meta_parts.push(format_duration(st.elapsed_ms));
    }
    if cfg.show_stats
        && let Some(tok) = st.tokens
        && tok > 0
    {
        meta_parts.push(format_tokens(tok));
    }

    let left_md = if meta_parts.is_empty() {
        format!(
            "**{}**  <font color='{status_color}'>{status_label}</font>",
            st.display_name
        )
    } else {
        format!(
            "**{}**  <font color='{status_color}'>{status_label}</font>\n<font color='namo-muted'>{}</font>",
            st.display_name,
            meta_parts.join(" · ")
        )
    };

    let mut columns = Vec::new();
    if let Some(img_key) = avatar_key {
        let sz = cfg.avatar_size.clamp(24, 128);
        columns.push(json!({
            "tag": "column",
            "width": "auto",
            "vertical_align": "center",
            "padding": "4px 0px 4px 8px",
            "elements": [{
                "tag": "img",
                "img_key": img_key,
                "alt": { "tag": "plain_text", "content": st.display_name },
                "scale_type": "crop_center",
                "size": format!("{sz}px {sz}px"),
                "corner_radius": "8px",
                "transparent": true,
                "preview": false
            }]
        }));
    }
    columns.push(json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "vertical_align": "center",
        "padding": "6px 10px 6px 10px",
        "elements": [{
            "tag": "markdown",
            "content": left_md,
            "text_size": "caption"
        }]
    }));

    json!({
        "tag": "column_set",
        "flex_mode": "none",
        "background_style": "namo-surface",
        "horizontal_spacing": "small",
        "columns": columns
    })
}

fn build_minimal_header_block(cfg: &CardConfig, st: &CardRenderState) -> Value {
    let (status_label, _) = status_badge(st);
    let color = match st.phase {
        CardPhase::Working => "namo-accent",
        CardPhase::Done => "namo-ok",
        CardPhase::Error => "namo-err",
    };
    let mut line = format!("<font color='{color}'>● {status_label}</font>");
    if cfg.show_engine_badge {
        line.push_str(&format!(
            "  <font color='namo-muted'>· {}</font>",
            st.model_name.as_deref().unwrap_or(&st.engine_name)
        ));
    }
    if cfg.show_stats && st.elapsed_ms > 0 {
        line.push_str(&format!(
            "  <font color='namo-muted'>· {}</font>",
            format_duration(st.elapsed_ms)
        ));
    }
    json!({
        "tag": "markdown",
        "content": line,
        "text_size": "caption",
        "margin": "0px 0px 4px 0px"
    })
}

fn build_steps_panel(cfg: &CardConfig, st: &CardRenderState) -> Value {
    let total = st.steps.len();
    let max_n = cfg.max_steps_preview.max(1);
    let shown = if total > max_n {
        &st.steps[total - max_n..]
    } else {
        &st.steps[..]
    };

    let mut lines = Vec::new();
    if total > max_n {
        lines.push(format!(
            "<font color='namo-muted'>… 前 {} 步已折叠</font>",
            total - max_n
        ));
    }
    for s in shown {
        let icon = if s.done { "✓" } else { "⋯" };
        let dur = s
            .duration_ms
            .map(|d| format!(" ({})", format_duration(d)))
            .unwrap_or_default();
        if s.summary.is_empty() {
            lines.push(format!("{icon} **{}**{dur}", s.name));
        } else {
            let formatted = format_inline_code(&s.summary);
            lines.push(format!("{icon} **{}** {formatted}{dur}", s.name));
        }
    }

    let expanded = if cfg.collapse_steps {
        st.phase == CardPhase::Working
    } else {
        true
    };

    json!({
        "tag": "collapsible_panel",
        "expanded": expanded,
        "background_color": "namo-surface",
        "border": { "color": "namo-accent-bg", "corner_radius": "6px" },
        "padding": "6px 10px 6px 10px",
        "header": {
            "title": {
                "tag": "markdown",
                "content": format!("<font color='namo-muted'>执行过程 · 共 {total} 步</font>"),
                "text_size": "caption"
            },
            "icon": {
                "tag": "standard_icon",
                "token": "down-small-ccm_outlined",
                "size": "14px 14px"
            },
            "icon_position": "right",
            "icon_expanded_angle": -180
        },
        "elements": [{
            "tag": "markdown",
            "content": lines.join("\n"),
            "text_size": "caption"
        }]
    })
}

fn build_footer(cfg: &CardConfig, st: &CardRenderState) -> Option<Value> {
    let mut parts = Vec::new();
    if cfg.header_style == "none" && cfg.show_stats {
        if cfg.show_engine_badge {
            parts.push(
                st.model_name
                    .clone()
                    .unwrap_or_else(|| st.engine_name.clone()),
            );
        }
        if st.elapsed_ms > 0 {
            parts.push(format_duration(st.elapsed_ms));
        }
        if let Some(t) = st.tokens
            && t > 0
        {
            parts.push(format_tokens(t));
        }
    }
    if let Some(note) = &cfg.footer_note
        && !note.trim().is_empty()
    {
        parts.push(note.trim().to_string());
    }
    if parts.is_empty() {
        return None;
    }
    Some(json!({
        "tag": "markdown",
        "content": format!("<font color='namo-muted'>{}</font>", parts.join(" · ")),
        "text_size": "caption",
        "margin": "6px 0px 0px 0px"
    }))
}

/// Builds dual-mode `{ light_mode, dark_mode }` color tokens so cards look crisp in BOTH
/// Feishu Light Mode and Dark Mode without ever hardcoding a dark background!
pub fn build_adaptive_color_tokens(cfg: &CardConfig) -> Value {
    let (def_acc_l, def_acc_d, def_acc_bg_l, def_acc_bg_d) = accent_palette(&cfg.accent);
    let custom = cfg.colors.as_ref();

    let acc_l = custom
        .and_then(|c| c.accent_light.as_deref())
        .unwrap_or(def_acc_l);
    let acc_d = custom
        .and_then(|c| c.accent_dark.as_deref())
        .unwrap_or(def_acc_d);
    let acc_bg_l = custom
        .and_then(|c| c.accent_bg_light.as_deref())
        .unwrap_or(def_acc_bg_l);
    let acc_bg_d = custom
        .and_then(|c| c.accent_bg_dark.as_deref())
        .unwrap_or(def_acc_bg_d);
    let surf_l = custom
        .and_then(|c| c.surface_light.as_deref())
        .unwrap_or("rgba(31, 35, 41, 0.04)");
    let surf_d = custom
        .and_then(|c| c.surface_dark.as_deref())
        .unwrap_or("rgba(255, 255, 255, 0.06)");
    let muted_l = custom
        .and_then(|c| c.muted_light.as_deref())
        .unwrap_or("rgba(100, 106, 115, 1)");
    let muted_d = custom
        .and_then(|c| c.muted_dark.as_deref())
        .unwrap_or("rgba(166, 172, 181, 1)");

    let pair = |l: &str, d: &str| match cfg.theme.as_str() {
        "light" => json!({ "light_mode": l, "dark_mode": l }),
        "dark" => json!({ "light_mode": d, "dark_mode": d }),
        _ => json!({ "light_mode": l, "dark_mode": d }),
    };

    json!({
        "namo-accent":    pair(acc_l, acc_d),
        "namo-accent-bg": pair(acc_bg_l, acc_bg_d),
        "namo-surface":   pair(surf_l, surf_d),
        "namo-muted":     pair(muted_l, muted_d),
        "namo-ok":        pair("rgba(36, 138, 61, 1)", "rgba(74, 222, 128, 1)"),
        "namo-err":       pair("rgba(217, 45, 32, 1)", "rgba(248, 113, 113, 1)")
    })
}

fn accent_palette(accent: &str) -> (&'static str, &'static str, &'static str, &'static str) {
    match accent {
        "orange" | "yellow" => (
            "rgba(217, 107, 14, 1)",
            "rgba(255, 174, 66, 1)",
            "rgba(234, 118, 12, 0.10)",
            "rgba(255, 174, 66, 0.16)",
        ),
        "green" | "turquoise" => (
            "rgba(22, 138, 92, 1)",
            "rgba(74, 222, 168, 1)",
            "rgba(22, 138, 92, 0.10)",
            "rgba(74, 222, 168, 0.16)",
        ),
        "purple" | "violet" => (
            "rgba(116, 68, 212, 1)",
            "rgba(182, 146, 255, 1)",
            "rgba(116, 68, 212, 0.10)",
            "rgba(182, 146, 255, 0.16)",
        ),
        "red" | "carmine" => (
            "rgba(217, 45, 32, 1)",
            "rgba(248, 113, 113, 1)",
            "rgba(217, 45, 32, 0.10)",
            "rgba(248, 113, 113, 0.16)",
        ),
        "grey" => (
            "rgba(80, 86, 94, 1)",
            "rgba(176, 182, 192, 1)",
            "rgba(80, 86, 94, 0.08)",
            "rgba(176, 182, 192, 0.14)",
        ),
        _ => (
            "rgba(30, 110, 240, 1)",
            "rgba(96, 165, 250, 1)",
            "rgba(30, 110, 240, 0.10)",
            "rgba(96, 165, 250, 0.16)",
        ),
    }
}

fn status_badge(st: &CardRenderState) -> (&'static str, &'static str) {
    match st.phase {
        CardPhase::Working => ("处理中", "orange"),
        CardPhase::Done => ("已完成", "green"),
        CardPhase::Error => ("出错", "red"),
    }
}

fn normalize_width_mode(w: &str) -> &'static str {
    match w {
        "compact" => "compact",
        "fill" => "fill",
        _ => "default",
    }
}

fn normalize_template(t: &str) -> &'static str {
    match t {
        "blue" => "blue",
        "wathet" => "wathet",
        "turquoise" => "turquoise",
        "green" => "green",
        "yellow" => "yellow",
        "orange" => "orange",
        "red" => "red",
        "carmine" => "carmine",
        "violet" => "violet",
        "purple" => "purple",
        "indigo" => "indigo",
        "grey" => "grey",
        _ => "default",
    }
}

fn format_duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

fn format_tokens(t: u64) -> String {
    if t >= 1000 {
        format!("{:.1}k tok", t as f64 / 1000.0)
    } else {
        format!("{t} tok")
    }
}

fn truncate_md(s: &str, max_chars: usize) -> String {
    let single: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if single.chars().count() <= max_chars {
        single
    } else {
        let head: String = single.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Formats text as a CommonMark inline code span without mutating any characters
/// (such as shell backticks in ``echo `pwd` ``).
fn format_inline_code(s: &str) -> String {
    let collapsed: String = s
        .chars()
        .map(|c| match c {
            '\n' | '\r' => ' ',
            _ => c,
        })
        .collect();
    let trimmed = truncate_md(collapsed.trim(), 120);
    let mut max_run = 0usize;
    let mut cur_run = 0usize;
    for ch in trimmed.chars() {
        if ch == '`' {
            cur_run += 1;
            max_run = max_run.max(cur_run);
        } else {
            cur_run = 0;
        }
    }
    let fence = "`".repeat(max_run + 1);
    let needs_pad = trimmed.starts_with('`')
        || trimmed.ends_with('`')
        || (max_run > 0 && (trimmed.starts_with(' ') || trimmed.ends_with(' ')));
    if needs_pad {
        format!("{fence} {trimmed} {fence}")
    } else {
        format!("{fence}{trimmed}{fence}")
    }
}

/// Strips real ATX heading prefix (`1..=6` `#` followed by space/tab or EOL)
/// without stripping issue numbers like `#123`.
fn strip_atx_heading(line: &str) -> &str {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &line[hashes..];
        if rest.is_empty() {
            return "";
        }
        if rest.starts_with(' ') || rest.starts_with('\t') {
            return rest.trim_start();
        }
    }
    line
}

/// Strips common Markdown markup so Feishu chat-list previews and push notifications
/// display clean plain text while preserving issue numbers (`#123`) and code identifiers (`__init__`).
fn strip_markdown_for_summary(s: &str) -> String {
    let mut lines = Vec::new();
    for raw_line in s.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") {
            continue;
        }
        let mut line = strip_atx_heading(trimmed);
        if let Some(rest) = line.strip_prefix("> ") {
            line = rest.trim_start();
        }
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            line = rest.trim_start();
        }
        if !line.is_empty() {
            lines.push(strip_inline_markdown(line));
        }
    }
    lines.join(" ")
}

fn strip_inline_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // 1. Preserve literal contents inside inline code spans (`...` or ``...``)
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let fence = &s[i..i + ticks];
            if let Some(rel_end) = s[i + ticks..].find(fence) {
                let inner = &s[i + ticks..i + ticks + rel_end];
                // CommonMark strips one matching leading+trailing space if non-empty
                let clean_inner = if inner.len() >= 2
                    && inner.starts_with(' ')
                    && inner.ends_with(' ')
                    && inner.bytes().any(|b| b != b' ')
                {
                    &inner[1..inner.len() - 1]
                } else {
                    inner
                };
                out.push_str(clean_inner);
                i += ticks + rel_end + ticks;
                continue;
            }
            out.push_str(fence);
            i += ticks;
            continue;
        }
        // 2. Convert markdown links `[label](url)` -> `label`
        if bytes[i] == b'['
            && let Some(close_br) = s[i + 1..].find(']')
        {
            let after_br = i + 1 + close_br + 1;
            if after_br < bytes.len()
                && bytes[after_br] == b'('
                && let Some(close_par) = s[after_br + 1..].find(')')
            {
                out.push_str(&strip_inline_markdown(&s[i + 1..i + 1 + close_br]));
                i = after_br + 1 + close_par + 1;
                continue;
            }
        }
        // 3. Strip `**` and `~~` emphasis markers outside code spans
        if s[i..].starts_with("**") || s[i..].starts_with("~~") {
            i += 2;
            continue;
        }
        // 4. Strip `__...__` only when it looks like emphasis, NOT Python/code identifiers like `__init__`
        if s[i..].starts_with("__") {
            let prev_is_word = i > 0 && bytes[i - 1].is_ascii_alphanumeric();
            if !prev_is_word
                && let Some(rel_end) = s[i + 2..].find("__")
            {
                let inner = &s[i + 2..i + 2 + rel_end];
                let after = i + 2 + rel_end + 2;
                let next_is_word = after < bytes.len() && bytes[after].is_ascii_alphanumeric();
                let looks_like_ident = !inner.is_empty()
                    && inner
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !next_is_word && !inner.is_empty() && !looks_like_ident {
                    out.push_str(&strip_inline_markdown(inner));
                    i = after;
                    continue;
                }
            }
            out.push_str("__");
            i += 2;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_card_emits_distinct_light_and_dark_tokens() {
        let cfg = CardConfig {
            theme: "auto".into(),
            accent: "orange".into(),
            header_style: "compact".into(),
            ..Default::default()
        };
        let st = CardRenderState {
            display_name: "🍯 MiMi".into(),
            engine_name: "agy".into(),
            model_name: Some("antigravity".into()),
            phase: CardPhase::Done,
            body_markdown: "Hello **world**".into(),
            thinking_preview: None,
            steps: vec![ToolStepInfo {
                name: "shell".into(),
                summary: "ls -la".into(),
                done: true,
                duration_ms: Some(120),
            }],
            elapsed_ms: 2300,
            tokens: Some(1500),
        };
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["schema"], "2.0");
        let surf = &card["config"]["style"]["color"]["namo-surface"];
        assert_ne!(surf["light_mode"], surf["dark_mode"]);
        let acc = &card["config"]["style"]["color"]["namo-accent"];
        assert_ne!(acc["light_mode"], acc["dark_mode"]);
        // No hardcoded black background anywhere
        let serialized = serde_json::to_string(&card).unwrap();
        assert!(!serialized.contains("#18181b"));
        assert!(!serialized.contains("#000000"));
    }

    #[test]
    fn banner_header_style_sets_top_level_header() {
        let cfg = CardConfig {
            header_style: "banner".into(),
            header_template_done: Some("turquoise".into()),
            ..Default::default()
        };
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "claude".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "Done".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 900,
            tokens: None,
        };
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["header"]["template"], "turquoise");
    }

    #[test]
    fn compact_avatar_uses_transparent_sized_crop_center_and_fallback() {
        let cfg = CardConfig {
            header_style: "compact".into(),
            avatar_working: Some("img_work".into()),
            avatar_done: Some("img_done".into()),
            avatar_size: 64,
            ..Default::default()
        };
        let mut st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Working,
            body_markdown: "**Hello** `world` [docs](https://example.com)".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 0,
            tokens: None,
        };
        let card = build_card_json(&cfg, &st, true);
        let img = &card["body"]["elements"][0]["columns"][0]["elements"][0];
        assert_eq!(img["img_key"], "img_work");
        assert_eq!(img["transparent"], true);
        assert_eq!(img["scale_type"], "crop_center");
        assert_eq!(img["size"], "64px 64px");
        assert_eq!(img["corner_radius"], "8px");

        // Error without avatar_error falls back cleanly to avatar_done
        st.phase = CardPhase::Error;
        let err_card = build_card_json(&cfg, &st, false);
        let err_img = &err_card["body"]["elements"][0]["columns"][0]["elements"][0];
        assert_eq!(err_img["img_key"], "img_done");

        // Done summary strips markdown markup
        st.phase = CardPhase::Done;
        let done_card = build_card_json(&cfg, &st, false);
        assert_eq!(done_card["config"]["summary"]["content"], "Hello world docs");
    }

    #[test]
    fn banner_header_attaches_custom_icon_when_avatar_configured() {
        let cfg = CardConfig {
            header_style: "banner".into(),
            avatar_done: Some("img_banner_done".into()),
            ..Default::default()
        };
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "ok".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 500,
            tokens: None,
        };
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["header"]["icon"]["tag"], "custom_icon");
        assert_eq!(card["header"]["icon"]["img_key"], "img_banner_done");
    }

    #[test]
    fn summary_preserves_issue_numbers_and_code_identifiers() {
        assert_eq!(
            strip_markdown_for_summary("#123 修复 `__init__` 与 __main__"),
            "#123 修复 __init__ 与 __main__"
        );
        assert_eq!(
            strip_markdown_for_summary("## 发布说明\n- **重要** [文档](https://example.com) `__重要__` __中文强调__"),
            "发布说明 重要 文档 __重要__ 中文强调"
        );
    }

    #[test]
    fn inline_code_preserves_backticks_without_mutating_command() {
        assert_eq!(format_inline_code("ls -la"), "`ls -la`");
        assert_eq!(format_inline_code("echo `pwd`"), "`` echo `pwd` ``");
        assert_eq!(format_inline_code("`foo`"), "`` `foo` ``");
    }
}
