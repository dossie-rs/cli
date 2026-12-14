//! HTML rendering of Markdown and AsciiDoc spec sources.
//!
//! Used by the static site / preview server and by packaging (to discover the
//! assets a document references, whose git history feeds its timestamps).

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashSet;
use std::fmt::Write;

use asciidoc_parser::{
    attributes::Attrlist,
    blocks::{
        Block as AsciidocBlock, Break as AsciidocBreak, BreakType, CompoundDelimitedBlock,
        IsBlock as _, MediaBlock, MediaType, RawDelimitedBlock, SectionBlock, SimpleBlock,
        SimpleBlockStyle,
    },
    document::Document as AsciidocDocument,
    Parser as AsciidocParser,
};
use lazy_static::lazy_static;
use pulldown_cmark::{
    html as md_html, CodeBlockKind, Event, Options as MdOptions, Parser, Tag, TagEnd,
};
use regex::Regex;
use thiserror::Error;

use crate::document::DocFormat;
use crate::highlight;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid UTF-8 from renderer: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    #[allow(dead_code)]
    #[error("Renderer failed: {0}")]
    Renderer(String),
}

#[derive(Clone, Copy, Default)]
pub struct DocRenderer;

impl DocRenderer {
    pub fn new() -> Self {
        Self
    }

    pub fn render(&self, source: &str, format: DocFormat) -> Result<String, RenderError> {
        match format {
            DocFormat::Markdown => Ok(render_markdown(source)),
            DocFormat::Asciidoc => self.render_asciidoc(source),
        }
    }

    pub fn render_asciidoc(&self, source: &str) -> Result<String, RenderError> {
        let rendered = std::panic::catch_unwind(|| {
            let mut parser = AsciidocParser::default();
            let document = parser.parse(source);
            render_asciidoc_document(&document)
        })
        .map_err(|panic| {
            RenderError::Renderer(format!("asciidoc panic: {}", describe_panic(panic)))
        })?;

        Ok(rendered)
    }
}

fn render_asciidoc_document(doc: &AsciidocDocument<'_>) -> String {
    let mut html = String::new();

    if let Some(title) = doc.header().title() {
        let attrs = build_attrs(None, &["adoc-doc-title"], &[]);
        let _ = write!(html, "<h1{attrs}>{title}</h1>");
    }

    render_asciidoc_blocks(doc.nested_blocks(), &mut html);
    html
}

fn render_asciidoc_blocks<'a>(
    blocks: impl IntoIterator<Item = &'a AsciidocBlock<'a>>,
    buf: &mut String,
) {
    for block in blocks {
        render_asciidoc_block(block, buf);
    }
}

fn render_asciidoc_block(block: &AsciidocBlock<'_>, buf: &mut String) {
    match block {
        AsciidocBlock::Simple(b) => render_simple_block(b, buf),
        AsciidocBlock::Media(b) => render_media_block(b, buf),
        AsciidocBlock::Section(b) => render_section_block(b, buf),
        AsciidocBlock::RawDelimited(b) => render_raw_block(b, buf),
        AsciidocBlock::CompoundDelimited(b) => render_compound_block(b, buf),
        AsciidocBlock::Preamble(b) => render_container(
            b.id(),
            &b.roles(),
            &["adoc-block", "preamble"],
            None,
            b.nested_blocks(),
            buf,
        ),
        AsciidocBlock::Break(b) => render_break_block(b, buf),
        AsciidocBlock::DocumentAttribute(_) => {}
        _ => {}
    }
}

fn render_simple_block(block: &SimpleBlock<'_>, buf: &mut String) {
    let roles = block.roles();
    let context = block.resolved_context();
    let classes = ["adoc-block", context.as_ref()];
    let attrs = build_attrs(block.id(), &classes, &roles);
    buf.push_str("<div");
    buf.push_str(&attrs);
    buf.push('>');
    render_block_title(block.title(), buf);

    match block.style() {
        SimpleBlockStyle::Paragraph => {
            let _ = write!(buf, "<p>{}</p>", block.content().rendered());
        }
        SimpleBlockStyle::Literal => {
            let _ = write!(
                buf,
                "<pre><code>{}</code></pre>",
                block.content().rendered()
            );
        }
        SimpleBlockStyle::Listing | SimpleBlockStyle::Source => {
            if is_mermaid_attrlist(block.attrlist()) {
                let _ = write!(
                    buf,
                    "<pre class=\"mermaid\">{}</pre>",
                    block.content().rendered()
                );
            } else if is_svgbob_attrlist(block.attrlist()) {
                let svg = render_svgbob_svg(block.content().rendered());
                let _ = write!(buf, "<div class=\"svgbob\">{svg}</div>");
            } else {
                let _ = write!(
                    buf,
                    "<pre><code>{}</code></pre>",
                    block.content().rendered()
                );
            }
        }
    }

    buf.push_str("</div>");
}

