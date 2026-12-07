//! Subcommands that work on document content and workspace organisation through the
//! sync protocol, plus the GraphQL-only collaboration commands.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use serde_json::{Map as JsonMap, Value, json};
use yrs::Transact;

use crate::blocks::{self, BlockEdit, BlockSpec, Placement, RichText};
use crate::client::AffineClient;
use crate::database;
use crate::docs;
use crate::error::{CliError, ErrorCode};
use crate::fail;
use crate::markdown;
use crate::meta;
use crate::organize;
use crate::properties;
use crate::queries;
use crate::surface;
use crate::sync::Session;

/// Run `f` inside a sync session for `workspace_id`, always closing the socket.
pub async fn in_session<F>(client: &AffineClient, workspace_id: &str, f: F) -> Result<Value>
where
    F: AsyncFnOnce(&mut Session) -> Result<Value>,
{
    let mut session = Session::open(client, workspace_id).await?;
    let result = f(&mut session).await;
    session.close().await;
    result
}

// ── shared arguments ───────────────────────────────────────────────────────────

#[derive(Args, Debug, Clone, Default)]
pub struct MarkdownInput {
    /// Markdown text.
    #[arg(long, conflicts_with = "markdown_file", allow_hyphen_values = true)]
    pub markdown: Option<String>,
    /// Read Markdown from a file (`-` for stdin).
    #[arg(long)]
    pub markdown_file: Option<PathBuf>,
}

impl MarkdownInput {
    pub fn read(&self) -> Result<Option<String>> {
        if let Some(m) = &self.markdown {
            return Ok(Some(m.clone()));
        }
        match &self.markdown_file {
            Some(p) if p.as_os_str() == "-" => {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)
                    .context("failed to read Markdown from stdin")?;
                Ok(Some(s))
            }
            Some(p) => {
                Ok(Some(std::fs::read_to_string(p).with_context(|| {
                    format!("failed to read {}", p.display())
                })?))
            }
            None => Ok(None),
        }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct PlacementArgs {
    /// Insert as children of this block (default: the doc's main note).
    #[arg(long = "parent-block")]
    pub parent_block: Option<String>,
    /// Insert right after this block.
    #[arg(long, conflicts_with_all = ["before", "parent_block"])]
    pub after: Option<String>,
    /// Insert right before this block.
    #[arg(long, conflicts_with_all = ["after", "parent_block"])]
    pub before: Option<String>,
    /// Position among the parent's children (0-based).
    #[arg(long, conflicts_with_all = ["after", "before"])]
    pub index: Option<usize>,
}

impl PlacementArgs {
    fn placement(&self) -> Placement {
        Placement {
            parent_id: self.parent_block.clone(),
            after: self.after.clone(),
            before: self.before.clone(),
            index: self.index,
        }
    }
}

fn parse_json_object(raw: &str, what: &str) -> Result<JsonMap<String, Value>> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => fail!(InvalidArguments, "{what} must be a JSON object"),
        Err(e) => fail!(InvalidArguments, "{what} is not valid JSON: {e}"),
    }
}

/// `key=value` pairs; values parse as JSON when they can (numbers, booleans, arrays).
fn parse_assignments(items: &[String]) -> Result<JsonMap<String, Value>> {
    let mut out = JsonMap::new();
    for item in items {
        let Some((k, v)) = item.split_once('=') else {
            fail!(InvalidArguments, "expected NAME=VALUE, got {item:?}");
        };
        let value = if v.is_empty() {
            Value::Null
        } else {
            serde_json::from_str::<Value>(v)
                .ok()
                .filter(|j| !j.is_string())
                .unwrap_or_else(|| Value::String(v.to_owned()))
        };
        out.insert(k.trim().to_owned(), value);
    }
    Ok(out)
}

fn specs_from(
    md: Option<String>,
    blocks_json: &[String],
    strict: bool,
) -> Result<(Vec<BlockSpec>, Vec<String>)> {
    let mut specs = Vec::new();
    let mut warnings = Vec::new();
    if let Some(md) = md {
        let parsed = markdown::parse(&md);
        if strict && parsed.lossy {
            return Err(CliError::new(
                ErrorCode::MarkdownLossy,
                "the Markdown uses features AFFiNE blocks cannot hold",
            )
            .guidance(parsed.warnings.join(" "))
            .into());
        }
        warnings = parsed.warnings;
        specs = parsed.blocks;
    }
    for raw in blocks_json {
        let spec: BlockSpec = serde_json::from_str(raw).map_err(|e| {
            CliError::new(
                ErrorCode::InvalidArguments,
                format!("invalid --block spec: {e}"),
            )
        })?;
        specs.push(spec);
    }
    Ok((specs, warnings))
}

