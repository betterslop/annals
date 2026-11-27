use std::fs;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use clap::builder::{PossibleValuesParser, RangedU64ValueParser, TypedValueParser};
use clap::{Args, Parser, Subcommand};
use serde_json::json;

use crate::app;
use crate::live::tui;
use annals::collect;
use annals::config::Config;
use annals::ingest::{self, Roots};
use annals::models::{Provider, SearchFilters, SessionRecord};
use annals::providers::opencode;
use annals::sessions;
use annals::store::Store;
use annals::util::{
    current_repo, list_title, mark_matches, normalize_path, parse_datetime, parse_store_query, prompt_confirm,
    relative_age, render_command, resume_plan, truncate_for_display, use_color, watch_id, which,
};
use bs_tui_common::query::Filter;

const EXAMPLES: &str = "\
Examples:
  annals search \"auth bug\"              Find sessions about a topic
  annals search redis --provider codex  Narrow to one tool
  annals list --path ~/src/app          Recent sessions in a repo
  annals show 79accec8                  Read a session (ID prefix is enough)
  annals resume 79accec8                Continue it in its original tool
  annals                                Watch Claude Code sessions live
  annals watch 79accec8                 Watch one session live
  annals tui                            Same as annals

The store updates before most commands. The TUI updates it in the background.";

#[derive(Debug, Parser)]
#[command(
    name = "annals",
    version,
    about = "Local-first search across Claude Code, Codex, Pi, and OpenCode session history",
    after_help = EXAMPLES
)]
struct Cli {
    /// Projects folder for the live view (default $CLAUDE_CONFIG_DIR/projects, else ~/.claude/projects)
    #[arg(long, value_name = "DIR")]
    root: Option<PathBuf>,
    /// Live view: open the list with this filter (same syntax as `/`), typing off
    #[arg(long, value_name = "QUERY")]
    filter: Option<String>,
    /// Live view: show this many of the newest subagents per session, 0 for all (running ones always show)
    #[arg(long, default_value_t = tui::LIMIT, value_name = "N")]
    limit: usize,
    /// With no command, annals opens the tree.
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Read new and changed session files into the store
    Reindex(ReindexArgs),
    /// List recent sessions, newest first
    List(QueryArgs),
    /// Search titles, prompts, transcripts, and paths by keyword
    Search(SearchArgs),
    /// Print a session's metadata and transcript
    Show(ShowArgs),
    /// Resume a session in its original tool (Claude Code, Codex, Pi, or OpenCode)
    Resume(ResumeArgs),
    /// Export a session as markdown, text, or JSON
    Export(ExportArgs),
    /// Dump full sessions (content, tool calls, model, token usage) as JSONL
    Collect(CollectArgs),
    /// Check provider paths, CLIs, and the store
    Doctor,
    /// Print the config, store, and provider paths in use
    Paths,
    /// Watch one Claude Code session live
    Watch(WatchArgs),
    /// Open the tree (same as no command)
    Tui,
}

#[derive(Debug, Args)]
struct ReindexArgs {
    /// Rebuild from scratch. Sessions whose source files no longer exist
    /// (e.g. removed by Claude Code's 30-day cleanup) are dropped
    #[arg(long)]
    full: bool,
}

#[derive(Debug, Args, Clone)]
struct QueryArgs {
    /// Only sessions from this tool
    #[arg(long, value_parser = provider_parser(), ignore_case = true)]
    provider: Option<Provider>,
    /// Only sessions whose working directory or repo root starts with this path
    #[arg(long)]
    path: Option<String>,
    /// Only sessions updated on or after this date (YYYY-MM-DD or RFC 3339)
    #[arg(long)]
    since: Option<String>,
    /// Maximum number of results [default: search.default_limit in config, 25]
    #[arg(long, value_parser = RangedU64ValueParser::<usize>::new().range(1..=10_000))]
    limit: Option<usize>,
}

#[derive(Debug, Args)]
struct SearchArgs {
    /// Search query (words, "text", /regex/, -not, OR, provider: project: title: model: state:)
    query: String,
    #[command(flatten)]
    filters: QueryArgs,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Session ID or unique prefix (e.g. claude:79accec8 or 79accec8)
    id: String,
    /// Omit the "Transcript" heading before the transcript
    #[arg(long)]
    raw: bool,
}

