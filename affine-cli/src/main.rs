mod blocks;
mod client;
mod commands;
mod config;
mod database;
mod docs;
mod error;
mod markdown;
mod meta;
mod organize;
mod properties;
mod queries;
mod surface;
mod sync;
mod ydoc;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::Method;
use serde_json::{Map, Value, json};

use client::{AffineClient, AuthState, UploadFile};
use config::{ConfigFile, default_config_path};

const DEFAULT_CLIENT_VERSION: &str = "0.25.0";
/// Below this threshold `blob upload` uses the original single-shot GraphQL mutation.
/// Above it, we ask the server for an upload plan (presigned PUT or multipart).
const LARGE_BLOB_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Parser, Debug)]
#[command(name = "affine-cli", version, about = "CLI for the AFFiNE GraphQL API")]
struct Cli {
    #[arg(long, env = "AFFINE_BASE_URL")]
    server: Option<String>,
    #[arg(long, env = "AFFINE_API_TOKEN")]
    token: Option<String>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long, env = "AFFINE_CLIENT_VERSION", default_value = DEFAULT_CLIENT_VERSION)]
    client_version: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    #[command(subcommand)]
    Auth(AuthCommand),
    Graphql(GraphqlCommand),
    #[command(subcommand)]
    Workspace(WorkspaceCommand),
    #[command(subcommand)]
    Doc(DocCommand),
    #[command(subcommand)]
    Blob(BlobCommand),
    #[command(subcommand)]
    Tag(TagCommand),
    /// Edit individual blocks in a doc.
    #[command(subcommand)]
    Block(commands::BlockCommand),
    /// Simple tables (affine:table blocks).
    #[command(subcommand)]
    Table(commands::TableCommand),
    /// Database blocks: columns, rows, views.
    #[command(subcommand, alias = "db")]
    Database(commands::DatabaseCommand),
    /// Edgeless canvas: shapes, connectors, text, groups, notes, frames.
    #[command(subcommand)]
    Canvas(commands::CanvasCommand),
    /// Native mindmaps on the edgeless canvas.
    #[command(subcommand)]
    Mindmap(commands::MindmapCommand),
    /// Sidebar collections.
    #[command(subcommand)]
    Collection(commands::CollectionCommand),
    /// Sidebar folders.
    #[command(subcommand)]
    Folder(commands::FolderCommand),
    /// Doc custom properties.
    #[command(subcommand)]
    Property(commands::PropertyCommand),
    /// Doc comments.
    #[command(subcommand)]
    Comment(commands::CommentCommand),
    #[command(subcommand)]
    Notification(commands::NotificationCommand),
    /// Your profile and notification settings.
    #[command(subcommand)]
    Profile(commands::ProfileCommand),
    #[command(subcommand)]
    Config(ConfigCommand),
}

/// Manage tags via the AFFiNE sync protocol (Yjs).
#[derive(Subcommand, Debug)]
enum TagCommand {
    /// List all tags in the workspace.
    List { workspace_id: String },
    /// Create a new tag (returns the existing one if the name is taken).
    Create {
        workspace_id: String,
        name: String,
        /// CSS colour; defaults to AFFiNE's tag palette.
        #[arg(long)]
        color: Option<String>,
    },
    /// Assign a tag (id or name) to a document.
    Assign {
        workspace_id: String,
        doc_id: String,
        tag: String,
        /// Create the tag if no tag has that name.
        #[arg(long)]
        create: bool,
    },
    /// Remove a tag (id or name) from a document.
    Unassign {
        workspace_id: String,
        doc_id: String,
        tag: String,
    },
    /// Delete a tag (id or name) entirely, detaching it from all documents.
    Delete { workspace_id: String, tag: String },
    /// List all pages with their current tag assignments.
    Pages { workspace_id: String },
    /// List the documents carrying a tag (id or name).
    Docs { workspace_id: String, tag: String },
}

#[derive(Subcommand, Debug)]
enum ConfigCommand {
    Show,
    ClearSession,
}

#[derive(Subcommand, Debug)]
enum AuthCommand {
    Login(LoginArgs),
    Logout,
    Whoami,
    /// Retrieve the current session record from /api/auth/session.
    Session,
    /// List all concurrent sessions for the signed-in user.
    Sessions,
    /// Exchange a magic-link OTP for a session.
    MagicLinkConfirm(MagicLinkConfirmArgs),
    /// Trigger an e-mail verification flow.
    #[command(subcommand)]
    VerifyEmail(VerifyEmailCommand),
    /// Build an OAuth authorization URL for a given provider (google, github, ...).
    Oauth(OauthArgs),
}

#[derive(Args, Debug)]
struct LoginArgs {
    email: String,
    #[arg(long)]
    password: Option<String>,
    /// Send a magic-link e-mail instead of using a password.
    #[arg(long)]
    magic_link: bool,
    #[arg(long)]
    callback_url: Option<String>,
    /// Request a refreshable bearer access token (via the native session-exchange
    /// flow) instead of a cookie session.
    #[arg(long)]
    native: bool,
}

#[derive(Args, Debug)]
struct MagicLinkConfirmArgs {
    email: String,
    token: String,
    #[arg(long)]
    callback_url: Option<String>,
    /// Request a refreshable bearer access token (via the native session-exchange
    /// flow) instead of a cookie session.
    #[arg(long)]
    native: bool,
}

#[derive(Subcommand, Debug)]
enum VerifyEmailCommand {
    /// Send a verification e-mail that links back to `--callback-url`.
    Send {
        #[arg(long)]
        callback_url: String,
    },
    /// Confirm a verification token received via e-mail.
    Confirm { token: String },
}

#[derive(Args, Debug)]
struct OauthArgs {
    provider: String,
    /// Where the provider should redirect after approval.
    #[arg(long)]
    callback_url: Option<String>,
}

#[derive(Args, Debug)]
struct GraphqlCommand {
    #[arg(long, conflicts_with = "query_file")]
    query: Option<String>,
    #[arg(long, conflicts_with = "query")]
    query_file: Option<PathBuf>,
    #[arg(long)]
    variables: Option<String>,
    #[arg(long)]
    operation_name: Option<String>,
}

#[derive(Subcommand, Debug)]
enum WorkspaceCommand {
    List,
    Get {
        id: String,
    },
    Create {
        #[arg(long)]
        init: Option<PathBuf>,
    },
    Update(WorkspaceUpdateArgs),
    /// Permanently delete a workspace.
    Delete {
        id: String,
        /// Must repeat the workspace id.
        #[arg(long)]
        confirm: String,
    },
}

#[derive(Args, Debug)]
struct WorkspaceUpdateArgs {
    id: String,
    #[arg(long)]
    public: Option<bool>,
    #[arg(long)]
    enable_ai: Option<bool>,
    #[arg(long)]
    enable_sharing: Option<bool>,
    #[arg(long)]
    enable_url_preview: Option<bool>,
    #[arg(long)]
    enable_doc_embedding: Option<bool>,
}

#[derive(Subcommand, Debug)]
enum DocCommand {
    List(DocListArgs),
    /// Fetch recently updated docs (populates title/summary).
    Recent(DocListArgs),
    /// List docs that have been published publicly.
    PublicList {
        workspace_id: String,
    },
    Get {
        workspace_id: String,
        doc_id: String,
    },
    Search(DocSearchArgs),
    /// View analytics for a single doc.
    Analytics(DocAnalyticsArgs),
    /// Publish a doc so anyone with the link can view it.
    Publish(DocPublishArgs),
    /// Revoke public access from a doc.
    Unpublish {
        workspace_id: String,
        doc_id: String,
    },
    /// Manage per-user roles on a doc.
    #[command(subcommand)]
    Role(DocRoleCommand),
    /// Move a doc to the workspace trash (recoverable with `doc restore`).
    Trash {
        workspace_id: String,
        doc_id: String,
    },
    #[command(flatten)]
    Content(commands::ContentCommand),
}

