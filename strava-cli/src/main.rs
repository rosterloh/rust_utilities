mod client;
mod config;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use client::{StravaClient, has_scope};
use config::{ConfigFile, default_config_path};

const REDIRECT_URI: &str = "http://127.0.0.1:8080/callback";
const AUTHORIZE_URL: &str = "https://www.strava.com/oauth/authorize";

#[derive(Parser, Debug)]
#[command(
    name = "strava-cli",
    version,
    about = "CLI for browsing and exporting your own Strava activities"
)]
struct Cli {
    #[arg(long, env = "STRAVA_CLIENT_ID")]
    client_id: Option<String>,
    #[arg(long, env = "STRAVA_CLIENT_SECRET")]
    client_secret: Option<String>,
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    #[command(subcommand)]
    Auth(AuthCommand),
    #[command(subcommand)]
    Activity(ActivityCommand),
}

#[derive(Subcommand, Debug)]
enum AuthCommand {
    /// Print the Strava authorize URL, wait for the OAuth callback, and store tokens.
    Login,
    /// Show whether a token is stored and its expiry.
    Status,
    /// Remove stored tokens from the config file.
    Logout,
}

#[derive(Subcommand, Debug)]
enum ActivityCommand {
    /// List your own activities.
    List {
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        before: Option<String>,
        #[arg(long, default_value_t = 30)]
        per_page: u32,
        #[arg(long, default_value_t = 1)]
        page: u32,
        /// Print the raw activities JSON array instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show one activity as pretty-printed JSON.
    Show { id: u64 },
    /// Export one activity's JSON to a file, or stdout if no --output is given.
    Export {
        id: u64,
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = match &cli.config {
        Some(path) => path.clone(),
        None => default_config_path()?,
    };
    let config = ConfigFile::load(&config_path)?;

    // `auth status`/`auth logout` must work without API credentials; logout only
    // revokes on Strava when it has them.
    if matches!(cli.command, Command::Auth(AuthCommand::Status)) {
        auth_status(&config);
        return Ok(());
    }
    if matches!(cli.command, Command::Auth(AuthCommand::Logout)) {
        let client_id = cli.client_id.or_else(|| config.client_id.clone());
        let client_secret = cli.client_secret.or_else(|| config.client_secret.clone());
        auth_logout(&config, &config_path, client_id, client_secret).await?;
        return Ok(());
    }

    let client_id = cli
        .client_id
        .or_else(|| config.client_id.clone())
        .ok_or_else(|| anyhow::anyhow!("missing --client-id (or STRAVA_CLIENT_ID)"))?;
    let client_secret = cli
        .client_secret
        .or_else(|| config.client_secret.clone())
        .ok_or_else(|| anyhow::anyhow!("missing --client-secret (or STRAVA_CLIENT_SECRET)"))?;

    let mut config = config;
    config.client_id = Some(client_id.clone());
    config.client_secret = Some(client_secret.clone());

    let mut strava = StravaClient::new(config, client_id, client_secret);

    match cli.command {
        Command::Auth(AuthCommand::Login) => auth_login(&mut strava, &config_path).await?,
        Command::Auth(AuthCommand::Status) | Command::Auth(AuthCommand::Logout) => {
            unreachable!("handled above before credentials were resolved")
        }
        Command::Activity(ActivityCommand::List {
            after,
            before,
            per_page,
            page,
            json,
        }) => {
            activity_list(&mut strava, &config_path, after, before, per_page, page, json).await?
        }
        Command::Activity(ActivityCommand::Show { id }) => {
            activity_show(&mut strava, &config_path, id).await?
        }
        Command::Activity(ActivityCommand::Export { id, output }) => {
            activity_export(&mut strava, &config_path, id, output).await?
        }
    }

    Ok(())
}

async fn auth_login(strava: &mut StravaClient, config_path: &std::path::Path) -> Result<()> {
    let client_id = strava.config().client_id.clone().expect("set in main");
    let state = random_state()?;
    let authorize_url = format!(
        "{AUTHORIZE_URL}?client_id={client_id}&redirect_uri={REDIRECT_URI}\
         &response_type=code&scope=activity:read_all&state={state}"
    );
    println!("Open this URL in your browser to authorize strava-cli:\n{authorize_url}");

    let code = wait_for_oauth_callback(&state)?;
    let scope = strava.exchange_code(&code).await?;
    strava.config().save(config_path)?;

    println!("Logged in to Strava.");
    if let Some(scope) = scope
        && !has_scope(&scope, "activity:read_all")
    {
        eprintln!(
            "warning: Strava granted `{scope}` without activity:read_all; private activities will be \
             missing. Re-run `strava-cli auth login` and tick every box."
        );
    }
    Ok(())
}

/// 128-bit hex token from the OS CSPRNG for the OAuth `state` parameter.
fn random_state() -> Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("failed to read /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Value of `name` in a request path's query string. No percent-decoding: Strava's codes are hex.
fn query_param<'a>(path: &'a str, name: &str) -> Option<&'a str> {
    path.split_once('?')?
        .1
        .split('&')
        .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
}

/// Blocks on a single connection to the local redirect URI, checking `state` and reading
/// `code` from the request line, then responds with a static "close this tab" page.
fn wait_for_oauth_callback(state: &str) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:8080")
        .context("failed to bind local OAuth callback listener on 127.0.0.1:8080")?;
    let (mut stream, _) = listener.accept().context("failed to accept OAuth callback")?;

    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).context("failed to read OAuth callback request")?;
    let request = String::from_utf8_lossy(&buf[..n]);
    let request_line = request.lines().next().unwrap_or_default();

    let path = request_line.split_whitespace().nth(1).unwrap_or_default();
    if query_param(path, "state") != Some(state) {
        bail!("OAuth callback state did not match; re-run `strava-cli auth login`");
    }
    let code = query_param(path, "code")
        .ok_or_else(|| anyhow::anyhow!("OAuth callback did not include a code parameter"))?
        .to_string();

    let response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
        <html><body>You can close this tab and return to the terminal.</body></html>";
    let _ = stream.write_all(response.as_bytes());

    Ok(code)
}