// ── doc content ────────────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum ContentCommand {
    /// Create a document (optionally from Markdown, under a parent doc or in a folder).
    Create {
        workspace_id: String,
        #[arg(long, default_value = "Untitled")]
        title: String,
        #[command(flatten)]
        input: MarkdownInput,
        /// Start from a structured outline: meeting-notes, project-hub, spec or wiki.
        #[arg(long)]
        kind: Option<String>,
        /// Link the new doc under this parent doc.
        #[arg(long)]
        parent: Option<String>,
        /// Add the new doc to this sidebar folder.
        #[arg(long)]
        folder: Option<String>,
        /// Tag (name or id); created if missing. Repeatable.
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Fail instead of dropping Markdown features AFFiNE cannot hold.
        #[arg(long)]
        strict: bool,
    },
    /// Read a doc's blocks as JSON.
    Read {
        workspace_id: String,
        doc_id: String,
    },
    /// Export a doc as Markdown.
    Export {
        workspace_id: String,
        doc_id: String,
        /// Prepend YAML front matter with title and tags.
        #[arg(long)]
        frontmatter: bool,
        /// Print only the Markdown (no JSON envelope).
        #[arg(long)]
        raw: bool,
        /// Write the Markdown to a file.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Report which blocks would not survive a Markdown round trip.
    Fidelity {
        workspace_id: String,
        doc_id: String,
    },
    /// Replace the main note's content with Markdown.
    Replace {
        workspace_id: String,
        doc_id: String,
        #[command(flatten)]
        input: MarkdownInput,
        #[arg(long)]
        strict: bool,
        /// Allow Markdown that yields no blocks (clears the doc).
        #[arg(long)]
        allow_empty: bool,
    },
    /// Insert Markdown and/or JSON block specs.
    Append {
        workspace_id: String,
        doc_id: String,
        #[command(flatten)]
        input: MarkdownInput,
        /// JSON block spec, e.g. '{"type":"callout","text":"Hi","icon":"⚠️"}'. Repeatable.
        #[arg(long = "block")]
        blocks: Vec<String>,
        #[command(flatten)]
        placement: PlacementArgs,
        /// Insert at the end of the section under this heading.
        #[arg(long, conflicts_with_all = ["after", "before", "parent_block", "index"])]
        section: Option<String>,
        /// With --section, add the heading if it does not exist.
        #[arg(long, requires = "section")]
        create_section: bool,
        #[arg(long)]
        strict: bool,
    },
    /// Rename a doc (page title and workspace registry).
    Rename {
        workspace_id: String,
        doc_id: String,
        title: String,
    },
    /// Restore a doc from the trash.
    Restore {
        workspace_id: String,
        doc_id: String,
    },
    /// Permanently remove a doc from the workspace, unlinking it from parents. AFFiNE servers keep its content.
    Delete {
        workspace_id: String,
        doc_id: String,
        /// Must repeat the doc id.
        #[arg(long)]
        confirm: String,
    },
    /// Move a doc under another doc, or to the top level with --root.
    Move {
        workspace_id: String,
        doc_id: String,
        #[arg(long, required_unless_present = "root")]
        parent: Option<String>,
        #[arg(long, conflicts_with = "parent")]
        root: bool,
    },
    /// Docs linked from this doc.
    Children {
        workspace_id: String,
        doc_id: String,
    },
    /// Docs that link to this doc.
    Backlinks {
        workspace_id: String,
        doc_id: String,
    },
    /// The workspace doc hierarchy (docs linked from docs).
    Tree {
        workspace_id: String,
        #[arg(long, default_value_t = 20)]
        depth: usize,
    },
    /// Docs no other doc links to.
    Orphans { workspace_id: String },
    /// Search block text across all docs (client-side, always current).
    Grep {
        workspace_id: String,
        query: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Set or clear the native journal date.
    Journal {
        workspace_id: String,
        doc_id: String,
        /// YYYY-MM-DD
        #[arg(long, required_unless_present = "clear")]
        date: Option<String>,
        #[arg(long, conflicts_with = "date")]
        clear: bool,
    },
    /// Show, set or clear a doc's sidebar icon (emoji or AFFiNE icon name[:color]).
    Icon {
        workspace_id: String,
        doc_id: String,
        #[arg(long, conflicts_with = "clear")]
        set: Option<String>,
        #[arg(long)]
        clear: bool,
    },
    /// Version history.
    #[command(subcommand)]
    History(HistoryCommand),
    /// Templates: copy a doc filling {{variables}}.
    #[command(subcommand)]
    Template(TemplateCommand),
}

#[derive(Subcommand, Debug)]
pub enum HistoryCommand {
    List {
        workspace_id: String,
        doc_id: String,
        #[arg(long, default_value_t = 20)]
        take: i64,
        /// Only snapshots before this ISO timestamp.
        #[arg(long)]
        before: Option<String>,
    },
    /// Restore a doc to a snapshot timestamp from `history list`.
    Recover {
        workspace_id: String,
        doc_id: String,
        #[arg(long)]
        timestamp: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum TemplateCommand {
    /// Show a template's {{variables}} and block makeup.
    Inspect {
        workspace_id: String,
        doc_id: String,
    },
    /// Create a doc from a template.
    Use {
        workspace_id: String,
        template_doc_id: String,
        #[arg(long)]
        title: Option<String>,
        /// NAME=VALUE for {{NAME}}. Repeatable.
        #[arg(long = "var")]
        vars: Vec<String>,
        #[arg(long)]
        parent: Option<String>,
    },
}

pub async fn handle_content(command: ContentCommand, client: &AffineClient) -> Result<Value> {
    match command {
        ContentCommand::Create { workspace_id, title, input, kind, parent, folder, tags, strict } => {
            let mut md = input.read()?;
            if let Some(k) = kind {
                let outline = docs::page_kind_markdown(&k)?;
                md = Some(match md {
                    Some(m) => format!("{outline}\n{m}"),
                    None => outline.to_owned(),
                });
            }
            in_session(client, &workspace_id, async |s| {
                docs::create(client, s, docs::NewDoc { title, markdown: md, specs: vec![], parent, folder, tags, strict }).await
            })
            .await
        }
        ContentCommand::Read { workspace_id, doc_id } => in_session(client, &workspace_id, async |s| docs::read(s, &doc_id).await).await,
        ContentCommand::Export { workspace_id, doc_id, frontmatter, raw, output } => {
            let result = in_session(client, &workspace_id, async |s| docs::export(s, &doc_id, frontmatter).await).await?;
            let md = result["markdown"].as_str().unwrap_or_default().to_owned();
            if let Some(path) = &output {
                std::fs::write(path, &md).with_context(|| format!("failed to write {}", path.display()))?;
            }
            if raw {
                print!("{md}");
                return Ok(Value::Null);
            }
            Ok(result)
        }
        ContentCommand::Fidelity { workspace_id, doc_id } => in_session(client, &workspace_id, async |s| docs::fidelity(s, &doc_id).await).await,
        ContentCommand::Replace { workspace_id, doc_id, input, strict, allow_empty } => {
            let Some(md) = input.read()? else { fail!(InvalidArguments, "pass --markdown or --markdown-file") };
            in_session(client, &workspace_id, async |s| docs::replace_markdown(s, &doc_id, &md, strict, allow_empty).await).await
        }
        ContentCommand::Append { workspace_id, doc_id, input, blocks, placement, section, create_section, strict } => {
            let (specs, warnings) = specs_from(input.read()?, &blocks, strict)?;
            in_session(client, &workspace_id, async |s| match &section {
                Some(h) => docs::append_to_section(s, &doc_id, h, specs, create_section).await,
                None => docs::append(s, &doc_id, specs, placement.placement(), warnings).await,
            })
            .await
        }
        ContentCommand::Rename { workspace_id, doc_id, title } => in_session(client, &workspace_id, async |s| docs::set_title(s, &doc_id, &title).await).await,
        ContentCommand::Restore { workspace_id, doc_id } => {
            in_session(client, &workspace_id, async |s| {
                let (changed, _) = s.update_root(|root| meta::restore(root, &doc_id)).await?;
                Ok(json!({ "status": if changed { "restored" } else { "already_active" }, "docId": doc_id }))
            })
            .await
        }
        ContentCommand::Delete { workspace_id, doc_id, confirm } => {
            if confirm != doc_id {
                fail!(ConfirmationMismatch, "--confirm must repeat the doc id to delete it permanently");
            }
            in_session(client, &workspace_id, async |s| docs::delete(s, &doc_id).await).await
        }
        ContentCommand::Move { workspace_id, doc_id, parent, root: _ } => {
            in_session(client, &workspace_id, async |s| docs::move_doc(s, &doc_id, parent.as_deref()).await).await
        }
        ContentCommand::Children { workspace_id, doc_id } => {
            in_session(client, &workspace_id, async |s| {
                let g = docs::graph(s, false).await?;
                Ok(json!({ "docId": doc_id, "children": titled(&g, g.children(&doc_id)) }))
            })
            .await
        }
        ContentCommand::Backlinks { workspace_id, doc_id } => {
            in_session(client, &workspace_id, async |s| {
                let g = docs::graph(s, false).await?;
                Ok(json!({ "docId": doc_id, "backlinks": titled(&g, g.parents(&doc_id)) }))
            })
            .await
        }
        ContentCommand::Tree { workspace_id, depth } => in_session(client, &workspace_id, async |s| Ok(docs::graph(s, false).await?.tree(depth))).await,
        ContentCommand::Orphans { workspace_id } => {
            in_session(client, &workspace_id, async |s| {
                let g = docs::graph(s, false).await?;
                Ok(json!({ "orphans": titled(&g, g.roots()), "unreadable": g.unreadable }))
            })
            .await
        }
        ContentCommand::Grep { workspace_id, query, limit } => in_session(client, &workspace_id, async |s| docs::grep(s, &query, limit).await).await,
        ContentCommand::Journal { workspace_id, doc_id, date, clear: _ } => {
            in_session(client, &workspace_id, async |s| properties::set_journal(s, &doc_id, date.as_deref()).await).await
        }
        ContentCommand::Icon { workspace_id, doc_id, set, clear } => {
            let key = format!("doc:{doc_id}");
            in_session(client, &workspace_id, async |s| {
                if set.is_none() && !clear {
                    return Ok(json!({ "docId": doc_id, "icon": organize::get_icon(s, &key).await? }));
                }
                let root = s.load_root().await?;
                meta::require_page(&root, &doc_id)?;
                let icon = organize::parse_icon(set.as_deref())?;
                organize::set_icon(s, &key, icon.clone()).await?;
                Ok(json!({ "docId": doc_id, "icon": icon }))
            })
            .await
        }
        ContentCommand::History(h) => handle_history(h, client).await,
        ContentCommand::Template(t) => match t {
            TemplateCommand::Inspect { workspace_id, doc_id } => in_session(client, &workspace_id, async |s| docs::inspect_template(s, &doc_id).await).await,
            TemplateCommand::Use { workspace_id, template_doc_id, title, vars, parent } => {
                let mut map = HashMap::new();
                for v in vars {
                    let Some((k, val)) = v.split_once('=') else { fail!(InvalidArguments, "expected NAME=VALUE, got {v:?}") };
                    map.insert(k.trim().to_owned(), val.to_owned());
                }
                in_session(client, &workspace_id, async |s| docs::instantiate(client, s, &template_doc_id, title.as_deref(), map, parent.as_deref()).await).await
            }
        },
    }
}

fn titled(g: &docs::Graph, ids: Vec<String>) -> Vec<Value> {
    ids.into_iter()
        .map(|id| {
            let title = g
                .pages
                .iter()
                .find(|p| p.id == id)
                .and_then(|p| p.title.clone());
            json!({ "docId": id, "title": title })
        })
        .collect()
}

async fn handle_history(command: HistoryCommand, client: &AffineClient) -> Result<Value> {
    match command {
        HistoryCommand::List {
            workspace_id,
            doc_id,
            take,
            before,
        } => {
            client
                .graphql(
                    queries::LIST_HISTORIES_QUERY,
                    Some("listHistories"),
                    history_list_vars(&workspace_id, &doc_id, take, before.as_deref()),
                )
                .await
        }
        HistoryCommand::Recover {
            workspace_id,
            doc_id,
            timestamp,
        } => {
            client
                .graphql(
                    queries::RECOVER_DOC_QUERY,
                    Some("recoverDoc"),
                    json!({ "workspaceId": workspace_id, "guid": doc_id, "timestamp": timestamp }),
                )
                .await
        }
    }
}

// An explicit `before: null` skips the server's default and crashes its resolver (0.27.4); omit it instead.
fn history_list_vars(workspace_id: &str, doc_id: &str, take: i64, before: Option<&str>) -> Value {
    let mut vars = json!({ "workspaceId": workspace_id, "guid": doc_id, "take": take });
    if let Some(before) = before {
        vars["before"] = json!(before);
    }
    vars
}

// ── blocks ─────────────────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum BlockCommand {
    /// Find blocks by text and/or flavour (e.g. paragraph, list, affine:code).
    Find {
        workspace_id: String,
        doc_id: String,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        flavour: Option<String>,
    },
    Get {
        workspace_id: String,
        doc_id: String,
        block_id: String,
    },
    /// Change a block's text or properties.
    Update {
        workspace_id: String,
        doc_id: String,
        block_id: String,
        /// New text (Markdown inline formatting is applied).
        #[arg(long, allow_hyphen_values = true)]
        text: Option<String>,
        /// text | quote | h1..h6 for paragraphs; bulleted | numbered | todo | toggle for lists.
        #[arg(long = "type")]
        kind: Option<blocks::BlockType>,
        #[arg(long)]
        checked: Option<bool>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        icon: Option<String>,
        #[arg(long)]
        color: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        caption: Option<String>,
        #[arg(long)]
        latex: Option<String>,
    },
    Move {
        workspace_id: String,
        doc_id: String,
        block_id: String,
        #[command(flatten)]
        placement: PlacementArgs,
    },
    /// Delete a block and everything under it.
    Delete {
        workspace_id: String,
        doc_id: String,
        block_id: String,
    },
}

/// Inline Markdown (bold, links...) for a single block's text.
fn inline_text(text: &str) -> RichText {
    match markdown::parse(text).blocks.into_iter().next() {
        Some(BlockSpec::Paragraph { text: rich }) if !text.contains('\n') => rich,
        _ => RichText::plain(text),
    }
}

pub async fn handle_block(command: BlockCommand, client: &AffineClient) -> Result<Value> {
    match command {
        BlockCommand::Find { workspace_id, doc_id, query, flavour } => {
            in_session(client, &workspace_id, async |s| {
                let doc = s.load_required(&doc_id).await?;
                let bm = doc.blocks();
                let txn = doc.doc.transact();
                Ok(json!({ "docId": doc_id, "blocks": blocks::find(&txn, &bm, query.as_deref(), flavour.as_deref()) }))
            })
            .await
        }
        BlockCommand::Get { workspace_id, doc_id, block_id } => {
            in_session(client, &workspace_id, async |s| {
                let doc = s.load_required(&doc_id).await?;
                let bm = doc.blocks();
                let txn = doc.doc.transact();
                match blocks::snapshot(&txn, &bm, &block_id) {
                    Some(v) => Ok(v),
                    None => fail!(BlockNotFound, "block {block_id} was not found"),
                }
            })
            .await
        }
        BlockCommand::Update { workspace_id, doc_id, block_id, text, kind, checked, language, icon, color, url, caption, latex } => {
            let edit = BlockEdit { text: text.as_deref().map(inline_text), kind, checked, language, icon, color, url, caption, latex };
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let changed = blocks::edit_block(txn, bm, &block_id, &edit)?;
                Ok(json!({ "status": "updated", "blockId": block_id, "changed": changed }))
            })
            .await
        }
        BlockCommand::Move { workspace_id, doc_id, block_id, placement } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let (parent, index) = blocks::move_block(txn, bm, &block_id, &placement.placement())?;
                Ok(json!({ "status": "moved", "blockId": block_id, "parentId": parent, "index": index }))
            })
            .await
        }
        BlockCommand::Delete { workspace_id, doc_id, block_id } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let b = blocks::require_block(txn, bm, &block_id)?;
                let fl = blocks::flavour(txn, &b);
                if fl == "affine:page" || fl == "affine:surface" {
                    fail!(UnsupportedEdit, "the {fl} block cannot be deleted");
                }
                let deleted = blocks::delete_subtree(txn, bm, &block_id);
                Ok(json!({ "status": "deleted", "deletedBlockIds": deleted }))
            })
            .await
        }
    }
}