fn render_media_block(block: &MediaBlock<'_>, buf: &mut String) {
    let roles = block.roles();
    let context = block.resolved_context();
    let classes = ["adoc-block", context.as_ref()];
    let attrs = build_attrs(block.id(), &classes, &roles);
    buf.push_str("<figure");
    buf.push_str(&attrs);
    buf.push('>');
    render_block_title(block.title(), buf);

    let target = block.target().map(|t| t.data()).unwrap_or_default();
    let alt = block
        .macro_attrlist()
        .named_or_positional_attribute("alt", 1)
        .map(|attr| attr.value())
        .unwrap_or("");

    match block.type_() {
        MediaType::Image => {
            let _ = write!(
                buf,
                "<img src=\"{}\" alt=\"{}\" />",
                escape_attr(target),
                escape_attr(alt)
            );
        }
        MediaType::Video => {
            let _ = write!(
                buf,
                "<video controls src=\"{}\"></video>",
                escape_attr(target)
            );
        }
        MediaType::Audio => {
            let _ = write!(
                buf,
                "<audio controls src=\"{}\"></audio>",
                escape_attr(target)
            );
        }
    }

    buf.push_str("</figure>");
}

fn render_section_block(block: &SectionBlock<'_>, buf: &mut String) {
    let roles = block.roles();
    let attrs = build_attrs(block.id(), &["adoc-section"], &roles);
    buf.push_str("<section");
    buf.push_str(&attrs);
    buf.push('>');

    let heading_level = (block.level().saturating_add(1)).min(6);
    let mut heading_text = String::new();
    if let Some(number) = block.section_number() {
        let _ = write!(heading_text, "{number} ");
    }
    heading_text.push_str(block.section_title());

    let _ = write!(
        buf,
        "<h{level}>{text}</h{level}>",
        level = heading_level,
        text = heading_text
    );

    render_asciidoc_blocks(block.nested_blocks(), buf);

    buf.push_str("</section>");
}

fn render_raw_block(block: &RawDelimitedBlock<'_>, buf: &mut String) {
    let context = block.resolved_context();
    if context.as_ref() == "comment" {
        return;
    }

    let roles = block.roles();
    let classes = ["adoc-block", context.as_ref()];
    let attrs = build_attrs(block.id(), &classes, &roles);
    buf.push_str("<div");
    buf.push_str(&attrs);
    buf.push('>');
    render_block_title(block.title(), buf);

    match context.as_ref() {
        "pass" => buf.push_str(block.content().rendered()),
        "literal" => {
            if is_mermaid_attrlist(block.attrlist()) {
                let _ = write!(
                    buf,
                    "<pre class=\"mermaid\">{}</pre>",
                    block.content().rendered()
                );
            } else if is_svgbob_attrlist(block.attrlist()) {
                let svg = render_svgbob_svg(block.content().rendered());
                let _ = write!(buf, "<div class=\"svgbob\">{svg}</div>");
            } else {
                let _ = write!(
                    buf,
                    "<pre><code>{}</code></pre>",
                    block.content().rendered()
                );
            }
        }
        "listing" => {
            if is_mermaid_attrlist(block.attrlist()) {
                let _ = write!(
                    buf,
                    "<pre class=\"mermaid\">{}</pre>",
                    block.content().rendered()
                );
            } else if is_svgbob_attrlist(block.attrlist()) {
                let svg = render_svgbob_svg(block.content().rendered());
                let _ = write!(buf, "<div class=\"svgbob\">{svg}</div>");
            } else {
                let _ = write!(
                    buf,
                    "<pre><code>{}</code></pre>",
                    block.content().rendered()
                );
            }
        }
        _ => buf.push_str(block.content().rendered()),
    }

    buf.push_str("</div>");
}

