//! Markdown <-> AFFiNE blocks.
//!
//! Import (via pulldown-cmark, GFM flavour): headings, paragraphs, quotes, GFM alerts
//! (`> [!NOTE]`) as callouts, bulleted/numbered/task lists with nesting, fenced code,
//! rules, tables, `$$` math blocks, and inline bold/italic/strike/code/links/`$math$`.
//! A paragraph that is only a link becomes a bookmark card; `[text](LinkedPage:<docId>)`
//! becomes an inline doc reference. Images are not uploaded: they become bookmarks.
//!
//! Export renders the main note(s) back to Markdown and reports anything it could not
//! represent, so callers know when a round trip is lossy.

use std::collections::HashMap;
use std::fmt::Write as _;

use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::Serialize;
use serde_json::{Map as JsonMap, Value, json};
use yrs::{MapRef, ReadTxn};

use crate::blocks::{self, BlockSpec, ListStyle, RichText};
use crate::database;
use crate::ydoc::{self, Delta};

pub const LINKED_PAGE_SCHEME: &str = "LinkedPage:";

#[derive(Debug, Default, Serialize)]
pub struct ParseResult {
    #[serde(skip)]
    pub blocks: Vec<BlockSpec>,
    pub warnings: Vec<String>,
    pub lossy: bool,
}

// ── import ─────────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Inline {
    deltas: Vec<Delta>,
    bold: u32,
    italic: u32,
    strike: u32,
    links: Vec<String>,
    /// Image destinations seen; a paragraph made of one image becomes a bookmark.
    images: Vec<(String, String)>,
    in_image: bool,
    display_math: Vec<String>,
    other_content: bool,
}

impl Inline {
    fn push(&mut self, text: &str, extra: Option<(&str, Value)>) {
        if text.is_empty() {
            return;
        }
        if self.in_image {
            if let Some((_, alt)) = self.images.last_mut() {
                alt.push_str(text);
            }
            return;
        }
        self.other_content = true;
        let mut attrs = JsonMap::new();
        if self.bold > 0 {
            attrs.insert("bold".into(), Value::Bool(true));
        }
        if self.italic > 0 {
            attrs.insert("italic".into(), Value::Bool(true));
        }
        if self.strike > 0 {
            attrs.insert("strike".into(), Value::Bool(true));
        }
        if let Some(link) = self.links.last() {
            attrs.insert("link".into(), Value::String(link.clone()));
        }
        if let Some((k, v)) = extra {
            attrs.insert(k.into(), v);
        }
        let attributes = (!attrs.is_empty()).then_some(attrs);
        // Merge with the previous run when formatting is identical.
        if let Some(last) = self.deltas.last_mut()
            && last.attributes == attributes
            && last.attr("latex").is_none()
            && last.attr("reference").is_none()
        {
            last.insert.push_str(text);
            return;
        }
        self.deltas.push(Delta {
            insert: text.to_owned(),
            attributes,
        });
    }

    fn push_node(&mut self, delta: Delta) {
        self.other_content = true;
        self.deltas.push(delta);
    }

    fn rich(&self) -> RichText {
        RichText::from_deltas(trim_deltas(self.deltas.clone()))
    }

    /// The whole paragraph is one plain link (bookmark candidate).
    fn single_link(&self) -> Option<(String, String)> {
        match self.deltas.as_slice() {
            [d] => {
                let link = d.attr("link")?.as_str()?;
                let attrs = d.attributes.as_ref()?;
                (attrs.len() == 1).then(|| (link.to_owned(), d.insert.clone()))
            }
            _ => None,
        }
    }
}

fn trim_deltas(mut deltas: Vec<Delta>) -> Vec<Delta> {
    if let Some(first) = deltas.first_mut().filter(|d| d.attributes.is_none()) {
        first.insert = first.insert.trim_start().to_owned();
    }
    if let Some(last) = deltas.last_mut().filter(|d| d.attributes.is_none()) {
        last.insert = last.insert.trim_end().to_owned();
    }
    deltas.retain(|d| !d.insert.is_empty());
    deltas
}

enum Frame {
    Root(Vec<BlockSpec>),
    Quote(Option<BlockQuoteKind>, Vec<BlockSpec>),
    List(Option<u64>, Vec<BlockSpec>),
    Item {
        text: Option<RichText>,
        checked: Option<bool>,
        children: Vec<BlockSpec>,
    },
}

struct Builder {
    frames: Vec<Frame>,
    inline: Option<Inline>,
    code: Option<(Option<String>, String)>,
    table: Option<(Vec<Vec<RichText>>, Vec<RichText>)>,
    html: Option<String>,
    warnings: Vec<String>,
    lossy: bool,
}