/// Load a page, run a synchronous edit on its blocks, push the delta.
async fn page_edit<F>(
    client: &AffineClient,
    workspace_id: &str,
    doc_id: &str,
    edit: F,
) -> Result<Value>
where
    F: FnOnce(&mut yrs::TransactionMut, &yrs::MapRef) -> Result<Value>,
{
    in_session(client, workspace_id, async |s| {
        let (value, changed) = s
            .update_page(doc_id, |doc| {
                let bm = doc.blocks();
                let mut txn = doc.doc.transact_mut();
                edit(&mut txn, &bm)
            })
            .await?;
        let mut value = value;
        if let Value::Object(m) = &mut value {
            m.insert("docId".into(), json!(doc_id));
            m.insert("saved".into(), json!(changed));
        }
        Ok(value)
    })
    .await
}

async fn page_read<F>(
    client: &AffineClient,
    workspace_id: &str,
    doc_id: &str,
    read: F,
) -> Result<Value>
where
    F: FnOnce(&yrs::Transaction, &yrs::MapRef) -> Result<Value>,
{
    in_session(client, workspace_id, async |s| {
        let doc = s.load_required(doc_id).await?;
        let bm = doc.blocks();
        let txn = doc.doc.transact();
        read(&txn, &bm)
    })
    .await
}

// ── tables ─────────────────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum TableCommand {
    Get {
        workspace_id: String,
        doc_id: String,
        table_id: String,
    },
    /// Add rows; cells separated by `|`. Repeatable.
    AddRows {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        #[arg(long = "row", required = true, allow_hyphen_values = true)]
        rows: Vec<String>,
        #[arg(long)]
        index: Option<usize>,
    },
    AddColumn {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        #[arg(long)]
        index: Option<usize>,
        /// Cell values top to bottom, separated by `|`.
        #[arg(long, allow_hyphen_values = true)]
        values: Option<String>,
    },
    SetCell {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        row: usize,
        column: usize,
        text: String,
    },
    DeleteRow {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        row: usize,
    },
    DeleteColumn {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        column: usize,
    },
    /// Column widths in px, comma separated (`-` resets one).
    Widths {
        workspace_id: String,
        doc_id: String,
        table_id: String,
        widths: String,
    },
}

