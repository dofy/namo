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
    let resolved_width = resolve_width_mode(cfg, st);
    let mut elements: Vec<Value> = Vec::new();

    // 1. Top status area (for "compact" or "minimal"; "banner" uses top-level `header`)
    match cfg.header_style.as_str() {
        "compact" => {
            elements.push(build_compact_header_block(cfg, st, resolved_width));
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

    elements.extend(build_body_elements(&body_text, streaming_mode));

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
        "width_mode": resolved_width,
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

fn build_compact_header_block(
    cfg: &CardConfig,
    st: &CardRenderState,
    resolved_width: &str,
) -> Value {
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

    let avatar_on_right = cfg.avatar_position.eq_ignore_ascii_case("right");
    let text_col = json!({
        "tag": "column",
        "width": "weighted",
        "weight": 1,
        "vertical_align": "center",
        "padding": if avatar_key.is_some() && avatar_on_right {
            "6px 6px 6px 10px"
        } else {
            "6px 10px 6px 10px"
        },
        "elements": [{
            "tag": "markdown",
            "content": left_md,
            "text_size": "caption"
        }]
    });

    let avatar_col = avatar_key.map(|img_key| {
        let max_w = if resolved_width == "compact" { 120 } else { 200 };
        let eff_w = cfg.avatar_width.unwrap_or(cfg.avatar_size).clamp(24, max_w);
        let use_crop =
            cfg.avatar_scale.eq_ignore_ascii_case("crop") || cfg.avatar_height.is_some();

        let (col_width, img) = if use_crop {
            let eff_h = cfg.avatar_height.unwrap_or(cfg.avatar_size).clamp(24, 128);
            (
                "auto".to_string(),
                json!({
                    "tag": "img",
                    "img_key": img_key,
                    "alt": { "tag": "plain_text", "content": st.display_name },
                    "scale_type": "crop_center",
                    "size": format!("{eff_w}px {eff_h}px"),
                    "corner_radius": "8px",
                    "transparent": true,
                    "preview": false
                }),
            )
        } else {
            // `fit_horizontal` inside a fixed-width column preserves the image's natural
            // aspect ratio without cropping (square, 16:9 wide banners, etc.).
            // +8px compensates for the single-side 8px horizontal column padding.
            (
                format!("{}px", eff_w + 8),
                json!({
                    "tag": "img",
                    "img_key": img_key,
                    "alt": { "tag": "plain_text", "content": st.display_name },
                    "scale_type": "fit_horizontal",
                    "corner_radius": "8px",
                    "transparent": true,
                    "preview": false
                }),
            )
        };

        let mut col = json!({
            "tag": "column",
            "width": col_width,
            "vertical_align": "center",
            "padding": if avatar_on_right {
                "4px 8px 4px 0px"
            } else {
                "4px 0px 4px 8px"
            },
            "elements": [img]
        });
        if avatar_on_right {
            col["horizontal_align"] = json!("right");
        }
        col
    });

    let mut columns = Vec::new();
    if avatar_on_right {
        columns.push(text_col);
        if let Some(av) = avatar_col {
            columns.push(av);
        }
    } else {
        if let Some(av) = avatar_col {
            columns.push(av);
        }
        columns.push(text_col);
    }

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

pub fn resolve_width_mode(cfg: &CardConfig, st: &CardRenderState) -> &'static str {
    match cfg.width_mode.as_str() {
        "compact" => "compact",
        "fill" => "fill",
        "auto" => auto_width_mode(cfg, st),
        _ => "default",
    }
}

fn display_units(s: &str) -> usize {
    s.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum()
}

/// Content-adaptive card width for `width_mode = "auto"`:
/// - `"fill"` for wide content (Markdown tables, wide/multi-line code blocks, long reports)
/// - `"compact"` (400px) for short finished/error replies without expanded steps
/// - `"default"` (<=600px) for medium replies and in-progress streaming
fn auto_width_mode(cfg: &CardConfig, st: &CardRenderState) -> &'static str {
    let body = st.body_markdown.trim();
    if has_markdown_table(body) || has_wide_code_block(body) {
        return "fill";
    }
    let visual_len = display_units(body);
    let total_lines = body.lines().count();
    if visual_len >= 700 || total_lines >= 14 {
        return "fill";
    }
    let non_empty_lines = body.lines().filter(|l| !l.trim().is_empty()).count();
    let steps_expanded = cfg.show_tool_steps
        && !st.steps.is_empty()
        && (!cfg.collapse_steps || st.phase == CardPhase::Working);
    if st.phase != CardPhase::Working
        && !body.contains("```")
        && !has_feishu_image(body)
        && visual_len <= 120
        && non_empty_lines <= 3
        && !steps_expanded
    {
        return "compact";
    }
    "default"
}

struct ParsedTable {
    headers: Vec<String>,
    alignments: Vec<&'static str>,
    rows: Vec<Vec<String>>,
}

const MAX_NATIVE_TABLES: usize = 5;
const MAX_NATIVE_IMAGES: usize = 10;

/// Returns true when `target` looks like a valid Feishu `img_key` (e.g. `img_v3_...`).
pub fn is_feishu_image_key(target: &str) -> bool {
    let t = target.trim();
    t.starts_with("img_")
        && t.len() >= 8
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Parses a Markdown image `![alt](dest "optional title")` starting at byte offset `start`.
/// Returns `(alt, destination, end_byte_offset)` if a complete image token is found on the same line.
pub fn parse_markdown_image_at(s: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = s.as_bytes();
    if start + 1 >= bytes.len() || bytes[start] != b'!' || bytes[start + 1] != b'[' {
        return None;
    }
    parse_markdown_link_at(s, start + 1)
}

/// Parses a Markdown link `[label](dest "optional title")` starting at byte offset `start` (`[`).
/// Returns `(label, destination, end_byte_offset)` if a complete token is found on the same line.
pub fn parse_markdown_link_at(s: &str, start: usize) -> Option<(String, String, usize)> {
    let bytes = s.as_bytes();
    if start + 3 >= bytes.len() || bytes[start] != b'[' {
        return None;
    }

    // Parse `[label]` on the same line, allowing `\]` escapes and nested `[...]`.
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' | b'\r' => return None,
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if bracket_depth != 0 {
        return None;
    }
    let label = s[start + 1..i].to_string();
    let paren_open = i + 1;
    if paren_open >= bytes.len() || bytes[paren_open] != b'(' {
        return None;
    }

    // Parse `(dest ...)` on the same line, preserving balanced nested parens like `photo(1).png`.
    let mut j = paren_open + 1;
    let mut paren_depth = 1usize;
    let mut in_angle = false;
    while j < bytes.len() {
        match bytes[j] {
            b'\n' | b'\r' => return None,
            b'\\' if !in_angle && j + 1 < bytes.len() => j += 2,
            b'<' if !in_angle && s[paren_open + 1..j].trim().is_empty() => {
                in_angle = true;
                j += 1;
            }
            b'>' if in_angle => {
                in_angle = false;
                j += 1;
            }
            b'(' if !in_angle => {
                paren_depth += 1;
                j += 1;
            }
            b')' if !in_angle => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    break;
                }
                j += 1;
            }
            _ => j += 1,
        }
    }
    if paren_depth != 0 {
        return None;
    }

    let raw_inner = s[paren_open + 1..j].trim();
    if raw_inner.is_empty() {
        return None;
    }
    let dest = extract_markdown_image_destination(raw_inner)?;
    Some((label, dest.to_string(), j + 1))
}