fn render_compound_block(block: &CompoundDelimitedBlock<'_>, buf: &mut String) {
    let roles = block.roles();
    let context = block.resolved_context();
    let classes = ["adoc-block", context.as_ref()];
    let attrs = build_attrs(block.id(), &classes, &roles);

    buf.push_str("<div");
    buf.push_str(&attrs);
    buf.push('>');
    render_block_title(block.title(), buf);
    render_asciidoc_blocks(block.nested_blocks(), buf);
    buf.push_str("</div>");
}

fn render_break_block(block: &AsciidocBreak<'_>, buf: &mut String) {
    let roles = block.roles();
    let context = block.resolved_context();
    let classes = ["adoc-block", context.as_ref()];
    let attrs = build_attrs(block.id(), &classes, &roles);

    match block.type_() {
        BreakType::Thematic => {
            let _ = write!(buf, "<hr{attrs} />");
        }
        BreakType::Page => {
            buf.push_str("<div");
            buf.push_str(&attrs);
            buf.push_str("></div>");
        }
    }
}

fn render_container<'a>(
    id: Option<&'a str>,
    roles: &[&'a str],
    classes: &[&'a str],
    title: Option<&str>,
    blocks: impl IntoIterator<Item = &'a AsciidocBlock<'a>>,
    buf: &mut String,
) {
    let attrs = build_attrs(id, classes, roles);
    buf.push_str("<div");
    buf.push_str(&attrs);
    buf.push('>');
    render_block_title(title, buf);
    render_asciidoc_blocks(blocks, buf);
    buf.push_str("</div>");
}

fn render_block_title(title: Option<&str>, buf: &mut String) {
    if let Some(title) = title {
        let _ = write!(buf, "<div class=\"adoc-title\">{title}</div>");
    }
}

fn build_attrs(id: Option<&str>, classes: &[&str], roles: &[&str]) -> String {
    let mut all_classes = Vec::new();
    all_classes.extend(classes.iter().copied().filter(|c| !c.is_empty()));
    all_classes.extend(roles.iter().copied().filter(|r| !r.is_empty()));

    let mut attrs = String::new();
    if let Some(id) = id {
        attrs.push_str(" id=\"");
        attrs.push_str(&escape_attr(id));
        attrs.push('"');
    }

    if !all_classes.is_empty() {
        let value = all_classes.join(" ");
        if !value.is_empty() {
            attrs.push_str(" class=\"");
            attrs.push_str(&escape_attr(&value));
            attrs.push('"');
        }
    }

    attrs
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The leading language token of a fenced code block's info string, e.g.
/// `rust` from ```` ```rust,ignore ````. Empty when there is no info string.
fn fence_token(info: &str) -> &str {
    info.trim()
        .split(|ch: char| ch.is_whitespace() || ch == ',' || ch == '{')
        .next()
        .unwrap_or("")
}

fn is_mermaid_fence(info: &str) -> bool {
    fence_token(info).eq_ignore_ascii_case("mermaid")
}

fn is_svgbob_fence(info: &str) -> bool {
    fence_token(info).eq_ignore_ascii_case("svgbob")
}

fn is_mermaid_attrlist(attrlist: Option<&Attrlist<'_>>) -> bool {
    let Some(attrlist) = attrlist else {
        return false;
    };

    if let Some(style) = attrlist.block_style() {
        if style.eq_ignore_ascii_case("mermaid") {
            return true;
        }
        if style.eq_ignore_ascii_case("source") || style.eq_ignore_ascii_case("listing") {
            if let Some(lang) = attrlist.nth_attribute(2).map(|attr| attr.value()) {
                if lang.eq_ignore_ascii_case("mermaid") {
                    return true;
                }
            }
        }
    }

    if let Some(lang) = attrlist
        .named_attribute("language")
        .or_else(|| attrlist.named_attribute("source-language"))
        .map(|attr| attr.value())
    {
        if lang.eq_ignore_ascii_case("mermaid") {
            return true;
        }
    }

    false
}

fn is_svgbob_attrlist(attrlist: Option<&Attrlist<'_>>) -> bool {
    let Some(attrlist) = attrlist else {
        return false;
    };

    if let Some(style) = attrlist.block_style() {
        if style.eq_ignore_ascii_case("svgbob") {
            return true;
        }
        if style.eq_ignore_ascii_case("source") || style.eq_ignore_ascii_case("listing") {
            if let Some(lang) = attrlist.nth_attribute(2).map(|attr| attr.value()) {
                if lang.eq_ignore_ascii_case("svgbob") {
                    return true;
                }
            }
        }
    }

    if let Some(lang) = attrlist
        .named_attribute("language")
        .or_else(|| attrlist.named_attribute("source-language"))
        .map(|attr| attr.value())
    {
        if lang.eq_ignore_ascii_case("svgbob") {
            return true;
        }
    }

    false
}

enum SpecialCodeBlock {
    Mermaid,
    Svgbob,
    /// A highlightable fenced block whose source is captured and re-emitted as a
    /// single pre-rendered, syntax-highlighted HTML event on the closing fence.
    Highlight {
        token: String,
    },
}

fn render_svgbob_svg(source: &str) -> String {
    let settings = svgbob::Settings {
        background: "var(--svgbob-background, transparent)".to_string(),
        stroke_color: "var(--svgbob-stroke, var(--text))".to_string(),
        fill_color: "var(--svgbob-fill, var(--text))".to_string(),
        include_backdrop: false,
        ..Default::default()
    };
    svgbob::to_svg_with_settings(source, &settings)
}

pub fn render_plaintext(source: &str) -> String {
    format!("<pre>{}</pre>", escape_html(source))
}

fn describe_panic(panic: Box<dyn Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

pub fn render_markdown(source: &str) -> String {
    let mut options = MdOptions::empty();
    options.insert(MdOptions::ENABLE_TABLES);
    options.insert(MdOptions::ENABLE_FOOTNOTES);
    let parser = Parser::new_ext(source, options);
    // Holds the source of the block currently being captured — svgbob (rendered
    // to SVG) or a highlightable block (rendered to highlighted spans). Both
    // states are mutually exclusive, so one buffer serves both.
    let special_block = RefCell::new(None::<SpecialCodeBlock>);
    let capture_buffer = RefCell::new(String::new());
    let is_capturing = || {
        matches!(
            &*special_block.borrow(),
            Some(SpecialCodeBlock::Svgbob) | Some(SpecialCodeBlock::Highlight { .. })
        )
    };
    let parser = parser.map(|event| match event {
        Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
            if is_mermaid_fence(&info) {
                *special_block.borrow_mut() = Some(SpecialCodeBlock::Mermaid);
                Event::Html("<pre class=\"mermaid\">".into())
            } else if is_svgbob_fence(&info) {
                *special_block.borrow_mut() = Some(SpecialCodeBlock::Svgbob);
                capture_buffer.borrow_mut().clear();
                Event::Html("".into())
            } else if highlight::is_highlightable(fence_token(&info)) {
                let token = fence_token(&info).to_string();
                *special_block.borrow_mut() = Some(SpecialCodeBlock::Highlight { token });
                capture_buffer.borrow_mut().clear();
                Event::Html("".into())
            } else {
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info)))
            }
        }
        Event::End(TagEnd::CodeBlock) => match special_block.borrow_mut().take() {
            Some(SpecialCodeBlock::Mermaid) => Event::Html("</pre>".into()),
            Some(SpecialCodeBlock::Svgbob) => {
                let source = capture_buffer.borrow().clone();
                let svg = render_svgbob_svg(&source);
                Event::Html(format!("<div class=\"svgbob\">{svg}</div>").into())
            }
            Some(SpecialCodeBlock::Highlight { token }) => {
                let code = capture_buffer.borrow();
                let inner =
                    highlight::highlight(&token, &code).unwrap_or_else(|| escape_html(&code));
                Event::Html(
                    format!(
                        "<pre class=\"hl\"><code class=\"language-{}\">{inner}</code></pre>\n",
                        escape_html(&token),
                    )
                    .into(),
                )
            }
            None => Event::End(TagEnd::CodeBlock),
        },
        Event::Text(text) => {
            if is_capturing() {
                capture_buffer.borrow_mut().push_str(&text);
                Event::Html("".into())
            } else {
                Event::Text(text)
            }
        }
        Event::SoftBreak | Event::HardBreak => {
            if is_capturing() {
                capture_buffer.borrow_mut().push('\n');
                Event::Html("".into())
            } else {
                event
            }
        }
        _ => event,
    });
    let mut html = String::new();
    md_html::push_html(&mut html, parser);
    html
}