fn split_cells(s: &str) -> Vec<String> {
    s.split('|').map(|c| c.trim().to_owned()).collect()
}

pub async fn handle_table(command: TableCommand, client: &AffineClient) -> Result<Value> {
    match command {
        TableCommand::Get {
            workspace_id,
            doc_id,
            table_id,
        } => {
            page_read(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!(database::read_table(
                    txn,
                    &database::require_table(txn, bm, &table_id)?
                )))
            })
            .await
        }
        TableCommand::AddRows {
            workspace_id,
            doc_id,
            table_id,
            rows,
            index,
        } => {
            let rows: Vec<Vec<String>> = rows.iter().map(|r| split_cells(r)).collect();
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                Ok(json!({ "rowIds": database::add_table_rows(txn, &t, &rows, index)? }))
            })
            .await
        }
        TableCommand::AddColumn {
            workspace_id,
            doc_id,
            table_id,
            index,
            values,
        } => {
            let values = values.as_deref().map(split_cells).unwrap_or_default();
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                Ok(json!({ "columnId": database::insert_table_column(txn, &t, index, &values)? }))
            })
            .await
        }
        TableCommand::SetCell {
            workspace_id,
            doc_id,
            table_id,
            row,
            column,
            text,
        } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                database::set_table_cell(txn, &t, row, column, &inline_text(&text))?;
                Ok(json!({ "status": "updated", "row": row, "column": column }))
            })
            .await
        }
        TableCommand::DeleteRow {
            workspace_id,
            doc_id,
            table_id,
            row,
        } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                Ok(json!({ "deletedRowId": database::delete_table_row(txn, &t, row)? }))
            })
            .await
        }
        TableCommand::DeleteColumn {
            workspace_id,
            doc_id,
            table_id,
            column,
        } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                Ok(json!({ "deletedColumnId": database::delete_table_column(txn, &t, column)? }))
            })
            .await
        }
        TableCommand::Widths {
            workspace_id,
            doc_id,
            table_id,
            widths,
        } => {
            let mut parsed = Vec::new();
            for w in widths.split(',').map(str::trim) {
                parsed.push(if w == "-" || w.is_empty() {
                    None
                } else {
                    Some(w.parse::<f64>().map_err(|_| {
                        CliError::new(ErrorCode::InvalidArguments, format!("bad width {w:?}"))
                    })?)
                });
            }
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let t = database::require_table(txn, bm, &table_id)?;
                database::set_table_column_widths(txn, &t, &parsed)?;
                Ok(json!({ "status": "updated", "widths": parsed }))
            })
            .await
        }
    }
}

// ── databases ──────────────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum DatabaseCommand {
    /// Columns, views and rows of a database block.
    Get {
        workspace_id: String,
        doc_id: String,
        database_id: String,
    },
    AddColumn {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        name: String,
        /// rich-text | number | checkbox | select | multi-select | date | link
        #[arg(long = "type", default_value = "rich-text")]
        kind: String,
        /// Select options. Repeatable.
        #[arg(long = "option")]
        options: Vec<String>,
    },
    UpdateColumn {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        column: String,
        #[arg(long)]
        name: Option<String>,
        /// Replace select options (labels, repeatable); existing labels keep their ids.
        #[arg(long = "option")]
        options: Vec<String>,
        #[arg(long)]
        width: Option<i64>,
    },
    DeleteColumn {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        column: String,
    },
    /// Add a row. Cells as NAME=VALUE (arrays as JSON for multi-select).
    AddRow {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        #[arg(long)]
        title: Option<String>,
        /// Make the row a link to this doc.
        #[arg(long)]
        linked_doc: Option<String>,
        #[arg(long = "cell")]
        cells: Vec<String>,
    },
    UpdateRow {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        row_id: String,
        #[arg(long)]
        title: Option<String>,
        /// NAME=VALUE; an empty value clears the cell.
        #[arg(long = "cell")]
        cells: Vec<String>,
    },
    DeleteRow {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        row_id: String,
    },
    AddView {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        name: String,
        #[arg(long)]
        kanban: bool,
        /// Select column to group a kanban view by.
        #[arg(long)]
        group_by: Option<String>,
    },
    UpdateView {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        view: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long = "hide")]
        hide: Vec<String>,
        #[arg(long = "show")]
        show: Vec<String>,
        #[arg(long)]
        group_by: Option<String>,
    },
    DeleteView {
        workspace_id: String,
        doc_id: String,
        database_id: String,
        view: String,
    },
}

pub async fn handle_database(command: DatabaseCommand, client: &AffineClient) -> Result<Value> {
    match command {
        DatabaseCommand::Get { workspace_id, doc_id, database_id } => page_read(client, &workspace_id, &doc_id, |txn, bm| database::describe(txn, bm, &database_id)).await,
        DatabaseCommand::AddColumn { workspace_id, doc_id, database_id, name, kind, options } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                Ok(json!({ "columnId": database::add_column(txn, &db, &name, &kind, &options)? }))
            })
            .await
        }
        DatabaseCommand::UpdateColumn { workspace_id, doc_id, database_id, column, name, options, width } => {
            let update = database::ColumnUpdate { name, options: (!options.is_empty()).then_some(options), width };
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                Ok(json!({ "column": database::update_column(txn, &db, &column, &update)? }))
            })
            .await
        }
        DatabaseCommand::DeleteColumn { workspace_id, doc_id, database_id, column } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                Ok(json!({ "deleted": database::delete_column(txn, &db, &column)? }))
            })
            .await
        }
        DatabaseCommand::AddRow { workspace_id, doc_id, database_id, title, linked_doc, cells } => {
            let cells = parse_assignments(&cells)?;
            let creator = docs::current_user_id(client).await.ok();
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let row = database::add_row(txn, bm, &database_id, title.as_deref(), linked_doc.as_deref(), &cells, creator.as_deref())?;
                Ok(json!({ "rowId": row }))
            })
            .await
        }
        DatabaseCommand::UpdateRow { workspace_id, doc_id, database_id, row_id, title, cells } => {
            let cells = parse_assignments(&cells)?;
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                database::update_row(txn, bm, &database_id, &row_id, title.as_deref(), &cells)?;
                Ok(json!({ "status": "updated", "rowId": row_id }))
            })
            .await
        }
        DatabaseCommand::DeleteRow { workspace_id, doc_id, database_id, row_id } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                database::delete_row(txn, bm, &database_id, &row_id)?;
                Ok(json!({ "status": "deleted", "rowId": row_id }))
            })
            .await
        }
        DatabaseCommand::AddView { workspace_id, doc_id, database_id, name, kanban, group_by } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                Ok(json!({ "viewId": database::add_view(txn, &db, &name, database::ViewMode::from_kanban(kanban), group_by.as_deref())? }))
            })
            .await
        }
        DatabaseCommand::UpdateView { workspace_id, doc_id, database_id, view, name, hide, show, group_by } => {
            let update = database::ViewUpdate { name, hide, show, group_by };
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                Ok(json!({ "view": database::update_view(txn, &db, &view, &update)? }))
            })
            .await
        }
        DatabaseCommand::DeleteView { workspace_id, doc_id, database_id, view } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let db = database::require_database(txn, bm, &database_id)?;
                database::delete_view(txn, &db, &view)?;
                Ok(json!({ "status": "deleted", "view": view }))
            })
            .await
        }
    }
}