fn extract_markdown_image_destination(raw_inner: &str) -> Option<&str> {
    if let Some(after_lt) = raw_inner.strip_prefix('<') {
        let end_gt = after_lt.find('>')?;
        let dest = after_lt[..end_gt].trim();
        return (!dest.is_empty()).then_some(dest);
    }

    // Strip optional trailing Markdown title `"..."` or `'...'` separated by whitespace.
    for quote in ['"', '\''] {
        if let Some(without_end) = raw_inner.strip_suffix(quote)
            && let Some(open_q) = without_end.rfind(quote)
        {
            let before = &without_end[..open_q];
            if before.ends_with(|c: char| c.is_ascii_whitespace()) {
                let dest = before.trim();
                if !dest.is_empty() {
                    return Some(dest);
                }
            }
        }
    }

    let dest = raw_inner.trim();
    (!dest.is_empty()).then_some(dest)
}

/// Formats a safe, non-failing Feishu Markdown fallback when an image target is not a valid
/// Feishu `img_key` (e.g. remote URL, data URI during streaming, missing file, or upload failure).
pub fn format_non_feishu_image_fallback(alt: &str, dest: &str) -> String {
    let trimmed_dest = dest.trim();
    let trimmed_alt = alt.trim();
    if trimmed_dest.len() >= 11 && trimmed_dest[..11].eq_ignore_ascii_case("data:image/") {
        return if trimmed_alt.is_empty() {
            "🖼 图片".to_string()
        } else {
            format!("🖼 {trimmed_alt}")
        };
    }
    if trimmed_dest.starts_with("http://") || trimmed_dest.starts_with("https://") {
        let label = if trimmed_alt.is_empty() {
            "图片链接".to_string()
        } else {
            format!("🖼 {trimmed_alt}")
        };
        return format!("[{label}]({trimmed_dest})");
    }
    if !trimmed_alt.is_empty() {
        format!("🖼 {trimmed_alt}")
    } else {
        format!("🖼 {}", format_inline_code(trimmed_dest))
    }
}