#[derive(Debug, Args)]
struct ResumeArgs {
    /// Session ID or unique prefix
    id: String,
    /// Run the resume command without asking for confirmation
    #[arg(long)]
    yes: bool,
    /// Print the resume command without running it
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct WatchArgs {
    /// Session ID or unique prefix of a Claude Code session
    id: String,
}

#[derive(Debug, Args)]
struct CollectArgs {
    /// Directory to write one JSONL file per session into
    #[arg(short, long)]
    output: PathBuf,
    /// Only this session (ID or unique prefix); repeat to pick several
    #[arg(long = "session")]
    sessions: Vec<String>,
    #[command(flatten)]
    filters: QueryArgs,
    /// List the sessions that would be collected, then stop
    #[arg(long)]
    dry_run: bool,
    /// Skip the confirmation prompt
    #[arg(long)]
    yes: bool,
}

#[derive(Debug, Args)]
struct ExportArgs {
    /// Session ID or unique prefix
    id: String,
    /// Output format
    #[arg(long, default_value = "markdown", value_parser = ["markdown", "md", "text", "json"])]
    format: String,
    /// Write to this file instead of stdout
    #[arg(short, long)]
    output: Option<PathBuf>,
}

fn provider_parser() -> impl TypedValueParser<Value = Provider> {
    PossibleValuesParser::new(["claude", "codex", "pi", "opencode"])
        .map(|value| value.parse().expect("possible values are valid providers"))
}

/// Parse the command line and run the command
pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load()?;

    let opts = app::LiveOptions {
        root: cli.root,
        filter: cli.filter,
        limit: cli.limit,
        pin: None,
    };
    let Some(command) = cli.command else {
        return run_tui(&config, &opts);
    };

    match command {
        Commands::Reindex(args) => {
            if args.full {
                remove_store()?;
            }
            let mut store = Store::open(&Config::store_path())?;
            let read = ingest::catch_up(&mut store, &Roots::from_config(&config))?;
            eprintln!("reindex complete: read {read} files");
        }
        Commands::List(args) => {
            let filters = build_filters(&args, &config)?;
            let sessions = sessions::list(&open_store(&config)?, &filters)?;
            print_sessions(&sessions);
        }
        Commands::Search(args) => {
            let filters = build_filters(&args.filters, &config)?;
            let current_repo = current_repo(&config);
            let hits = sessions::search(&open_store(&config)?, &args.query, &filters, current_repo.as_deref())?;
            if hits.is_empty() {
                eprintln!("no sessions matched");
            } else {
                let filter = parse_store_query(&args.query).filter;
                let color = use_color();
                for hit in hits {
                    print_search_hit(&hit, filter.as_ref(), color);
                }
            }
        }
        Commands::Show(args) => {
            let session = sessions::resolve_with_transcript(&open_store(&config)?, &args.id)?;
            print_session_detail(&session.session);
            if args.raw {
                println!("\n{}", session.transcript_text);
            } else {
                println!("\nTranscript\n{}\n", session.transcript_text);
            }
        }
        Commands::Resume(args) => {
            let session = sessions::resolve(&open_store(&config)?, &args.id)?;
            let (cmd, cwd) = resume_plan(&session)?;
            let rendered = render_command(&cmd);
            println!("resume command: {rendered}");
            if let Some(cwd) = &cwd {
                println!("cwd: {cwd}");
            }
            if args.dry_run {
                return Ok(());
            }
            if !args.yes && !prompt_confirm("Execute resume command?")? {
                eprintln!("resume cancelled");
                return Ok(());
            }

            let mut command = Command::new(&cmd[0]);
            command.args(&cmd[1..]);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let status = command.status()?;
            if !status.success() {
                return Err(anyhow!("resume command failed with status {status}"));
            }
        }
        Commands::Export(args) => {
            let session = sessions::resolve_with_transcript(&open_store(&config)?, &args.id)?;
            let output = export_session(&session, &args.format)?;
            if let Some(path) = args.output {
                fs::write(&path, output)?;
                eprintln!("wrote {}", path.display());
            } else {
                print!("{output}");
            }
        }
        Commands::Collect(args) => collect(&config, &open_store(&config)?, &args)?,
        Commands::Doctor => print_doctor(&config, &open_store(&config)?)?,
        Commands::Paths => print_paths(&config),
        Commands::Watch(args) => {
            let session = sessions::resolve(&open_store(&config)?, &args.id)?;
            if session.provider != Provider::Claude {
                return Err(anyhow!(
                    "can only watch Claude Code sessions; {} is a {} session",
                    session.id,
                    session.provider
                ));
            }
            let opts = app::LiveOptions {
                filter: Some(format!("session:{}", watch_id(&session))),
                pin: Some(PathBuf::from(&session.source_path)),
                ..opts
            };
            return run_tui(&config, &opts);
        }
        Commands::Tui => return run_tui(&config, &opts),
    }