// ── canvas and mindmaps ────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum CanvasCommand {
    /// Canvas blocks and surface elements, in layer order.
    Get {
        workspace_id: String,
        doc_id: String,
        /// Only surface elements of this type (shape, connector, text, group, mindmap).
        #[arg(long = "type")]
        kind: Option<String>,
    },
    /// Add a shape | connector | text | group. Fields as JSON, e.g.
    /// '{"x":0,"y":0,"width":120,"height":60,"text":"Hi","shapeType":"ellipse"}' or
    /// '{"sourceId":"…","targetId":"…","label":"calls"}'.
    Add {
        workspace_id: String,
        doc_id: String,
        kind: String,
        #[arg(long, default_value = "{}")]
        json: String,
    },
    /// Change element fields (JSON; x/y/width/height adjust xywh; null removes a field).
    Update {
        workspace_id: String,
        doc_id: String,
        element_id: String,
        json: String,
    },
    /// Delete an element (a mindmap takes its nodes with it).
    Delete {
        workspace_id: String,
        doc_id: String,
        element_id: String,
    },
    /// Add a note | frame | edgeless_text block. JSON: x, y, width, height, text,
    /// background, children (frames), displayMode (notes).
    AddBlock {
        workspace_id: String,
        doc_id: String,
        kind: String,
        #[arg(long, default_value = "{}")]
        json: String,
    },
    /// Move/resize a canvas block or change its background/title/displayMode (JSON).
    UpdateBlock {
        workspace_id: String,
        doc_id: String,
        block_id: String,
        json: String,
    },
    /// Replace the elements and blocks a frame contains.
    FrameChildren {
        workspace_id: String,
        doc_id: String,
        frame_id: String,
        children: Vec<String>,
    },
}

pub async fn handle_canvas(command: CanvasCommand, client: &AffineClient) -> Result<Value> {
    match command {
        CanvasCommand::Get {
            workspace_id,
            doc_id,
            kind,
        } => {
            page_read(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(match kind {
                    Some(k) => json!({ "elements": surface::list_elements(txn, bm, Some(&k)) }),
                    None => surface::canvas(txn, bm),
                })
            })
            .await
        }
        CanvasCommand::Add {
            workspace_id,
            doc_id,
            kind,
            json,
        } => {
            let input = parse_json_object(&json, "--json")?;
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!({ "elementId": surface::add_element(txn, bm, &kind, &input)? }))
            })
            .await
        }
        CanvasCommand::Update {
            workspace_id,
            doc_id,
            element_id,
            json,
        } => {
            let input = parse_json_object(&json, "fields")?;
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!({ "element": surface::update_element(txn, bm, &element_id, &input)? }))
            })
            .await
        }
        CanvasCommand::Delete {
            workspace_id,
            doc_id,
            element_id,
        } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!({ "deleted": surface::delete_element(txn, bm, &element_id)? }))
            })
            .await
        }
        CanvasCommand::AddBlock {
            workspace_id,
            doc_id,
            kind,
            json,
        } => {
            let input = parse_json_object(&json, "--json")?;
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!({ "blockIds": surface::add_canvas_block(txn, bm, &kind, &input)? }))
            })
            .await
        }
        CanvasCommand::UpdateBlock {
            workspace_id,
            doc_id,
            block_id,
            json,
        } => {
            let input = parse_json_object(&json, "fields")?;
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                Ok(json!({ "block": surface::update_canvas_block(txn, bm, &block_id, &input)? }))
            })
            .await
        }
        CanvasCommand::FrameChildren {
            workspace_id,
            doc_id,
            frame_id,
            children,
        } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                surface::set_frame_children(txn, bm, &frame_id, &children)?;
                Ok(json!({ "status": "updated", "frameId": frame_id, "children": children }))
            })
            .await
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum MindmapCommand {
    /// Create a mindmap. Give a root --text and/or a nested --outline
    /// '{"text":"Root","children":[{"text":"A"}]}', or a Markdown bullet list.
    Create {
        workspace_id: String,
        doc_id: String,
        #[arg(long, required_unless_present_any = ["outline", "markdown"])]
        text: Option<String>,
        #[arg(long)]
        outline: Option<String>,
        /// Bullet list; the first item is the root.
        #[arg(long, allow_hyphen_values = true)]
        markdown: Option<String>,
        /// right | left | balance
        #[arg(long, default_value = "right")]
        layout: String,
        /// 1-4, AFFiNE's mindmap styles.
        #[arg(long, default_value_t = 1)]
        style: i64,
        #[arg(long, default_value_t = 0.0)]
        x: f64,
        #[arg(long, default_value_t = 0.0)]
        y: f64,
    },
    Get {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
    },
    AddNode {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
        #[arg(long)]
        parent: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        before: Option<String>,
    },
    UpdateNode {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
        node_id: String,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        collapsed: Option<bool>,
    },
    MoveNode {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
        node_id: String,
        #[arg(long)]
        parent: String,
        #[arg(long)]
        before: Option<String>,
    },
    DeleteNode {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
        node_id: String,
    },
    /// Change layout/style, or lock/unlock.
    Set {
        workspace_id: String,
        doc_id: String,
        mindmap_id: String,
        #[arg(long)]
        layout: Option<String>,
        #[arg(long)]
        style: Option<i64>,
        #[arg(long, conflicts_with = "unlock")]
        lock: bool,
        #[arg(long)]
        unlock: bool,
    },
}

/// A Markdown bullet list as a mindmap outline.
fn outline_from_markdown(md: &str) -> Result<surface::Outline> {
    fn convert(spec: &BlockSpec) -> Option<surface::Outline> {
        match spec {
            BlockSpec::List { text, children, .. } => Some(surface::Outline {
                text: text.text.clone(),
                children: children.iter().filter_map(convert).collect(),
            }),
            BlockSpec::Paragraph { text } | BlockSpec::Heading { text, .. } => {
                Some(surface::Outline {
                    text: text.text.clone(),
                    children: vec![],
                })
            }
            _ => None,
        }
    }
    let items: Vec<surface::Outline> = markdown::parse(md)
        .blocks
        .iter()
        .filter_map(convert)
        .collect();
    match items.len() {
        0 => fail!(InvalidArguments, "the Markdown has no list items"),
        1 => Ok(items.into_iter().next().unwrap()),
        _ => {
            let mut it = items.into_iter();
            let mut root = it.next().unwrap();
            root.children.extend(it);
            Ok(root)
        }
    }
}

pub async fn handle_mindmap(command: MindmapCommand, client: &AffineClient) -> Result<Value> {
    match command {
        MindmapCommand::Create { workspace_id, doc_id, text, outline, markdown, layout, style, x, y } => {
            let mut root = match (&outline, &markdown) {
                (Some(o), _) => serde_json::from_str::<surface::Outline>(o).map_err(|e| CliError::new(ErrorCode::InvalidArguments, format!("invalid --outline: {e}")))?,
                (None, Some(m)) => outline_from_markdown(m)?,
                (None, None) => surface::Outline { text: String::new(), children: vec![] },
            };
            if let Some(t) = text {
                root.text = t;
            }
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                let (mm, rootid) = surface::create_mindmap(txn, bm, &root, &layout, style, x, y)?;
                let mut out = surface::read_mindmap(txn, bm, &mm)?;
                out["rootId"] = json!(rootid);
                Ok(out)
            })
            .await
        }
        MindmapCommand::Get { workspace_id, doc_id, mindmap_id } => page_read(client, &workspace_id, &doc_id, |txn, bm| surface::read_mindmap(txn, bm, &mindmap_id)).await,
        MindmapCommand::AddNode { workspace_id, doc_id, mindmap_id, parent, text, before } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| Ok(json!({ "nodeId": surface::add_mindmap_node(txn, bm, &mindmap_id, &parent, &text, before.as_deref())? }))).await
        }
        MindmapCommand::UpdateNode { workspace_id, doc_id, mindmap_id, node_id, text, collapsed } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                surface::update_mindmap_node(txn, bm, &mindmap_id, &node_id, text.as_deref(), collapsed)?;
                Ok(json!({ "status": "updated", "nodeId": node_id }))
            })
            .await
        }
        MindmapCommand::MoveNode { workspace_id, doc_id, mindmap_id, node_id, parent, before } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                surface::reparent_mindmap_node(txn, bm, &mindmap_id, &node_id, &parent, before.as_deref())?;
                Ok(json!({ "status": "moved", "nodeId": node_id, "parentId": parent }))
            })
            .await
        }
        MindmapCommand::DeleteNode { workspace_id, doc_id, mindmap_id, node_id } => {
            page_edit(client, &workspace_id, &doc_id, |txn, bm| Ok(json!({ "deleted": surface::delete_mindmap_node(txn, bm, &mindmap_id, &node_id)? }))).await
        }
        MindmapCommand::Set { workspace_id, doc_id, mindmap_id, layout, style, lock, unlock } => {
            let locked = if lock { Some(true) } else if unlock { Some(false) } else { None };
            page_edit(client, &workspace_id, &doc_id, |txn, bm| {
                surface::set_mindmap(txn, bm, &mindmap_id, layout.as_deref(), style, locked)?;
                surface::read_mindmap(txn, bm, &mindmap_id)
            })
            .await
        }
    }
}