#[derive(Args, Debug)]
struct DocListArgs {
    workspace_id: String,
    #[arg(long, default_value_t = 20)]
    first: i64,
    #[arg(long)]
    after: Option<String>,
    #[arg(long, default_value_t = 0)]
    offset: i64,
    /// When set on `list`, fetch each doc individually so title/summary are populated
    /// (the raw list query returns nulls until the indexer runs).
    #[arg(long)]
    resolve: bool,
    /// Output as a compact table instead of raw JSON.
    #[arg(long)]
    table: bool,
    /// Auto-paginate through all pages (outputs all results).
    #[arg(long)]
    all: bool,
}

#[derive(Args, Debug)]
struct DocSearchArgs {
    workspace_id: String,
    keyword: String,
    #[arg(long, default_value_t = 20)]
    limit: i64,
}

#[derive(Args, Debug)]
struct DocAnalyticsArgs {
    workspace_id: String,
    doc_id: String,
    /// Rolling window, in days (server default is 30).
    #[arg(long)]
    window_days: Option<i64>,
    /// IANA timezone name (e.g. `Europe/London`).
    #[arg(long)]
    timezone: Option<String>,
}

#[derive(Args, Debug)]
struct DocPublishArgs {
    workspace_id: String,
    doc_id: String,
    /// Page (document view) or Edgeless (whiteboard view).
    #[arg(long)]
    mode: Option<PublicDocMode>,
}

#[derive(Clone, Debug, ValueEnum)]
#[clap(rename_all = "PascalCase")]
enum PublicDocMode {
    Page,
    Edgeless,
}

impl PublicDocMode {
    fn as_graphql(&self) -> &'static str {
        match self {
            Self::Page => "Page",
            Self::Edgeless => "Edgeless",
        }
    }
}

#[derive(Clone, Debug, ValueEnum)]
#[clap(rename_all = "PascalCase")]
enum DocRole {
    Owner,
    Manager,
    Editor,
    Reader,
    Commenter,
    External,
    None,
}

impl DocRole {
    fn as_graphql(&self) -> &'static str {
        match self {
            Self::Owner => "Owner",
            Self::Manager => "Manager",
            Self::Editor => "Editor",
            Self::Reader => "Reader",
            Self::Commenter => "Commenter",
            Self::External => "External",
            Self::None => "None",
        }
    }
}

#[derive(Subcommand, Debug)]
enum DocRoleCommand {
    /// Grant a role to one or more users.
    Grant(DocRoleGrantArgs),
    /// Change the role of a single user.
    Update(DocRoleUpdateArgs),
    /// Remove a user's access to a doc.
    Revoke(DocRoleRevokeArgs),
    /// Set the default role applied to workspace members who aren't explicitly listed.
    Default(DocRoleDefaultArgs),
}

#[derive(Args, Debug)]
struct DocRoleGrantArgs {
    workspace_id: String,
    doc_id: String,
    /// Repeat for each user id.
    #[arg(long = "user", required = true)]
    users: Vec<String>,
    #[arg(long)]
    role: DocRole,
}

#[derive(Args, Debug)]
struct DocRoleUpdateArgs {
    workspace_id: String,
    doc_id: String,
    #[arg(long = "user")]
    user: String,
    #[arg(long)]
    role: DocRole,
}

#[derive(Args, Debug)]
struct DocRoleRevokeArgs {
    workspace_id: String,
    doc_id: String,
    #[arg(long = "user")]
    user: String,
}

#[derive(Args, Debug)]
struct DocRoleDefaultArgs {
    workspace_id: String,
    doc_id: String,
    #[arg(long)]
    role: DocRole,
}

#[derive(Subcommand, Debug)]
enum BlobCommand {
    List {
        workspace_id: String,
    },
    /// Upload a file. For files smaller than ~5 MiB (or with `--mode graphql`) uses the
    /// single-shot mutation; otherwise asks the server for a presigned plan and streams
    /// directly to object storage.
    Upload(BlobUploadArgs),
    Download {
        workspace_id: String,
        // Content-hash keys are base64url and may start with '-'.
        #[arg(allow_hyphen_values = true)]
        key: String,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Probe a blob's size / content-type without fetching the body.
    Head {
        workspace_id: String,
        // Content-hash keys are base64url and may start with '-'.
        #[arg(allow_hyphen_values = true)]
        key: String,
    },
    /// Show storage usage for the workspace.
    Usage {
        workspace_id: String,
    },
    /// Permanently remove any blobs that have been soft-deleted.
    Release {
        workspace_id: String,
    },
    /// Abort an in-flight multipart upload.
    AbortUpload {
        workspace_id: String,
        // Content-hash keys are base64url and may start with '-'.
        #[arg(allow_hyphen_values = true)]
        key: String,
        #[arg(long)]
        upload_id: String,
    },
    Delete {
        workspace_id: String,
        // Content-hash keys are base64url and may start with '-'.
        #[arg(allow_hyphen_values = true)]
        key: String,
        #[arg(long)]
        permanently: bool,
    },
}

#[derive(Args, Debug)]
struct BlobUploadArgs {
    workspace_id: String,
    file: PathBuf,
    /// Force a specific upload path. Defaults to `auto` (picks based on size).
    #[arg(long, default_value = "auto")]
    mode: BlobUploadMode,
    /// Override the blob key; defaults to the file name.
    #[arg(long)]
    key: Option<String>,
    /// Override the content-type; defaults to a guess from the file extension.
    #[arg(long)]
    mime: Option<String>,
}

#[derive(Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
enum BlobUploadMode {
    /// Pick based on file size: GraphQL for small, presigned PUT for large.
    Auto,
    /// Always go through the legacy GraphQL multipart mutation.
    Graphql,
    /// Use `createBlobUpload` + presigned PUT (single part).
    Presigned,
    /// Use `createBlobUpload` + per-part presigned PUTs.
    Multipart,
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        // One JSON object on stderr: { ok, code, message, retryable, guidance }.
        let cli = error::classify(&err);
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&cli.to_json()).unwrap_or_else(|_| cli.to_string())
        );
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let config_path = cli.config.clone().unwrap_or(default_config_path()?);
    let cli_context = CliContext {
        server: cli.server.clone(),
        token: cli.token.clone(),
        client_version: cli.client_version.clone(),
    };
    let mut config = ConfigFile::load(&config_path)?;

    match cli.command {
        Command::Config(command) => handle_config(&command, &config_path, &mut config),
        Command::Auth(command) => {
            handle_auth(command, &cli_context, &config_path, &mut config).await
        }
        Command::Graphql(command) => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            handle_graphql(command, &client).await
        }
        Command::Workspace(command) => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            handle_workspace(command, &client).await
        }
        Command::Doc(command) => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            handle_doc(command, &client).await
        }
        Command::Blob(command) => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            handle_blob(command, &client).await
        }
        Command::Tag(command) => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            handle_tag(command, &client).await
        }
        command => {
            let client = build_client(&cli_context, &config_path, &mut config).await?;
            let value = match command {
                Command::Block(c) => commands::handle_block(c, &client).await?,
                Command::Table(c) => commands::handle_table(c, &client).await?,
                Command::Database(c) => commands::handle_database(c, &client).await?,
                Command::Canvas(c) => commands::handle_canvas(c, &client).await?,
                Command::Mindmap(c) => commands::handle_mindmap(c, &client).await?,
                Command::Collection(c) => commands::handle_collection(c, &client).await?,
                Command::Folder(c) => commands::handle_folder(c, &client).await?,
                Command::Property(c) => commands::handle_property(c, &client).await?,
                Command::Comment(c) => commands::handle_comment(c, &client).await?,
                Command::Notification(c) => commands::handle_notification(c, &client).await?,
                Command::Profile(c) => commands::handle_profile(c, &client).await?,
                _ => unreachable!("handled above"),
            };
            print_json_pretty(&value)
        }
    }
}

