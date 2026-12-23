//! `hirn-data` — thin CLI over the `hirn_data` library APIs.

use std::collections::BTreeSet;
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
    #[arg(long, global = true)]
    project: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true, value_enum, default_value_t = LogLevel::Info)]
    log_level: LogLevel,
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
    Init(InitArgs),
    Read(ReadArgs),
    Cat(CatArgs),
    New(NewArgs),
    Find(FindArgs),
    Query(QueryArgs),
    Set(SetArgs),
    Mv(MvArgs),
    Lint(LintArgs),
    Summary,
    Rebuild(RebuildArgs),
    Doctor,
    Watch(WatchArgs),
}

#[derive(Debug, Args)]
struct InitArgs {
    #[arg(long)]
    dir: Option<PathBuf>,
    #[arg(long = "type")]
    type_name: Option<String>,
}

#[derive(Debug, Args)]
struct ReadArgs {
    doc: String,
    #[arg(long)]
    lines: Option<String>,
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
    query: Option<String>,
    #[arg(long)]
    tag: Vec<String>,
    #[arg(long = "type")]
    type_name: Option<String>,
    #[arg(long)]
    glob: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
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
    #[arg(long = "property")]
    properties: Vec<String>,
    #[arg(long)]
    filenames_only: bool,
}

#[derive(Debug, Args)]
struct QueryArgs {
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
    #[arg(long = "property", required = true)]
    properties: Vec<String>,
    #[command(flatten)]
    selector: SelectorArgs,
    #[arg(long = "where")]
    selectors: Vec<String>,
    #[arg(long)]
    string: bool,
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    dry_run: bool,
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
    #[arg(long)]
    once: bool,
    #[arg(long, conflicts_with = "no_rebuild")]
    rebuild: bool,
    #[arg(long)]
    no_rebuild: bool,
    #[arg(long, default_value_t = 300)]
    debounce: u64,
    #[arg(long, default_value_t = hirn_data::FLUSH_INTERVAL_MS)]
    flush_interval: u64,
    #[arg(long, default_value_t = 60)]
    maintenance_interval: u64,
    /// Keep edited documents open in memory instead of releasing after flush.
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
            | DataError::Embedding(_)
            | DataError::Internal(_) => 2,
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
    fn is_debug(&self) -> bool {
        matches!(self.level, LogLevel::Debug)
    }
    fn debug(&self, message: impl std::fmt::Display) {
        if self.is_debug() {
            eprintln!("DEBUG {message}");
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

fn log_crdt_debug(logger: Logger, backend: &DataBackend, doc: &DocPath, op: &str) {
    if !logger.is_debug() {
        return;
    }
    let Some((block_ids, vv)) = backend.debug_crdt_info(doc) else {
        return;
    };
    logger.debug(format!("doc={doc} op={op} blocks=[{}] vv={vv}", block_ids.join(",")));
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

    fn error(self, message: &str) {
        if self.json {
            eprintln!("{}", json!({ "error": message }));
        } else {
            eprintln!("error: {message}");
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let output = Output { json: cli.json };
    let logger = Logger {
        level: cli.log_level,
    };
    match run(&cli, output, logger) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if !error.message.is_empty() {
                output.error(&error.message);
            }
            ExitCode::from(error.code)
        }
    }
}

fn run(cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    match &cli.command {
        Command::Init(args) => init(args, cli, output),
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
    let start = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut current = start.clone();
    loop {
        if current.join(".hirn").is_dir() {
            return Ok(current);
        }
        if !current.pop() {
            return Ok(start);
        }
    }
}

fn init(args: &InitArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = match &args.dir {
        Some(path) => path.clone(),
        None => root_for(cli)?,
    };
    let report = hirn_data::api::init_project(&root, args.type_name.as_deref())?;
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
        Some(spec) => parse_line_range(spec, args.limit)?,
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
                result.end.saturating_add(args.limit).min(result.total)
            );
        }
    });
    Ok(())
}

fn parse_line_range(spec: &str, default_limit: usize) -> Result<(usize, usize), CliError> {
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
        default_limit
    } else {
        let end: usize = end
            .parse()
            .map_err(|_| CliError::user("--lines end is not a number"))?;
        if end < start {
            return Err(CliError::user("--lines end must be >= start"));
        }
        end - start + 1
    };
    Ok((start, limit))
}