// ── collections and folders ───────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum CollectionCommand {
    List {
        workspace_id: String,
    },
    /// Show a collection (id or name) with its docs.
    Get {
        workspace_id: String,
        collection: String,
    },
    /// Create a collection; optional --rules JSON
    /// '{"match":"any","filters":[{"field":"tag","operator":"equals","value":"robots"}]}'.
    Create {
        workspace_id: String,
        name: String,
        #[arg(long)]
        rules: Option<String>,
    },
    Rename {
        workspace_id: String,
        collection: String,
        name: String,
    },
    /// Replace the rules and rebuild the doc list from them.
    Rules {
        workspace_id: String,
        collection: String,
        rules: String,
    },
    AddDoc {
        workspace_id: String,
        collection: String,
        doc_id: String,
    },
    RemoveDoc {
        workspace_id: String,
        collection: String,
        doc_id: String,
    },
    Delete {
        workspace_id: String,
        collection: String,
    },
}

fn parse_rules(raw: &str) -> Result<organize::Rules> {
    serde_json::from_str(raw).map_err(|e| {
        CliError::new(
            ErrorCode::InvalidArguments,
            format!("invalid rules JSON: {e}"),
        )
        .into()
    })
}

pub async fn handle_collection(command: CollectionCommand, client: &AffineClient) -> Result<Value> {
    match command {
        CollectionCommand::List { workspace_id } => in_session(client, &workspace_id, async |s| Ok(json!(organize::list_collections(&s.load_root().await?)))).await,
        CollectionCommand::Get { workspace_id, collection } => {
            in_session(client, &workspace_id, async |s| {
                let root = s.load_root().await?;
                let (_, c) = organize::find_collection(&root, &collection)?;
                let titles = docs::titles(&root);
                let docs: Vec<Value> = c.allow_list.iter().map(|d| json!({ "docId": d, "title": titles.get(d) })).collect();
                Ok(json!({ "collection": c, "docs": docs }))
            })
            .await
        }
        CollectionCommand::Create { workspace_id, name, rules } => {
            let rules = rules.as_deref().map(parse_rules).transpose()?;
            in_session(client, &workspace_id, async |s| Ok(json!(s.update_root(|r| organize::create_collection(r, &name, rules)).await?.0))).await
        }
        CollectionCommand::Rename { workspace_id, collection, name } => {
            in_session(client, &workspace_id, async |s| Ok(json!(s.update_root(|r| organize::update_collection(r, &collection, Some(&name), None)).await?.0))).await
        }
        CollectionCommand::Rules { workspace_id, collection, rules } => {
            let rules = parse_rules(&rules)?;
            in_session(client, &workspace_id, async |s| Ok(json!(s.update_root(|r| organize::update_collection(r, &collection, None, Some(rules))).await?.0))).await
        }
        CollectionCommand::AddDoc { workspace_id, collection, doc_id } => {
            in_session(client, &workspace_id, async |s| {
                let ((c, changed), _) = s.update_root(|r| organize::add_to_collection(r, &collection, &doc_id)).await?;
                Ok(json!({ "collection": c, "changed": changed }))
            })
            .await
        }
        CollectionCommand::RemoveDoc { workspace_id, collection, doc_id } => {
            in_session(client, &workspace_id, async |s| {
                let ((c, changed), _) = s.update_root(|r| organize::remove_from_collection(r, &collection, &doc_id)).await?;
                Ok(json!({ "collection": c, "changed": changed }))
            })
            .await
        }
        CollectionCommand::Delete { workspace_id, collection } => {
            in_session(client, &workspace_id, async |s| Ok(json!({ "deleted": s.update_root(|r| organize::delete_collection(r, &collection)).await?.0 }))).await
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum FolderCommand {
    /// The sidebar folder tree.
    List {
        workspace_id: String,
        /// Flat node list instead of a tree.
        #[arg(long)]
        flat: bool,
    },
    Create {
        workspace_id: String,
        name: String,
        #[arg(long)]
        parent: Option<String>,
    },
    Rename {
        workspace_id: String,
        folder_id: String,
        name: String,
    },
    /// Move a folder or link under another folder, or a folder to the top (--root).
    Move {
        workspace_id: String,
        node_id: String,
        #[arg(long, required_unless_present = "root")]
        parent: Option<String>,
        #[arg(long, conflicts_with = "parent")]
        root: bool,
    },
    /// Delete a folder (with everything under it) or a link. Targets are untouched.
    Delete {
        workspace_id: String,
        node_id: String,
    },
    /// Put a doc, tag or collection in a folder.
    Link {
        workspace_id: String,
        folder_id: String,
        kind: organize::NodeKind,
        target_id: String,
    },
    /// Create nested folders from JSON: '[{"name":"Work","children":[{"name":"Robots"}]}]'.
    Blueprint {
        workspace_id: String,
        json: String,
        #[arg(long)]
        parent: Option<String>,
    },
    /// Show, set or clear a folder's icon.
    Icon {
        workspace_id: String,
        folder_id: String,
        #[arg(long, conflicts_with = "clear")]
        set: Option<String>,
        #[arg(long)]
        clear: bool,
    },
}

pub async fn handle_folder(command: FolderCommand, client: &AffineClient) -> Result<Value> {
    match command {
        FolderCommand::List { workspace_id, flat } => {
            in_session(client, &workspace_id, async |s| {
                let nodes = organize::list_folders(s).await?;
                Ok(if flat {
                    json!(nodes)
                } else {
                    organize::folder_tree(&nodes)
                })
            })
            .await
        }
        FolderCommand::Create {
            workspace_id,
            name,
            parent,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!(
                    organize::create_folder(s, &name, parent.as_deref()).await?
                ))
            })
            .await
        }
        FolderCommand::Rename {
            workspace_id,
            folder_id,
            name,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!(organize::rename_folder(s, &folder_id, &name).await?))
            })
            .await
        }
        FolderCommand::Move {
            workspace_id,
            node_id,
            parent,
            root: _,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!(
                    organize::move_node(s, &node_id, parent.as_deref()).await?
                ))
            })
            .await
        }
        FolderCommand::Delete {
            workspace_id,
            node_id,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!({ "deleted": organize::delete_node_tree(s, &node_id).await? }))
            })
            .await
        }
        FolderCommand::Link {
            workspace_id,
            folder_id,
            kind,
            target_id,
        } => {
            in_session(client, &workspace_id, async |s| {
                let target = match kind {
                    organize::NodeKind::Tag => {
                        meta::resolve_tag(&s.load_root().await?, &target_id)?.id
                    }
                    organize::NodeKind::Collection => {
                        organize::find_collection(&s.load_root().await?, &target_id)?
                            .1
                            .id
                    }
                    organize::NodeKind::Doc | organize::NodeKind::Folder => target_id.clone(),
                };
                Ok(json!({ "nodeId": organize::add_link(s, &folder_id, kind, &target).await? }))
            })
            .await
        }
        FolderCommand::Blueprint {
            workspace_id,
            json,
            parent,
        } => {
            let folders: Vec<organize::Blueprint> = serde_json::from_str(&json).map_err(|e| {
                CliError::new(
                    ErrorCode::InvalidArguments,
                    format!("invalid blueprint JSON: {e}"),
                )
            })?;
            in_session(client, &workspace_id, async |s| Ok(json!({ "created": organize::create_blueprint(s, &folders, parent.as_deref()).await? }))).await
        }
        FolderCommand::Icon {
            workspace_id,
            folder_id,
            set,
            clear,
        } => {
            let key = format!("folder:{folder_id}");
            in_session(client, &workspace_id, async |s| {
                if set.is_none() && !clear {
                    return Ok(json!({ "folderId": folder_id, "icon": organize::get_icon(s, &key).await? }));
                }
                if !organize::list_folders(s).await?.iter().any(|n| n.id == folder_id && n.kind == organize::NodeKind::Folder) {
                    fail!(FolderNotFound, "no folder {folder_id}");
                }
                let icon = organize::parse_icon(set.as_deref())?;
                organize::set_icon(s, &key, icon.clone()).await?;
                Ok(json!({ "folderId": folder_id, "icon": icon }))
            })
            .await
        }
    }
}