pub fn collect_doc_assets(html: &str, spec_id: Option<&str>) -> Vec<String> {
    lazy_static! {
        static ref ASSET_RE: Regex = Regex::new(r#"(?i)\b(?:src|href)=['"]([^'">]+)['"]"#).unwrap();
    }

    ASSET_RE
        .captures_iter(html)
        .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
        .map(|raw| normalize_asset_path(&raw, spec_id))
        .filter(|path| !path.is_empty())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect()
}

fn normalize_asset_path(raw: &str, spec_id: Option<&str>) -> String {
    if raw.is_empty() || raw.starts_with('#') || raw.starts_with('/') || raw.starts_with("//") {
        return String::new();
    }

    lazy_static! {
        static ref SCHEME_RE: Regex = Regex::new(r"(?i)^[a-z][a-z0-9+.\-]*:").unwrap();
    }

    if SCHEME_RE.is_match(raw) {
        return String::new();
    }

    let without_query = raw
        .split(['?', '#'])
        .next()
        .unwrap_or(raw)
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string();

    let mut path = without_query
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string();
    while path.starts_with("../") {
        path = path.trim_start_matches("../").to_string();
    }
    if let Some(spec_id) = spec_id {
        if let Some(stripped) = path.strip_prefix(spec_id) {
            path = stripped.trim_start_matches('/').to_string();
        }
    }

    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_basic_asciidoc() {
        let renderer = DocRenderer::new();
        let src = "= Test Doc\n\nA paragraph with *bold* text.";
        let html = renderer
            .render_asciidoc(src)
            .expect("asciidoc render succeeds");

        assert!(
            html.contains("<p>A paragraph with <strong>bold</strong> text.</p>"),
            "html should include rendered paragraph, got: {html}"
        );
        assert!(
            html.contains("<h1"),
            "doctype title should be present, got: {html}"
        );
    }

    #[test]
    fn fenced_code_block_is_syntax_highlighted() {
        let html = render_markdown("```rust\nfn main() {}\n```\n");
        assert!(
            html.contains("<pre class=\"hl\">"),
            "not highlighted: {html}"
        );
        assert!(html.contains("class=\"hl-"), "no scope spans: {html}");
        assert!(
            html.contains("class=\"language-rust\""),
            "lang lost: {html}"
        );
    }

    #[test]
    fn mermaid_code_block_passes_through_untouched() {
        // Diagram blocks are rendered client-side from raw source, so they must
        // keep the `mermaid` marker and must not be highlighted.
        let html = render_markdown("```mermaid\ngraph TD; A-->B;\n```\n");
        assert!(
            html.contains("class=\"mermaid\""),
            "mermaid marker lost: {html}"
        );
        assert!(
            !html.contains("class=\"hl-"),
            "mermaid was highlighted: {html}"
        );
        assert!(html.contains("graph TD"), "mermaid source lost: {html}");
    }

    #[test]
    fn svgbob_code_block_renders_svg_not_highlighted() {
        // svgbob is rendered server-side to inline SVG and must not be treated
        // as a highlightable language.
        let html = render_markdown("```svgbob\n+--+\n|  |\n+--+\n```\n");
        assert!(html.contains("class=\"svgbob\""), "no svgbob div: {html}");
        assert!(html.contains("<svg"), "svgbob svg missing: {html}");
        assert!(!html.contains("class=\"hl-"), "svgbob highlighted: {html}");
    }

    #[test]
    fn unknown_language_renders_as_plain_escaped_code() {
        let html = render_markdown("```\n<not code>\n```\n");
        assert!(
            !html.contains("class=\"hl-"),
            "plain block highlighted: {html}"
        );
        assert!(html.contains("&lt;not code&gt;"), "not escaped: {html}");
    }
}