impl Builder {
    fn warn(&mut self, w: &str) {
        self.lossy = true;
        if !self.warnings.iter().any(|x| x == w) {
            self.warnings.push(w.to_owned());
        }
    }

    fn push_block(&mut self, spec: BlockSpec) {
        match self.frames.last_mut() {
            Some(Frame::Root(b)) | Some(Frame::Quote(_, b)) | Some(Frame::List(_, b)) => {
                b.push(spec)
            }
            Some(Frame::Item { text, children, .. }) => {
                // An item's first paragraph is its own text.
                if text.is_none() {
                    if let BlockSpec::Paragraph { text: t } = spec {
                        *text = Some(t);
                        return;
                    }
                    *text = Some(RichText::default());
                }
                children.push(spec);
            }
            None => {}
        }
    }

    fn inline(&mut self) -> &mut Inline {
        self.inline.get_or_insert_with(Inline::default)
    }

    /// Close the implicit paragraph of a tight list item, if any.
    fn flush_loose_inline(&mut self) {
        if let Some(inline) = self.inline.take() {
            let rich = inline.rich();
            if !rich.text.is_empty() || rich.deltas.as_ref().is_some_and(|d| !d.is_empty()) {
                self.push_block(BlockSpec::Paragraph { text: rich });
            }
        }
    }

    fn end_paragraph(&mut self) {
        let Some(inline) = self.inline.take() else {
            return;
        };
        if !inline.other_content && inline.images.is_empty() && !inline.display_math.is_empty() {
            for latex in inline.display_math {
                self.push_block(BlockSpec::Latex {
                    latex: latex.trim().to_owned(),
                });
            }
            return;
        }
        if !inline.display_math.is_empty() {
            self.warn("Display math inside a paragraph was kept as inline math.");
        }
        if !inline.other_content && inline.images.len() == 1 {
            let (url, alt) = inline.images[0].clone();
            self.warn(
                "Markdown images were imported as bookmark blocks (image files are not uploaded).",
            );
            self.push_block(BlockSpec::Bookmark {
                url,
                caption: (!alt.is_empty()).then_some(alt),
            });
            return;
        }
        if !inline.images.is_empty() {
            self.warn("Inline images were dropped from paragraphs (image files are not uploaded).");
        }
        if let Some((url, caption)) = inline.single_link()
            && !url.starts_with(LINKED_PAGE_SCHEME)
        {
            self.push_block(BlockSpec::Bookmark {
                url,
                caption: (!caption.is_empty()).then_some(caption),
            });
            return;
        }
        let rich = inline.rich();
        if rich.deltas.as_ref().is_some_and(|d| !d.is_empty()) {
            self.push_block(BlockSpec::Paragraph { text: rich });
        }
    }
}

fn quote_text(blocks: Vec<BlockSpec>, warn: &mut dyn FnMut(&str)) -> RichText {
    let mut deltas: Vec<Delta> = Vec::new();
    for (i, b) in blocks.into_iter().enumerate() {
        if i > 0 {
            deltas.push(Delta::plain("\n"));
        }
        match b {
            BlockSpec::Paragraph { text }
            | BlockSpec::Heading { text, .. }
            | BlockSpec::Quote { text }
            | BlockSpec::Callout { text, .. } => deltas.extend(text.deltas()),
            BlockSpec::List { text, .. } => {
                warn("Lists inside quotes were flattened to text.");
                deltas.push(Delta::plain("• "));
                deltas.extend(text.deltas());
            }
            BlockSpec::Code { text, .. } => {
                warn("Code blocks inside quotes were flattened to text.");
                deltas.push(Delta::plain(text));
            }
            _ => warn("Some content inside a quote was dropped."),
        }
    }
    RichText::from_deltas(deltas)
}

