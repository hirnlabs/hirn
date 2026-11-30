//! `hirn-data` — the agent- and human-facing command line over the data crate.
//!
//! Parsing and formatting live here. Every command calls a public `hirn-data`
//! API so the desktop app, an agent and the SDK share the same behaviour.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use hirn_data::api::{
    DoctorReport, FindQuery, LintReport, MoveReport, NewDocumentRequest, SetOutcome, SummaryReport,
    cat_file_at, read_file_range_at,
};
use hirn_data::backend::{DataBackend, infer_graph_query};
use hirn_data::types::DocPath;
use hirn_data::{Error as DataError, FileEventKind};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Parser)]
#[command(name = "hirn-data", version, about = "Query and edit a Hirn project")]
struct Cli {
    /// Project root. Defaults to the nearest ancestor containing `.hirn/`.
    #[arg(long, global = true)]
    project: Option<PathBuf>,
    /// Machine-readable output.
    #[arg(long, global = true)]
    json: bool,
    /// Log level for stderr diagnostics.
    #[arg(long, global = true, value_enum, default_value_t = LogLevel::Info)]
    log_level: LogLevel,
    /// Log format. Only `text` is supported in v1.
    #[arg(long, global = true, default_value = "text")]
    log_format: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Initialise a project and import its Markdown without rewriting it.
    Init(InitArgs),
    /// Read a line range from a Markdown file.
    Read(ReadArgs),
    /// Print a whole Markdown file.
    Cat(CatArgs),
    /// Create a document from a type schema.
    New(NewArgs),
    /// Search full text, properties, tags, types and paths.
    Find(FindArgs),
    /// Run a read-only SQL or openCypher query.
    Query(QueryArgs),
    /// Update frontmatter on selected documents.
    Set(SetArgs),
    /// Move one document and rewrite inbound links.
    Mv(MvArgs),
    /// Lint the project or selected paths.
    Lint(LintArgs),
    /// Show an operational summary.
    Summary,
    /// Rebuild derived indices from Markdown.
    Rebuild(RebuildArgs),
    /// Diagnose index drift and orphaned state.
    Doctor,
    /// Keep the project converged while running.
    Watch(WatchArgs),
}

#[derive(Debug, Args)]
struct InitArgs {
    /// Directory to initialise. Defaults to the project root.
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Create a type folder with an empty schema.
    #[arg(long = "type")]
    type_name: Option<String>,
}

#[derive(Debug, Args)]
struct ReadArgs {
    /// Document path.
    doc: String,
    /// Inclusive 1-based line range, e.g. `10:25` or `10:`.
    #[arg(long)]
    lines: Option<String>,
    /// Number of lines when `--lines` is not given.
    #[arg(long, default_value_t = 50)]
    limit: usize,
}

#[derive(Debug, Args)]
struct CatArgs {
    doc: String,
}