// ── properties ─────────────────────────────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum PropertyCommand {
    /// Workspace custom property definitions.
    Defs { workspace_id: String },
    Create {
        workspace_id: String,
        name: String,
        #[arg(long = "type", value_enum, default_value_t = properties::PropertyType::Text)]
        kind: properties::PropertyType,
        #[arg(long)]
        icon: Option<String>,
    },
    /// Delete a property definition (id or name).
    Delete {
        workspace_id: String,
        property: String,
    },
    /// A doc's property values (and journal date, creator).
    Get {
        workspace_id: String,
        doc_id: String,
    },
    Set {
        workspace_id: String,
        doc_id: String,
        property: String,
        value: String,
    },
    Clear {
        workspace_id: String,
        doc_id: String,
        property: String,
    },
}

pub async fn handle_property(command: PropertyCommand, client: &AffineClient) -> Result<Value> {
    match command {
        PropertyCommand::Defs { workspace_id } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!(properties::list_definitions(s).await?))
            })
            .await
        }
        PropertyCommand::Create {
            workspace_id,
            name,
            kind,
            icon,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!(
                    properties::create_definition(s, &name, kind, icon.as_deref()).await?
                ))
            })
            .await
        }
        PropertyCommand::Delete {
            workspace_id,
            property,
        } => {
            in_session(client, &workspace_id, async |s| {
                Ok(json!({ "deleted": properties::delete_definition(s, &property).await? }))
            })
            .await
        }
        PropertyCommand::Get {
            workspace_id,
            doc_id,
        } => {
            in_session(client, &workspace_id, async |s| {
                properties::list_values(s, &doc_id).await
            })
            .await
        }
        PropertyCommand::Set {
            workspace_id,
            doc_id,
            property,
            value,
        } => {
            in_session(client, &workspace_id, async |s| {
                properties::set_value(s, &doc_id, &property, Some(&value)).await
            })
            .await
        }
        PropertyCommand::Clear {
            workspace_id,
            doc_id,
            property,
        } => {
            in_session(client, &workspace_id, async |s| {
                properties::set_value(s, &doc_id, &property, None).await
            })
            .await
        }
    }
}

// ── comments, notifications, account ──────────────────────────────────────────

#[derive(Subcommand, Debug)]
pub enum CommentCommand {
    List {
        workspace_id: String,
        doc_id: String,
        #[arg(long, default_value_t = 20)]
        first: i64,
        #[arg(long)]
        after: Option<String>,
        /// Drop resolved threads from the output.
        #[arg(long)]
        unresolved: bool,
    },
    /// Comment on a doc (plain text is converted to AFFiNE's comment format).
    Create {
        workspace_id: String,
        doc_id: String,
        text: String,
        /// Mention a user id. Repeatable.
        #[arg(long = "mention")]
        mentions: Vec<String>,
        #[arg(long)]
        edgeless: bool,
    },
    Reply {
        workspace_id: String,
        doc_id: String,
        comment_id: String,
        text: String,
        #[arg(long = "mention")]
        mentions: Vec<String>,
    },
    Update {
        comment_id: String,
        text: String,
    },
    Delete {
        comment_id: String,
    },
    Resolve {
        comment_id: String,
    },
    Reopen {
        comment_id: String,
    },
}

/// AFFiNE 0.27 comments are BlockSuite doc snapshots, not plain strings.
pub fn comment_content(text: &str) -> Value {
    let delta = if text.is_empty() {
        json!([])
    } else {
        json!([{ "insert": text }])
    };
    json!({
        "snapshot": {
            "type": "page",
            "meta": { "id": crate::ydoc::new_id(), "title": "", "createDate": crate::ydoc::now_ms() as i64, "tags": [] },
            "blocks": {
                "type": "block", "id": "page", "flavour": "affine:page", "version": 2,
                "props": { "title": { "$blocksuite:internal:text$": true, "delta": [] } },
                "children": [{
                    "type": "block", "id": "note", "flavour": "affine:note", "version": 1,
                    "props": { "displayMode": "both" },
                    "children": [{
                        "type": "block", "id": "paragraph", "flavour": "affine:paragraph", "version": 1,
                        "props": { "type": "text", "collapsed": false, "text": { "$blocksuite:internal:text$": true, "delta": delta } },
                        "children": []
                    }]
                }]
            }
        }
    })
}

/// Plain text of a comment snapshot, for readable listings.
fn comment_text(content: &Value) -> Option<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        if let Some(delta) = v.pointer("/props/text/delta").and_then(Value::as_array) {
            out.push(delta.iter().filter_map(|d| d["insert"].as_str()).collect());
        }
        for c in v["children"].as_array().into_iter().flatten() {
            walk(c, out);
        }
    }
    let mut out = Vec::new();
    walk(content.pointer("/snapshot/blocks")?, &mut out);
    Some(out.join("\n"))
}

async fn doc_title(client: &AffineClient, workspace_id: &str, doc_id: &str) -> String {
    client
        .graphql(
            queries::GET_DOC_QUERY,
            Some("getDoc"),
            json!({ "workspaceId": workspace_id, "docId": doc_id }),
        )
        .await
        .ok()
        .and_then(|v| v["workspace"]["doc"]["title"].as_str().map(str::to_owned))
        .unwrap_or_default()
}