pub fn parse(markdown: &str) -> ParseResult {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
        | Options::ENABLE_GFM
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut b = Builder {
        frames: vec![Frame::Root(Vec::new())],
        inline: None,
        code: None,
        table: None,
        html: None,
        warnings: Vec::new(),
        lossy: false,
    };
    let mut in_metadata = false;

    for event in Parser::new_ext(markdown, options) {
        if in_metadata {
            if matches!(event, Event::End(TagEnd::MetadataBlock(_))) {
                in_metadata = false;
            }
            continue;
        }
        if let Some((_, code)) = b.code.as_mut() {
            match event {
                Event::Text(t) => code.push_str(&t),
                Event::End(TagEnd::CodeBlock) => {
                    let (lang, text) = b.code.take().expect("matched Some above");
                    b.push_block(BlockSpec::Code {
                        language: lang,
                        text: text.strip_suffix('\n').unwrap_or(&text).to_owned(),
                    });
                }
                _ => {}
            }
            continue;
        }
        if let Some(html) = b.html.as_mut() {
            match event {
                Event::Html(t) | Event::Text(t) => html.push_str(&t),
                Event::End(TagEnd::HtmlBlock) => {
                    let html = b.html.take().expect("matched Some above");
                    b.warn("Raw HTML blocks were imported as code blocks.");
                    b.push_block(BlockSpec::Code {
                        language: Some("html".into()),
                        text: html.trim_end().to_owned(),
                    });
                }
                _ => {}
            }
            continue;
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::MetadataBlock(_) => in_metadata = true,
                Tag::Paragraph | Tag::Heading { .. } | Tag::TableCell => {
                    b.flush_loose_inline();
                    b.inline = Some(Inline::default());
                }
                Tag::BlockQuote(kind) => {
                    b.flush_loose_inline();
                    b.frames.push(Frame::Quote(kind, Vec::new()));
                }
                Tag::CodeBlock(kind) => {
                    b.flush_loose_inline();
                    let lang = match kind {
                        CodeBlockKind::Fenced(l) => l.split_whitespace().next().map(str::to_owned),
                        CodeBlockKind::Indented => None,
                    };
                    b.code = Some((lang, String::new()));
                }
                Tag::HtmlBlock => {
                    b.flush_loose_inline();
                    b.html = Some(String::new());
                }
                Tag::List(start) => {
                    b.flush_loose_inline();
                    b.frames.push(Frame::List(start, Vec::new()));
                }
                Tag::Item => b.frames.push(Frame::Item {
                    text: None,
                    checked: None,
                    children: Vec::new(),
                }),
                Tag::Table(_) => b.table = Some((Vec::new(), Vec::new())),
                Tag::TableHead | Tag::TableRow => {
                    if let Some((_, row)) = b.table.as_mut() {
                        row.clear();
                    }
                }
                Tag::Emphasis => b.inline().italic += 1,
                Tag::Strong => b.inline().bold += 1,
                Tag::Strikethrough => b.inline().strike += 1,
                Tag::Link { dest_url, .. } => {
                    let dest = dest_url.to_string();
                    if let Some(page) = dest.strip_prefix(LINKED_PAGE_SCHEME) {
                        // The reference node replaces the link text.
                        b.inline().push_node(ydoc::linked_page_delta(page.trim()));
                        b.inline().links.push(String::new());
                        b.inline().in_image = true;
                        b.inline().images.push((String::new(), String::new()));
                    } else {
                        b.inline().links.push(dest);
                    }
                }
                Tag::Image { dest_url, .. } => {
                    let i = b.inline();
                    i.images.push((dest_url.to_string(), String::new()));
                    i.in_image = true;
                }
                Tag::FootnoteDefinition(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition => {
                    b.warn("Footnotes and definition lists were imported as plain paragraphs.");
                }
                Tag::Superscript | Tag::Subscript => {
                    b.warn("Superscript and subscript formatting was dropped.")
                }
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => b.end_paragraph(),
                TagEnd::Heading(level) => {
                    let text = b.inline.take().map(|i| i.rich()).unwrap_or_default();
                    b.push_block(BlockSpec::Heading {
                        level: level as u8,
                        text,
                    });
                }
                TagEnd::BlockQuote(_) => {
                    b.flush_loose_inline();
                    if let Some(Frame::Quote(kind, blocks)) = b.frames.pop() {
                        let mut warnings = Vec::new();
                        let text = quote_text(blocks, &mut |w| warnings.push(w.to_owned()));
                        for w in warnings {
                            b.warn(&w);
                        }
                        let spec = match kind {
                            Some(k) => BlockSpec::Callout {
                                text,
                                icon: Some(alert_icon(k).to_owned()),
                                color: None,
                            },
                            None => BlockSpec::Quote { text },
                        };
                        b.push_block(spec);
                    }
                }
                TagEnd::Item => {
                    b.flush_loose_inline();
                    if let Some(Frame::Item {
                        text,
                        checked,
                        children,
                    }) = b.frames.pop()
                    {
                        let ordered = matches!(b.frames.last(), Some(Frame::List(Some(_), _)));
                        let style = match (checked, ordered) {
                            (Some(_), _) => ListStyle::Todo,
                            (None, true) => ListStyle::Numbered,
                            (None, false) => ListStyle::Bulleted,
                        };
                        b.push_block(BlockSpec::List {
                            style,
                            checked: checked.unwrap_or(false),
                            text: text.unwrap_or_default(),
                            children,
                        });
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Frame::List(_, items)) = b.frames.pop() {
                        for item in items {
                            b.push_block(item);
                        }
                    }
                }
                TagEnd::TableCell => {
                    let cell = b.inline.take().map(|i| i.rich()).unwrap_or_default();
                    if let Some((_, row)) = b.table.as_mut() {
                        row.push(cell);
                    }
                }
                TagEnd::TableHead | TagEnd::TableRow => {
                    if let Some((rows, row)) = b.table.as_mut() {
                        rows.push(std::mem::take(row));
                    }
                }
                TagEnd::Table => {
                    if let Some((rows, _)) = b.table.take() {
                        b.push_block(BlockSpec::Table { rows });
                    }
                }
                TagEnd::Emphasis => b.inline().italic = b.inline().italic.saturating_sub(1),
                TagEnd::Strong => b.inline().bold = b.inline().bold.saturating_sub(1),
                TagEnd::Strikethrough => b.inline().strike = b.inline().strike.saturating_sub(1),
                TagEnd::Link => {
                    let i = b.inline();
                    if i.links.pop().is_some_and(|l| l.is_empty()) {
                        // End of a LinkedPage reference: discard the swallowed text.
                        i.in_image = false;
                        i.images.pop();
                    }
                }
                TagEnd::Image => b.inline().in_image = false,
                _ => {}
            },
            Event::Text(t) => b.inline().push(&t, None),
            Event::Code(t) => b.inline().push(&t, Some(("code", Value::Bool(true)))),
            Event::InlineMath(t) => b.inline().push_node(Delta {
                insert: " ".into(),
                attributes: Some(JsonMap::from_iter([(
                    "latex".to_owned(),
                    Value::String(t.trim().to_owned()),
                )])),
            }),
            Event::DisplayMath(t) => b.inline().display_math.push(t.to_string()),
            Event::SoftBreak => b.inline().push(" ", None),
            Event::HardBreak => b.inline().push("\n", None),
            Event::Rule => {
                b.flush_loose_inline();
                b.push_block(BlockSpec::Divider);
            }
            Event::TaskListMarker(checked) => {
                if let Some(Frame::Item { checked: c, .. }) = b.frames.last_mut() {
                    *c = Some(checked);
                }
            }
            Event::Html(t) | Event::InlineHtml(t) => {
                b.warn("Inline HTML was imported as literal text.");
                b.inline().push(&t, None);
            }
            Event::FootnoteReference(t) => b.inline().push(&format!("[^{t}]"), None),
        }
    }
    b.flush_loose_inline();
    let blocks = match b.frames.into_iter().next() {
        Some(Frame::Root(blocks)) => blocks,
        _ => Vec::new(),
    };
    ParseResult {
        blocks,
        warnings: b.warnings,
        lossy: b.lossy,
    }
}