    Ok(())
}

/// Open the store after it reads the session files that are new or changed
fn open_store(config: &Config) -> Result<Store> {
    let mut store = Store::open(&Config::store_path())?;
    ingest::catch_up(&mut store, &Roots::from_config(config))?;
    Ok(store)
}

/// Open the TUI, then resume the session the user picked, if any
fn run_tui(config: &Config, opts: &app::LiveOptions) -> Result<()> {
    if let app::AppAction::Resume(session) = app::run(config, opts)? {
        resume(&session)?;
    }
    Ok(())
}

/// Run the resume command of `session` after the terminal is restored
fn resume(session: &SessionRecord) -> Result<()> {
    let (command, cwd) = resume_plan(session)?;
    println!("resume command: {}", render_command(&command));
    if let Some(cwd) = &cwd {
        println!("cwd: {cwd}");
    }
    if !prompt_confirm("Execute resume command?")? {
        eprintln!("resume cancelled");
        return Ok(());
    }
    let mut process = Command::new(&command[0]);
    process.args(&command[1..]);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    let status = process.status()?;
    if !status.success() {
        anyhow::bail!("resume command failed with status {status}");
    }
    Ok(())
}

/// Dump the chosen sessions of the store as JSONL files
fn collect(config: &Config, store: &Store, args: &CollectArgs) -> Result<()> {
    let mut sessions = if args.sessions.is_empty() {
        let mut filters = build_filters(&args.filters, config)?;
        filters.limit = args.filters.limit.unwrap_or(10_000);
        // Filter by provider in the query so --limit counts only collectable sessions.
        let mut found = Vec::new();
        let enabled = [
            (Provider::Claude, config.providers.claude.enabled),
            (Provider::Codex, config.providers.codex.enabled),
            (Provider::OpenCode, config.providers.opencode.enabled),
        ];
        for (provider, enabled) in enabled {
            if enabled && args.filters.provider.is_none_or(|wanted| wanted == provider) {
                filters.provider = Some(provider);
                found.extend(sessions::list(store, &filters)?);
            }
        }
        found.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        found.truncate(filters.limit);
        found
    } else {
        args.sessions
            .iter()
            .map(|id| sessions::resolve(store, id))
            .collect::<Result<_>>()?
    };
    sessions.retain(|session| match session.provider {
        Provider::Claude => config.providers.claude.enabled,
        Provider::Codex => config.providers.codex.enabled,
        Provider::OpenCode => config.providers.opencode.enabled,
        _ => false,
    });
    if sessions.is_empty() {
        eprintln!("no Claude, Codex, or OpenCode sessions matched");
        return Ok(());
    }
    print_sessions(&sessions);
    if args.dry_run {
        return Ok(());
    }
    let prompt = format!(
        "\nCollect {} sessions into {}? This copies full content, including tool output. \
         Common secrets are redacted, but review the files before sharing them.",
        sessions.len(),
        args.output.display()
    );
    if !args.yes {
        if !std::io::stdin().is_terminal() {
            return Err(anyhow!("refusing to collect without confirmation; pass --yes"));
        }
        if !prompt_confirm(&prompt)? {
            eprintln!("collect cancelled");
            return Ok(());
        }
    }

    fs::create_dir_all(&args.output)?;
    let mut records = 0;
    for session in &sessions {
        let path = args.output.join(collect::output_file_name(
            session.provider,
            &session.provider_session_id,
        ));
        let opencode_source = (session.provider == Provider::OpenCode)
            .then(|| opencode::split_source(&session.source_path))
            .flatten();
        let source = match &opencode_source {
            Some((db, _)) => db.as_path(),
            None => std::path::Path::new(&session.source_path),
        };
        if !source.exists() {
            eprintln!("skipped {}: source file is gone", session.id);
            continue;
        }
        if fs::canonicalize(&path).is_ok_and(|dest| Some(dest) == fs::canonicalize(source).ok()) {
            return Err(anyhow!(
                "output file {} is the session's own source file",
                path.display()
            ));
        }
        let mut out = std::io::BufWriter::new(fs::File::create(&path)?);
        records += if opencode_source.is_some() {
            collect::collect_opencode(&session.provider_session_id, source, &mut out)?
        } else {
            collect::collect_file(session.provider, &session.provider_session_id, source, &mut out)?
        };
        out.flush()?;
    }
    eprintln!(
        "collected {records} records from {} sessions into {}",
        sessions.len(),
        args.output.display()
    );
    Ok(())
}