pub async fn handle_comment(command: CommentCommand, client: &AffineClient) -> Result<Value> {
    match command {
        CommentCommand::List {
            workspace_id,
            doc_id,
            first,
            after,
            unresolved,
        } => {
            let mut data = client
                .graphql(queries::LIST_COMMENTS_QUERY, Some("listComments"), json!({ "workspaceId": workspace_id, "docId": doc_id, "pagination": { "first": first, "after": after } }))
                .await?;
            let comments = &mut data["workspace"]["comments"];
            if let Some(edges) = comments["edges"].as_array_mut() {
                if unresolved {
                    edges.retain(|e| e["node"]["resolved"] != true);
                }
                for e in edges.iter_mut() {
                    let text = comment_text(&e["node"]["content"]);
                    e["node"]["text"] = json!(text);
                    for r in e["node"]["replies"].as_array_mut().into_iter().flatten() {
                        r["text"] = json!(comment_text(&r["content"]));
                    }
                }
            }
            Ok(comments.take())
        }
        CommentCommand::Create {
            workspace_id,
            doc_id,
            text,
            mentions,
            edgeless,
        } => {
            let title = doc_title(client, &workspace_id, &doc_id).await;
            let input = json!({
                "workspaceId": workspace_id, "docId": doc_id, "docTitle": title,
                "docMode": if edgeless { "edgeless" } else { "page" },
                "content": comment_content(&text),
                "mentions": (!mentions.is_empty()).then_some(mentions),
            });
            client
                .graphql(
                    queries::CREATE_COMMENT_QUERY,
                    Some("createComment"),
                    json!({ "input": input }),
                )
                .await
        }
        CommentCommand::Reply {
            workspace_id,
            doc_id,
            comment_id,
            text,
            mentions,
        } => {
            let title = doc_title(client, &workspace_id, &doc_id).await;
            let input = json!({
                "commentId": comment_id, "docTitle": title, "docMode": "page",
                "content": comment_content(&text),
                "mentions": (!mentions.is_empty()).then_some(mentions),
            });
            client
                .graphql(
                    queries::CREATE_REPLY_QUERY,
                    Some("createReply"),
                    json!({ "input": input }),
                )
                .await
        }
        CommentCommand::Update { comment_id, text } => confirm_bool(
            &client
                .graphql(
                    queries::UPDATE_COMMENT_QUERY,
                    Some("updateComment"),
                    json!({ "input": { "id": comment_id, "content": comment_content(&text) } }),
                )
                .await?,
            "updateComment",
            ErrorCode::CommentUpdateFailed,
        ),
        CommentCommand::Delete { comment_id } => confirm_bool(
            &client
                .graphql(
                    queries::DELETE_COMMENT_QUERY,
                    Some("deleteComment"),
                    json!({ "id": comment_id }),
                )
                .await?,
            "deleteComment",
            ErrorCode::CommentDeleteFailed,
        ),
        CommentCommand::Resolve { comment_id } => confirm_bool(
            &client
                .graphql(
                    queries::RESOLVE_COMMENT_QUERY,
                    Some("resolveComment"),
                    json!({ "input": { "id": comment_id, "resolved": true } }),
                )
                .await?,
            "resolveComment",
            ErrorCode::CommentResolveFailed,
        ),
        CommentCommand::Reopen { comment_id } => confirm_bool(
            &client
                .graphql(
                    queries::RESOLVE_COMMENT_QUERY,
                    Some("resolveComment"),
                    json!({ "input": { "id": comment_id, "resolved": false } }),
                )
                .await?,
            "resolveComment",
            ErrorCode::CommentResolveFailed,
        ),
    }
}

/// Boolean mutations: `false` means the server did not apply the change.
fn confirm_bool(data: &Value, field: &str, code: ErrorCode) -> Result<Value> {
    if data[field] != true {
        return Err(CliError::new(code, format!("AFFiNE did not confirm {field}")).into());
    }
    Ok(json!({ "ok": true, field: true }))
}

#[derive(Subcommand, Debug)]
pub enum NotificationCommand {
    List {
        #[arg(long, default_value_t = 20)]
        first: i64,
        #[arg(long)]
        after: Option<String>,
        /// Filter the fetched page to unread notifications.
        #[arg(long)]
        unread: bool,
    },
    /// Mark one notification read.
    Read { notification_id: String },
    /// Mark all notifications read.
    ReadAll,
}

pub async fn handle_notification(
    command: NotificationCommand,
    client: &AffineClient,
) -> Result<Value> {
    match command {
        NotificationCommand::List {
            first,
            after,
            unread,
        } => {
            let mut data = client
                .graphql(
                    queries::LIST_NOTIFICATIONS_QUERY,
                    Some("listNotifications"),
                    json!({ "pagination": { "first": first, "after": after } }),
                )
                .await?;
            let mut n = data["currentUser"]["notifications"].take();
            if unread && let Some(edges) = n["edges"].as_array_mut() {
                edges.retain(|e| e["node"]["read"] != true);
            }
            Ok(n)
        }
        NotificationCommand::Read { notification_id } => confirm_bool(
            &client
                .graphql(
                    queries::READ_NOTIFICATION_QUERY,
                    Some("readNotification"),
                    json!({ "id": notification_id }),
                )
                .await?,
            "readNotification",
            ErrorCode::NotificationReadFailed,
        ),
        NotificationCommand::ReadAll => confirm_bool(
            &client
                .graphql(
                    queries::READ_ALL_NOTIFICATIONS_QUERY,
                    Some("readAllNotifications"),
                    json!({}),
                )
                .await?,
            "readAllNotifications",
            ErrorCode::NotificationReadFailed,
        ),
    }
}

#[derive(Subcommand, Debug)]
pub enum ProfileCommand {
    /// Change your display name.
    Update {
        #[arg(long)]
        name: String,
    },
    /// Show or change e-mail notification settings.
    Settings {
        #[arg(long)]
        comment_email: Option<bool>,
        #[arg(long)]
        invitation_email: Option<bool>,
        #[arg(long)]
        mention_email: Option<bool>,
    },
}

pub async fn handle_profile(command: ProfileCommand, client: &AffineClient) -> Result<Value> {
    match command {
        ProfileCommand::Update { name } => {
            if name.trim().is_empty() {
                fail!(InvalidArguments, "name must not be empty");
            }
            client
                .graphql(
                    queries::UPDATE_PROFILE_QUERY,
                    Some("updateProfile"),
                    json!({ "input": { "name": name.trim() } }),
                )
                .await
        }
        ProfileCommand::Settings {
            comment_email,
            invitation_email,
            mention_email,
        } => {
            let mut input = JsonMap::new();
            for (k, v) in [
                ("receiveCommentEmail", comment_email),
                ("receiveInvitationEmail", invitation_email),
                ("receiveMentionEmail", mention_email),
            ] {
                if let Some(v) = v {
                    input.insert(k.into(), json!(v));
                }
            }
            if !input.is_empty() {
                confirm_bool(
                    &client
                        .graphql(
                            queries::UPDATE_SETTINGS_QUERY,
                            Some("updateSettings"),
                            json!({ "input": input }),
                        )
                        .await?,
                    "updateSettings",
                    ErrorCode::SettingsUpdateFailed,
                )?;
            }
            Ok(client
                .graphql(
                    queries::USER_SETTINGS_QUERY,
                    Some("userSettings"),
                    json!({}),
                )
                .await?["currentUser"]["settings"]
                .take())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_list_omits_unset_before() {
        let v = history_list_vars("w", "d", 5, None);
        assert!(v.get("before").is_none());
        assert_eq!(
            history_list_vars("w", "d", 5, Some("2026-12-01T00:00:00Z"))["before"],
            "2026-12-01T00:00:00Z"
        );
    }

    #[test]
    fn assignments_parse_json_values() {
        let m = parse_assignments(&[
            "Points=3".into(),
            "Tags=[\"a\",\"b\"]".into(),
            "Name=hello world".into(),
            "Done=true".into(),
            "Gone=".into(),
        ])
        .unwrap();
        assert_eq!(m["Points"], 3);
        assert_eq!(m["Tags"], json!(["a", "b"]));
        assert_eq!(m["Name"], "hello world");
        assert_eq!(m["Done"], true);
        assert!(m["Gone"].is_null());
        assert!(parse_assignments(&["nope".into()]).is_err());
    }

    #[test]
    fn comment_snapshot_round_trips_text() {
        assert_eq!(
            comment_text(&comment_content("hello")).as_deref(),
            Some("hello")
        );
    }

    #[test]
    fn outline_from_bullets() {
        let o = outline_from_markdown("- Root\n  - A\n    - A1\n  - B\n").unwrap();
        assert_eq!(o.text, "Root");
        assert_eq!(o.children.len(), 2);
        assert_eq!(o.children[0].children[0].text, "A1");
    }
}