fn auth_status(config: &ConfigFile) {
    match (&config.access_token, config.access_token_expires_at) {
        (Some(_), Some(expires_at)) => println!("Logged in. Token expires at unix time {expires_at}."),
        (Some(_), None) => println!("Logged in. Token has no known expiry."),
        (None, _) => println!("Not logged in. Run `strava-cli auth login`."),
    }
}

async fn auth_logout(
    config: &ConfigFile,
    config_path: &std::path::Path,
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<()> {
    let token = config
        .refresh_token
        .clone()
        .or_else(|| config.access_token.clone());
    match (token, client_id, client_secret) {
        (Some(token), Some(id), Some(secret)) => {
            // Keep local tokens on failure so the user can retry the revoke.
            StravaClient::new(config.clone(), id, secret)
                .revoke_token(&token)
                .await
                .context(
                    "local tokens kept; retry, or revoke at https://www.strava.com/settings/apps",
                )?;
        }
        (Some(_), _, _) => eprintln!(
            "warning: no client credentials, token not revoked on Strava; revoke it at \
             https://www.strava.com/settings/apps"
        ),
        (None, _, _) => {}
    }

    let mut config = config.clone();
    config.access_token = None;
    config.refresh_token = None;
    config.access_token_expires_at = None;
    config.client_secret = None;
    config.save(config_path)?;
    println!("Logged out.");
    Ok(())
}

/// Parses `--after`/`--before` as either a unix timestamp or `YYYY-MM-DD`.
fn parse_date_flag(value: &str) -> Result<i64> {
    if let Ok(timestamp) = value.parse::<i64>() {
        return Ok(timestamp);
    }
    let date = chrono_free_parse_ymd(value)
        .with_context(|| format!("invalid date `{value}`; expected epoch seconds or YYYY-MM-DD"))?;
    Ok(date)
}

/// Minimal YYYY-MM-DD -> unix seconds (UTC midnight) parser, avoiding a chrono dependency.
fn chrono_free_parse_ymd(value: &str) -> Result<i64> {
    let parts: Vec<&str> = value.split('-').collect();
    if parts.len() != 3 {
        bail!("expected YYYY-MM-DD");
    }
    let year: i64 = parts[0].parse().context("invalid year")?;
    let month: i64 = parts[1].parse().context("invalid month")?;
    let day: i64 = parts[2].parse().context("invalid day")?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        bail!("invalid date `{value}`");
    }

    // Days-from-civil algorithm (Howard Hinnant), UTC midnight.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Ok(days * 86_400)
}