/// Rewrites every Markdown non-image link `[label](dest)` outside fenced code blocks and inline
/// code spans. `standalone` is true when the link is the sole non-whitespace token on its line.
pub fn rewrite_markdown_links<F>(md: &str, mut rewrite: F) -> String
where
    F: FnMut(&str, &str, bool) -> Option<String>,
{
    let mut out = String::with_capacity(md.len());
    let mut in_fence: Option<(u8, usize)> = None;
    let mut first = true;

    for line in md.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;

        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            out.push_str(line);
            if is_closing_fence(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(trimmed) {
            in_fence = Some(fence);
            out.push_str(line);
            continue;
        }

        let trimmed_all = line.trim();
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                let fence = &line[i..i + ticks];
                if let Some(rel_end) = line[i + ticks..].find(fence) {
                    let end = i + ticks + rel_end + ticks;
                    out.push_str(&line[i..end]);
                    i = end;
                    continue;
                }
                out.push_str(fence);
                i += ticks;
                continue;
            }

            // Skip Markdown images `![alt](dest)` intact
            if bytes[i] == b'!'
                && let Some((_, _, end)) = parse_markdown_image_at(line, i)
            {
                out.push_str(&line[i..end]);
                i = end;
                continue;
            }

            if bytes[i] == b'['
                && let Some((label, dest, end)) = parse_markdown_link_at(line, i)
            {
                let standalone = &line[i..end] == trimmed_all;
                if let Some(replacement) = rewrite(&label, &dest, standalone) {
                    out.push_str(&replacement);
                } else {
                    out.push_str(&line[i..end]);
                }
                i = end;
                continue;
            }

            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Rewrites every Markdown image outside fenced code blocks and inline code spans using `rewrite`.
pub fn rewrite_markdown_images<F>(md: &str, mut rewrite: F) -> String
where
    F: FnMut(&str, &str) -> String,
{
    let mut out = String::with_capacity(md.len());
    let mut in_fence: Option<(u8, usize)> = None;
    let mut first = true;

    for line in md.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;

        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            out.push_str(line);
            if is_closing_fence(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(trimmed) {
            in_fence = Some(fence);
            out.push_str(line);
            continue;
        }

        rewrite_line_markdown_images(line, &mut rewrite, &mut out);
    }
    out
}

fn rewrite_line_markdown_images<F>(line: &str, rewrite: &mut F, out: &mut String)
where
    F: FnMut(&str, &str) -> String,
{
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Preserve inline code spans verbatim
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let fence = &line[i..i + ticks];
            if let Some(rel_end) = line[i + ticks..].find(fence) {
                let end = i + ticks + rel_end + ticks;
                out.push_str(&line[i..end]);
                i = end;
                continue;
            }
            out.push_str(fence);
            i += ticks;
            continue;
        }

        if bytes[i] == b'!'
            && let Some((alt, dest, end)) = parse_markdown_image_at(line, i)
        {
            out.push_str(&rewrite(&alt, &dest));
            i = end;
            continue;
        }

        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}

fn parse_opening_fence(trimmed: &str) -> Option<(u8, usize)> {
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

fn is_closing_fence(trimmed: &str, fence_ch: u8, fence_len: usize) -> bool {
    let count = trimmed.bytes().take_while(|&b| b == fence_ch).count();
    count >= fence_len && trimmed[count..].trim().is_empty()
}

/// Ensures Feishu CardKit 2.0 / `post` Markdown never contains non-`img_` image keys
/// (which Feishu rejects with `code=200570` or renders as `<Image data error>`), and
/// trims any unclosed streaming `![...](data:image/...` base64 tails.
pub fn sanitize_card_markdown_for_feishu(md: &str) -> String {
    let rewritten = rewrite_markdown_images(md, |alt, dest| {
        if is_feishu_image_key(dest) {
            format!("![{alt}]({dest})")
        } else {
            format_non_feishu_image_fallback(alt, dest)
        }
    });
    if !rewritten.contains("](data:image/") {
        return rewritten;
    }
    let mut out = String::with_capacity(rewritten.len());
    let mut in_fence: Option<(u8, usize)> = None;
    let mut first = true;
    for line in rewritten.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let trimmed = line.trim_start();
        if let Some((fc, fl)) = in_fence {
            out.push_str(line);
            if is_closing_fence(trimmed, fc, fl) {
                in_fence = None;
            }
            continue;
        }
        if let Some(f) = parse_opening_fence(trimmed) {
            in_fence = Some(f);
            out.push_str(line);
            continue;
        }
        if let Some(pos) = line.find("![")
            && let Some(rel) = line[pos..].find("](data:image/")
            && !line[pos + rel..].contains(')')
        {
            out.push_str(&line[..pos]);
            out.push_str("🖼 图片加载中…");
        } else {
            out.push_str(line);
        }
    }
    out
}