/// Handle tag subcommands.
async fn handle_tag(command: TagCommand, client: &AffineClient) -> Result<()> {
    let workspace_id = match &command {
        TagCommand::List { workspace_id }
        | TagCommand::Create { workspace_id, .. }
        | TagCommand::Assign { workspace_id, .. }
        | TagCommand::Unassign { workspace_id, .. }
        | TagCommand::Delete { workspace_id, .. }
        | TagCommand::Pages { workspace_id }
        | TagCommand::Docs { workspace_id, .. } => workspace_id.clone(),
    };
    let mut session = sync::Session::open(client, &workspace_id).await?;
    let result = run_tag(command, &mut session).await;
    session.close().await;
    print_json_pretty(&result?)
}

async fn run_tag(command: TagCommand, session: &mut sync::Session) -> Result<Value> {
    Ok(match command {
        TagCommand::List { .. } => json!(meta::list_tags(&session.load_root().await?)),
        TagCommand::Create { name, color, .. } => {
            let ((tag, created), _) = session
                .update_root(|root| meta::create_tag(root, &name, color.as_deref()))
                .await?;
            json!({ "tag": tag, "created": created })
        }
        TagCommand::Assign {
            doc_id,
            tag,
            create,
            ..
        } => {
            let ((tag, changed), _) = session
                .update_root(|root| {
                    let tag = match meta::resolve_tag(root, &tag) {
                        Ok(t) => t,
                        Err(_) if create => meta::create_tag(root, &tag, None)?.0,
                        Err(e) => return Err(e),
                    };
                    let changed = meta::assign_tag(root, &doc_id, &tag.id)?;
                    Ok((tag, changed))
                })
                .await?;
            json!({ "status": if changed { "assigned" } else { "already_assigned" }, "docId": doc_id, "tag": tag })
        }
        TagCommand::Unassign { doc_id, tag, .. } => {
            let ((tag, changed), _) = session
                .update_root(|root| {
                    let tag = meta::resolve_tag(root, &tag)?;
                    let changed = meta::unassign_tag(root, &doc_id, &tag.id)?;
                    Ok((tag, changed))
                })
                .await?;
            json!({ "status": if changed { "unassigned" } else { "not_assigned" }, "docId": doc_id, "tag": tag })
        }
        TagCommand::Delete { tag, .. } => {
            let ((tag, detached), _) = session
                .update_root(|root| {
                    let tag = meta::resolve_tag(root, &tag)?;
                    let detached = meta::delete_tag(root, &tag.id);
                    Ok((tag, detached))
                })
                .await?;
            json!({ "status": "deleted", "tag": tag, "detachedFromDocs": detached })
        }
        TagCommand::Pages { .. } => {
            let pages: Vec<Value> = meta::list_pages(&session.load_root().await?)
                .into_iter()
                .map(|p| json!({ "id": p.id, "title": p.title, "tags": p.tags }))
                .collect();
            json!({ "pages": pages })
        }
        TagCommand::Docs { tag, .. } => {
            let root = session.load_root().await?;
            let tag = meta::resolve_tag(&root, &tag)?;
            let docs: Vec<_> = meta::list_pages(&root)
                .into_iter()
                .filter(|p| p.tags.contains(&tag.id))
                .collect();
            json!({ "tag": tag, "docs": docs })
        }
    })
}

#[derive(Debug, Clone)]
struct CliContext {
    server: Option<String>,
    token: Option<String>,
    client_version: String,
}

fn handle_config(
    command: &ConfigCommand,
    config_path: &Path,
    config: &mut ConfigFile,
) -> Result<()> {
    match command {
        ConfigCommand::Show => print_json_pretty(&json!({
            "path": config_path.display().to_string(),
            "config": config
        })),
        ConfigCommand::ClearSession => {
            config.cookies.clear();
            config.access_token = None;
            config.refresh_token = None;
            config.access_token_expires_at = None;
            config.save(config_path)?;
            print_json_pretty(&json!({
                "cleared": true,
                "path": config_path.display().to_string(),
            }))
        }
    }
}

async fn handle_auth(
    command: AuthCommand,
    cli: &CliContext,
    config_path: &Path,
    config: &mut ConfigFile,
) -> Result<()> {
    match command {
        AuthCommand::Login(args) => {
            let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
            let client =
                AffineClient::new(server.clone(), cli.client_version.clone(), AuthState::None)?;

            let response = if args.magic_link {
                // Send-only: the server e-mails the user an OTP. They must then call
                // `auth magic-link-confirm`.
                client
                    .sign_in(&args.email, None, args.callback_url.as_deref(), args.native)
                    .await?
            } else if args.password.is_some() {
                client
                    .sign_in(
                        &args.email,
                        args.password.as_deref(),
                        args.callback_url.as_deref(),
                        args.native,
                    )
                    .await?
            } else {
                bail!("pass `--password PW` or `--magic-link` to choose an auth flow");
            };

            config.server = Some(server.clone());
            if !response.cookies.is_empty() {
                config.cookies = response.cookies.clone();
            }
            let native_established =
                establish_native_session(&client, config, args.native, &response.body).await?;
            config.save(config_path)?;

            print_json_pretty(&json!({
                "savedConfig": config_path.display().to_string(),
                "native": native_established,
                "response": response.body,
            }))
        }
        AuthCommand::Logout => {
            let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
            let auth = resolved_auth(cli, config);
            let existing_cookies = match &auth {
                AuthState::Cookies(cookies) => cookies.clone(),
                _ => config.cookies.clone(),
            };
            let existing_refresh_token = config.refresh_token.clone();

            if existing_cookies.is_empty()
                && existing_refresh_token.is_none()
                && !matches!(auth, AuthState::Bearer(_))
            {
                bail!("no saved session found; sign in first or pass --token");
            }

            let client = AffineClient::new(server, cli.client_version.clone(), auth)?;
            if let Some(refresh_token) = existing_refresh_token {
                client.revoke_session(&refresh_token).await?;
                config.access_token = None;
                config.refresh_token = None;
                config.access_token_expires_at = None;
            } else {
                config.cookies = client.sign_out(&existing_cookies).await?;
            }
            config.save(config_path)?;

            print_json_pretty(&json!({
                "signedOut": true,
                "savedConfig": config_path.display().to_string(),
            }))
        }
        AuthCommand::Whoami => {
            let client = build_client(cli, config_path, config).await?;
            let data = client
                .graphql(
                    queries::CURRENT_USER_QUERY,
                    Some("getCurrentUser"),
                    json!({}),
                )
                .await?;
            print_json_pretty(&data)
        }
        AuthCommand::Session => {
            let client = build_client(cli, config_path, config).await?;
            let data = client
                .rest_json(Method::GET, "/api/auth/session", None)
                .await?;
            print_json_pretty(&data)
        }
        AuthCommand::Sessions => {
            let client = build_client(cli, config_path, config).await?;
            let data = client
                .rest_json(Method::GET, "/api/auth/sessions", None)
                .await?;
            print_json_pretty(&data)
        }
        AuthCommand::MagicLinkConfirm(args) => {
            let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
            let client =
                AffineClient::new(server.clone(), cli.client_version.clone(), AuthState::None)?;
            let response = client
                .magic_link(
                    &args.email,
                    &args.token,
                    args.callback_url.as_deref(),
                    args.native,
                )
                .await?;

            config.server = Some(server);
            if !response.cookies.is_empty() {
                config.cookies = response.cookies.clone();
            }
            let native_established =
                establish_native_session(&client, config, args.native, &response.body).await?;
            config.save(config_path)?;

            print_json_pretty(&json!({
                "savedConfig": config_path.display().to_string(),
                "native": native_established,
                "response": response.body,
            }))
        }
        AuthCommand::VerifyEmail(sub) => match sub {
            VerifyEmailCommand::Send { callback_url } => {
                let client = build_client(cli, config_path, config).await?;
                let data = client
                    .graphql(
                        queries::SEND_VERIFY_EMAIL_QUERY,
                        Some("sendVerifyEmail"),
                        json!({ "callbackUrl": callback_url }),
                    )
                    .await?;
                print_json_pretty(&data)
            }
            VerifyEmailCommand::Confirm { token } => {
                let client = build_client(cli, config_path, config).await?;
                let data = client
                    .graphql(
                        queries::VERIFY_EMAIL_QUERY,
                        Some("verifyEmail"),
                        json!({ "token": token }),
                    )
                    .await?;
                print_json_pretty(&data)
            }
        },
        AuthCommand::Oauth(args) => {
            let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
            let mut url = format!(
                "{server}/api/oauth/authorize?provider={provider}",
                provider = urlencoding_encode(&args.provider)
            );
            if let Some(callback_url) = args.callback_url {
                url.push_str("&redirect_uri=");
                url.push_str(&urlencoding_encode(&callback_url));
            }
            print_json_pretty(&json!({
                "authorize_url": url,
                "callback_path": "/api/oauth/callback",
            }))
        }
    }
}