fn alert_icon(kind: BlockQuoteKind) -> &'static str {
    match kind {
        BlockQuoteKind::Note => "💡",
        BlockQuoteKind::Tip => "✅",
        BlockQuoteKind::Important => "❗",
        BlockQuoteKind::Warning => "⚠️",
        BlockQuoteKind::Caution => "🛑",
    }
}

fn alert_kind(icon: Option<&str>) -> &'static str {
    match icon {
        Some("✅") => "TIP",
        Some("❗") => "IMPORTANT",
        Some("⚠️") | Some("⚠") => "WARNING",
        Some("🛑") => "CAUTION",
        _ => "NOTE",
    }
}

// ── export ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Default, Serialize)]
pub struct RenderResult {
    pub markdown: String,
    pub warnings: Vec<String>,
    pub lossy: bool,
}

struct Renderer<'a, T: ReadTxn> {
    txn: &'a T,
    blocks: &'a MapRef,
    titles: &'a HashMap<String, String>,
    out: String,
    warnings: Vec<String>,
    lossy: bool,
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*' | '_' | '`' | '[' | ']' | '~' | '$' | '<' | '|'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Escape a line start that Markdown would read as structure.
fn escape_line_start(s: String) -> String {
    let lead = s.len() - s.trim_start().len();
    let (indent, t) = s.split_at(lead);
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && t[digits..].starts_with(['.', ')']) {
        return format!("{indent}{}\\{}", &t[..digits], &t[digits..]);
    }
    let structural = t.starts_with('#')
        || t.starts_with('>')
        || t.starts_with("- ")
        || t.starts_with("+ ")
        || t.starts_with("---")
        || t.starts_with("===");
    if structural {
        format!("{indent}\\{t}")
    } else {
        s
    }
}

impl<'a, T: ReadTxn> Renderer<'a, T> {
    fn warn(&mut self, w: String) {
        self.lossy = true;
        if !self.warnings.contains(&w) {
            self.warnings.push(w);
        }
    }

    fn inline(&mut self, deltas: &[Delta]) -> String {
        let mut out = String::new();
        for d in deltas {
            if let Some(latex) = d.attr("latex").and_then(Value::as_str) {
                let _ = write!(out, "${latex}$");
                continue;
            }
            if let Some(page) = d
                .attr("reference")
                .filter(|r| r["type"] == "LinkedPage")
                .and_then(|r| r["pageId"].as_str())
            {
                let title = self
                    .titles
                    .get(page)
                    .cloned()
                    .unwrap_or_else(|| page.to_owned());
                let _ = write!(out, "[{}]({LINKED_PAGE_SCHEME}{page})", escape(&title));
                continue;
            }
            let mut s = if d.flag("code") {
                let ticks = if d.insert.contains('`') { "``" } else { "`" };
                format!("{ticks}{}{ticks}", d.insert)
            } else {
                escape(&d.insert)
            };
            if let Some(attrs) = &d.attributes {
                for key in attrs.keys() {
                    if !matches!(key.as_str(), "bold" | "italic" | "strike" | "code" | "link") {
                        self.warn(format!(
                            "Inline formatting {key:?} has no Markdown equivalent and was dropped."
                        ));
                    }
                }
            }
            // Keep surrounding whitespace outside the markers.
            let lead: String = s.chars().take_while(|c| c.is_whitespace()).collect();
            let trail: String = s
                .chars()
                .rev()
                .take_while(|c| c.is_whitespace())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let core = s.trim().to_owned();
            if !core.is_empty() {
                let mut core = core;
                if d.flag("strike") {
                    core = format!("~~{core}~~");
                }
                if d.flag("italic") {
                    core = format!("*{core}*");
                }
                if d.flag("bold") {
                    core = format!("**{core}**");
                }
                if let Some(link) = d.attr("link").and_then(Value::as_str) {
                    core = format!("[{core}]({link})");
                }
                s = format!("{lead}{core}{trail}");
            }
            out.push_str(&s);
        }
        out
    }

    fn text_of(&mut self, b: &MapRef) -> String {
        let deltas = ydoc::prop_deltas(self.txn, b, "prop:text").unwrap_or_default();
        self.inline(&deltas)
    }

    fn block(&mut self, id: &str, depth: usize, numbered_index: &mut usize) {
        let Some(b) = blocks::block(self.txn, self.blocks, id) else {
            return;
        };
        let flavour = blocks::flavour(self.txn, &b);
        let kind = ydoc::get_str(self.txn, &b, "prop:type").unwrap_or_default();
        let indent = "  ".repeat(depth);
        if flavour != "affine:list" {
            *numbered_index = 0;
        }
        match flavour.as_str() {
            "affine:paragraph" => {
                let text = self.text_of(&b);
                let line = match kind.as_str() {
                    k if k.len() == 2 && k.starts_with('h') => {
                        format!("{} {text}", "#".repeat(k[1..].parse().unwrap_or(1)))
                    }
                    "quote" => text
                        .lines()
                        .map(|l| format!("> {l}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => escape_line_start(text),
                };
                let _ = write!(self.out, "{indent}{line}\n\n");
                self.children(&b, depth + 1);
            }
            "affine:list" => {
                let text = self.text_of(&b);
                let marker = match kind.as_str() {
                    "numbered" => {
                        *numbered_index += 1;
                        format!("{numbered_index}.")
                    }
                    "todo" => {
                        let checked = ydoc::get_bool(self.txn, &b, "prop:checked").unwrap_or(false);
                        format!("- [{}]", if checked { "x" } else { " " })
                    }
                    "toggle" => {
                        self.warn("Toggle lists were exported as bulleted lists.".into());
                        "-".into()
                    }
                    _ => "-".into(),
                };
                let _ = writeln!(self.out, "{indent}{marker} {text}");
                self.children(&b, depth + 1);
            }
            "affine:code" => {
                let lang = ydoc::get_str(self.txn, &b, "prop:language")
                    .filter(|l| l != "plain text")
                    .unwrap_or_default();
                let text = ydoc::prop_deltas(self.txn, &b, "prop:text")
                    .map(|d| ydoc::deltas_to_string(&d))
                    .unwrap_or_default();
                let fence = if text.contains("```") { "````" } else { "```" };
                let _ = write!(
                    self.out,
                    "{indent}{fence}{lang}\n{text}\n{indent}{fence}\n\n"
                );
            }
            "affine:divider" => {
                let _ = write!(self.out, "{indent}---\n\n");
            }
            "affine:callout" => {
                let icon = ydoc::get_str(self.txn, &b, "prop:icon.unicode");
                let mut lines = vec![format!("[!{}]", alert_kind(icon.as_deref()))];
                for k in blocks::children(self.txn, &b) {
                    if let Some(p) = blocks::block(self.txn, self.blocks, &k) {
                        let t = self.text_of(&p);
                        lines.extend(t.lines().map(str::to_owned));
                    }
                }
                let body = lines
                    .iter()
                    .map(|l| format!("{indent}> {l}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let _ = write!(self.out, "{body}\n\n");
            }
            "affine:table" => {
                let data = database::read_table(self.txn, &b);
                let rows: Vec<Vec<String>> = data
                    .cell_deltas
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|c| {
                                // Header bold is presentational in AFFiNE; drop it for Markdown.
                                let plain: Vec<Delta> = c
                                    .iter()
                                    .map(|d| {
                                        let mut d = d.clone();
                                        if let Some(a) = d.attributes.as_mut() {
                                            a.remove("bold");
                                            if a.is_empty() {
                                                d.attributes = None;
                                            }
                                        }
                                        d
                                    })
                                    .collect();
                                self.inline(&plain).replace('\n', "<br>")
                            })
                            .collect()
                    })
                    .collect();
                self.out.push_str(&table_md(&rows, &indent));
            }
            "affine:database" => {
                let title = ydoc::prop_deltas(self.txn, &b, "prop:title")
                    .map(|d| ydoc::deltas_to_string(&d))
                    .unwrap_or_default();
                let cols = database::columns(self.txn, &b);
                let rows = database::rows(self.txn, self.blocks, &b);
                let mut grid = vec![cols.iter().map(|c| escape(&c.name)).collect::<Vec<_>>()];
                for r in rows {
                    grid.push(cols.iter().map(|c| cell_md(&r["cells"][&c.name])).collect());
                }
                if !title.is_empty() {
                    let _ = write!(self.out, "{indent}**{}**\n\n", escape(&title));
                }
                self.warn("Database blocks were exported as static tables (views and column types are not kept).".into());
                self.out.push_str(&table_md(&grid, &indent));
            }
            "affine:bookmark"
            | "affine:embed-youtube"
            | "affine:embed-github"
            | "affine:embed-figma"
            | "affine:embed-loom"
            | "affine:embed-iframe" => {
                let url = ydoc::get_str(self.txn, &b, "prop:url").unwrap_or_default();
                let caption = ydoc::get_str(self.txn, &b, "prop:caption")
                    .or_else(|| ydoc::get_str(self.txn, &b, "prop:title"))
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| url.clone());
                let _ = write!(self.out, "{indent}[{}]({url})\n\n", escape(&caption));
            }
            "affine:embed-linked-doc" | "affine:embed-synced-doc" => {
                let page = ydoc::get_str(self.txn, &b, "prop:pageId").unwrap_or_default();
                let title = self
                    .titles
                    .get(&page)
                    .cloned()
                    .unwrap_or_else(|| page.clone());
                if flavour == "affine:embed-synced-doc" {
                    self.warn("Synced doc embeds were exported as links.".into());
                }
                let _ = write!(
                    self.out,
                    "{indent}[{}]({LINKED_PAGE_SCHEME}{page})\n\n",
                    escape(&title)
                );
            }
            "affine:image" => {
                let src = ydoc::get_str(self.txn, &b, "prop:sourceId").unwrap_or_default();
                let caption = ydoc::get_str(self.txn, &b, "prop:caption").unwrap_or_default();
                let _ = write!(self.out, "{indent}![{}](blob:{src})\n\n", escape(&caption));
            }
            "affine:attachment" => {
                let src = ydoc::get_str(self.txn, &b, "prop:sourceId").unwrap_or_default();
                let name = ydoc::get_str(self.txn, &b, "prop:name").unwrap_or_default();
                let _ = write!(self.out, "{indent}[{}](blob:{src})\n\n", escape(&name));
            }
            "affine:latex" => {
                let latex = ydoc::get_str(self.txn, &b, "prop:latex").unwrap_or_default();
                let _ = write!(self.out, "{indent}$$\n{latex}\n$$\n\n");
            }
            "affine:note" => self.children(&b, depth),
            other => {
                self.warn(format!(
                    "{other} blocks have no Markdown form and were skipped."
                ));
                self.children(&b, depth);
            }
        }
    }

    fn list_kind(&self, id: &str) -> Option<String> {
        let b = blocks::block(self.txn, self.blocks, id)?;
        (blocks::flavour(self.txn, &b) == "affine:list").then(|| {
            match ydoc::get_str(self.txn, &b, "prop:type").as_deref() {
                Some("numbered") => "numbered".to_owned(),
                _ => "bulleted".to_owned(),
            }
        })
    }

    fn children(&mut self, b: &MapRef, depth: usize) {
        let mut n = 0;
        let kids = blocks::children(self.txn, b);
        for (i, k) in kids.iter().enumerate() {
            self.block(k, depth, &mut n);
            // Lists render item by item; a blank line closes a run of the same kind.
            if let Some(kind) = self.list_kind(k) {
                let next = kids.get(i + 1).and_then(|n| self.list_kind(n));
                if next.as_deref() != Some(kind.as_str()) {
                    if depth == 0 {
                        self.out.push('\n');
                    }
                    n = 0;
                }
            }
        }
    }
}