/// Delete the store and its SQLite side files, so the next open rebuilds it
fn remove_store() -> Result<()> {
    let path = Config::store_path();
    for suffix in ["", "-wal", "-shm"] {
        let file = PathBuf::from(format!("{}{suffix}", path.display()));
        if file.exists() {
            fs::remove_file(&file).with_context(|| format!("remove {}", file.display()))?;
        }
    }
    Ok(())
}

fn build_filters(args: &QueryArgs, config: &Config) -> Result<SearchFilters> {
    Ok(SearchFilters {
        provider: args.provider,
        path_prefix: args.path.clone().map(|path| {
            if path.starts_with('~') {
                normalize_path(&annals::util::expand_tilde(&path))
            } else {
                path
            }
        }),
        since: match args.since.as_deref() {
            Some(value) => {
                Some(parse_datetime(value).ok_or_else(|| {
                    anyhow!("invalid --since value '{value}': expected RFC3339 timestamp or YYYY-MM-DD")
                })?)
            }
            None => None,
        },
        limit: args.limit.unwrap_or(config.search.default_limit).max(1),
    })
}

fn print_sessions(sessions: &[SessionRecord]) {
    if sessions.is_empty() {
        eprintln!("no sessions found");
        return;
    }
    for session in sessions {
        print_session_row(session, None, None);
    }
}

fn print_session_row(session: &SessionRecord, match_source: Option<&str>, score: Option<i64>) {
    let title = session
        .title
        .as_deref()
        .map(|value| truncate_for_display(value, 72))
        .unwrap_or_else(|| session.preview_text.clone());
    let cwd = session.cwd.as_deref().unwrap_or("-");
    let mut suffix = String::new();
    if let Some(source) = match_source {
        suffix.push_str(&format!(" match={source}"));
    }
    if let Some(score) = score {
        suffix.push_str(&format!(" score={score}"));
    }
    println!(
        "{}  {:<6}  {:<38}  {:<72}{}",
        relative_age(session.updated_at),
        session.provider,
        session.provider_session_id,
        title,
        suffix
    );
    println!("  cwd={}  preview={}", cwd, session.preview_text);
}

fn print_search_hit(hit: &annals::models::SearchHit, filter: Option<&Filter>, color: bool) {
    let mark = |text: &str| mark_matches(text, filter, color);
    let title = mark(&list_title(&hit.session));
    let cwd = hit.session.cwd.as_deref().unwrap_or("-");
    println!(
        "{}  {:<6}  {:<38}  {} match={} score={}",
        relative_age(hit.session.updated_at),
        hit.session.provider,
        hit.session.provider_session_id,
        title,
        hit.match_source,
        hit.score
    );
    println!("  cwd={}  preview={}", mark(cwd), mark(&hit.session.preview_text));
    println!("  hit[{}]: {}", hit.match_source, mark(&hit.match_snippet));
}

fn print_session_detail(session: &SessionRecord) {
    println!("ID: {}", session.id);
    println!("Provider: {}", session.provider);
    println!("Provider Session ID: {}", session.provider_session_id);
    println!("Title: {}", session.title.as_deref().unwrap_or("-"));
    println!("Summary: {}", session.summary.as_deref().unwrap_or("-"));
    println!("CWD: {}", session.cwd.as_deref().unwrap_or("-"));
    println!("Repo Root: {}", session.repo_root.as_deref().unwrap_or("-"));
    println!(
        "Created: {}",
        session
            .created_at
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "-".to_string())
    );
    println!(
        "Updated: {}",
        session
            .updated_at
            .map(|value| value.to_rfc3339())
            .unwrap_or_else(|| "-".to_string())
    );
    println!("Messages: {}", session.message_count.unwrap_or_default());
    println!("Source Path: {}", session.source_path);
}