fn cat(args: &CatArgs, cli: &Cli, output: Output) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let result = cat_file_at(&root, &DocPath::new(&args.doc))?;
    output.print(&result, |result| print!("{}", result.content));
    Ok(())
}

fn new(args: &NewArgs, cli: &Cli, output: Output, logger: Logger) -> Result<(), CliError> {
    let root = root_for(cli)?;
    let mut backend = DataBackend::open(&root)?;
    let request = NewDocumentRequest {
        type_name: args.type_name.clone(),
        path: args.file.clone(),
        vars: parse_pairs(&args.vars)?.into_iter().collect(),
        title: args.title.clone(),
        placeholders: args.placeholders,
        dry_run: args.dry_run,
    };
    let result = backend.new_document(&request)?;
    if result.created {
        log_crdt_debug(logger, &backend, &DocPath::new(result.path.as_str()), "new");
    }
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
        backend.query_sql_named(&args.request, &params)?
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
    print_preview: impl FnOnce() -> Result<(), CliError>,
) -> Result<(), CliError> {
    if multi && !apply {
        print_preview()?;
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
                let outcomes = backend.set_properties(&docs, &updates, args.string, false)?;
                output.print(&outcomes, |outcomes| print_set_outcomes(outcomes));
                Ok(())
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
        let written: BTreeSet<&str> = outcomes.iter().map(|o| o.doc_path.as_str()).collect();
        for doc in written {
            log_crdt_debug(logger, &backend, &DocPath::new(doc), "set");
        }
    }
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
    if args.dry_run || !args.apply {
        let plan = backend.move_with_links(&from, &to, false)?;
        if args.dry_run {
            output.print(&plan, |plan| {
                print_move(plan);
                println!("(dry run — nothing written)");
            });
            return Ok(());
        }
        let multi = plan.rewrites.iter().any(|r| r.doc_path != plan.from);
        confirm_multi_file(
            multi,
            args.apply,
            "apply this move and rewrite inbound links?",
            "preview only: re-run with --apply to rewrite multiple documents",
            || {
                output.print(&plan, print_move);
                Ok(())
            },
        )?;
    }
    let report = backend.move_with_links(&from, &to, true)?;
    if report.applied {
        let moved_to = DocPath::new(report.to.as_str());
        log_crdt_debug(logger, &backend, &moved_to, "mv");
        for rewrite in &report.rewrites {
            let rewritten = DocPath::new(rewrite.doc_path.as_str());
            if rewritten != moved_to {
                log_crdt_debug(logger, &backend, &rewritten, "mv.rewrite");
            }
        }
    }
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
        if args.dry_run || !args.apply {
            let preview = backend.lint_fix(
                &paths,
                args.type_name.as_deref(),
                args.rule.as_deref(),
                false,
            )?;
            if args.dry_run {
                output.print(&preview, |preview| {
                    print_lint_fix(preview);
                    println!("(dry run — nothing written)");
                });
                return Ok(());
            }
            let affected: BTreeSet<&str> = preview
                .actions
                .iter()
                .map(|a| a.doc_path.as_str())
                .collect();
            confirm_multi_file(
                affected.len() > 1,
                args.apply,
                "apply these lint fixes?",
                "preview only: re-run with --apply to fix multiple documents",
                || {
                    output.print(&preview, print_lint_fix);
                    Ok(())
                },
            )?;
        }
        let report = backend.lint_fix(
            &paths,
            args.type_name.as_deref(),
            args.rule.as_deref(),
            true,
        )?;
        if report.applied {
            for path in &report.changed_files {
                log_crdt_debug(logger, &backend, &DocPath::new(path.as_str()), "lint.fix");
            }
        }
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
    for item in &report.findings {
        let f = &item.finding;
        println!(
            "{}:{}:{}: {} {}{}: {}",
            item.doc_path,
            f.line,
            f.column,
            f.severity,
            f.rule,
            if f.fixable { " (fixable)" } else { "" },
            f.message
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
    for (name, count) in &report.types {
        println!("  type {name}: {count}");
    }
    let prop_word = if report.properties.len() == 1 {
        "property"
    } else {
        "properties"
    };
    println!(
        "  {} {prop_word}, {} tag(s), {} task(s), {} link(s)",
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
        for (status, count) in &report.status {
            println!("    {status}: {count}");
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
        match backend.open_vector_index() {
            Ok(vectors) => match backend.rebuild_index_with_vectors(vectors.as_ref()) {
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
    let mut pending_flush: BTreeSet<DocPath> = BTreeSet::new();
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
                ingest_watch_event(
                    &mut backend,
                    event,
                    source,
                    &mut pending_flush,
                    &mut flush_deadline,
                    flush,
                    &mut changed,
                    logger,
                );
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
    backend.stop_watching();
    for (event, source) in receiver.try_iter() {
        ingest_watch_event(
            &mut backend,
            event,
            source,
            &mut pending_flush,
            &mut flush_deadline,
            flush,
            &mut changed,
            logger,
        );
    }
    flush_pending(&mut backend, &mut pending_flush, args.live, &mut changed, logger);
    if interrupted.load(Ordering::SeqCst)
        && let Err(error) = backend.flush_all()
    {
        logger.warn(format!("flush on shutdown: {error}"));
    }
    summary.changed = changed;
    summary.documents = backend.document_count().unwrap_or(summary.documents);
    summary.fresh = backend.check_freshness().map_or(summary.fresh, |f| f.fresh);
    output.print(&summary, print_watch_report);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ingest_watch_event(
    backend: &mut DataBackend,
    event: hirn_data::FileEvent,
    source: Option<String>,
    pending_flush: &mut BTreeSet<DocPath>,
    flush_deadline: &mut Option<Instant>,
    flush: Duration,
    changed: &mut usize,
    logger: Logger,
) {
    let path = event.path;
    match (event.kind, source) {
        (FileEventKind::Removed, _) => {
            pending_flush.remove(&path);
            match backend.delete(&path) {
                Ok(()) => {
                    *changed += 1;
                    logger.info(format!("removed {path}"));
                }
                Err(error) => logger.warn(format!("remove {path}: {error}")),
            }
        }
        (_, Some(source)) => match backend.apply_external_edit(&path, &source) {
            Ok(()) => {
                log_crdt_debug(logger, backend, &path, "external_edit");
                pending_flush.insert(path);
                flush_deadline.get_or_insert_with(|| Instant::now() + flush);
            }
            Err(error) => logger.warn(format!("ingest {path}: {error}")),
        },
        (_, None) => logger.warn(format!("could not read {path}")),
    }
}

fn flush_pending(
    backend: &mut DataBackend,
    pending: &mut BTreeSet<DocPath>,
    live: bool,
    changed: &mut usize,
    logger: Logger,
) {
    for path in std::mem::take(pending) {
        if let Err(error) = backend.flush(&path) {
            logger.warn(format!("writeback {path}: {error}"));
        } else {
            *changed += 1;
            log_crdt_debug(logger, backend, &path, "flush");
            logger.info(format!("changed {path}"));
        }
        if !live {
            backend.release(&path);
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
    if let Err(error) = backend.checkpoint_index() {
        logger.warn(format!("index wal checkpoint: {error}"));
    }
    if let Err(error) = backend.checkpoint_crdt() {
        logger.warn(format!("crdt wal checkpoint: {error}"));
    }
    match backend.compact_storage() {
        Ok(0) => {}
        Ok(count) => logger.info(format!("compacted {count} CRDT delta journal(s)")),
        Err(error) => logger.warn(format!("CRDT compaction: {error}")),
    }
    if let Ok(vectors) = backend.open_vector_index() {
        match backend.embed_pending(vectors.as_ref()) {
            Ok(0) => {}
            Ok(count) => logger.info(format!("embedded {count} changed chunk(s)")),
            Err(error) => logger.warn(format!("embedding pass: {error}")),
        }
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

fn split_kv(raw: &str) -> Result<(String, &str), CliError> {
    raw.split_once('=')
        .map(|(k, v)| (k.trim().to_string(), v))
        .ok_or_else(|| CliError::user(format!("expected key=value, got `{raw}`")))
}

fn parse_pairs(values: &[String]) -> Result<Vec<(String, String)>, CliError> {
    values
        .iter()
        .map(|raw| split_kv(raw).map(|(k, v)| (k, v.to_string())))
        .collect()
}

fn parse_params(values: &[String]) -> Result<Vec<(String, Value)>, CliError> {
    values
        .iter()
        .map(|raw| {
            let (k, v) = split_kv(raw)?;
            Ok((
                k,
                serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string())),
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