async fn activity_list(
    strava: &mut StravaClient,
    config_path: &std::path::Path,
    after: Option<String>,
    before: Option<String>,
    per_page: u32,
    page: u32,
    json: bool,
) -> Result<()> {
    let after = after.map(|value| parse_date_flag(&value)).transpose()?;
    let before = before.map(|value| parse_date_flag(&value)).transpose()?;

    let activities = strava.list_activities(after, before, per_page, page).await?;
    strava.config().save(config_path)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&activities)?);
        return Ok(());
    }

    let items = activities.as_array().cloned().unwrap_or_default();
    println!("{:<12} {:<24} {:<10} {:<20} {:>10} {:>12}", "ID", "NAME", "TYPE", "START DATE", "DIST(m)", "MOVING(s)");
    for activity in items {
        println!(
            "{:<12} {:<24} {:<10} {:<20} {:>10} {:>12}",
            activity.get("id").and_then(|v| v.as_u64()).unwrap_or_default(),
            activity.get("name").and_then(|v| v.as_str()).unwrap_or_default(),
            activity.get("sport_type").and_then(|v| v.as_str()).unwrap_or_default(),
            activity.get("start_date").and_then(|v| v.as_str()).unwrap_or_default(),
            activity.get("distance").and_then(|v| v.as_f64()).unwrap_or_default(),
            activity.get("moving_time").and_then(|v| v.as_u64()).unwrap_or_default(),
        );
    }
    Ok(())
}

async fn activity_show(strava: &mut StravaClient, config_path: &std::path::Path, id: u64) -> Result<()> {
    let activity = strava.get_activity(id).await?;
    strava.config().save(config_path)?;
    println!("{}", serde_json::to_string_pretty(&activity)?);
    Ok(())
}

async fn activity_export(
    strava: &mut StravaClient,
    config_path: &std::path::Path,
    id: u64,
    output: Option<PathBuf>,
) -> Result<()> {
    let activity = strava.get_activity(id).await?;
    strava.config().save(config_path)?;
    let json = serde_json::to_string_pretty(&activity)?;

    match output {
        Some(path) => {
            std::fs::write(&path, json)
                .with_context(|| format!("failed to write export to {}", path.display()))?;
            println!("Wrote {}", path.display());
        }
        None => println!("{json}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{chrono_free_parse_ymd, query_param};

    #[test]
    fn query_param_matches_whole_names() {
        let path = "/callback?state=s1&xcode=bad&code=abc&scope=read";
        assert_eq!(query_param(path, "code"), Some("abc"));
        assert_eq!(query_param(path, "state"), Some("s1"));
        assert_eq!(query_param(path, "error"), None);
        assert_eq!(query_param("/callback", "code"), None);
    }

    #[test]
    fn parses_normal_date() {
        assert_eq!(chrono_free_parse_ymd("2024-06-15").unwrap(), 1_718_409_600);
    }

    #[test]
    fn parses_leap_year_feb_29() {
        assert_eq!(chrono_free_parse_ymd("2024-02-29").unwrap(), 1_709_164_800);
    }

    #[test]
    fn parses_century_boundary() {
        assert_eq!(chrono_free_parse_ymd("2000-01-01").unwrap(), 946_684_800);
    }
}