fn cell_md(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => escape(s),
        Value::Array(items) => items.iter().map(cell_md).collect::<Vec<_>>().join(", "),
        Value::Bool(b) => {
            if *b {
                "✓".into()
            } else {
                String::new()
            }
        }
        other => other.to_string(),
    }
}

fn table_md(rows: &[Vec<String>], indent: &str) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if cols == 0 {
        return String::new();
    }
    let line = |r: &Vec<String>| {
        let cells: Vec<String> = (0..cols)
            .map(|i| r.get(i).cloned().unwrap_or_default())
            .collect();
        format!("{indent}| {} |", cells.join(" | "))
    };
    let mut out = String::new();
    out.push_str(&line(&rows[0]));
    out.push('\n');
    let _ = writeln!(out, "{indent}|{}", " --- |".repeat(cols));
    for r in &rows[1..] {
        out.push_str(&line(r));
        out.push('\n');
    }
    out.push('\n');
    out
}

/// Render the doc's notes (in page order) to Markdown. `titles` resolves linked-doc names.
pub fn render<T: ReadTxn>(
    txn: &T,
    blocks_map: &MapRef,
    titles: &HashMap<String, String>,
) -> RenderResult {
    let mut r = Renderer {
        txn,
        blocks: blocks_map,
        titles,
        out: String::new(),
        warnings: Vec::new(),
        lossy: false,
    };
    let roots: Vec<String> =
        match blocks::page_id(txn, blocks_map).and_then(|p| blocks::block(txn, blocks_map, &p)) {
            Some(page) => blocks::children(txn, &page),
            None => blocks::find_by_flavour(txn, blocks_map, "affine:note")
                .into_iter()
                .collect(),
        };
    for root in roots {
        let Some(b) = blocks::block(txn, blocks_map, &root) else {
            continue;
        };
        match blocks::flavour(txn, &b).as_str() {
            "affine:note" => {
                if ydoc::get_str(txn, &b, "prop:displayMode").as_deref() == Some("edgeless") {
                    r.warn("Notes shown only on the canvas were skipped.".into());
                    continue;
                }
                r.children(&b, 0);
            }
            "affine:surface"
                if blocks::children(txn, &b).len()
                    + crate::surface::list_elements(txn, blocks_map, None).len()
                    > 0 =>
            {
                r.warn("Edgeless canvas content (shapes, frames, mindmaps) has no Markdown form and was skipped.".into());
            }
            _ => {}
        }
    }
    let mut markdown = r.out.trim_end().to_owned();
    markdown.push('\n');
    RenderResult {
        markdown,
        warnings: r.warnings,
        lossy: r.lossy,
    }
}