async fn handle_graphql(command: GraphqlCommand, client: &AffineClient) -> Result<()> {
    let query = match (command.query, command.query_file) {
        (Some(query), None) => query,
        (None, Some(path)) => tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("failed to read query file {}", path.display()))?,
        _ => bail!("pass exactly one of --query or --query-file"),
    };

    let variables = parse_optional_json_object(command.variables.as_deref())?;
    let data = client
        .graphql(
            &query,
            command.operation_name.as_deref(),
            Value::Object(variables),
        )
        .await?;
    print_json_pretty(&data)
}

async fn handle_workspace(command: WorkspaceCommand, client: &AffineClient) -> Result<()> {
    match command {
        WorkspaceCommand::List => {
            let data = client
                .graphql(
                    queries::LIST_WORKSPACES_QUERY,
                    Some("getWorkspaces"),
                    json!({}),
                )
                .await?;
            print_json_pretty(&data)
        }
        WorkspaceCommand::Get { id } => {
            let data = client
                .graphql(
                    queries::GET_WORKSPACE_QUERY,
                    Some("getWorkspace"),
                    json!({ "id": id }),
                )
                .await?;
            print_json_pretty(&data)
        }
        WorkspaceCommand::Create { init } => {
            let data = if let Some(init) = init {
                client
                    .graphql_upload(
                        queries::CREATE_WORKSPACE_WITH_INIT_QUERY,
                        "createWorkspace",
                        json!({}),
                        "init",
                        UploadFile {
                            path: &init,
                            name: None,
                            mime: None,
                        },
                    )
                    .await?
            } else {
                client
                    .graphql(
                        queries::CREATE_WORKSPACE_QUERY,
                        Some("createWorkspace"),
                        json!({}),
                    )
                    .await?
            };
            print_json_pretty(&data)
        }
        WorkspaceCommand::Update(args) => {
            let mut input = Map::new();
            input.insert("id".to_owned(), Value::String(args.id));

            maybe_insert_bool(&mut input, "public", args.public);
            maybe_insert_bool(&mut input, "enableAi", args.enable_ai);
            maybe_insert_bool(&mut input, "enableSharing", args.enable_sharing);
            maybe_insert_bool(&mut input, "enableUrlPreview", args.enable_url_preview);
            maybe_insert_bool(&mut input, "enableDocEmbedding", args.enable_doc_embedding);

            if input.len() == 1 {
                bail!("no update fields were provided");
            }

            let data = client
                .graphql(
                    queries::UPDATE_WORKSPACE_QUERY,
                    Some("updateWorkspace"),
                    json!({ "input": input }),
                )
                .await?;
            print_json_pretty(&data)
        }
        WorkspaceCommand::Delete { id, confirm } => {
            if confirm != id {
                return Err(error::CliError::new(
                    error::ErrorCode::ConfirmationMismatch,
                    "--confirm must repeat the workspace id to delete it",
                )
                .into());
            }
            let data = client
                .graphql(
                    queries::DELETE_WORKSPACE_QUERY,
                    Some("deleteWorkspace"),
                    json!({ "id": id }),
                )
                .await?;
            print_json_pretty(&data)
        }
    }
}