#[derive(Debug, Args)]
struct NewArgs {
    #[arg(long = "type")]
    type_name: String,
    #[arg(long)]
    file: Option<String>,
    #[arg(long = "var")]
    vars: Vec<String>,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    placeholders: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct SelectorArgs {
    /// Boolean full-text query.
    query: Option<String>,
    /// Tag that must be present. Repeatable.
    #[arg(long)]
    tag: Vec<String>,
    /// Type folder name.
    #[arg(long = "type")]
    type_name: Option<String>,
    /// Glob against the project-relative path.
    #[arg(long)]
    glob: Option<String>,
    /// Maximum hits (default 20).
    #[arg(long)]
    limit: Option<usize>,
    /// Return every hit.
    #[arg(long)]
    all: bool,
}

impl SelectorArgs {
    fn to_find_query(&self, properties: Vec<String>, filenames_only: bool) -> FindQuery {
        FindQuery {
            text: self.query.clone(),
            properties,
            tags: self.tag.clone(),
            type_name: self.type_name.clone(),
            glob: self.glob.clone(),
            limit: self.limit,
            all: self.all,
            filenames_only,
        }
    }
}

#[derive(Debug, Args)]
struct FindArgs {
    #[command(flatten)]
    selector: SelectorArgs,
    /// Hyalo property filter, e.g. `status=todo`, `priority>=3`, `!archived`.
    #[arg(long = "property")]
    properties: Vec<String>,
    /// Return document paths only.
    #[arg(long)]
    filenames_only: bool,
}

#[derive(Debug, Args)]
struct QueryArgs {
    /// SQL or openCypher.
    request: String,
    #[arg(long, conflicts_with = "graph")]
    sql: bool,
    #[arg(long, conflicts_with = "sql")]
    graph: bool,
    #[arg(long = "param")]
    params: Vec<String>,
    #[arg(long)]
    csv: bool,
    #[arg(long)]
    all: bool,
}

#[derive(Debug, Args)]
struct SetArgs {
    /// Property update, `key=value`. Repeatable.
    #[arg(long = "property", required = true)]
    properties: Vec<String>,
    #[command(flatten)]
    selector: SelectorArgs,
    /// Hyalo property selector, e.g. `status=todo` or `priority>=3`.
    #[arg(long = "where", alias = "property-selector")]
    selectors: Vec<String>,
    /// Store the value as text instead of coercing it through the schema.
    #[arg(long)]
    string: bool,
    /// Apply a multi-file preview without a TTY prompt.
    #[arg(long)]
    apply: bool,
    /// Preview without writing.
    #[arg(long)]
    dry_run: bool,
    /// Keep updating other documents after one fails.
    #[arg(long)]
    continue_on_error: bool,
}

#[derive(Debug, Args)]
struct MvArgs {
    from: String,
    to: String,
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct LintArgs {
    paths: Vec<String>,
    #[arg(long = "type")]
    type_name: Option<String>,
    #[arg(long)]
    rule: Option<String>,
    #[arg(long)]
    fix: bool,
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
struct RebuildArgs {
    #[arg(long)]
    no_vectors: bool,
}

#[derive(Debug, Args)]
struct WatchArgs {
    /// Scan, run one maintenance pass and exit.
    #[arg(long)]
    once: bool,
    /// Rebuild even when no drift is detected.
    #[arg(long, conflicts_with = "no_rebuild")]
    rebuild: bool,
    /// Never rebuild on startup.
    #[arg(long)]
    no_rebuild: bool,
    /// Watcher debounce in milliseconds.
    #[arg(long, default_value_t = 300)]
    debounce: u64,
    /// Flush cadence in milliseconds.
    #[arg(long, default_value_t = hirn_data::tier2::FLUSH_INTERVAL_MS)]
    flush_interval: u64,
    /// Idle maintenance interval in seconds.
    #[arg(long, default_value_t = 60)]
    maintenance_interval: u64,
    /// Open changed documents through Loro and report CRDT changes.
    ///
    /// Debug-only: this keeps edited documents open and mints `.loro` state
    /// for them. The desktop/mobile live session uses the same backend path,
    /// but with an explicit subscription set instead of every edited file.
    #[arg(long)]
    live: bool,
}

#[derive(Debug)]
struct CliError {
    code: u8,
    message: String,
}

impl CliError {
    fn user(message: impl Into<String>) -> Self {
        Self {
            code: 1,
            message: message.into(),
        }
    }

    fn silent(code: u8) -> Self {
        Self {
            code,
            message: String::new(),
        }
    }
}

impl From<DataError> for CliError {
    fn from(error: DataError) -> Self {
        let code = match error {
            DataError::Io { .. }
            | DataError::Loro(_)
            | DataError::Sqlite(_)
            | DataError::Graph(_)
            | DataError::GraphLocked(_)
            | DataError::Embedding(_) => 2,
            DataError::Parse(_)
            | DataError::Schema(_)
            | DataError::NotFound(_)
            | DataError::Invalid(_)
            | DataError::StaleIndex(_)
            | DataError::Rpc(_) => 1,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Logger {
    level: LogLevel,
}

impl Logger {
    fn debug(&self, message: impl AsRef<str>) {
        if matches!(self.level, LogLevel::Debug) {
            eprintln!("DEBUG {}", message.as_ref());
        }
    }
    fn info(&self, message: impl AsRef<str>) {
        if matches!(self.level, LogLevel::Debug | LogLevel::Info) {
            eprintln!("INFO  {}", message.as_ref());
        }
    }
    fn warn(&self, message: impl AsRef<str>) {
        if !matches!(self.level, LogLevel::Error) {
            eprintln!("WARN  {}", message.as_ref());
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Output {
    json: bool,
}

impl Output {
    fn print<T: Serialize>(self, value: &T, human: impl FnOnce(&T)) {
        if self.json {
            match serde_json::to_string_pretty(value) {
                Ok(text) => println!("{text}"),
                Err(error) => eprintln!("error: cannot serialise output: {error}"),
            }
        } else {
            human(value);
        }
    }

    fn json_error(&self, message: &str) {
        if self.json {
            eprintln!("{}", json!({ "error": message }));
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let output = Output { json: cli.json };
    let logger = Logger {
        level: cli.log_level,
    };
    if cli.log_format != "text" {
        let message = "only --log-format text is supported in v1";
        if output.json {
            output.json_error(message);
        } else {
            eprintln!("error: {message}");
        }
        return ExitCode::from(1);
    }
    match run(&cli, output, logger) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.message.is_empty() {
                if output.json {
                    output.json_error(&error.message);
                } else {
                    eprintln!("error: {}", error.message);
                }
            }
            ExitCode::from(error.code)
        }
    }
}

fn run(cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    match &cli.command {
        Command::Init(args) => init(args, cli, output, logger),
        Command::Read(args) => read(args, cli, output),
        Command::Cat(args) => cat(args, cli, output),
        Command::New(args) => new(args, cli, output, logger),
        Command::Find(args) => find(args, cli, output),
        Command::Query(args) => query(args, cli, output),
        Command::Set(args) => set(args, cli, output, logger),
        Command::Mv(args) => mv(args, cli, output, logger),
        Command::Lint(args) => lint(args, cli, output, logger),
        Command::Summary => summary(cli, output),
        Command::Rebuild(args) => rebuild(args, cli, output, logger),
        Command::Doctor => doctor(cli, output),
        Command::Watch(args) => watch(args, cli, output, logger),
    }
}

fn root_for(cli: &Cli) -> Result<PathBuf, CliError> {
    match &cli.project {
        Some(path) => Ok(path.clone()),
        None => find_project_root().map_err(CliError::user),
    }
}

fn find_project_root() -> Result<PathBuf, String> {
    let mut current = std::env::current_dir().map_err(|e| e.to_string())?;
    loop {
        if current.join(".hirn").is_dir() {
            return Ok(current);
        }
        if !current.pop() {
            break;
        }
    }
    std::env::current_dir().map_err(|e| e.to_string())
}

fn init(args: &InitArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = match &args.dir {
        Some(path) => path.clone(),
        None => root_for(cli)?,
    };
    let report = hirn_data::api::init_project(&root, args.type_name.as_deref())?;
    if report.created_type {
        logger.info(format!(
            "created type folder `{}`",
            args.type_name.as_deref().unwrap_or_default()
        ));
    }
    logger.info(format!(
        "imported {} document(s) into {}",
        report.import.documents,
        root.display()
    ));
    output.print(&report, |report| {
        println!(
            "initialised {} — {} document(s) imported",
            root.display(),
            report.import.documents
        );
        for (path, error) in &report.import.skipped {
            println!("  skipped {path}: {error}");
        }
    });
    Ok(())
}

fn read(args: &ReadArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let doc = DocPath::new(&args.doc);
    let (start, limit) = match args.lines.as_deref() {
        Some(spec) => parse_line_range(spec)?,
        None => (1, args.limit),
    };
    let result = read_file_range_at(&root, &doc, start, limit)?;
    output.print(&result, |result| {
        for line in &result.lines {
            println!("{}: {}", line.n, line.text);
        }
        if result.total == 0 {
            println!("(empty file)");
        } else {
            println!(
                "— lines {}-{} of {} (use --lines {}:{} for more)",
                result.start,
                result.end,
                result.total,
                result.end.saturating_add(1),
                (result.end + 50).min(result.total)
            );
        }
    });
    Ok(())
}

fn parse_line_range(spec: &str) -> Result<(usize, usize), CliError> {
    let (start, end) = spec
        .split_once(':')
        .ok_or_else(|| CliError::user("--lines expects START:END"))?;
    let start: usize = start
        .parse()
        .map_err(|_| CliError::user("--lines start is not a number"))?;
    if start == 0 {
        return Err(CliError::user("--lines is 1-based"));
    }
    let limit = if end.trim().is_empty() {
        50
    } else {
        let end: usize = end
            .parse()
            .map_err(|_| CliError::user("--lines end is not a number"))?;
        end.saturating_sub(start).saturating_add(1)
    };
    Ok((start, limit))
}

fn cat(args: &CatArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let result = cat_file_at(&root, &DocPath::new(&args.doc))?;
    output.print(&result, |result| print!("{}", result.content));
    Ok(())
}

fn log_change(backend: &DataBackend, logger: Logger, op: &str, doc: &DocPath) {
    if let Some(document) = backend.document(doc) {
        let blocks = document
            .snapshot()
            .map(|s| s.blocks.iter().map(|b| b.id.to_string()).collect::<Vec<_>>())
            .unwrap_or_default();
        logger.debug(format!(
            "loro change: doc={doc} op={op} deltas={} blocks={blocks:?} vv={:?}",
            document.loaded_delta_count(),
            document.version_vector(),
        ));
    }
}

fn new(args: &NewArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let request = NewDocumentRequest {
        type_name: args.type_name.clone(),
        path: args.file.clone(),
        vars: parse_vars(&args.vars)?,
        title: args.title.clone(),
        placeholders: args.placeholders,
        dry_run: args.dry_run,
    };
    let result = backend.new_document(&request)?;
    if result.created {
        log_change(&backend, logger, "new", &DocPath::new(&result.path));
    }
    logger.info(format!(
        "{} {}",
        if result.created {
            "created"
        } else {
            "previewed"
        },
        result.path
    ));
    output.print(&result, |result| {
        if result.created {
            println!("created {}", result.path);
        } else {
            println!("would create {}", result.path);
            println!("{}", result.content);
        }
    });
    Ok(())
}

fn find(args: &FindArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let backend = DataBackend::open(&root)?;
    let query = args
        .selector
        .to_find_query(args.properties.clone(), args.filenames_only);
    let hits = backend.find(&query)?;
    output.print(&hits, |hits| {
        for hit in hits {
            let title = hit.title.as_deref().unwrap_or("");
            if args.filenames_only || title.is_empty() {
                println!("{}", hit.doc_path);
            } else {
                println!("{} — {}", hit.doc_path, title);
            }
        }
        if hits.is_empty() {
            println!("no matches");
        }
    });
    Ok(())
}

fn query(args: &QueryArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let backend = DataBackend::open(&root)?;
    backend.ensure_fresh()?;
    let params = parse_params(&args.params)?;
    let graph = if args.graph {
        true
    } else if args.sql {
        false
    } else {
        infer_graph_query(&args.request)
    };
    if graph && !params.is_empty() {
        return Err(CliError::user("graph queries do not accept --param in v1"));
    }
    let rows = if graph {
        backend.query_graph(&args.request)?
    } else {
        backend
            .query_sql_named(&args.request, &params)
            .map_err(|error| CliError::user(error.to_string()))?
    };
    if rows.len() > 1000 && !args.all {
        eprintln!(
            "warning: {} rows returned; use --all to silence this warning",
            rows.len()
        );
    }
    if args.csv {
        print_csv(&rows);
    } else {
        output.print(&rows, |rows| print_table(rows));
    }
    Ok(())
}

fn confirm_multi_file(
    multi: bool,
    apply: bool,
    prompt: &str,
    err_msg: &str,
    print_preview: impl FnOnce(),
) -> Result<(), CliError> {
    if multi && !apply {
        print_preview();
        if !confirm_apply(prompt) {
            return Err(CliError::user(err_msg));
        }
    }
    Ok(())
}

fn set(args: &SetArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let query = args
        .selector
        .to_find_query(args.selectors.clone(), true);
    let docs: Vec<DocPath> = backend
        .find_for_write(&query)?
        .into_iter()
        .map(|hit| DocPath::new(hit.doc_path))
        .collect();
    if docs.is_empty() {
        return Err(CliError::user("no documents matched the selectors"));
    }
    let updates = parse_pairs(&args.properties)?;
    if !args.dry_run {
        confirm_multi_file(
            docs.len() > 1,
            args.apply,
            "apply this multi-file update?",
            "preview only: re-run with --apply to update multiple documents",
            || {
                if let Ok(outcomes) = backend.set_properties(&docs, &updates, args.string, false) {
                    output.print(&outcomes, |outcomes| print_set_outcomes(outcomes));
                }
            },
        )?;
    }
    let write = !args.dry_run;
    let outcomes = if args.continue_on_error {
        let mut all = Vec::new();
        for doc in &docs {
            match backend.set_properties(std::slice::from_ref(doc), &updates, args.string, write) {
                Ok(mut outcomes) => all.append(&mut outcomes),
                Err(error) => logger.warn(format!("{doc}: {error}")),
            }
        }
        all
    } else {
        backend.set_properties(&docs, &updates, args.string, write)?
    };
    if write {
        let mut logged = BTreeSet::new();
        for outcome in &outcomes {
            if logged.insert(outcome.doc_path.clone()) {
                log_change(&backend, logger, "set", &DocPath::new(&outcome.doc_path));
            }
        }
    }
    logger.info(format!(
        "{} {} document(s), {} property update(s)",
        if write { "updated" } else { "previewed" },
        docs.len(),
        outcomes.len()
    ));
    output.print(&outcomes, |outcomes| {
        print_set_outcomes(outcomes);
        if args.dry_run {
            println!("(dry run — nothing written)");
        }
    });
    Ok(())
}

fn mv(args: &MvArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let from = DocPath::new(&args.from);
    let to = DocPath::new(&args.to);
    let plan = backend.move_with_links(&from, &to, false)?;
    // A move always touches the moved document. Link rewrites add more.
    let mut affected: BTreeSet<&str> = BTreeSet::from([plan.from.as_str()]);
    affected.extend(plan.rewrites.iter().map(|item| item.doc_path.as_str()));
    if args.dry_run {
        output.print(&plan, print_move);
        println!("(dry run — nothing written)");
        return Ok(());
    }
    confirm_multi_file(
        affected.len() > 1,
        args.apply,
        "apply this move and rewrite inbound links?",
        "preview only: re-run with --apply to rewrite multiple documents",
        || output.print(&plan, print_move),
    )?;
    let report = backend.move_with_links(&from, &to, true)?;
    logger.debug(format!(
        "loro change op=mv from={from} to={to} rewrites={}",
        report.rewrites.len()
    ));
    for item in &report.rewrites {
        log_change(&backend, logger, "mv-link", &DocPath::new(&item.doc_path));
    }
    logger.info(format!("moved {from} -> {to}"));
    output.print(&report, print_move);
    Ok(())
}

fn print_move(report: &MoveReport) {
    println!(
        "{} {} -> {}",
        if report.applied {
            "moved"
        } else {
            "would move"
        },
        report.from,
        report.to
    );
    if let Some(new_type) = &report.new_type {
        println!("  type -> {new_type}");
    }
    for rewrite in &report.rewrites {
        println!("  rewrite {}", rewrite.doc_path);
    }
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    if report.rewrites.is_empty() {
        println!("  no inbound links");
    }
}

fn lint(args: &LintArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let paths: Vec<DocPath> = args.paths.iter().map(DocPath::new).collect();
    if args.fix {
        let preview = backend.lint_fix(
            &paths,
            args.type_name.as_deref(),
            args.rule.as_deref(),
            false,
        )?;
        let affected: BTreeSet<&str> = preview
            .actions
            .iter()
            .map(|action| action.doc_path.as_str())
            .collect();
        if args.dry_run {
            output.print(&preview, print_lint_fix);
            println!("(dry run — nothing written)");
            return Ok(());
        }
        confirm_multi_file(
            affected.len() > 1,
            args.apply,
            "apply these lint fixes?",
            "preview only: re-run with --apply to fix multiple documents",
            || output.print(&preview, print_lint_fix),
        )?;
        let report = backend.lint_fix(
            &paths,
            args.type_name.as_deref(),
            args.rule.as_deref(),
            true,
        )?;
        for path in &report.changed_files {
            log_change(&backend, logger, "lint-fix", &DocPath::new(path));
        }
        logger.info(format!(
            "applied {} fix(es) across {} document(s)",
            report.actions.len(),
            report.changed_files.len()
        ));
        output.print(&report, print_lint_fix);
        return Ok(());
    }
    let report = backend.lint_project(&paths, args.type_name.as_deref(), args.rule.as_deref())?;
    let has_findings = !report.findings.is_empty();
    output.print(&report, print_lint);
    if has_findings {
        return Err(CliError::silent(1));
    }
    Ok(())
}

fn print_lint(report: &LintReport) {
    for finding in &report.findings {
        println!(
            "{}:{}:{}: {} {}{}: {}",
            finding.doc_path,
            finding.line,
            finding.column,
            finding.severity,
            finding.rule,
            if finding.fixable { " (fixable)" } else { "" },
            finding.message
        );
    }
    let (errors, warnings) = report.counts();
    println!("{errors} error(s), {warnings} warning(s)");
}

fn print_lint_fix(report: &hirn_data::api::LintFixReport) {
    for action in &report.actions {
        println!(
            "{} {}: {}",
            action.doc_path, action.kind, action.description
        );
    }
    for conflict in &report.conflicts {
        println!("conflict: {conflict}");
    }
    println!(
        "{} fix(es), {} document(s) {}",
        report.actions.len(),
        report.changed_files.len(),
        if report.applied {
            "changed"
        } else {
            "would change"
        }
    );
}

fn summary(cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let backend = DataBackend::open(&root)?;
    let report = backend.summary()?;
    output.print(&report, print_summary);
    Ok(())
}

fn print_summary(report: &SummaryReport) {
    println!("{}", report.root);
    println!(
        "  {} file(s), {} directories, {} document(s)",
        report.files, report.directories, report.documents
    );
    for ty in &report.types {
        println!("  type {}: {}", ty.name, ty.documents);
    }
    println!(
        "  {} propertie(s), {} tag(s), {} task(s), {} link(s)",
        report.properties.len(),
        report.tags.len(),
        report.tasks,
        report.links
    );
    println!(
        "  {} orphan(s), {} dead-end(s)",
        report.orphans, report.dead_ends
    );
    if !report.status.is_empty() {
        println!("  status:");
        for status in &report.status {
            println!("    {}: {}", status.status, status.documents);
        }
    }
    if !report.freshness.fresh {
        println!("  index: {}", report.freshness.hint());
    } else {
        println!("  index: fresh");
    }
}

fn rebuild(args: &RebuildArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let report = if args.no_vectors {
        backend.rebuild_index_preserving_vectors()?
    } else {
        match hirn_data::tier3::vector::SqliteVectorIndex::open(backend.index().clone()) {
            Ok(vectors) => match backend.rebuild_index_with_vectors(&vectors) {
                Ok(report) => report,
                Err(DataError::Embedding(message)) => {
                    logger.warn(format!(
                        "embedding failed ({message}); keeping text indices and existing vectors"
                    ));
                    backend.rebuild_index_preserving_vectors()?
                }
                Err(error) => return Err(error.into()),
            },
            Err(error) => {
                logger.warn(format!(
                    "embedding model unavailable ({error}); rebuilding text indices only"
                ));
                backend.rebuild_index_preserving_vectors()?
            }
        }
    };
    logger.info(format!(
        "rebuilt {} document(s), vectors {}/{}",
        report.documents, report.vectors_after, report.embeddable_blocks
    ));
    output.print(&report, |report| {
        println!(
            "rebuilt {} document(s); vectors {}/{} ({:.0}%)",
            report.documents,
            report.vectors_after,
            report.embeddable_blocks,
            report.vector_coverage * 100.0
        );
    });
    Ok(())
}

fn doctor(cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let report = hirn_data::api::doctor_at(&root)?;
    let healthy = report.healthy;
    output.print(&report, print_doctor);
    if healthy {
        Ok(())
    } else {
        Err(CliError::silent(1))
    }
}

fn print_doctor(report: &DoctorReport) {
    println!(
        "index: {}; vectors {}/{} block(s)",
        if report.freshness.fresh {
            "fresh"
        } else {
            "stale"
        },
        report.vectors,
        report.embeddable_blocks
    );
    for issue in &report.issues {
        println!("  issue: {issue}");
    }
    for warning in &report.warnings {
        println!("  warning: {warning}");
    }
    if report.healthy {
        println!("healthy");
    }
}

fn watch(args: &WatchArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root).map_err(|error| CliError {
        code: 2,
        message: format!("unrecoverable startup inconsistency: {error}"),
    })?;
    let mut summary = startup_scan(&mut backend, args, logger).map_err(|error| CliError {
        code: 2,
        message: format!("unrecoverable startup inconsistency: {}", error.message),
    })?;
    if args.once {
        maintenance(&mut backend, logger);
        output.print(&summary, print_watch_report);
        return Ok(());
    }

    let interrupted = Arc::new(AtomicBool::new(false));
    let signal = Arc::clone(&interrupted);
    let _ = ctrlc::set_handler(move || {
        signal.store(true, Ordering::SeqCst);
    });

    let (sender, receiver) = mpsc::channel();
    let watch_root = root.clone();
    backend.start_watching_with_debounce(
        Duration::from_millis(args.debounce.max(1)),
        move |event| {
            let source = if event.kind == FileEventKind::Removed {
                None
            } else {
                // The callback receives a project-relative path; resolve it
                // against the project root captured before the watcher thread.
                let path = event.path.to_fs_path(&watch_root);
                std::fs::read_to_string(path).ok()
            };
            let _ = sender.send((event, source));
        },
    )?;
    logger.info(format!(
        "watching {} (debounce {} ms, flush {} ms, maintenance {} s)",
        root.display(),
        args.debounce,
        args.flush_interval,
        args.maintenance_interval
    ));

    let flush = Duration::from_millis(args.flush_interval.max(1));
    let maintenance_every = Duration::from_secs(args.maintenance_interval.max(1));
    let mut flush_deadline: Option<Instant> = None;
    let mut last_maintenance = Instant::now();
    let mut pending_flush: BTreeMap<DocPath, (&'static str, bool)> = BTreeMap::new();
    let mut changed = 0usize;
    loop {
        if interrupted.load(Ordering::SeqCst) {
            break;
        }
        let timeout = flush_deadline.map_or(flush, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        match receiver.recv_timeout(timeout) {
            Ok((event, source)) => {
                let path = event.path.clone();
                let kind_name = event_kind_name(event.kind);
                let already_indexed = backend.is_indexed(&path).unwrap_or(false);
                let first_time = !already_indexed;
                match (event.kind, source) {
                    (FileEventKind::Removed, _) => {
                        logger.debug(format!(
                            "watch event: kind=removed doc={path} indexed={already_indexed}"
                        ));
                        pending_flush.remove(&path);
                        match backend.delete(&path) {
                            Ok(()) => {
                                changed += 1;
                                logger.info(format!("removed {path}"));
                                logger.debug(format!("cleared Tier 2/3 state for {path}"));
                            }
                            Err(error) => logger.warn(format!("remove {path}: {error}")),
                        }
                    }
                    (_, Some(source)) => {
                        logger.debug(format!(
                            "watch event: kind={kind_name} doc={path} bytes={} indexed={already_indexed}",
                            source.len()
                        ));
                        let op = if args.live {
                            "apply_external_edit"
                        } else {
                            "index_external_edit"
                        };
                        let result = if args.live {
                            backend.apply_external_edit_ops(&path, &source).map(Some)
                        } else {
                            backend.index_external_edit_ops(&path, &source)
                        };
                        match result {
                            Ok(Some(ops)) => {
                                logger.debug(format!(
                                    "crdt diff: doc={path} op={op} ops=[{}]",
                                    format_block_ops(&ops)
                                ));
                                pending_flush
                                    .entry(path.clone())
                                    .and_modify(|entry| {
                                        entry.0 = op;
                                        entry.1 |= first_time;
                                    })
                                    .or_insert((op, first_time));
                                let deadline =
                                    *flush_deadline.get_or_insert_with(|| Instant::now() + flush);
                                logger.debug(format!(
                                    "queued flush: doc={path} op={op} first_time={first_time} pending={} flush_in_ms={}",
                                    pending_flush.len(),
                                    deadline
                                        .saturating_duration_since(Instant::now())
                                        .as_millis()
                                ));
                            }
                            Ok(None) => {
                                changed += 1;
                                logger.info(format!(
                                    "{} {path}",
                                    if first_time { "indexed" } else { "changed" }
                                ));
                                logger.debug(format!(
                                    "indexed {path} without Loro (kind={kind_name} first_time={first_time} bytes={})",
                                    source.len()
                                ));
                            }
                            Err(error) => logger.warn(format!("ingest {path}: {error}")),
                        }
                    }
                    (_, None) => logger.warn(format!("could not read {path}")),
                }
                if flush_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    flush_pending(&mut backend, &mut pending_flush, args.live, &mut changed, logger);
                    flush_deadline = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !pending_flush.is_empty() {
                    flush_pending(&mut backend, &mut pending_flush, args.live, &mut changed, logger);
                }
                flush_deadline = None;
                if last_maintenance.elapsed() >= maintenance_every {
                    maintenance(&mut backend, logger);
                    last_maintenance = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    flush_pending(&mut backend, &mut pending_flush, args.live, &mut changed, logger);
    backend.stop_watching();
    if interrupted.load(Ordering::SeqCst)
        && let Err(error) = backend.flush_all()
    {
        logger.warn(format!("flush on shutdown: {error}"));
    }
    summary.changed = changed;
    output.print(&summary, print_watch_report);
    Ok(())
}

fn event_kind_name(kind: FileEventKind) -> &'static str {
    match kind {
        FileEventKind::Created => "created",
        FileEventKind::Modified => "modified",
        FileEventKind::Removed => "removed",
    }
}

fn format_block_ops(ops: &[hirn_data::tier1::diff::BlockOp]) -> String {
    if ops.is_empty() {
        return "frontmatter/noop".to_string();
    }
    ops.iter()
        .map(|op| match op {
            hirn_data::tier1::diff::BlockOp::Insert { index, .. } => format!("insert@{index}"),
            hirn_data::tier1::diff::BlockOp::Delete { index } => format!("delete@{index}"),
            hirn_data::tier1::diff::BlockOp::Update { index, .. } => format!("update@{index}"),
            hirn_data::tier1::diff::BlockOp::Move { from, to } => format!("move@{from}->{to}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn flush_pending(
    backend: &mut DataBackend,
    pending: &mut BTreeMap<DocPath, (&'static str, bool)>,
    live: bool,
    changed: &mut usize,
    logger: Logger,
) {
    for (path, (op, first_time)) in std::mem::take(pending) {
        if let Err(error) = backend.flush(&path) {
            logger.warn(format!("writeback {path}: {error}"));
        } else {
            *changed += 1;
            logger.info(format!(
                "{} {path}",
                if first_time { "indexed" } else { "changed" }
            ));
            log_change(backend, logger, op, &path);
        }
        if !live {
            // Maintenance must not accumulate open documents.
            backend.release(&path);
            logger.debug(format!("released {path} from memory"));
        }
    }
}

fn startup_scan(
    backend: &mut DataBackend,
    args: &WatchArgs,
    logger: Logger,
) -> Result<WatchReport, CliError> {
    let freshness = backend.check_freshness()?;
    let rebuilt = args.rebuild || (!args.no_rebuild && !freshness.fresh);
    if rebuilt {
        let count = backend.rebuild_index()?;
        logger.info(format!("startup rebuild: {count} document(s)"));
    } else if !freshness.fresh {
        logger.warn(freshness.hint());
    }
    Ok(WatchReport {
        root: backend.root().display().to_string(),
        documents: backend.document_count()?,
        rebuilt,
        changed: 0,
        fresh: backend.check_freshness()?.fresh,
    })
}

fn maintenance(backend: &mut DataBackend, logger: Logger) {
    match backend.index_mut().checkpoint() {
        Ok(()) => logger.debug("wal checkpoint"),
        Err(error) => logger.warn(format!("wal checkpoint: {error}")),
    }
    match backend.compact_storage() {
        Ok(0) => logger.debug("no CRDT deltas to compact"),
        Ok(count) => logger.info(format!("compacted {count} CRDT delta journal(s)")),
        Err(error) => logger.warn(format!("CRDT compaction: {error}")),
    }
    match hirn_data::tier3::vector::SqliteVectorIndex::open(backend.index().clone()) {
        Ok(vectors) => match backend.embed_pending(&vectors) {
            Ok(0) => {}
            Ok(count) => logger.info(format!("embedded {count} changed chunk(s)")),
            Err(error) => logger.warn(format!("embedding pass: {error}")),
        },
        Err(error) => logger.debug(format!("embedding model unavailable: {error}")),
    }
}

#[derive(Debug, Serialize)]
struct WatchReport {
    root: String,
    documents: usize,
    rebuilt: bool,
    changed: usize,
    fresh: bool,
}

fn print_watch_report(report: &WatchReport) {
    println!(
        "{}: {} document(s), {} rebuilt, {} changed, index {}",
        report.root,
        report.documents,
        if report.rebuilt { "yes" } else { "no" },
        report.changed,
        if report.fresh { "fresh" } else { "stale" }
    );
}

fn confirm_apply(prompt: &str) -> bool {
    use std::io::{IsTerminal, Write};

    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!("{prompt} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn parse_vars(values: &[String]) -> Result<std::collections::BTreeMap<String, String>, CliError> {
    Ok(parse_pairs(values)?.into_iter().collect())
}

fn parse_pairs(values: &[String]) -> Result<Vec<(String, String)>, CliError> {
    values
        .iter()
        .map(|value| {
            value
                .split_once('=')
                .map(|(key, value)| (key.trim().to_string(), value.to_string()))
                .ok_or_else(|| CliError::user(format!("expected key=value, got `{value}`")))
        })
        .collect()
}

fn parse_params(values: &[String]) -> Result<Vec<(String, Value)>, CliError> {
    values
        .iter()
        .map(|value| {
            let (key, raw) = value
                .split_once('=')
                .ok_or_else(|| CliError::user(format!("expected key=value, got `{value}`")))?;
            Ok((
                key.trim().to_string(),
                serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string())),
            ))
        })
        .collect()
}

fn print_set_outcomes(outcomes: &[SetOutcome]) {
    for outcome in outcomes {
        println!(
            "{} {}: {} -> {}",
            outcome.doc_path,
            outcome.property,
            outcome.old.as_deref().unwrap_or("<missing>"),
            outcome.new
        );
    }
    println!("{} change(s)", outcomes.len());
}

fn json_columns(rows: &[Value]) -> Vec<String> {
    let mut columns = Vec::new();
    for row in rows {
        if let Some(object) = row.as_object() {
            for key in object.keys() {
                if !columns.contains(key) {
                    columns.push(key.clone());
                }
            }
        }
    }
    columns
}

fn print_table(rows: &[Value]) {
    if rows.is_empty() {
        println!("no rows");
        return;
    }
    let columns = json_columns(rows);
    if columns.is_empty() {
        for row in rows {
            println!("{row}");
        }
        return;
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            columns
                .iter()
                .map(|column| row.get(column).map(display_json).unwrap_or_default())
                .collect()
        })
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            cells
                .iter()
                .map(|row| row[index].chars().count())
                .max()
                .unwrap_or(0)
                .max(column.chars().count())
        })
        .collect();
    print_row(&columns, &widths);
    for row in &cells {
        print_row(row, &widths);
    }
}

fn print_row(cells: &[String], widths: &[usize]) {
    let line = cells
        .iter()
        .enumerate()
        .map(|(index, cell)| format!("{cell:<width$}", width = widths[index]))
        .collect::<Vec<_>>()
        .join("  ");
    println!("{line}");
}

fn print_csv(rows: &[Value]) {
    let columns = json_columns(rows);
    if columns.is_empty() {
        return;
    }
    println!("{}", columns.join(","));
    for row in rows {
        let line = columns
            .iter()
            .map(|column| csv_cell(&row.get(column).map(display_json).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(",");
        println!("{line}");
    }
}

fn csv_cell(value: &str) -> String {
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn display_json(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        other => other.to_string(),
    }
}