/// YAML front matter with title and tags.
pub fn frontmatter(title: &str, tags: &[String]) -> String {
    let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = format!("---\ntitle: {}\n", quote(title));
    if !tags.is_empty() {
        let _ = writeln!(
            out,
            "tags: [{}]",
            tags.iter().map(|t| quote(t)).collect::<Vec<_>>().join(", ")
        );
    }
    out.push_str("---\n\n");
    out
}

/// Stats for a fidelity report: how a doc's blocks map to Markdown.
pub fn fidelity<T: ReadTxn>(txn: &T, blocks_map: &MapRef) -> Value {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for id in blocks::ordered_ids(txn, blocks_map) {
        if let Some(b) = blocks::block(txn, blocks_map, &id) {
            *counts.entry(blocks::flavour(txn, &b)).or_default() += 1;
        }
    }
    let rendered = render(txn, blocks_map, &HashMap::new());
    let mut flavours: Vec<_> = counts.into_iter().collect();
    flavours.sort();
    json!({
        "blockCounts": flavours.into_iter().map(|(k, v)| (k, json!(v))).collect::<JsonMap<_, _>>(),
        "lossy": rendered.lossy,
        "warnings": rendered.warnings,
        "markdownChars": rendered.markdown.chars().count(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::{Placement, insert, new_page_doc};
    use yrs::Transact;

    fn round_trip(md: &str) -> (String, ParseResult) {
        let parsed = parse(md);
        let (doc, _) = new_page_doc("T");
        let bm = doc.blocks();
        {
            let mut txn = doc.doc.transact_mut();
            insert(&mut txn, &bm, &parsed.blocks, &Placement::default()).unwrap();
        }
        // Remove the skeleton's empty paragraph-free note content check: render all.
        let txn = doc.doc.transact();
        (render(&txn, &bm, &HashMap::new()).markdown, parsed)
    }

    #[test]
    fn parses_common_markdown() {
        let md = "# Title\n\nSome **bold** and *it* and `code` with [link](https://x.y).\n\n- a\n- b\n  - nested\n\n1. one\n2. two\n\n- [x] done\n- [ ] todo\n\n> quoted\n\n> [!WARNING]\n> careful\n\n```rust\nfn main() {}\n```\n\n---\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n$$\nE=mc^2\n$$\n\n[Card](https://example.com)\n";
        let parsed = parse(md);
        let kinds: Vec<&str> = parsed
            .blocks
            .iter()
            .map(|b| match b {
                BlockSpec::Heading { .. } => "h",
                BlockSpec::Paragraph { .. } => "p",
                BlockSpec::List {
                    style: ListStyle::Bulleted,
                    ..
                } => "ul",
                BlockSpec::List {
                    style: ListStyle::Numbered,
                    ..
                } => "ol",
                BlockSpec::List {
                    style: ListStyle::Todo,
                    ..
                } => "todo",
                BlockSpec::Quote { .. } => "quote",
                BlockSpec::Callout { .. } => "callout",
                BlockSpec::Code { .. } => "code",
                BlockSpec::Divider => "hr",
                BlockSpec::Table { .. } => "table",
                BlockSpec::Latex { .. } => "latex",
                BlockSpec::Bookmark { .. } => "bookmark",
                _ => "?",
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "h", "p", "ul", "ul", "ol", "ol", "todo", "todo", "quote", "callout", "code", "hr",
                "table", "latex", "bookmark"
            ]
        );
        let BlockSpec::List { children, .. } = &parsed.blocks[3] else {
            panic!()
        };
        assert_eq!(children.len(), 1);
        let BlockSpec::Paragraph { text } = &parsed.blocks[1] else {
            panic!()
        };
        let d = text.deltas.as_ref().unwrap();
        assert!(d.iter().any(|x| x.insert == "bold" && x.flag("bold")));
        assert!(d.iter().any(|x| x.insert == "code" && x.flag("code")));
        assert!(d.iter().any(|x| x.attr("link").is_some()));
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    }

    #[test]
    fn round_trips_through_blocks() {
        let md = "# Title\n\nSome **bold** text with `code` and a [link](https://x.y).\n\n- a\n  - nested\n- b\n\n1. one\n2. two\n\n- [x] done\n\n> [!NOTE]\n> remember\n\n```rust\nfn main() {}\n```\n\n---\n\n| A | B |\n| --- | --- |\n| 1 | 2 |\n\n$$\nE=mc^2\n$$\n";
        let (out, _) = round_trip(md);
        assert_eq!(out, md);
        // And again, to be stable.
        assert_eq!(round_trip(&out).0, out);
    }

    #[test]
    fn linked_pages_and_inline_math() {
        let parsed = parse("See [Other](LinkedPage:doc42) and $x^2$.\n");
        let BlockSpec::Paragraph { text } = &parsed.blocks[0] else {
            panic!()
        };
        let d = text.deltas.as_ref().unwrap();
        assert_eq!(d[1].attr("reference").unwrap()["pageId"], "doc42");
        assert!(
            d.iter()
                .any(|x| x.attr("latex").is_some_and(|l| l == "x^2"))
        );
        let (out, _) = round_trip("See [Other](LinkedPage:doc42) and $x^2$.\n");
        assert_eq!(out, "See [doc42](LinkedPage:doc42) and $x^2$.\n");
    }

    #[test]
    fn images_become_bookmarks_with_warning() {
        let parsed = parse("![alt](https://img/x.png)\n");
        assert!(
            matches!(&parsed.blocks[0], BlockSpec::Bookmark { url, caption: Some(c) } if url == "https://img/x.png" && c == "alt")
        );
        assert!(parsed.lossy);
    }

    #[test]
    fn escapes_markdown_syntax_in_text() {
        let (out, _) = round_trip("1\\. not a list and \\*stars\\*\n");
        assert_eq!(out, "1\\. not a list and \\*stars\\*\n");
    }
}