fn parse_standalone_feishu_image(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    let (alt, dest, end) = parse_markdown_image_at(trimmed, 0)?;
    if end == trimmed.len() && is_feishu_image_key(&dest) {
        Some((alt, dest))
    } else {
        None
    }
}

fn has_feishu_image(md: &str) -> bool {
    let mut found = false;
    let _ = rewrite_markdown_images(md, |_, dest| {
        if is_feishu_image_key(dest) {
            found = true;
        }
        String::new()
    });
    found
}

fn build_native_image_element(alt: &str, img_key: &str) -> Value {
    json!({
        "tag": "img",
        "img_key": img_key,
        "alt": { "tag": "plain_text", "content": alt.trim() },
        "scale_type": "fit_horizontal",
        "corner_radius": "8px",
        "preview": true
    })
}

fn build_body_elements(body_text: &str, streaming_mode: bool) -> Vec<Value> {
    let safe_body = sanitize_card_markdown_for_feishu(body_text);
    if streaming_mode || (!has_markdown_table(&safe_body) && !has_standalone_feishu_image(&safe_body)) {
        return vec![json!({
            "tag": "markdown",
            "element_id": BODY_ELEMENT_ID,
            "content": safe_body,
            "text_size": "body"
        })];
    }

    let lines: Vec<&str> = safe_body.lines().collect();
    let mut elements: Vec<Value> = Vec::new();
    let mut md_buf: Vec<&str> = Vec::new();
    let mut in_fence: Option<(u8, usize)> = None;
    let mut native_tables = 0usize;
    let mut native_images = 0usize;
    let mut emitted_body_id = false;
    let mut i = 0usize;

    let flush_md = |buf: &mut Vec<&str>, els: &mut Vec<Value>, emitted_id: &mut bool| {
        let text = buf.join("\n");
        buf.clear();
        if text.trim().is_empty() {
            return;
        }
        let mut obj = json!({
            "tag": "markdown",
            "content": text,
            "text_size": "body"
        });
        if !*emitted_id {
            obj["element_id"] = json!(BODY_ELEMENT_ID);
            *emitted_id = true;
        }
        els.push(obj);
    };

    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            md_buf.push(lines[i]);
            if is_closing_fence(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            i += 1;
            continue;
        }
        if let Some(fence) = parse_opening_fence(trimmed) {
            in_fence = Some(fence);
            md_buf.push(lines[i]);
            i += 1;
            continue;
        }
        if native_tables < MAX_NATIVE_TABLES
            && i + 1 < lines.len()
            && let Some((table, next_idx)) = try_parse_markdown_table(&lines, i)
        {
            flush_md(&mut md_buf, &mut elements, &mut emitted_body_id);
            elements.push(build_native_table_element(&table));
            native_tables += 1;
            i = next_idx;
            continue;
        }
        if native_images < MAX_NATIVE_IMAGES
            && let Some((alt, img_key)) = parse_standalone_feishu_image(lines[i])
        {
            flush_md(&mut md_buf, &mut elements, &mut emitted_body_id);
            elements.push(build_native_image_element(&alt, &img_key));
            native_images += 1;
            i += 1;
            continue;
        }
        md_buf.push(lines[i]);
        i += 1;
    }
    flush_md(&mut md_buf, &mut elements, &mut emitted_body_id);

    if elements.is_empty() {
        elements.push(json!({
            "tag": "markdown",
            "element_id": BODY_ELEMENT_ID,
            "content": safe_body,
            "text_size": "body"
        }));
    }
    elements
}