fn export_session(session: &annals::models::SessionWithTranscript, format: &str) -> Result<String> {
    match format {
        "text" => Ok(format!(
            "{}\n\n{}\n",
            session
                .session
                .title
                .clone()
                .unwrap_or_else(|| session.session.id.clone()),
            session.transcript_text
        )),
        "markdown" | "md" => Ok(format!(
            "# {}\n\n- Provider: {}\n- Session ID: {}\n- CWD: {}\n- Updated At: {}\n\n## Preview\n\n{}\n\n## Transcript\n\n```\n{}\n```\n",
            session
                .session
                .title
                .clone()
                .unwrap_or_else(|| session.session.id.clone()),
            session.session.provider,
            session.session.provider_session_id,
            session.session.cwd.as_deref().unwrap_or("-"),
            session
                .session
                .updated_at
                .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339())
                .unwrap_or_else(|| "-".to_string()),
            session.session.preview_text,
            session.transcript_text
        )),
        "json" => Ok(serde_json::to_string_pretty(&json!(session))?),
        other => Err(anyhow!("unsupported export format: {other}")),
    }
}

/// The providers annals reads, with the binary that resumes them
const PROVIDERS: [(Provider, &str); 4] = [
    (Provider::Claude, "claude"),
    (Provider::Codex, "codex"),
    (Provider::Pi, "pi"),
    (Provider::OpenCode, "opencode"),
];

/// The session folders, or the databases for OpenCode, that annals reads for `provider`
fn provider_roots(config: &Config, provider: Provider) -> Vec<PathBuf> {
    match provider {
        Provider::Claude => config.claude_paths(),
        Provider::Codex => config.codex_paths(),
        Provider::Pi => config.pi_paths(),
        Provider::OpenCode => config.opencode_paths(),
    }
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn print_doctor(config: &Config, store: &Store) -> Result<()> {
    let counts = store.session_counts()?;
    println!("Store: {}", Config::store_path().display());
    for (provider, binary) in PROVIDERS {
        println!("\nProvider: {provider}");
        println!(
            "  binary: {}",
            if which(binary).is_some() { "present" } else { "missing" }
        );
        println!("  roots: {}", join_paths(&provider_roots(config, provider)));
        println!(
            "  sessions stored: {}",
            counts.get(provider.as_str()).copied().unwrap_or_default()
        );
    }
    Ok(())
}

fn print_paths(config: &Config) {
    println!("Config: {}", Config::config_path().display());
    println!("Store: {}", Config::store_path().display());
    for (provider, _) in PROVIDERS {
        println!("{provider} roots: {}", join_paths(&provider_roots(config, provider)));
    }
    println!("Codex metadata home: {}", config.codex_home().display());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse `args` as if typed after `annals`
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("annals").chain(args.iter().copied()))
    }

    #[test]
    fn no_args_opens_the_tree_with_defaults() {
        let cli = parse(&[]).unwrap();
        assert!(cli.command.is_none());
        assert!(cli.root.is_none());
        assert!(cli.filter.is_none());
        assert_eq!(cli.limit, tui::LIMIT);
    }

    #[test]
    fn live_flags_parse() {
        let cli = parse(&["--limit", "0", "--filter", "state:working"]).unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.limit, 0);
        assert_eq!(cli.filter.as_deref(), Some("state:working"));
    }

    #[test]
    fn tui_subcommand_parses() {
        assert!(matches!(parse(&["tui"]).unwrap().command, Some(Commands::Tui)));
    }

    #[test]
    fn watch_subcommand_takes_an_id() {
        match parse(&["watch", "abc"]).unwrap().command {
            Some(Commands::Watch(args)) => assert_eq!(args.id, "abc"),
            other => panic!("expected watch, got {other:?}"),
        }
    }

    #[test]
    fn since_and_all_are_rejected() {
        assert!(parse(&["--since", "8h"]).is_err());
        assert!(parse(&["--all"]).is_err());
    }
}