async fn handle_doc(command: DocCommand, client: &AffineClient) -> Result<()> {
    match command {
        DocCommand::List(args) => {
            let data = if args.all {
                collect_all_docs_paginated(
                    client,
                    &args.workspace_id,
                    None,
                    args.after.as_deref(),
                    args.resolve,
                )
                .await?
            } else {
                client
                    .graphql(
                        queries::LIST_DOCS_QUERY,
                        Some("listDocs"),
                        json!({
                            "workspaceId": args.workspace_id,
                            "pagination": {
                                "first": args.first,
                                "after": args.after,
                                "offset": args.offset,
                            }
                        }),
                    )
                    .await?
            };

            if args.table {
                let enriched = if args.resolve || args.all {
                    resolve_doc_list_titles(client, &args.workspace_id, &data).await?
                } else {
                    data
                };
                print_doc_table(&enriched)
            } else if args.resolve || args.all {
                // Re-resolve to make sure title/summary are populated
                let enriched = resolve_doc_list_titles(client, &args.workspace_id, &data).await?;
                print_json_pretty(&enriched)
            } else {
                print_json_pretty(&data)
            }
        }
        DocCommand::Recent(args) => {
            let data = if args.all {
                collect_all_docs_paginated(
                    client,
                    &args.workspace_id,
                    Some(true),
                    args.after.as_deref(),
                    false,
                )
                .await?
            } else {
                client
                    .graphql(
                        queries::LIST_RECENT_DOCS_QUERY,
                        Some("listRecentDocs"),
                        json!({
                            "workspaceId": args.workspace_id,
                            "pagination": {
                                "first": args.first,
                                "after": args.after,
                                "offset": args.offset,
                            }
                        }),
                    )
                    .await?
            };

            if args.table {
                // Recent docs already have titles populated, but resolve for summaries
                let enriched = resolve_doc_list_titles(client, &args.workspace_id, &data).await?;
                print_doc_table(&enriched)
            } else {
                print_json_pretty(&data)
            }
        }
        DocCommand::PublicList { workspace_id } => {
            let data = client
                .graphql(
                    queries::LIST_PUBLIC_DOCS_QUERY,
                    Some("listPublicDocs"),
                    json!({ "workspaceId": workspace_id }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocCommand::Get {
            workspace_id,
            doc_id,
        } => {
            let data = client
                .graphql(
                    queries::GET_DOC_QUERY,
                    Some("getDoc"),
                    json!({
                        "workspaceId": workspace_id,
                        "docId": doc_id,
                    }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocCommand::Search(args) => {
            let data = client
                .graphql(
                    queries::SEARCH_DOCS_QUERY,
                    Some("searchDocs"),
                    search_docs_vars(&args.workspace_id, &args.keyword, args.limit),
                )
                .await?;
            let mut docs = search_docs_from_aggregate(&data);
            fill_missing_titles(client, &args.workspace_id, &mut docs).await?;
            print_json_pretty(&json!({ "workspace": { "searchDocs": docs } }))
        }
        DocCommand::Analytics(args) => {
            let mut input = Map::new();
            if let Some(window_days) = args.window_days {
                input.insert("windowDays".to_owned(), Value::from(window_days));
            }
            if let Some(tz) = args.timezone {
                input.insert("timezone".to_owned(), Value::String(tz));
            }
            let vars = if input.is_empty() {
                json!({
                    "workspaceId": args.workspace_id,
                    "docId": args.doc_id,
                    "input": Value::Null,
                })
            } else {
                json!({
                    "workspaceId": args.workspace_id,
                    "docId": args.doc_id,
                    "input": input,
                })
            };
            let data = client
                .graphql(
                    queries::GET_DOC_ANALYTICS_QUERY,
                    Some("getDocAnalytics"),
                    vars,
                )
                .await?;
            print_json_pretty(&data)
        }
        DocCommand::Publish(args) => {
            let data = client
                .graphql(
                    queries::PUBLISH_DOC_QUERY,
                    Some("publishDoc"),
                    json!({
                        "workspaceId": args.workspace_id,
                        "docId": args.doc_id,
                        "mode": args.mode.as_ref().map(|m| m.as_graphql()),
                    }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocCommand::Unpublish {
            workspace_id,
            doc_id,
        } => {
            let data = client
                .graphql(
                    queries::REVOKE_PUBLIC_DOC_QUERY,
                    Some("revokePublicDoc"),
                    json!({
                        "workspaceId": workspace_id,
                        "docId": doc_id,
                    }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocCommand::Role(sub) => handle_doc_role(sub, client).await,
        DocCommand::Content(sub) => {
            let value = commands::handle_content(sub, client).await?;
            if value.is_null() {
                return Ok(());
            }
            print_json_pretty(&value)
        }
        DocCommand::Trash {
            workspace_id,
            doc_id,
        } => {
            let mut session = sync::Session::open(client, &workspace_id).await?;
            let result = session.update_root(|root| meta::trash(root, &doc_id)).await;
            session.close().await;
            let (changed, _) = result?;
            print_json_pretty(&json!({
                "status": if changed { "trashed" } else { "already_trashed" },
                "workspaceId": workspace_id,
                "docId": doc_id,
            }))
        }
    }
}

/// The query `searchDocs` runs server-side: blocks matching the keyword, grouped by doc,
/// with a doc's title block ranked first.
fn search_docs_vars(workspace_id: &str, keyword: &str, limit: i64) -> Value {
    json!({
        "id": workspace_id,
        "input": {
            "table": "block",
            "field": "docId",
            "query": {
                "type": "boolean",
                "occur": "must",
                "queries": [
                    { "type": "match", "field": "content", "match": keyword },
                    {
                        "type": "boolean",
                        "occur": "should",
                        "queries": [
                            { "type": "match", "field": "content", "match": keyword },
                            {
                                "type": "boost",
                                "boost": 1.5,
                                "query": { "type": "match", "field": "flavour", "match": "affine:page" },
                            },
                        ],
                    },
                ],
            },
            "options": {
                "hits": {
                    "fields": ["blockId", "flavour", "content", "createdAt", "updatedAt", "createdByUserId", "updatedByUserId"],
                    "highlights": [{ "field": "content", "before": "<b>", "end": "</b>" }],
                    "pagination": { "limit": 2 },
                },
                "pagination": { "limit": limit },
            },
        },
    })
}

/// One entry per doc bucket, from its best hit. `title` is null unless that hit is the title block.
fn search_docs_from_aggregate(data: &Value) -> Vec<Value> {
    let first = |v: &Value| v.get(0).cloned().unwrap_or(Value::Null);
    let buckets = data["workspace"]["aggregate"]["buckets"].as_array();
    buckets
        .into_iter()
        .flatten()
        .filter_map(|bucket| {
            let node = bucket["hits"]["nodes"].get(0)?;
            let f = &node["fields"];
            let is_title = f["flavour"].get(0).and_then(Value::as_str) == Some("affine:page");
            Some(json!({
                "docId": bucket["key"],
                "blockId": first(&f["blockId"]),
                "title": if is_title { first(&f["content"]) } else { Value::Null },
                "highlight": first(&node["highlights"]["content"]),
                "createdAt": first(&f["createdAt"]),
                "updatedAt": first(&f["updatedAt"]),
                "createdByUserId": first(&f["createdByUserId"]),
                "updatedByUserId": first(&f["updatedByUserId"]),
            }))
        })
        .collect()
}

/// Look up titles for hits that were not the title block, in one aliased query.
async fn fill_missing_titles(
    client: &AffineClient,
    workspace_id: &str,
    docs: &mut [Value],
) -> Result<()> {
    let missing: Vec<usize> = (0..docs.len())
        .filter(|&i| docs[i]["title"].is_null())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut vars = Map::new();
    vars.insert("id".into(), json!(workspace_id));
    let (mut params, mut fields) = (String::new(), String::new());
    for &i in &missing {
        write!(params, ", $d{i}: String!")?;
        write!(fields, " d{i}: doc(docId: $d{i}) {{ title }}")?;
        vars.insert(format!("d{i}"), docs[i]["docId"].clone());
    }
    let query =
        format!("query searchTitles($id: String!{params}) {{ workspace(id: $id) {{{fields} }} }}");
    let data = client
        .graphql(&query, Some("searchTitles"), Value::Object(vars))
        .await?;
    for i in missing {
        docs[i]["title"] = data["workspace"][format!("d{i}")]["title"].clone();
    }
    Ok(())
}

async fn handle_doc_role(command: DocRoleCommand, client: &AffineClient) -> Result<()> {
    match command {
        DocRoleCommand::Grant(args) => {
            let input = json!({
                "workspaceId": args.workspace_id,
                "docId": args.doc_id,
                "userIds": args.users,
                "role": args.role.as_graphql(),
            });
            let data = client
                .graphql(
                    queries::GRANT_DOC_USER_ROLES_QUERY,
                    Some("grantDocUserRoles"),
                    json!({ "input": input }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocRoleCommand::Update(args) => {
            let input = json!({
                "workspaceId": args.workspace_id,
                "docId": args.doc_id,
                "userId": args.user,
                "role": args.role.as_graphql(),
            });
            let data = client
                .graphql(
                    queries::UPDATE_DOC_USER_ROLE_QUERY,
                    Some("updateDocUserRole"),
                    json!({ "input": input }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocRoleCommand::Revoke(args) => {
            let input = json!({
                "workspaceId": args.workspace_id,
                "docId": args.doc_id,
                "userId": args.user,
            });
            let data = client
                .graphql(
                    queries::REVOKE_DOC_USER_ROLES_QUERY,
                    Some("revokeDocUserRoles"),
                    json!({ "input": input }),
                )
                .await?;
            print_json_pretty(&data)
        }
        DocRoleCommand::Default(args) => {
            let input = json!({
                "workspaceId": args.workspace_id,
                "docId": args.doc_id,
                "role": args.role.as_graphql(),
            });
            let data = client
                .graphql(
                    queries::UPDATE_DOC_DEFAULT_ROLE_QUERY,
                    Some("updateDocDefaultRole"),
                    json!({ "input": input }),
                )
                .await?;
            print_json_pretty(&data)
        }
    }
}

/// Helper: navigate the mutable workspace doc container (docs or recentlyUpdatedDocs).
fn find_doc_edges_mut(value: &mut Value) -> Option<&mut Vec<Value>> {
    const PATHS: [&str; 4] = [
        "/data/workspace/docs/edges",
        "/data/workspace/recentlyUpdatedDocs/edges",
        "/workspace/docs/edges",
        "/workspace/recentlyUpdatedDocs/edges",
    ];
    // Find the path with a shared borrow first, so the mutable borrow is taken once.
    let path = PATHS
        .into_iter()
        .find(|p| value.pointer(p).is_some_and(Value::is_array))?;
    value.pointer_mut(path)?.as_array_mut()
}

/// Fetch all docs via cursor-based pagination. When `is_recent` is Some(true),
/// uses `recentlyUpdatedDocs` instead of `docs`.
async fn collect_all_docs_paginated(
    client: &AffineClient,
    workspace_id: &str,
    is_recent: Option<bool>,
    start_after: Option<&str>,
    resolve: bool,
) -> Result<Value> {
    let use_recent = is_recent.unwrap_or(false);
    let page_size = 50;
    let mut all_edges: Vec<Value> = Vec::new();
    let mut cursor = start_after.map(|s| s.to_owned());
    let query = if use_recent {
        queries::LIST_RECENT_DOCS_QUERY
    } else {
        queries::LIST_DOCS_QUERY
    };
    let op_name = if use_recent {
        "listRecentDocs"
    } else {
        "listDocs"
    };

    loop {
        let mut pagination = Map::new();
        pagination.insert("first".to_owned(), Value::from(page_size));
        if let Some(c) = &cursor {
            pagination.insert("after".to_owned(), Value::String(c.clone()));
        }

        let page = client
            .graphql(
                query,
                Some(op_name),
                json!({
                    "workspaceId": workspace_id,
                    "pagination": pagination,
                }),
            )
            .await?;

        let ws = page
            .get("data")
            .and_then(|d| d.get("workspace"))
            .or_else(|| page.get("workspace"));
        let container_key = if use_recent {
            "recentlyUpdatedDocs"
        } else {
            "docs"
        };
        let container = ws.and_then(|w| w.get(container_key));
        let edges = container
            .and_then(|c| c.get("edges"))
            .and_then(|e| e.as_array())
            .cloned()
            .unwrap_or_default();
        let _total = container
            .and_then(|c| c.get("totalCount"))
            .and_then(Value::as_i64)
            .unwrap_or(0);

        if edges.is_empty() {
            break;
        }

        let page_info = container.and_then(|c| c.get("pageInfo"));
        let has_next = page_info
            .and_then(|p| p.get("hasNextPage"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        for edge in &edges {
            all_edges.push(edge.clone());
        }

        if !has_next {
            break;
        }
        cursor = edges
            .last()
            .and_then(|e| e.get("cursor"))
            .and_then(Value::as_str)
            .map(|s| s.to_owned());
    }

    // Build a combined response
    let container_key = if use_recent {
        "recentlyUpdatedDocs"
    } else {
        "docs"
    };
    let combined = json!({
        "data": {
            "workspace": {
                container_key: {
                    "edges": all_edges,
                    "totalCount": all_edges.len() as i64,
                    "pageInfo": {
                        "hasNextPage": false,
                        "hasPreviousPage": false,
                    }
                }
            }
        }
    });

    if resolve && !use_recent {
        resolve_doc_list_titles(client, workspace_id, &combined).await
    } else {
        Ok(combined)
    }
}

async fn resolve_doc_list_titles(
    client: &AffineClient,
    workspace_id: &str,
    list_response: &Value,
) -> Result<Value> {
    let mut enriched = list_response.clone();

    let Some(edges) = find_doc_edges_mut(&mut enriched) else {
        return Ok(enriched);
    };

    for edge in edges.iter_mut() {
        let Some(node) = edge.get_mut("node") else {
            continue;
        };
        if node.get("title").and_then(Value::as_str).is_some() {
            continue;
        }
        let Some(doc_id) = node.get("id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };

        let fetched = client
            .graphql(
                queries::GET_DOC_QUERY,
                Some("getDoc"),
                json!({ "workspaceId": workspace_id, "docId": doc_id }),
            )
            .await
            .ok();

        if let Some(fetched) = fetched
            && let Some(doc) = fetched.get("workspace").and_then(|w| w.get("doc"))
        {
            for field in ["title", "summary"] {
                if let Some(v) = doc.get(field)
                    && !v.is_null()
                {
                    node[field] = v.clone();
                }
            }
        }
    }

    Ok(enriched)
}

async fn handle_blob(command: BlobCommand, client: &AffineClient) -> Result<()> {
    match command {
        BlobCommand::List { workspace_id } => {
            let data = client
                .graphql(
                    queries::LIST_BLOBS_QUERY,
                    Some("listBlobs"),
                    json!({ "workspaceId": workspace_id }),
                )
                .await?;
            print_json_pretty(&data)
        }
        BlobCommand::Upload(args) => handle_blob_upload(args, client).await,
        BlobCommand::Download {
            workspace_id,
            key,
            output,
        } => {
            let destination = output.unwrap_or_else(|| PathBuf::from(&key));
            let download = client.download_blob(&workspace_id, &key).await?;
            tokio::fs::write(&destination, &download.bytes)
                .await
                .with_context(|| format!("failed to write blob to {}", destination.display()))?;

            print_json_pretty(&json!({
                "key": key,
                "output": destination.display().to_string(),
                "bytes": download.bytes.len(),
                "contentType": download.content_type,
            }))
        }
        BlobCommand::Head { workspace_id, key } => {
            let head = client.head_blob(&workspace_id, &key).await?;
            print_json_pretty(&json!({
                "key": key,
                "status": head.status.as_u16(),
                "contentLength": head.content_length,
                "contentType": head.content_type,
                "etag": head.etag,
                "lastModified": head.last_modified,
            }))
        }
        BlobCommand::Usage { workspace_id } => {
            let data = client
                .graphql(
                    queries::BLOB_USAGE_QUERY,
                    Some("blobUsage"),
                    json!({ "workspaceId": workspace_id }),
                )
                .await?;
            print_json_pretty(&data)
        }
        BlobCommand::Release { workspace_id } => {
            let data = client
                .graphql(
                    queries::RELEASE_DELETED_BLOBS_QUERY,
                    Some("releaseDeletedBlobs"),
                    json!({ "workspaceId": workspace_id }),
                )
                .await?;
            print_json_pretty(&data)
        }
        BlobCommand::AbortUpload {
            workspace_id,
            key,
            upload_id,
        } => {
            let data = client
                .graphql(
                    queries::ABORT_BLOB_UPLOAD_QUERY,
                    Some("abortBlobUpload"),
                    json!({
                        "workspaceId": workspace_id,
                        "key": key,
                        "uploadId": upload_id,
                    }),
                )
                .await?;
            print_json_pretty(&data)
        }
        BlobCommand::Delete {
            workspace_id,
            key,
            permanently,
        } => {
            let data = client
                .graphql(
                    queries::DELETE_BLOB_QUERY,
                    Some("deleteBlob"),
                    json!({
                        "workspaceId": workspace_id,
                        "key": key,
                        "permanently": permanently,
                    }),
                )
                .await?;
            print_json_pretty(&data)
        }
    }
}

async fn handle_blob_upload(args: BlobUploadArgs, client: &AffineClient) -> Result<()> {
    let metadata = tokio::fs::metadata(&args.file)
        .await
        .with_context(|| format!("failed to stat upload file {}", args.file.display()))?;
    let size = metadata.len();
    let mime = args.mime.clone().unwrap_or_else(|| {
        mime_guess::from_path(&args.file)
            .first_or_octet_stream()
            .to_string()
    });

    let file_name_default = args
        .file
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned);
    let key = args
        .key
        .clone()
        .or(file_name_default)
        .ok_or_else(|| anyhow!("unable to derive a blob key; pass --key"))?;

    let mode = resolve_upload_mode(&args.mode, size);

    if matches!(mode, BlobUploadMode::Graphql) {
        let data = client
            .graphql_upload(
                queries::SET_BLOB_QUERY,
                "setBlob",
                json!({ "workspaceId": args.workspace_id }),
                "blob",
                UploadFile {
                    path: &args.file,
                    name: Some(&key),
                    mime: Some(&mime),
                },
            )
            .await?;
        return print_json_pretty(&data);
    }

    // Everything below asks the server for an upload plan. For PRESIGNED it hands us
    // a single URL; for MULTIPART it gives us a part size and we request presigned
    // URLs per part.
    let init = client
        .graphql(
            queries::CREATE_BLOB_UPLOAD_QUERY,
            Some("createBlobUpload"),
            json!({
                "workspaceId": args.workspace_id,
                "key": key,
                "mime": mime,
                "size": size as i64,
            }),
        )
        .await?;
    let init = init
        .get("createBlobUpload")
        .cloned()
        .ok_or_else(|| anyhow!("createBlobUpload returned no payload"))?;

    if init
        .get("alreadyUploaded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return print_json_pretty(&json!({
            "key": init.get("blobKey").cloned().unwrap_or(Value::String(key)),
            "alreadyUploaded": true,
        }));
    }

    let method = init
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("createBlobUpload response missing `method`"))?;

    // The server can downgrade a client-requested multipart/presigned upload back to
    // GRAPHQL when the backend is not configured for object storage. Fall back for
    // `auto`, but surface an error if the caller explicitly asked for a different path.
    if method == "GRAPHQL" {
        if matches!(mode, BlobUploadMode::Presigned | BlobUploadMode::Multipart) {
            bail!(
                "server responded with upload method GRAPHQL; rerun with `--mode graphql` or `auto`"
            );
        }
        let data = client
            .graphql_upload(
                queries::SET_BLOB_QUERY,
                "setBlob",
                json!({ "workspaceId": args.workspace_id }),
                "blob",
                UploadFile {
                    path: &args.file,
                    name: Some(&key),
                    mime: Some(&mime),
                },
            )
            .await?;
        return print_json_pretty(&data);
    }

    let bytes = tokio::fs::read(&args.file)
        .await
        .with_context(|| format!("failed to read upload file {}", args.file.display()))?;
    let blob_key = init
        .get("blobKey")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| key.clone());

    let completion = match (method, &mode) {
        ("MULTIPART", _) | (_, BlobUploadMode::Multipart) => {
            upload_multipart(client, &args.workspace_id, &blob_key, &init, bytes).await?
        }
        _ => upload_presigned(client, &args.workspace_id, &blob_key, &init, bytes).await?,
    };
    print_json_pretty(&completion)
}

fn resolve_upload_mode(requested: &BlobUploadMode, size: u64) -> BlobUploadMode {
    match requested {
        BlobUploadMode::Auto => {
            if size < LARGE_BLOB_BYTES {
                BlobUploadMode::Graphql
            } else {
                BlobUploadMode::Presigned
            }
        }
        other => other.clone(),
    }
}

async fn upload_presigned(
    client: &AffineClient,
    workspace_id: &str,
    key: &str,
    init: &Value,
    bytes: Vec<u8>,
) -> Result<Value> {
    let url = init
        .get("uploadUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("createBlobUpload/PRESIGNED response missing uploadUrl"))?;
    let headers = init.get("headers").and_then(Value::as_object);
    let outcome = client.put_presigned(url, bytes, headers).await?;

    let complete = client
        .graphql(
            queries::COMPLETE_BLOB_UPLOAD_QUERY,
            Some("completeBlobUpload"),
            json!({
                "workspaceId": workspace_id,
                "key": key,
                "uploadId": init.get("uploadId").cloned().unwrap_or(Value::Null),
                "parts": Value::Null,
            }),
        )
        .await?;

    Ok(json!({
        "mode": "presigned",
        "key": key,
        "presignedStatus": outcome.status.as_u16(),
        "etag": outcome.etag,
        "complete": complete,
    }))
}

async fn upload_multipart(
    client: &AffineClient,
    workspace_id: &str,
    key: &str,
    init: &Value,
    bytes: Vec<u8>,
) -> Result<Value> {
    let upload_id = init
        .get("uploadId")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("createBlobUpload/MULTIPART missing uploadId"))?
        .to_owned();

    // Default to a reasonable part size when the server doesn't pin one.
    let part_size = init
        .get("partSize")
        .and_then(Value::as_u64)
        .unwrap_or(8 * 1024 * 1024) as usize;
    if part_size == 0 {
        bail!("server returned partSize=0");
    }

    // Skip parts that an earlier run already uploaded.
    let mut already_uploaded = std::collections::HashMap::new();
    if let Some(parts) = init.get("uploadedParts").and_then(Value::as_array) {
        for part in parts {
            if let (Some(n), Some(e)) = (
                part.get("partNumber").and_then(Value::as_i64),
                part.get("etag").and_then(Value::as_str),
            ) {
                already_uploaded.insert(n, e.to_owned());
            }
        }
    }

    let mut completed_parts = Vec::new();
    let total_parts = bytes.len().div_ceil(part_size);
    for part_number_zero_based in 0..total_parts {
        let part_number = (part_number_zero_based + 1) as i64;
        let start = part_number_zero_based * part_size;
        let end = usize::min(start + part_size, bytes.len());
        let chunk = bytes[start..end].to_vec();

        if let Some(etag) = already_uploaded.get(&part_number) {
            completed_parts.push(json!({ "partNumber": part_number, "etag": etag }));
            continue;
        }

        let part_url = client
            .graphql(
                queries::BLOB_UPLOAD_PART_URL_QUERY,
                Some("blobUploadPartUrl"),
                json!({
                    "workspaceId": workspace_id,
                    "key": key,
                    "uploadId": upload_id,
                    "partNumber": part_number,
                }),
            )
            .await?;
        let part = part_url
            .get("workspace")
            .and_then(|w| w.get("blobUploadPartUrl"))
            .ok_or_else(|| anyhow!("blobUploadPartUrl returned no payload"))?;
        let url = part
            .get("uploadUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("blobUploadPartUrl missing uploadUrl"))?;
        let headers = part.get("headers").and_then(Value::as_object);

        let outcome = client.put_presigned(url, chunk, headers).await?;
        let etag = outcome
            .etag
            .ok_or_else(|| anyhow!("presigned PUT returned no ETag; cannot complete multipart"))?;
        completed_parts.push(json!({ "partNumber": part_number, "etag": etag }));
    }

    let complete = client
        .graphql(
            queries::COMPLETE_BLOB_UPLOAD_QUERY,
            Some("completeBlobUpload"),
            json!({
                "workspaceId": workspace_id,
                "key": key,
                "uploadId": upload_id,
                "parts": completed_parts,
            }),
        )
        .await?;

    Ok(json!({
        "mode": "multipart",
        "key": key,
        "uploadId": upload_id,
        "parts": total_parts,
        "complete": complete,
    }))
}

async fn build_client(
    cli: &CliContext,
    config_path: &Path,
    config: &mut ConfigFile,
) -> Result<AffineClient> {
    if ensure_fresh_native_session(cli, config).await? {
        config.save(config_path)?;
    }

    let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
    let auth = resolved_auth(cli, config);
    if matches!(auth, AuthState::None) {
        bail!("no authentication configured; pass --token or run `affine-cli auth login` first");
    }

    AffineClient::new(server, cli.client_version.clone(), auth)
}

/// After a native-session login, trade the response's one-time `exchangeCode` for a
/// bearer access/refresh token pair and store it in `config`. No-op unless `--native`
/// was passed and the server actually returned an `exchangeCode` (only native-tagged
/// sign-in/magic-link requests get one).
async fn establish_native_session(
    client: &AffineClient,
    config: &mut ConfigFile,
    native: bool,
    response_body: &Value,
) -> Result<bool> {
    if !native {
        return Ok(false);
    }
    let Some(code) = response_body.get("exchangeCode").and_then(Value::as_str) else {
        return Ok(false);
    };

    let token_pair = client.exchange_session(code).await?;
    apply_token_pair(config, &token_pair)?;
    Ok(true)
}

/// Refresh the stored native access token if it's missing or about to expire.
/// Returns `true` if `config` was updated (caller should persist it). A `--token`
/// override always takes precedence, so refreshing is skipped in that case.
async fn ensure_fresh_native_session(cli: &CliContext, config: &mut ConfigFile) -> Result<bool> {
    if cli.token.is_some() {
        return Ok(false);
    }
    let Some(refresh_token) = config.refresh_token.clone() else {
        return Ok(false);
    };

    const EXPIRY_BUFFER_SECS: u64 = 30;
    let still_fresh = config
        .access_token
        .is_some()
        .then(|| config.access_token_expires_at.unwrap_or(0))
        .is_some_and(|expires_at| expires_at > now_unix() + EXPIRY_BUFFER_SECS);
    if still_fresh {
        return Ok(false);
    }

    let server = resolve_server(cli.server.as_deref(), config.server.as_deref())?;
    let client = AffineClient::new(server, cli.client_version.clone(), AuthState::None)?;
    let token_pair = client.refresh_session(&refresh_token).await?;
    apply_token_pair(config, &token_pair)?;
    Ok(true)
}

fn apply_token_pair(config: &mut ConfigFile, token_pair: &Value) -> Result<()> {
    let access_token = token_pair
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("session response missing accessToken"))?;
    let refresh_token = token_pair
        .get("refreshToken")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("session response missing refreshToken"))?;
    let expires_in = token_pair
        .get("expiresIn")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow!("session response missing expiresIn"))?;

    config.access_token = Some(access_token.to_owned());
    config.refresh_token = Some(refresh_token.to_owned());
    config.access_token_expires_at = Some(now_unix() + expires_in);
    config.cookies.clear();
    Ok(())
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn resolved_auth(cli: &CliContext, config: &ConfigFile) -> AuthState {
    if let Some(token) = &cli.token {
        AuthState::Bearer(token.clone())
    } else if let Some(access_token) = &config.access_token {
        AuthState::Bearer(access_token.clone())
    } else if !config.cookies.is_empty() {
        AuthState::Cookies(config.cookies.clone())
    } else {
        AuthState::None
    }
}

fn resolve_server(cli_server: Option<&str>, config_server: Option<&str>) -> Result<String> {
    cli_server
        .or(config_server)
        .map(str::to_owned)
        .ok_or_else(|| {
            anyhow!("no AFFiNE server configured; pass --server or run `affine-cli auth login`")
        })
}

fn parse_optional_json_object(raw: Option<&str>) -> Result<Map<String, Value>> {
    let Some(raw) = raw else {
        return Ok(Map::new());
    };

    let value: Value = serde_json::from_str(raw).context("failed to parse --variables JSON")?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("--variables must be a JSON object"))
}

fn maybe_insert_bool(target: &mut Map<String, Value>, key: &str, value: Option<bool>) {
    if let Some(value) = value {
        target.insert(key.to_owned(), Value::Bool(value));
    }
}

fn print_json_pretty(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Print a compact table of doc edges. Works with both `data.workspace.X.edges`
/// and flat `workspace.X.edges` structures.
fn print_doc_table(value: &Value) -> Result<()> {
    // Find edges regardless of nesting
    let edges = value
        .get("data")
        .and_then(|d| d.get("workspace"))
        .or_else(|| value.get("workspace"))
        .and_then(|w| {
            w.get("docs")
                .or_else(|| w.get("recentlyUpdatedDocs"))
                .or_else(|| w.get("publicDocs"))
                .or_else(|| w.get("searchDocs"))
        })
        .and_then(|d| d.get("edges"))
        .and_then(|e| e.as_array());

    let nodes: Vec<&Value> = match edges {
        Some(edges) => edges.iter().filter_map(|e| e.get("node")).collect(),
        None => {
            let arr = value
                .get("data")
                .and_then(|d| d.get("workspace"))
                .or_else(|| value.get("workspace"))
                .and_then(|w| w.get("searchDocs"))
                .and_then(|e| e.as_array());
            match arr {
                Some(items) => items.iter().collect(),
                None => return Ok(()),
            }
        }
    };

    if nodes.is_empty() {
        println!("(no docs)");
        return Ok(());
    }

    // Compute column widths
    let id_w = nodes
        .iter()
        .map(|n| n.get("id").and_then(Value::as_str).unwrap_or("").len())
        .max()
        .unwrap_or(4)
        .clamp(8, 24);
    let title_w = nodes
        .iter()
        .map(|n| {
            n.get("title")
                .and_then(Value::as_str)
                .map(|s| s.trim().len())
                .unwrap_or(0)
        })
        .max()
        .unwrap_or(5)
        .clamp(10, 60);
    let summary_w = nodes
        .iter()
        .map(|n| {
            n.get("summary")
                .and_then(Value::as_str)
                .map(|s| s.trim().len())
                .unwrap_or(0)
        })
        .max()
        .unwrap_or(7)
        .clamp(8, 80);
    let updated_w = nodes
        .iter()
        .map(|n| {
            n.get("updatedAt")
                .and_then(Value::as_str)
                .unwrap_or("")
                .len()
        })
        .max()
        .unwrap_or(7)
        .clamp(10, 20);

    let sep = format!(
        "{}{}{}{}",
        "-".repeat(id_w + 2),
        "+".to_string() + &"-".repeat(title_w + 2),
        "+".to_string() + &"-".repeat(summary_w + 2),
        "+".to_string() + &"-".repeat(updated_w + 2),
    );

    let header = format!(
        " {} | {} | {} | {} ",
        pad_or_trunc("ID", id_w),
        pad_or_trunc("Title", title_w),
        pad_or_trunc("Summary", summary_w),
        pad_or_trunc("Updated", updated_w),
    );

    println!("{sep}");
    println!("{header}");
    println!("{sep}");

    for node in &nodes {
        let id = node.get("id").and_then(Value::as_str).unwrap_or("");
        let title = node
            .get("title")
            .and_then(Value::as_str)
            .map(|s| s.trim())
            .unwrap_or("");
        let summary = node
            .get("summary")
            .and_then(Value::as_str)
            .map(|s| s.trim())
            .unwrap_or("");
        let updated = node.get("updatedAt").and_then(Value::as_str).unwrap_or("");

        println!(
            " {} | {} | {} | {} ",
            pad_or_trunc(id, id_w),
            pad_or_trunc(title, title_w),
            pad_or_trunc(summary, summary_w),
            pad_or_trunc(updated, updated_w),
        );
    }

    println!("{sep}");
    let total = value
        .get("data")
        .and_then(|d| d.get("workspace"))
        .or_else(|| value.get("workspace"))
        .and_then(|w| w.get("docs").or_else(|| w.get("recentlyUpdatedDocs")))
        .and_then(|d| d.get("totalCount"))
        .and_then(Value::as_i64)
        .map(|t| format!("{} total", t))
        .unwrap_or_else(|| format!("{} rows", nodes.len()));
    println!(" {} ", total);

    Ok(())
}

/// Right-pad or truncate a string to the given width.
fn pad_or_trunc(s: &str, width: usize) -> String {
    if s.len() > width {
        let mut truncated: String = s.chars().take(width.saturating_sub(1)).collect();
        truncated.push('…');
        truncated
    } else {
        format!("{:<width$}", s, width = width)
    }
}

fn urlencoding_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_keys_may_start_with_a_hyphen() {
        let key = "-N8vit85IfD4z9x__LQG-BVXzZL6kKTaUDfwMbx5-PY=";
        for args in [
            vec!["affine-cli", "blob", "download", "ws", key, "--output", "f"],
            vec!["affine-cli", "blob", "head", "ws", key],
            vec!["affine-cli", "blob", "delete", "ws", key, "--permanently"],
            vec![
                "affine-cli",
                "blob",
                "abort-upload",
                "ws",
                key,
                "--upload-id",
                "u",
            ],
        ] {
            let cli = Cli::try_parse_from(&args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
            let parsed = match cli.command {
                Command::Blob(command) => match command {
                    BlobCommand::Download { key, .. }
                    | BlobCommand::Head { key, .. }
                    | BlobCommand::Delete { key, .. }
                    | BlobCommand::AbortUpload { key, .. } => key,
                    other => panic!("unexpected {other:?}"),
                },
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(parsed, key);
        }
    }

    #[test]
    fn search_hits_map_without_projection_fields() {
        // Blocks indexed before 0.27 have no unitId/sourceHash; the mapping must not need them.
        let data = json!({ "workspace": { "aggregate": { "buckets": [
            { "key": "docA", "hits": { "nodes": [{
                "fields": { "blockId": ["b1"], "flavour": ["affine:page"], "content": ["Synapse"], "updatedAt": ["2026-06-18T09:13:52.000Z"] },
                "highlights": { "content": ["<b>Synapse</b>"] }
            }] } },
            { "key": "docB", "hits": { "nodes": [{
                "fields": { "blockId": ["b2"], "flavour": ["affine:paragraph"], "content": ["about Synapse"] },
                "highlights": null
            }] } },
            { "key": "docC", "hits": { "nodes": [] } }
        ] } } });
        let docs = search_docs_from_aggregate(&data);
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0]["title"], "Synapse");
        assert_eq!(docs[0]["highlight"], "<b>Synapse</b>");
        assert_eq!(docs[1]["docId"], "docB");
        assert!(docs[1]["title"].is_null() && docs[1]["highlight"].is_null());
    }
}