fn has_standalone_feishu_image(s: &str) -> bool {
    let mut in_fence: Option<(u8, usize)> = None;
    for line in s.lines() {
        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = in_fence {
            if is_closing_fence(trimmed, fence_ch, fence_len) {
                in_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(trimmed) {
            in_fence = Some(fence);
            continue;
        }
        if parse_standalone_feishu_image(line).is_some() {
            return true;
        }
    }
    false
}

fn split_table_cells(line: &str) -> Vec<String> {
    let mut t = line.trim();
    if let Some(rest) = t.strip_prefix('|') {
        t = rest;
    }
    if t.ends_with('|') && !t.ends_with("\\|") {
        t = &t[..t.len() - 1];
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            chars.next();
            cur.push('|');
        } else if ch == '|' {
            cells.push(normalize_table_cell(&cur));
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(normalize_table_cell(&cur));
    cells
}

fn normalize_table_cell(raw: &str) -> String {
    raw.trim()
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n")
        .replace("<BR>", "\n")
}

fn parse_table_alignments(line: &str) -> Option<Vec<&'static str>> {
    let t = line.trim();
    if !t.contains('|') || !t.contains('-') {
        return None;
    }
    let stripped = t.strip_prefix('|').unwrap_or(t);
    let stripped = stripped.strip_suffix('|').unwrap_or(stripped);
    let cells: Vec<&str> = stripped.split('|').map(str::trim).collect();
    if cells.len() < 2 {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for c in cells {
        if c.is_empty() || !c.contains('-') || !c.bytes().all(|b| matches!(b, b'-' | b':')) {
            return None;
        }
        let left = c.starts_with(':');
        let right = c.ends_with(':');
        aligns.push(match (left, right) {
            (true, true) => "center",
            (false, true) => "right",
            _ => "left",
        });
    }
    Some(aligns)
}

fn try_parse_markdown_table(lines: &[&str], start: usize) -> Option<(ParsedTable, usize)> {
    let header_line = lines[start].trim();
    if !header_line.contains('|') {
        return None;
    }
    let alignments = parse_table_alignments(lines[start + 1])?;
    let mut headers = split_table_cells(header_line);
    let col_count = alignments.len();
    if headers.len() != col_count || col_count < 2 {
        return None;
    }
    for h in &mut headers {
        *h = strip_inline_markdown(h);
    }

    let mut rows = Vec::new();
    let mut idx = start + 2;
    while idx < lines.len() {
        let row_trimmed = lines[idx].trim();
        if row_trimmed.is_empty()
            || !row_trimmed.contains('|')
            || row_trimmed.starts_with("```")
            || row_trimmed.starts_with("~~~")
        {
            break;
        }
        let mut cells = split_table_cells(row_trimmed);
        cells.resize(col_count, String::new());
        rows.push(cells);
        idx += 1;
    }
    if rows.is_empty() {
        return None;
    }
    Some((
        ParsedTable {
            headers,
            alignments,
            rows,
        },
        idx,
    ))
}

fn compute_column_widths(headers: &[String], rows: &[Vec<String>]) -> Vec<String> {
    let n = headers.len();
    if n > 5 {
        return vec!["auto".to_string(); n];
    }
    let mut weights = Vec::with_capacity(n);
    for (col, hdr) in headers.iter().enumerate() {
        let hdr_w = display_units(hdr) + 2;
        let max_cell_w = rows
            .iter()
            .map(|r| {
                r.get(col)
                    .map(|c| {
                        c.lines()
                            .map(|l| display_units(&strip_inline_markdown(l)))
                            .max()
                            .unwrap_or(0)
                    })
                    .unwrap_or(0)
            })
            .max()
            .unwrap_or(0);
        weights.push(hdr_w.max(max_cell_w).clamp(4, 56));
    }

    let min_pct: usize = match n {
        2 => 15,
        3 => 12,
        4 => 11,
        _ => 10,
    };
    let rem = 100usize.saturating_sub(n * min_pct);
    let total_w: usize = weights.iter().sum::<usize>().max(1);
    let mut pcts: Vec<usize> = weights
        .iter()
        .map(|&w| min_pct + (w * rem) / total_w)
        .collect();

    let sum: usize = pcts.iter().sum();
    if sum < 100
        && let Some((max_i, _)) = weights.iter().enumerate().max_by_key(|&(_, w)| w)
    {
        pcts[max_i] += 100 - sum;
    }
    pcts.into_iter().map(|p| format!("{p}%")).collect()
}

fn build_native_table_element(t: &ParsedTable) -> Value {
    let widths = compute_column_widths(&t.headers, &t.rows);
    let columns: Vec<Value> = t
        .headers
        .iter()
        .enumerate()
        .map(|(idx, hdr)| {
            json!({
                "name": format!("c{idx}"),
                "display_name": hdr,
                "data_type": "lark_md",
                "horizontal_align": t.alignments[idx],
                "width": widths[idx]
            })
        })
        .collect();

    let rows: Vec<Value> = t
        .rows
        .iter()
        .map(|r| {
            let mut obj = serde_json::Map::with_capacity(r.len());
            for (idx, cell) in r.iter().enumerate() {
                obj.insert(format!("c{idx}"), Value::String(cell.clone()));
            }
            Value::Object(obj)
        })
        .collect();

    json!({
        "tag": "table",
        "page_size": t.rows.len().clamp(1, 10),
        "row_height": "auto",
        "header_style": {
            "text_align": "left",
            "text_size": "normal",
            "background_style": "grey",
            "bold": true,
            "lines": 1
        },
        "columns": columns,
        "rows": rows
    })
}

fn is_table_separator_row(line: &str) -> bool {
    parse_table_alignments(line).is_some()
}

fn has_markdown_table(s: &str) -> bool {
    let mut in_fence = false;
    let mut prev_has_pipe = false;
    for line in s.lines() {
        let t = line.trim();
        if t.starts_with("```") {
            in_fence = !in_fence;
            prev_has_pipe = false;
            continue;
        }
        if in_fence {
            continue;
        }
        if prev_has_pipe && is_table_separator_row(t) {
            return true;
        }
        prev_has_pipe = t.contains('|');
    }
    false
}

fn has_wide_code_block(s: &str) -> bool {
    let mut in_fence = false;
    let mut code_lines = 0usize;
    for line in s.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            code_lines = 0;
            continue;
        }
        if in_fence {
            code_lines += 1;
            if code_lines >= 5 || display_units(line) >= 56 {
                return true;
            }
        }
    }
    false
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
        // 2. Convert markdown images `![alt](target)` -> `[图片] alt` (avoid stray `!` or raw keys)
        if bytes[i] == b'!'
            && let Some((alt, _, end)) = parse_markdown_image_at(s, i)
        {
            let clean_alt = strip_inline_markdown(alt.trim());
            if clean_alt.is_empty() {
                out.push_str("[图片]");
            } else {
                out.push_str("[图片] ");
                out.push_str(&clean_alt);
            }
            i = end;
            continue;
        }
        // 3. Convert markdown links `[label](url)` -> `label`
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
    fn compact_avatar_uses_transparent_fit_horizontal_and_crop_modes() {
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
        let col = &card["body"]["elements"][0]["columns"][0];
        let img = &col["elements"][0];
        // Default "fit" mode preserves aspect ratio with fit_horizontal + fixed column width (+8px pad)
        assert_eq!(col["width"], "72px");
        assert_eq!(img["img_key"], "img_work");
        assert_eq!(img["transparent"], true);
        assert_eq!(img["scale_type"], "fit_horizontal");
        assert!(img.get("size").is_none());
        assert_eq!(img["corner_radius"], "8px");

        // Explicit crop mode (or avatar_height) uses crop_center with WxH size
        let crop_cfg = CardConfig {
            avatar_scale: "crop".into(),
            avatar_width: Some(112),
            avatar_height: Some(56),
            ..cfg.clone()
        };
        let crop_card = build_card_json(&crop_cfg, &st, true);
        let crop_col = &crop_card["body"]["elements"][0]["columns"][0];
        let crop_img = &crop_col["elements"][0];
        assert_eq!(crop_col["width"], "auto");
        assert_eq!(crop_img["scale_type"], "crop_center");
        assert_eq!(crop_img["size"], "112px 56px");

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

    #[test]
    fn avatar_position_right_places_text_left_and_avatar_right() {
        let cfg = CardConfig {
            header_style: "compact".into(),
            width_mode: "auto".into(),
            avatar_done: Some("img_right".into()),
            avatar_position: "right".into(),
            avatar_width: Some(160),
            ..Default::default()
        };
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "收到！".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 800,
            tokens: None,
        };
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["config"]["width_mode"], "compact");
        let header = &card["body"]["elements"][0];
        assert_eq!(header["flex_mode"], "none");
        let cols = header["columns"].as_array().unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0]["width"], "weighted");
        assert_eq!(cols[0]["elements"][0]["tag"], "markdown");
        // Compact card caps wide avatar at 120px (+8px pad = 128px) so header text stays spacious
        assert_eq!(cols[1]["width"], "128px");
        assert_eq!(cols[1]["horizontal_align"], "right");
        assert_eq!(cols[1]["elements"][0]["tag"], "img");
        assert_eq!(cols[1]["elements"][0]["img_key"], "img_right");
        assert_eq!(cols[1]["elements"][0]["scale_type"], "fit_horizontal");
    }

    #[test]
    fn auto_width_mode_adapts_to_short_medium_and_wide_content() {
        let cfg = CardConfig {
            width_mode: "auto".into(),
            ..Default::default()
        };
        let base = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "嗨，Seven 🦊 今天想一起搞定什么？".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 900,
            tokens: None,
        };
        // Short finished reply -> compact (400px)
        assert_eq!(build_card_json(&cfg, &base, false)["config"]["width_mode"], "compact");

        // In-progress working reply -> default (avoid jarring resize from tiny box)
        let mut working = base.clone();
        working.phase = CardPhase::Working;
        assert_eq!(build_card_json(&cfg, &working, true)["config"]["width_mode"], "default");

        // Medium explanation -> default
        let mut medium = base.clone();
        medium.body_markdown = "这是一段中等长度的回复说明，包含若干要点和上下文解释，超过 120 个字符但还没有到长文档或宽表格的程度，因此应该采用 default 宽度（最大 600px）以保持舒适的阅读行宽，不至于太窄也不至于铺满整个宽屏聊天窗口。".into();
        assert_eq!(build_card_json(&cfg, &medium, false)["config"]["width_mode"], "default");

        // Markdown table (standard, short-dash, and outer-pipe-free GFM) -> fill
        let mut table = base.clone();
        table.body_markdown = "| 平台 | 状态 |\n|---|---|\n| X | 已发 |".into();
        assert_eq!(build_card_json(&cfg, &table, false)["config"]["width_mode"], "fill");
        table.body_markdown = "| A | B |\n| - | :-: |\n| 1 | 2 |".into();
        assert_eq!(build_card_json(&cfg, &table, false)["config"]["width_mode"], "fill");
        table.body_markdown = "Col A | Col B\n--- | ---\n1 | 2".into();
        assert_eq!(build_card_json(&cfg, &table, false)["config"]["width_mode"], "fill");

        // Wide code block & multi-line streaming code block -> fill
        let mut code = base.clone();
        code.body_markdown = "```rust\nlet long_line = \"this line exceeds fifty-two characters easily for fill mode\";\n```".into();
        assert_eq!(build_card_json(&cfg, &code, false)["config"]["width_mode"], "fill");
        code.phase = CardPhase::Working;
        code.body_markdown = "```rust\na()\nb()\nc()\nd()\ne()".into();
        assert_eq!(build_card_json(&cfg, &code, true)["config"]["width_mode"], "fill");
    }

    #[test]
    fn finished_markdown_tables_convert_to_adaptive_native_feishu_tables() {
        let cfg = CardConfig {
            width_mode: "auto".into(),
            header_style: "none".into(),
            show_stats: false,
            ..Default::default()
        };
        let md = "前文说明：\n\n| ID | 状态 | 详细说明 |\n| :--: | ---: | --- |\n| #1 | OK | 这是一段非常长的详细说明，用来验证宽列会拿到更大百分比，并且 [文档](https://example.com/very/long/url) 按显示文字计宽 |\n| #2 | Done | 支持 `a \\| b` 转义和<br>换行 |\n\n后文总结。";
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: md.into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 0,
            tokens: None,
        };

        // Streaming keeps a single markdown body element for CardKit typewriter updates
        let streaming = build_card_json(&cfg, &st, true);
        let s_els = streaming["body"]["elements"].as_array().unwrap();
        assert_eq!(s_els.len(), 1);
        assert_eq!(s_els[0]["tag"], "markdown");
        assert_eq!(s_els[0]["element_id"], BODY_ELEMENT_ID);

        // Finished splits into markdown -> native table -> markdown
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["config"]["width_mode"], "fill");
        let els = card["body"]["elements"].as_array().unwrap();
        assert_eq!(els.len(), 3);
        assert_eq!(els[0]["tag"], "markdown");
        assert_eq!(els[1]["tag"], "table");
        assert_eq!(els[2]["tag"], "markdown");

        let tbl = &els[1];
        assert_eq!(tbl["row_height"], "auto");
        let cols = tbl["columns"].as_array().unwrap();
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0]["horizontal_align"], "center");
        assert_eq!(cols[1]["horizontal_align"], "right");
        assert_eq!(cols[2]["horizontal_align"], "left");

        let pcts: Vec<usize> = cols
            .iter()
            .map(|c| c["width"].as_str().unwrap().trim_end_matches('%').parse().unwrap())
            .collect();
        assert_eq!(pcts.iter().sum::<usize>(), 100);
        assert!(pcts[2] > pcts[0] * 2, "wide column should get >2x narrow column: {pcts:?}");

        let rows = tbl["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1]["c2"], "支持 `a | b` 转义和\n换行");
    }

    #[test]
    fn wide_six_column_tables_use_auto_width_and_fences_stay_markdown() {
        let md = "```md\n| A | B |\n|---|---|\n| 1 | 2 |\n```\n\n| C1 | C2 | C3 | C4 | C5 | C6 |\n|---|---|---|---|---|---|\n| 1 | 2 | 3 | 4 | 5 | 6 |";
        let els = build_body_elements(md, false);
        assert_eq!(els.len(), 2);
        assert_eq!(els[0]["tag"], "markdown");
        assert_eq!(els[1]["tag"], "table");
        for col in els[1]["columns"].as_array().unwrap() {
            assert_eq!(col["width"], "auto");
        }
    }

    #[test]
    fn sanitizes_non_feishu_images_and_preserves_code_spans_and_fences() {
        let md = concat!(
            "本地图：![麦克风](/Users/seven/.codex/generated_images/a.png)\n",
            "远程图：![官网](https://example.com/pic.png)\n",
            "飞书图：![已上传](img_v3_0218g_abc123)\n",
            "行内代码：`![示例](/tmp/a.png)`\n",
            "```md\n",
            "![代码块内](/tmp/b.png)\n",
            "```"
        );
        let safe = sanitize_card_markdown_for_feishu(md);
        assert!(safe.contains("本地图：🖼 麦克风"));
        assert!(!safe.contains("![麦克风](/Users/seven"));
        assert!(safe.contains("远程图：[🖼 官网](https://example.com/pic.png)"));
        assert!(safe.contains("飞书图：![已上传](img_v3_0218g_abc123)"));
        assert!(safe.contains("行内代码：`![示例](/tmp/a.png)`"));
        assert!(safe.contains("```md\n![代码块内](/tmp/b.png)\n```"));
    }

    #[test]
    fn standalone_feishu_image_renders_as_native_card_img_element() {
        let cfg = CardConfig {
            width_mode: "auto".into(),
            header_style: "none".into(),
            show_stats: false,
            ..Default::default()
        };
        let st = CardRenderState {
            display_name: "Namo".into(),
            engine_name: "codex".into(),
            model_name: None,
            phase: CardPhase::Done,
            body_markdown: "🎙️ 村委会广播站\n\n![Mac mini 特别版](img_v3_0218g_ae2b3ff4)".into(),
            thinking_preview: None,
            steps: vec![],
            elapsed_ms: 1000,
            tokens: None,
        };

        // Streaming keeps a single markdown element
        let streaming = build_card_json(&cfg, &st, true);
        assert_eq!(streaming["body"]["elements"].as_array().unwrap().len(), 1);
        assert_eq!(streaming["body"]["elements"][0]["tag"], "markdown");

        // Final card splits text + native Feishu Card 2.0 `img` component and avoids cramped compact width
        let card = build_card_json(&cfg, &st, false);
        assert_eq!(card["config"]["width_mode"], "default");
        let els = card["body"]["elements"].as_array().unwrap();
        assert_eq!(els.len(), 2);
        assert_eq!(els[0]["tag"], "markdown");
        assert_eq!(els[1]["tag"], "img");
        assert_eq!(els[1]["img_key"], "img_v3_0218g_ae2b3ff4");
        assert_eq!(els[1]["alt"]["content"], "Mac mini 特别版");
        assert_eq!(els[1]["scale_type"], "fit_horizontal");
        assert_eq!(els[1]["preview"], true);

        // Summary strips image syntax cleanly without raw img_key or stray `!`
        let summary = card["config"]["summary"]["content"].as_str().unwrap();
        assert!(!summary.contains("img_v3_"));
        assert!(!summary.contains('!'));
        assert!(summary.contains("[图片] Mac mini 特别版"));
    }

    #[test]
    fn parses_markdown_image_with_spaces_parens_and_titles() {
        let s1 = "![a](/Users/seven/My Photos/mic (1).png)";
        let (alt1, dest1, end1) = parse_markdown_image_at(s1, 0).unwrap();
        assert_eq!(alt1, "a");
        assert_eq!(dest1, "/Users/seven/My Photos/mic (1).png");
        assert_eq!(end1, s1.len());

        let s2 = "![b](</Users/seven/My Photos/mic.png> \"hover\")";
        let (alt2, dest2, end2) = parse_markdown_image_at(s2, 0).unwrap();
        assert_eq!(alt2, "b");
        assert_eq!(dest2, "/Users/seven/My Photos/mic.png");
        assert_eq!(end2, s2.len());

        let s3 = "![c](/tmp/mic.png 'single title')";
        let (alt3, dest3, end3) = parse_markdown_image_at(s3, 0).unwrap();
        assert_eq!(alt3, "c");
        assert_eq!(dest3, "/tmp/mic.png");
        assert_eq!(end3, s3.len());
    }

    #[test]
    fn sanitizes_complete_and_unclosed_data_uri_images_for_streaming() {
        let complete = "结果：![](data:image/png;base64,iVBORw0KGgoAAAANSUhEUg==)";
        let safe = sanitize_card_markdown_for_feishu(complete);
        assert_eq!(safe, "结果：🖼 图片");

        let partial = "正在生成：![架构图](data:image/png;base64,iVBORw0KGgoAAAANS";
        let safe_partial = sanitize_card_markdown_for_feishu(partial);
        assert_eq!(safe_partial, "正在生成：🖼 图片加载中…");
    }
}
