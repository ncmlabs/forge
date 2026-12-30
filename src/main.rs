use clap::{CommandFactory, Parser, Subcommand};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use forge::ast::TopLevel;
use forge::portability::{
    build_package, inspect_package, load_package, prepare_imported_entries, verify_integrity,
    AgentSchema, SchemaField, SchemaKnowledgeConfig,
};
use forge::runtime::agent::AgentProcess;
use forge::runtime::command_manager::CommandManager;
use forge::runtime::confidence::{ConfidentValue, Value};
use forge::runtime::executor::RuntimeError;
use forge::runtime::knowledge_store::{open_server_stores, KnowledgeStore};

/// Result of building an executor: (executor, config, skill_sigs, skill_exec).
type BuildResult = (
    forge::runtime::executor::TaskExecutor,
    forge::config::ForgeConfig,
    HashMap<String, forge::types::CapabilitySignature>,
    Option<Arc<forge::runtime::skill_executor::SkillExecutor>>,
);

#[derive(Parser)]
#[command(
    name = "forge",
    // Without this, clap takes the usage's program name from argv[0], so
    // `forge --help` prints `Usage: forge.exe …` on Windows while our own
    // `forge help` prints `forge` (tests/cli_schema_tests.rs).
    bin_name = "forge",
    about = "FORGE — an agent-native programming language",
    long_about = "FORGE — an agent-native programming language\n\n\
        Compiles declarative task/flow/agent definitions into LLM-powered programs.\n\
        Configure providers in forge.config.toml or use FORGE_MOCK=1 for testing.",
    version,
    // `forge help` is our own subcommand (#476) so it can grow `--json`;
    // clap's built-in help subcommand would swallow the flag.
    disable_help_subcommand = true,
    after_help = "\
ENVIRONMENT VARIABLES:
  FORGE_CONFIG         Path to config file (default: ./forge.config.toml)
  FORGE_PROVIDER       Override default LLM provider
  FORGE_MOCK=1         Use mock provider (no API key needed)
  FORGE_BUDGET         Set max cost in USD (e.g., 0.50)
  FORGE_OUTPUT=json    Emit one JSON envelope per command (same as --json)
  FORGE_TRACE=1        Enable JSON tracing to stderr
  FORGE_LOG_LEVEL      Log level: quiet, info (default), debug
  ANTHROPIC_API_KEY    API key for Anthropic provider
  OPENAI_API_KEY       API key for OpenAI provider
  GROQ_API_KEY         API key for Groq provider
  TOGETHER_API_KEY     API key for Together provider
  MISTRAL_API_KEY      API key for Mistral provider"
)]
struct Cli {
    /// Emit one JSON envelope on stdout instead of human text (#475)
    #[arg(long, global = true)]
    json: bool,
    /// Comma-separated top-level `data` keys to keep in JSON mode, e.g. `--fields diagnostics`
    #[arg(long, global = true, value_delimiter = ',')]
    fields: Vec<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Parse a .forge file and print the AST (useful for debugging grammar)
    Parse {
        /// Path to the .forge source file
        file: PathBuf,
    },
    /// Type-check capabilities, composition types, and purity constraints
    Check {
        /// Paths to .forge source files
        #[arg(required_unless_present = "manifest")]
        files: Vec<PathBuf>,
        /// Merge files before checking (for multi-file projects with cross-file references)
        #[arg(long)]
        merge: bool,
        /// Project manifest: check its sources with its declared skills registered
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Explain a diagnostic code, or list every registered code
    Explain {
        /// Diagnostic code to explain, e.g. E030 or W070
        #[arg(required_unless_present = "list")]
        code: Option<String>,
        /// List every registered code and its title
        #[arg(long)]
        list: bool,
    },
    /// Print the JSON Schema of a command's `--json` output (#476)
    Schema {
        /// Command whose envelope schema to print (e.g. check, run, wake)
        command: Option<String>,
        /// Print `{command: schema}` for every command with a JSON contract
        #[arg(long, conflicts_with = "command")]
        all: bool,
    },
    /// Execute a .forge program
    Run {
        /// Path to the .forge source file
        file: Option<PathBuf>,
        /// Path to a forge.project.toml manifest for multi-file execution
        #[arg(long, conflicts_with = "file")]
        manifest: Option<PathBuf>,
        /// Record every provider response as JSON fixtures for `forge test`
        #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
        record: Option<String>,
        /// Print the static execution plan (operations, cost, effects) and run nothing
        #[arg(long, conflicts_with = "record")]
        dry_run: bool,
    },
    /// Replay a .forge program from recorded fixtures (no provider calls)
    Test {
        /// Path to the .forge source file
        file: PathBuf,
        /// Fixture file to replay (default: <file>.fixtures.json beside the program)
        #[arg(long)]
        fixtures: Option<PathBuf>,
        /// File holding the program output this replay must reproduce
        #[arg(long)]
        expect: Option<PathBuf>,
    },
    /// Execute with full JSON trace output to stderr
    Trace {
        /// Path to the .forge source file
        file: PathBuf,
    },
    /// Start an interactive agent REPL session
    Agent {
        /// Path to a .forge file containing an agent declaration
        file: PathBuf,
    },
    /// Print an agent's declared wake surface: schedules, webhooks, correlations
    AgentInspect {
        /// Path to a .forge file containing an agent declaration
        file: PathBuf,
        /// Name of the agent to inspect (if the file has multiple agents)
        #[arg(long)]
        agent: Option<String>,
    },
    /// Estimate token usage and cost via static analysis (no API calls)
    Cost {
        /// Path to the .forge source file
        file: PathBuf,
    },
    /// Start an HTTP server for endpoint declarations
    Serve {
        /// Path to a .forge file containing endpoint declarations
        file: PathBuf,
        /// Host to bind to (overrides config)
        #[arg(long)]
        host: Option<String>,
        /// Port to bind to (overrides config)
        #[arg(long)]
        port: Option<u16>,
        /// Removed in v0.3: hot reload belongs to the app (#485). Hidden so a
        /// stale invocation gets the removal message, not clap's unknown flag.
        #[arg(long, hide = true)]
        watch: bool,
        /// Additional source files to merge (for multi-file projects)
        #[arg(long = "source", short = 's')]
        sources: Vec<PathBuf>,
        /// Path to forge.project.toml (enables project-level skill declarations)
        #[arg(long)]
        manifest: Option<PathBuf>,
    },
    /// Export an agent's knowledge and config as a .forgepkg.json package
    Export {
        /// Path to the .forge source file
        file: PathBuf,
        /// Name of the agent to export (if file has multiple agents)
        #[arg(long)]
        agent: Option<String>,
        /// Layers to export (comma-separated: config,knowledge,memory)
        #[arg(long, default_value = "config,knowledge")]
        layers: String,
        /// Output file path
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Import knowledge from a .forgepkg.json package into a local store
    Import {
        /// Path to the .forgepkg.json package
        package: PathBuf,
        /// Target knowledge store path
        #[arg(long)]
        into: String,
        /// Project scope for the target store; entries are tagged with it
        #[arg(long)]
        project_id: Option<String>,
        /// Confidence cap for imported entries (0.0-1.0)
        #[arg(long, default_value = "0.7")]
        confidence_cap: f32,
    },
    /// Inspect a .forgepkg.json package
    Inspect {
        /// Path to the .forgepkg.json package
        package: PathBuf,
    },
    /// Send a single event to an agent non-interactively and print the result
    Send {
        /// Path to a .forge file containing an agent declaration
        file: PathBuf,
        /// Event name to dispatch (e.g., "query", "ingest", "status")
        event: String,
        /// Arguments for the event handler (positional, matching handler params)
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Build a standalone binary from a .forge project
    Build {
        /// Path to a .forge file or directory containing forge.project.toml
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Entry source file for a multi-file build (overrides manifest [build].entry)
        #[arg(long)]
        entry: Option<PathBuf>,
        /// Additional source files for a multi-file build (overrides manifest [build].sources)
        #[arg(long = "source", short = 's')]
        sources: Vec<PathBuf>,
        /// Output binary name
        #[arg(long, short)]
        output: Option<String>,
        /// Path to forge.project.toml (overrides auto-detection)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Build with optimizations
        #[arg(long)]
        release: bool,
        /// Embed a forge.config.toml as default config
        #[arg(long)]
        embed_config: Option<PathBuf>,
        /// Validate without compiling
        #[arg(long)]
        dry_run: bool,
    },
    /// Generate skeleton FORGE code from a plain-text system description
    Fleet {
        /// Plain-text system description (e.g., "a chat system with moderator and logger")
        #[arg(long)]
        spec: String,
        /// Output directory (default: print to stdout)
        #[arg(long, short)]
        output: Option<PathBuf>,
    },
    /// Manage HMAC secrets for the wake-webhook driver (issue #335)
    Wake {
        #[command(subcommand)]
        action: WakeAction,
    },
    /// Inspect / recover persistent redb stores (issue #448)
    Store {
        #[command(subcommand)]
        action: StoreAction,
    },
    /// Scaffold a new project from a template (issue #481)
    Init {
        /// Directory to scaffold into
        dir: PathBuf,
        /// Template to scaffold
        #[arg(long, default_value = "pipeline")]
        template: String,
        /// Write into a non-empty directory
        #[arg(long)]
        force: bool,
        /// Print the files that would be written, and write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Print help, or the machine-readable command index with --json (#476)
    Help {
        /// Subcommand to print help for, as `forge help <command>`
        #[arg(conflicts_with = "json")]
        command: Vec<String>,
    },
}

#[derive(clap::Subcommand)]
enum StoreAction {
    /// Health-check every .redb file under the storage root; rotate the
    /// broken ones to <name>.bak-<timestamp> so the next run starts clean.
    Recover {
        /// Storage root directory (default: config storage path or .forge-data)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Only diagnose, never rename files
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum WakeAction {
    /// Register a new HMAC secret for `(agent, trigger)`. Secret bytes are
    /// read from stdin (trimmed); refuses to overwrite without `--force`.
    Register {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        trigger: String,
        #[arg(long)]
        force: bool,
    },
    /// Generate a fresh 32-byte secret for `(agent, trigger)`, upsert it,
    /// and print the hex-encoded value to stdout exactly once.
    Rotate {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        trigger: String,
    },
    /// List every `(agent, trigger)` pair with a registered secret. Secret
    /// material is never printed.
    List,
    /// Remove a registered secret. Reports whether a row was deleted.
    Delete {
        #[arg(long)]
        agent: String,
        #[arg(long)]
        trigger: String,
    },
}

impl Command {
    /// Subcommand name as used on the command line and in the JSON envelope.
    fn name(&self) -> &'static str {
        match self {
            Command::Parse { .. } => "parse",
            Command::Check { .. } => "check",
            Command::Explain { .. } => "explain",
            Command::Schema { .. } => "schema",
            Command::Run { .. } => "run",
            Command::Test { .. } => "test",
            Command::Trace { .. } => "trace",
            Command::Agent { .. } => "agent",
            Command::AgentInspect { .. } => "agent-inspect",
            Command::Cost { .. } => "cost",
            Command::Serve { .. } => "serve",
            Command::Export { .. } => "export",
            Command::Import { .. } => "import",
            Command::Inspect { .. } => "inspect",
            Command::Send { .. } => "send",
            Command::Build { .. } => "build",
            Command::Fleet { .. } => "fleet",
            Command::Wake { .. } => "wake",
            Command::Store { .. } => "store",
            Command::Init { .. } => "init",
            Command::Help { .. } => "help",
        }
    }
}

/// The executor polls a program's whole future tree on the calling thread, and
/// Windows sizes the main thread's stack at 1 MiB — deep flows, pools and
/// agents overflow it and abort (`ulimit -s 1024` reproduces this on Linux).
/// Run the CLI on a thread whose stack we choose instead.
// ponytail: 8 MiB, and it matches CI's RUST_MIN_STACK. The upgrade path is to
// flatten the executor's future nesting so no stack bump is needed at all.
const MAIN_STACK_BYTES: usize = 8 * 1024 * 1024;

fn main() -> anyhow::Result<()> {
    // First thing: every envelope's `duration_ms` is wall-clock time of the
    // command, not the time since `emit` first asked (#479).
    forge::cli_output::start_clock();
    let handle = std::thread::Builder::new()
        .name("forge".to_string())
        .stack_size(MAIN_STACK_BYTES)
        .spawn(run)
        .map_err(|e| anyhow::anyhow!("cannot start the forge runtime: {e}"))?;
    match handle.join() {
        Ok(result) => result,
        // Keep a panic in the CLI a panic of the process, as it was before.
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[tokio::main]
async fn run() -> anyhow::Result<()> {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => usage_exit(e),
    };
    let out = forge::cli_output::OutputMode::from_flags(cli.json, cli.fields);
    let command = cli.command;
    let name = command.name();
    if let Err(e) = dispatch(command, &out).await {
        out.fail(name, &e);
    }
    Ok(())
}

/// `forge serve --watch` was removed in v0.3 (#485): hot reload is the app's
/// job, not the language's. One message for the CLI error and its test.
const SERVE_WATCH_REMOVED: &str =
    "`forge serve --watch` was removed in v0.3: hot reload belongs to the app, not the language (see CHANGELOG, #485)";

/// A command line clap could not parse. `--help` and `--version` print as usual
/// and exit `0`; every other usage error exits `1`, not clap's default `2`,
/// which this CLI reserves for "warnings only". In JSON mode the error is one
/// envelope on stdout instead of clap's stderr text (#475).
fn usage_exit(e: clap::Error) -> ! {
    if !e.use_stderr() {
        let _ = e.print();
        forge::cli_output::exit(forge::cli_output::ExitCode::Success);
    }
    if usage_json_mode() {
        let command = argv_subcommand().unwrap_or_default();
        let suggestion = if command.is_empty() {
            "run forge --help".to_string()
        } else {
            format!("run forge {command} --help")
        };
        // `Error::render`'s `Display` is colour-unaware, so no ANSI escape
        // reaches the JSON string.
        let env = forge::cli_output::Envelope::error(
            command,
            forge::cli_output::ErrorInfo::new("usage", e.render().to_string())
                .with_suggestion(suggestion),
            "the command line could not be parsed",
        );
        forge::cli_output::emit(&env, None);
    }
    let _ = e.print();
    forge::cli_output::exit(forge::cli_output::ExitCode::Error);
}

/// JSON mode for a command line that did not parse, so the parsed `--json` flag
/// is unavailable: `--json` in argv, or `FORGE_OUTPUT=json`.
fn usage_json_mode() -> bool {
    forge::cli_output::OutputMode::from_flags(
        std::env::args().any(|arg| arg == "--json"),
        Vec::new(),
    )
    .json
}

/// The subcommand named in argv, for the usage-error envelope's `command` field.
/// Asked of clap's own command definition so the names cannot drift.
fn argv_subcommand() -> Option<String> {
    let names: Vec<String> = <Cli as CommandFactory>::command()
        .get_subcommands()
        .map(|command| command.get_name().to_string())
        .collect();
    std::env::args().skip(1).find(|arg| names.contains(arg))
}

/// A usage error raised by an introspection command whose argument names a
/// command that has no JSON contract (`forge schema <command>`): exit 1, one
/// envelope in JSON mode and stderr text otherwise (#476).
fn introspection_usage_error(
    out: &forge::cli_output::OutputMode,
    command: &str,
    message: String,
    suggestion: String,
) -> ! {
    if out.json {
        let env = forge::cli_output::Envelope::error(
            command,
            forge::cli_output::ErrorInfo::new("usage", message.clone()).with_suggestion(suggestion),
            format!("{command}: {message}"),
        );
        out.done(&env);
    }
    eprintln!("Error: {message}");
    eprintln!("suggestion: {suggestion}");
    forge::cli_output::exit(forge::cli_output::ExitCode::Error)
}

/// Dispatch a parsed command to its implementation.
async fn dispatch(command: Command, out: &forge::cli_output::OutputMode) -> anyhow::Result<()> {
    match command {
        Command::Parse { file } => {
            let source = read_source(&file)?;
            match forge::parser::parse(&source) {
                Ok(program) => {
                    let data = serde_json::json!({
                        "file": file.display().to_string(),
                        // The AST derives Debug, not Serialize; the debug tree is
                        // the same text human mode prints.
                        "ast": format!("{program:#?}"),
                    });
                    if !out.json {
                        println!("{program:#?}");
                    }
                    out.done(&forge::cli_output::Envelope::success(
                        "parse",
                        data,
                        format!("parsed {}", file.display()),
                    ));
                }
                Err(e) => {
                    let diag = e.to_diagnostic(&file.display().to_string());
                    if !out.json {
                        diag.render(&source);
                    }
                    let env = forge::cli_output::Envelope::error(
                        "parse",
                        forge::cli_output::ErrorInfo::new("parse", diag.message.clone())
                            .with_code(diag.code)
                            .with_suggestion(format!("forge explain {}", diag.code)),
                        format!("parse failed: {}", diag.message),
                    )
                    .with_data(serde_json::json!({
                        "file": file.display().to_string(),
                        "diagnostics": [forge::cli_output::diagnostic_json(&diag, Some(&source))],
                    }));
                    out.done(&env);
                }
            }
        }
        Command::Check {
            files,
            merge,
            manifest,
        } => {
            // Skills must be registered before resolving (#495), exactly as the
            // `run` path does: `--manifest` declares project skills, else the
            // config `skill_dirs` fallback applies. Nothing runs or is spawned.
            let loaded: Option<(forge::manifest::ProjectManifest, PathBuf)> = match manifest {
                Some(path) => {
                    let base_dir = path
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .to_path_buf();
                    Some((forge::manifest::ProjectManifest::load(&path)?, base_dir))
                }
                None => None,
            };
            // `check` runs no provider, so having no config at all is fine: it
            // only means no config-declared skills. A config that exists but
            // cannot be loaded is still an error (#447) — otherwise its
            // `skill_dirs` would silently go unregistered.
            let config = match forge::config::ForgeConfig::try_load_or_default() {
                Ok(config) => config,
                Err(forge::config::ConfigError::NoConfigurationFound { .. }) => {
                    forge::config::ForgeConfig::default_mock_config()
                }
                Err(e) => anyhow::bail!("{e}"),
            };
            let (m, bd) = match &loaded {
                Some((m, bd)) => (Some(m), Some(bd.as_path())),
                None => (None, None),
            };
            let skill_sigs = skill_signatures(&config, m, bd);

            // A manifest project is one composed program (#516). Explicit files
            // compose only with `--merge`: without it each file stands alone, so
            // `forge check a.forge b.forge` over unrelated programs still works.
            let (files, compose) = match loaded {
                Some((m, bd)) if files.is_empty() => (m.resolve_sources(&bd)?, true),
                _ => (files, merge),
            };

            let mut parsed_programs = Vec::new();

            for file in &files {
                let source = read_source(file)?;
                let program = parse_or_exit(&source, file, "check", out);
                parsed_programs.push((program, file.display().to_string(), source));
            }
            let source_files: Vec<_> = parsed_programs
                .iter()
                .map(|(p, f, s)| forge::compose::SourceFile {
                    path: f.clone(),
                    source: s.clone(),
                    program: p.clone(),
                })
                .collect();

            let all_diagnostics = if compose {
                // One composed program: the checkers run once on the merge, so a
                // lifecycle declared in one source resolves from another (#516).
                // The resolver and the boundary check stay per file.
                match check_source_files(&source_files, &skill_sigs) {
                    Ok(diagnostics) => diagnostics,
                    Err(errs) => {
                        let messages: Vec<String> = errs.iter().map(|e| e.to_string()).collect();
                        if !out.json {
                            for e in &errs {
                                eprintln!("Merge error: {e}");
                            }
                        }
                        let env = forge::cli_output::Envelope::error(
                            "check",
                            forge::cli_output::ErrorInfo::new("check", messages.join("; "))
                                .with_suggestion(
                                    "fix the merge conflicts between the listed files".to_string(),
                                ),
                            "merge failed before checking",
                        );
                        out.done(&env);
                    }
                }
            } else {
                // Explicit files without `--merge`: each is checked on its own,
                // so a set of unrelated programs (each with its own `fn main`)
                // is not reported as one broken composition.
                check_files_individually(&source_files, &skill_sigs)
            };

            let has_errors = all_diagnostics
                .iter()
                .any(|d| d.kind == forge::diagnostic::DiagnosticKind::Error);
            let next_steps = forge::cli_output::explain_next_steps(&all_diagnostics);
            let data = serde_json::json!({
                "files": files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>(),
                "diagnostics": all_diagnostics
                    .iter()
                    .map(|d| {
                        // No parsed source for this file means no position to
                        // report; `diagnostic_json` then emits null line/col.
                        let source = parsed_programs
                            .iter()
                            .find(|(_, f, _)| f == &d.file)
                            .map(|(_, _, s)| s.as_str());
                        forge::cli_output::diagnostic_json(d, source)
                    })
                    .collect::<Vec<_>>(),
            });

            let env = if has_errors {
                let first_code = all_diagnostics
                    .iter()
                    .find(|d| d.kind == forge::diagnostic::DiagnosticKind::Error)
                    .map(|d| d.code.to_string());
                let mut info = forge::cli_output::ErrorInfo::new(
                    "check",
                    format!(
                        "{} error(s) in {} file(s)",
                        error_count(&all_diagnostics),
                        files.len()
                    ),
                );
                if let Some(code) = first_code {
                    info = info.with_code(code);
                }
                forge::cli_output::Envelope::error("check", info, "check found errors")
                    .with_data(data)
                    .with_next_steps(next_steps)
            } else if all_diagnostics.is_empty() {
                forge::cli_output::Envelope::success(
                    "check",
                    data,
                    format!("{} file(s) checked, no diagnostics", files.len()),
                )
            } else {
                forge::cli_output::Envelope::new(
                    "check",
                    forge::cli_output::Status::Warning,
                    data,
                    format!(
                        "{} file(s) checked, {} warning(s)",
                        files.len(),
                        all_diagnostics.len()
                    ),
                )
                .with_warnings(warning_messages(&all_diagnostics))
            };

            if !out.json {
                if all_diagnostics.is_empty() {
                    println!("OK");
                } else {
                    // Render diagnostics for each file with its source
                    for diag in &all_diagnostics {
                        if let Some((_, _, source)) =
                            parsed_programs.iter().find(|(_, f, _)| f == &diag.file)
                        {
                            diag.render(source);
                        }
                    }
                }
            }
            out.done(&env);
        }
        Command::Explain { code, list } => {
            if list {
                let data = serde_json::json!({
                    "codes": forge::diagnostic_codes::CODES
                        .iter()
                        .map(|i| serde_json::json!({"code": i.code, "title": i.title}))
                        .collect::<Vec<_>>(),
                });
                if !out.json {
                    for info in forge::diagnostic_codes::CODES {
                        println!("{} — {}", info.code, info.title);
                    }
                }
                out.done(&forge::cli_output::Envelope::success(
                    "explain",
                    data,
                    format!(
                        "listed {} diagnostic code(s)",
                        forge::diagnostic_codes::CODES.len()
                    ),
                ));
            } else {
                let code = code.unwrap_or_default();
                match forge::diagnostic_codes::lookup(&code) {
                    Some(info) => {
                        if !out.json {
                            println!("{} — {}", info.code, info.title);
                            println!();
                            println!("{}", info.explain);
                        }
                        let data = serde_json::json!({
                            "code": info.code,
                            "title": info.title,
                            "explain": info.explain,
                        });
                        out.done(&forge::cli_output::Envelope::success(
                            "explain",
                            data,
                            format!("{} — {}", info.code, info.title),
                        ));
                    }
                    None => {
                        if !out.json {
                            eprintln!("unknown code {}; run `forge explain --list`", code);
                        }
                        let env = forge::cli_output::Envelope::error(
                            "explain",
                            forge::cli_output::ErrorInfo::new(
                                "runtime",
                                format!("unknown code {code}"),
                            )
                            .with_suggestion("run `forge explain --list`"),
                            format!("unknown code {code}"),
                        );
                        out.done(&env);
                    }
                }
            }
        }
        Command::Schema { command, all } => {
            let schema = match (command, all) {
                (_, true) => forge::cli_schema::all(),
                (Some(name), false) => match forge::cli_schema::envelope_for(&name) {
                    Some(schema) => schema,
                    None => introspection_usage_error(
                        out,
                        "schema",
                        format!("unknown command '{name}'"),
                        format!(
                            "run `forge schema --all`; commands with a schema: {}",
                            forge::cli_schema::commands().join(", ")
                        ),
                    ),
                },
                (None, false) => forge::cli_schema::envelope_only(),
            };
            println!("{}", serde_json::to_string_pretty(&schema)?);
            forge::cli_output::exit(forge::cli_output::ExitCode::Success);
        }
        Command::Run {
            file,
            manifest,
            record,
            dry_run,
        } => {
            if dry_run {
                if manifest.is_some() {
                    anyhow::bail!(
                        "--manifest is not supported with --dry-run: a dry run plans one .forge \
                         file, use `forge cost <file>` for single-file plans"
                    );
                }
                let Some(file) = file else {
                    anyhow::bail!("--dry-run requires a .forge file");
                };
                return dry_run_program(&file, out);
            }
            if let Some(record) = record {
                let Some(file) = file else {
                    anyhow::bail!(
                        "--record requires a program file: forge run <program.forge> --record [path] \
                         (--manifest recording is not supported yet)"
                    );
                };
                let path = if record.is_empty() {
                    forge::llm::fixtures::default_path(&file)
                } else {
                    PathBuf::from(record)
                };
                forge::llm::fixtures::set_mode(forge::llm::fixtures::FixtureMode::Record(path));
                run_program(&file, "run", false, out).await?;
            } else if let Some(manifest_path) = manifest {
                run_manifest(&manifest_path, false, out).await?;
            } else if let Some(file) = file {
                run_program(&file, "run", false, out).await?;
            } else {
                anyhow::bail!("either a .forge file or --manifest is required");
            }
        }
        Command::Test {
            file,
            fixtures,
            expect,
        } => {
            let path = fixtures.unwrap_or_else(|| forge::llm::fixtures::default_path(&file));
            if !path.exists() {
                if !out.json {
                    eprintln!(
                        "no fixtures at {}; record them with: forge run {} --record",
                        path.display(),
                        file.display()
                    );
                }
                let env = forge::cli_output::Envelope::error(
                    "test",
                    forge::cli_output::ErrorInfo::new(
                        "io",
                        format!("no fixtures at {}", path.display()),
                    )
                    .with_suggestion(format!("forge run {} --record", file.display())),
                    "test could not replay: fixtures missing",
                )
                .with_data(serde_json::json!({
                    "file": file.display().to_string(),
                    "fixtures": path.display().to_string(),
                }));
                out.done(&env);
            }
            if let Some(expect) = expect {
                check_expected_output(&file, &path, &expect, out).await?;
            } else {
                forge::llm::fixtures::set_mode(forge::llm::fixtures::FixtureMode::Replay(path));
                run_program(&file, "test", false, out).await?;
            }
        }
        Command::Trace { file } => {
            run_program(&file, "trace", true, out).await?;
        }
        Command::Agent { file } => {
            if out.json {
                out.unsupported("agent");
            }
            run_agent(&file).await?;
        }
        Command::AgentInspect { file, agent } => {
            if out.json {
                out.unsupported("agent-inspect");
            }
            run_agent_inspect(&file, agent.as_deref())?;
        }
        Command::Cost { file } => {
            let source = read_source(&file)?;
            let program = parse_or_exit(&source, &file, "cost", out);
            // Same static pass as `run --dry-run`: no provider is built, but
            // skills resolve from the configuration found as usual plus the
            // `forge.project.toml` beside the program when present.
            let config = forge::config::ForgeConfig::load_or_default()?;
            let scope = match load_program_scope(&file, &config, true) {
                Ok(scope) => scope,
                Err(e) => report_skill_load_error("cost", e, out),
            };
            let diagnostics =
                check_single_program(&program, &file.display().to_string(), &scope.signatures());
            if error_count(&diagnostics) > 0 {
                blocked_program(
                    "cost",
                    &file,
                    &source,
                    &diagnostics,
                    serde_json::json!({}),
                    false,
                    out,
                );
            }
            if !diagnostics.is_empty() && !out.json {
                forge::diagnostic::render_diagnostics(&source, &diagnostics);
            }
            let estimate = forge::cost_estimator::estimate(&program, &config);
            if !out.json {
                print!("{}", estimate);
            }
            let data = plan_json(&file, &estimate);
            let context = format!(
                "estimated {} LLM operation(s) in {}",
                estimate.operations.len(),
                file.display()
            );
            // `cost` estimates only: nothing is spent, so the envelope keeps its
            // default `cost: 0.0` (#528) and the estimate stays in `data`.
            // Warnings do not block the estimate but keep `forge check`'s exit
            // code 2, as with `run --dry-run`.
            let env = if diagnostics.is_empty() {
                forge::cli_output::Envelope::success("cost", data, context)
            } else {
                forge::cli_output::Envelope::new(
                    "cost",
                    forge::cli_output::Status::Warning,
                    data,
                    context,
                )
                .with_warnings(warning_messages(&diagnostics))
            };
            out.done(&env);
        }
        Command::Serve {
            file,
            host,
            port,
            watch,
            sources,
            manifest,
        } => {
            if watch {
                // #485 — hot reload left core in v0.3: the app owns its dev loop.
                usage_exit(clap::Error::raw(
                    clap::error::ErrorKind::UnknownArgument,
                    SERVE_WATCH_REMOVED,
                ));
            }
            if out.json {
                out.unsupported("serve");
            }
            serve_program(&file, &sources, host, port, manifest.as_deref()).await?;
        }
        Command::Export {
            file,
            agent,
            layers,
            output,
        } => {
            let source = read_source(&file)?;
            let program = parse_or_exit(&source, &file, "export", out);

            // Find the agent declaration
            let agent_decl = if let Some(ref name) = agent {
                program
                    .items
                    .iter()
                    .find_map(|item| match &item.node {
                        TopLevel::Agent(a) if a.name.node == *name => Some(a.as_ref().clone()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("no agent named '{}' found in {}", name, file.display())
                    })?
            } else {
                program
                    .items
                    .iter()
                    .find_map(|item| match &item.node {
                        TopLevel::Agent(a) => Some(a.as_ref().clone()),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!("no agent declaration found in {}", file.display())
                    })?
            };

            let layer_set: Vec<&str> = layers.split(',').map(|s| s.trim()).collect();

            // Build schema from AST if "config" layer requested
            let schema = if layer_set.contains(&"config") {
                let fields: Vec<SchemaField> = agent_decl
                    .memory
                    .iter()
                    .map(|f| SchemaField {
                        name: f.node.name.clone(),
                        field_type: format!("{:?}", f.node.type_name.node),
                        default: None,
                    })
                    .collect();

                let knowledge_config =
                    agent_decl
                        .knowledge
                        .as_ref()
                        .map(|k| SchemaKnowledgeConfig {
                            max_entries: k.node.max_entries.as_ref().map(|m| m.node as usize),
                            retention_days: k.node.retention.as_ref().map(|r| {
                                use forge::ast::DurationUnit;
                                let dur = &r.node;
                                match dur.unit {
                                    DurationUnit::Days => dur.value,
                                    DurationUnit::Hours => dur.value / 24,
                                    DurationUnit::Minutes => dur.value / 1440,
                                    DurationUnit::Seconds => dur.value / 86400,
                                }
                            }),
                        });

                AgentSchema {
                    fields,
                    knowledge_config,
                }
            } else {
                AgentSchema {
                    fields: vec![],
                    knowledge_config: None,
                }
            };

            // Load knowledge entries if "knowledge" layer requested
            let knowledge = if layer_set.contains(&"knowledge") {
                match agent_decl.knowledge.as_ref() {
                    Some(k) => {
                        let (store_path, project_id) =
                            forge::runtime::knowledge_store::resolve_store_config(&k.node);
                        let store = KnowledgeStore::new_scoped(
                            &store_path,
                            project_id.as_deref(),
                            None,
                            None,
                        )?;
                        store.export_entries()
                    }
                    None => vec![],
                }
            } else {
                vec![]
            };

            let agent_name = agent_decl.name.node.clone();
            let knowledge_len = knowledge.len();
            let pkg = build_package(&agent_name, &agent_name, None, schema, knowledge);
            let json = serde_json::to_string_pretty(&pkg)?;

            match output {
                Some(path) => {
                    std::fs::write(&path, &json)?;
                    if !out.json {
                        println!("exported to {}", path.display());
                    }
                    out.done(&forge::cli_output::Envelope::success(
                        "export",
                        serde_json::json!({
                            "agent": agent_name,
                            "layers": layer_set,
                            "output": path.display().to_string(),
                            "entries": knowledge_len,
                        }),
                        format!("exported {agent_name} to {}", path.display()),
                    ));
                }
                None => {
                    let default_path = format!("{}.forgepkg.json", agent_name);
                    std::fs::write(&default_path, &json)?;
                    if !out.json {
                        println!("exported to {}", default_path);
                    }
                    out.done(&forge::cli_output::Envelope::success(
                        "export",
                        serde_json::json!({
                            "agent": agent_name,
                            "layers": layer_set,
                            "output": default_path,
                            "entries": knowledge_len,
                        }),
                        format!("exported {agent_name} to {default_path}"),
                    ));
                }
            }
        }
        Command::Import {
            package,
            into,
            project_id,
            confidence_cap,
        } => {
            if let Some(id) = &project_id {
                let invalid_component = id
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..");
                let forbidden_char = id.chars().any(|c| {
                    matches!(c, '\\' | ':' | '{' | '}' | '"') || c.is_whitespace() || c.is_control()
                });
                if invalid_component || forbidden_char {
                    anyhow::bail!(
                        "invalid --project-id '{}': expected a relative scope such as 'repo-a' or 'owner/name'",
                        id
                    );
                }
            }
            let json = std::fs::read_to_string(&package)
                .map_err(|e| anyhow::anyhow!("could not read {}: {}", package.display(), e))?;
            let pkg =
                load_package(&json).map_err(|e| anyhow::anyhow!("invalid package: {:?}", e))?;
            verify_integrity(&pkg)
                .map_err(|e| anyhow::anyhow!("integrity check failed: {:?}", e))?;

            let mut entries = prepare_imported_entries(&pkg, confidence_cap);
            for entry in &mut entries {
                entry.project_id = project_id.clone();
            }
            // Import must never evict existing entries; `None` would apply the
            // default 10,000-entry cap and `merge_imported` would evict to fit.
            let mut store =
                KnowledgeStore::new_scoped(&into, project_id.as_deref(), Some(usize::MAX), None)?;
            let count = store.merge_imported(entries)?;

            let message = match &project_id {
                Some(id) => format!(
                    "imported {} entries into {} for project '{}'",
                    count, into, id
                ),
                None => format!("imported {} entries into {}", count, into),
            };
            if !out.json {
                println!("{message}");
            }
            out.done(&forge::cli_output::Envelope::success(
                "import",
                serde_json::json!({
                    "package": package.display().to_string(),
                    "into": into,
                    "imported": count,
                    "confidence_cap": confidence_cap,
                    "project_id": project_id,
                }),
                message,
            ));
        }
        Command::Inspect { package } => {
            let json = std::fs::read_to_string(&package)
                .map_err(|e| anyhow::anyhow!("could not read {}: {}", package.display(), e))?;
            let pkg =
                load_package(&json).map_err(|e| anyhow::anyhow!("invalid package: {:?}", e))?;
            let rendered = inspect_package(&pkg);
            if !out.json {
                print!("{}", rendered);
            }
            out.done(&forge::cli_output::Envelope::success(
                "inspect",
                serde_json::json!({
                    "package": package.display().to_string(),
                    "inspection": rendered,
                }),
                format!("inspected {}", package.display()),
            ));
        }
        Command::Send { file, event, args } => {
            send_to_agent(&file, &event, args, out).await?;
        }
        Command::Build {
            path,
            entry,
            sources,
            output,
            manifest,
            release,
            embed_config,
            dry_run,
        } => {
            build_program(
                &path,
                BuildProgramOptions {
                    entry: entry.as_deref(),
                    sources: &sources,
                    output: output.as_deref(),
                    manifest_path: manifest.as_deref(),
                    release,
                    embed_config,
                    dry_run,
                },
                out,
            )
            .await?;
        }
        Command::Fleet { spec, output } => {
            if out.json {
                out.unsupported("fleet");
            }
            let result = forge::fleet::generate(&spec)?;
            match output {
                Some(dir) => {
                    forge::fleet::write_to_dir(&result, &dir)?;
                }
                None => {
                    print!("{}", result.source);
                }
            }
        }
        Command::Wake { action } => {
            run_wake_command(action, out)?;
        }
        Command::Store { action } => {
            run_store_command(action, out)?;
        }
        Command::Init {
            dir,
            template,
            force,
            dry_run,
        } => {
            let files = forge::init::scaffold(&dir, &template, force, dry_run)?;
            let verb = if dry_run {
                "would write into"
            } else {
                "created"
            };
            if !out.json {
                println!("{verb} {}:", dir.display());
                for path in &files {
                    println!("  {path}");
                }
            }
            out.done(&forge::cli_output::Envelope::success(
                "init",
                serde_json::json!({
                    "dir": dir.display().to_string(),
                    "template": template,
                    "dry_run": dry_run,
                    "files": files,
                }),
                format!("{verb} {}", dir.display()),
            ));
        }
        Command::Help { command } => {
            // `forge help --json` prints the index for the whole CLI. JSON mode
            // with a command name is a usage error, exactly as `forge help
            // --json <command>` is today: JSON mode is one envelope per
            // command, and a help page is not an envelope. `--json` cannot
            // reach this point with a name (clap rejects the conflict), but
            // `FORGE_OUTPUT=json` can, and must not print text.
            if out.json {
                if command.is_empty() {
                    println!("{}", serde_json::to_string_pretty(&help_index())?);
                    forge::cli_output::exit(forge::cli_output::ExitCode::Success);
                }
                introspection_usage_error(
                    out,
                    "help",
                    format!(
                        "JSON mode (`--json` or FORGE_OUTPUT=json) cannot be combined with a command name ('{}')",
                        command.join(" ")
                    ),
                    format!(
                        "run `forge help --json` for the index, or `forge help {}` without JSON mode",
                        command.join(" ")
                    ),
                );
            }
            print_help_for(&command);
        }
    }

    Ok(())
}

/// `forge help --json`: the command index, built from clap's own definition
/// (#476) so commands, flags and their required/value-taking shape cannot drift
/// from the CLI. `json_supported` and the exit-code table are the only policy
/// here, and both live with the schemas in [`forge::cli_schema`].
///
/// Nested subcommands (`wake register`, `store recover`) are listed as their
/// own entries, named with a space, so every flag is reachable.
fn help_index() -> serde_json::Value {
    let cli = <Cli as CommandFactory>::command();
    // clap keeps global flags on the root command and matches them at any
    // depth, so `get_arguments()` never yields them for a subcommand. They are
    // listed on every command anyway: that is where they are accepted.
    let globals: Vec<serde_json::Value> = cli
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .map(arg_json)
        .collect();
    let mut commands = Vec::new();
    collect_commands(&cli, "", "", &globals, &mut commands);
    serde_json::json!({
        "commands": commands,
        "exit_codes": forge::cli_schema::exit_codes(),
        "env": forge::cli_schema::env_vars(),
    })
}

fn collect_commands(
    parent: &clap::Command,
    prefix: &str,
    top: &str,
    globals: &[serde_json::Value],
    out: &mut Vec<serde_json::Value>,
) {
    for subcommand in parent.get_subcommands() {
        let name = if prefix.is_empty() {
            subcommand.get_name().to_string()
        } else {
            format!("{prefix} {}", subcommand.get_name())
        };
        // Nested actions inherit the top-level command's JSON contract.
        let top = if prefix.is_empty() {
            name.as_str()
        } else {
            top
        };
        let mut args: Vec<serde_json::Value> = subcommand
            .get_arguments()
            // clap's auto-generated help/version flags are not part of the
            // command's own surface.
            .filter(|arg| !matches!(arg.get_id().as_str(), "help" | "version"))
            .map(arg_json)
            .collect();
        args.extend(globals.iter().cloned());
        out.push(serde_json::json!({
            "name": name,
            "about": subcommand.get_about().map(|a| a.to_string()),
            "args": args,
            "json_supported": forge::cli_schema::json_supported(top),
        }));
        collect_commands(subcommand, &name, top, globals, out);
    }
}

fn arg_json(arg: &clap::Arg) -> serde_json::Value {
    serde_json::json!({
        "name": arg.get_long().unwrap_or(arg.get_id().as_str()),
        "long": arg.get_long(),
        "required": arg.is_required_set(),
        "takes_value": arg.get_action().takes_values(),
        "help": arg.get_help().map(|h| h.to_string()),
    })
}

/// `forge help [COMMAND...]`: clap's long help, exactly as the built-in help
/// subcommand printed it, then exit 0. An unknown name is a usage error.
fn print_help_for(path: &[String]) -> ! {
    let mut command = <Cli as CommandFactory>::command();
    // clap propagates global flags into a subcommand while parsing; a cloned
    // subcommand printed stand-alone would not show them.
    let globals: Vec<clap::Arg> = command
        .get_arguments()
        .filter(|arg| arg.is_global_set())
        .cloned()
        .collect();
    for name in path {
        match command.find_subcommand(name).cloned() {
            // A stand-alone clone is unbuilt, so the root's
            // `disable_help_subcommand` has not reached it yet: clap would
            // synthesise its auto `help` subcommand and the page would list a
            // command that `forge <path> --help` does not have.
            Some(subcommand) => command = subcommand.disable_help_subcommand(true),
            None => usage_exit(command.error(
                clap::error::ErrorKind::InvalidSubcommand,
                format!("unrecognized subcommand '{name}'"),
            )),
        }
    }
    if !path.is_empty() {
        // clap sets the bin name of a subcommand while parsing; stand-alone it
        // would print `Usage: check ...` instead of `Usage: forge check ...`.
        command = command
            .bin_name(format!("forge {}", path.join(" ")))
            .args(globals);
    }
    // clap's built-in help subcommand printed the long form only for commands
    // that declare one (`Command::long_help_exists` is crate-private).
    let use_long = command.get_long_about().is_some()
        || command
            .get_arguments()
            .any(|arg| arg.get_long_help().is_some());
    let _ = if use_long {
        command.print_long_help()
    } else {
        command.print_help()
    };
    forge::cli_output::exit(forge::cli_output::ExitCode::Success)
}

/// Handle `forge wake <action>` — manages HMAC secrets for `WebhookDriver`
/// (issue #335). All paths open the unified storage database via the config
/// loader so they see the same `FORGE_WAKE_SECRETS` table as `forge serve`.
/// #448: `forge store recover` — health-check every .redb file under the
/// storage root; rotate broken ones to `<name>.bak-<timestamp>` so the next
/// run starts clean instead of wedging or dying on an opaque version abort.
fn run_store_command(
    action: StoreAction,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    match action {
        StoreAction::Recover { root, dry_run } => {
            let root = match root {
                Some(r) => r,
                None => {
                    let config = forge::config::ForgeConfig::load_or_default()?;
                    std::path::PathBuf::from(
                        config
                            .storage
                            .as_ref()
                            .map(|s| s.root.clone())
                            .unwrap_or_else(|| Some(".forge-data".to_string()))
                            .unwrap_or_else(|| ".forge-data".to_string()),
                    )
                }
            };
            if !root.exists() {
                anyhow::bail!("storage root {} does not exist", root.display());
            }

            let mut broken = 0usize;
            let mut healthy = 0usize;
            let mut rotated: Vec<serde_json::Value> = Vec::new();
            let mut entries: Vec<_> = std::fs::read_dir(&root)?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().map(|x| x == "redb").unwrap_or(false))
                .collect();
            entries.sort();

            for path in entries {
                if !out.json {
                    print!("checking {} … ", path.display());
                }
                match forge::runtime::storage::ForgeStorage::open(&path) {
                    Ok(_) => {
                        if !out.json {
                            println!("ok");
                        }
                        healthy += 1;
                    }
                    Err(e) => {
                        broken += 1;
                        if !out.json {
                            println!("BROKEN: {e}");
                        }
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)?
                            .as_secs();
                        let backup = path.with_extension(format!("redb.bak-{ts}"));
                        if dry_run {
                            if !out.json {
                                println!("  dry-run: would rotate to {}", backup.display());
                            }
                        } else {
                            std::fs::rename(&path, &backup)?;
                            if !out.json {
                                println!("  rotated to {}", backup.display());
                            }
                        }
                        rotated.push(serde_json::json!({
                            "path": path.display().to_string(),
                            "backup": backup.display().to_string(),
                            "error": e.to_string(),
                            "rotated": !dry_run,
                        }));
                    }
                }
            }

            if !out.json {
                if dry_run {
                    println!(
                        "dry-run complete: {healthy} healthy, {broken} broken (nothing moved)"
                    );
                } else {
                    println!("done: {healthy} healthy, {broken} rotated");
                }
            }
            let env = forge::cli_output::Envelope::success(
                "store",
                serde_json::json!({
                    "action": "recover",
                    "root": root.display().to_string(),
                    "dry_run": dry_run,
                    "healthy": healthy,
                    "broken": broken,
                    "stores": rotated,
                }),
                format!("{healthy} healthy, {broken} broken store(s)"),
            );
            out.done(&env);
        }
    }
}

fn run_wake_command(action: WakeAction, out: &forge::cli_output::OutputMode) -> anyhow::Result<()> {
    use std::io::Read;
    let config = forge::config::ForgeConfig::load_or_default()?;
    let storage = open_forge_storage(&config)?;

    match action {
        WakeAction::Register {
            agent,
            trigger,
            force,
        } => {
            if !force && storage.lookup_wake_secret(&agent, &trigger)?.is_some() {
                anyhow::bail!(
                    "a secret is already registered for {}:{} — pass --force to replace it",
                    agent,
                    trigger
                );
            }
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| anyhow::anyhow!("failed to read secret from stdin: {e}"))?;
            let secret = buf.trim();
            if secret.is_empty() {
                anyhow::bail!("refusing to register an empty secret");
            }
            storage.upsert_wake_secret(&agent, &trigger, secret)?;
            let chars = secret.len();
            if !out.json {
                eprintln!(
                    "registered wake secret for {}:{} ({} chars)",
                    agent, trigger, chars
                );
            }
            out.done(&forge::cli_output::Envelope::success(
                "wake",
                serde_json::json!({
                    "action": "register",
                    "agent": agent,
                    "trigger": trigger,
                    "chars": chars,
                }),
                format!("registered wake secret for {agent}:{trigger}"),
            ));
        }
        WakeAction::Rotate { agent, trigger } => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom failed: {e}"))?;
            let hex = hex::encode(bytes);
            storage.upsert_wake_secret(&agent, &trigger, &hex)?;
            // Print once. Stderr gets the warning; stdout gets only the
            // secret so scripts can capture it cleanly.
            if !out.json {
                eprintln!(
                    "rotated wake secret for {}:{}. Store this now — it will not be shown again:",
                    agent, trigger
                );
                println!("{hex}");
            }
            out.done(&forge::cli_output::Envelope::success(
                "wake",
                serde_json::json!({
                    "action": "rotate",
                    "agent": agent,
                    "trigger": trigger,
                    // Shown exactly once, as in human mode.
                    "secret": hex,
                }),
                format!("rotated wake secret for {agent}:{trigger}; it will not be shown again"),
            ));
        }
        WakeAction::List => {
            let pairs = storage.list_wake_triggers()?;
            if !out.json {
                if pairs.is_empty() {
                    eprintln!("(no wake secrets registered)");
                } else {
                    for (agent, trigger) in &pairs {
                        println!("{agent}:{trigger}");
                    }
                }
            }
            let data = serde_json::json!({
                "action": "list",
                "triggers": pairs
                    .iter()
                    .map(|(a, t)| serde_json::json!({"agent": a, "trigger": t}))
                    .collect::<Vec<_>>(),
            });
            out.done(&forge::cli_output::Envelope::success(
                "wake",
                data,
                format!("{} registered wake secret(s)", pairs.len()),
            ));
        }
        WakeAction::Delete { agent, trigger } => {
            let removed = storage.delete_wake_secret(&agent, &trigger)?;
            if !out.json {
                if removed {
                    eprintln!("deleted wake secret for {}:{}", agent, trigger);
                } else {
                    eprintln!("no wake secret for {}:{} (nothing removed)", agent, trigger);
                }
            }
            out.done(&forge::cli_output::Envelope::success(
                "wake",
                serde_json::json!({
                    "action": "delete",
                    "agent": agent,
                    "trigger": trigger,
                    "removed": removed,
                }),
                format!("delete {agent}:{trigger}: removed={removed}"),
            ));
        }
    }
}

/// Open the FORGE persistent storage database (issue #48/#57).
///
/// Uses the unified storage root configured via `[storage]` in forge.config.toml
/// (issue #253), with env-var override and knowledge.store_path fallback.
fn open_forge_storage(
    config: &forge::config::ForgeConfig,
) -> anyhow::Result<forge::runtime::storage::SharedStorage> {
    let storage = forge::runtime::storage::ForgeStorage::open_from_config(
        config.storage.as_ref(),
        None,
        forge::runtime::storage::ForgeStorage::WAKE_SECRETS_DB,
    )
    .map_err(|e| anyhow::anyhow!("failed to open storage: {}", e))?;
    Ok(Arc::new(storage))
}

/// Open agent-state storage for `forge run` only when it is opted into via a
/// non-empty `FORGE_STORAGE_ROOT` or `[storage] root` (#601). Returns `None`
/// without falling back to `./.forge-data` or creating a directory.
fn open_forge_run_storage(
    config: &forge::config::ForgeConfig,
) -> anyhow::Result<Option<forge::runtime::storage::SharedStorage>> {
    let storage = forge::runtime::storage::ForgeStorage::open_opt_in_from_config(
        config.storage.as_ref(),
        forge::runtime::storage::ForgeStorage::WAKE_SECRETS_DB,
    )
    .map_err(|e| match e {
        forge::runtime::storage::StorageError::RootInUse { .. } => anyhow::anyhow!("{e}"),
        other => anyhow::anyhow!("failed to open storage: {other}"),
    })?;
    Ok(storage.map(Arc::new))
}

fn read_source(file: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(file)
        .map_err(|e| anyhow::anyhow!("could not read {}: {}", file.display(), e))
}

/// Parse a source file, or terminate. Human mode renders the diagnostic to
/// stderr as before; JSON mode emits a `parse` error envelope (#475).
fn parse_or_exit(
    source: &str,
    file: &Path,
    command: &str,
    out: &forge::cli_output::OutputMode,
) -> forge::ast::Program {
    match forge::parser::parse(source) {
        Ok(program) => program,
        Err(e) => {
            let diag = e.to_diagnostic(&file.display().to_string());
            if !out.json {
                diag.render(source);
            }
            let env = forge::cli_output::Envelope::error(
                command,
                forge::cli_output::ErrorInfo::new("parse", diag.message.clone())
                    .with_code(diag.code)
                    .with_suggestion(format!("forge explain {}", diag.code)),
                format!("{command} failed: {}", diag.message),
            )
            .with_data(serde_json::json!({
                "file": file.display().to_string(),
                "diagnostics": [forge::cli_output::diagnostic_json(&diag, Some(source))],
            }));
            out.done(&env)
        }
    }
}

/// Number of error diagnostics: the count every blocking decision uses.
fn error_count(diagnostics: &[forge::diagnostic::Diagnostic]) -> usize {
    diagnostics
        .iter()
        .filter(|d| d.kind == forge::diagnostic::DiagnosticKind::Error)
        .count()
}

/// Envelope `warnings` entries: only diagnostics of kind Warning belong there.
fn warning_messages(diagnostics: &[forge::diagnostic::Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .filter(|d| d.kind == forge::diagnostic::DiagnosticKind::Warning)
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect()
}

/// Envelope for a `run`/`trace` that was blocked by static diagnostics.
fn blocked_run_envelope(
    command: &str,
    check_hint: &str,
    diagnostics: &[forge::diagnostic::Diagnostic],
    data: serde_json::Value,
) -> forge::cli_output::Envelope {
    let errors = error_count(diagnostics);
    let warnings = diagnostics.len() - errors;
    let mut steps = forge::cli_output::explain_next_steps(diagnostics);
    steps.insert(0, check_hint.to_string());
    forge::cli_output::Envelope::error(
        command,
        forge::cli_output::ErrorInfo::new(
            "check",
            format!(
                "{} diagnostic(s) blocked execution ({errors} error(s), {warnings} warning(s))",
                diagnostics.len()
            ),
        )
        .with_suggestion(check_hint),
        format!("{command} did not start: static checks failed"),
    )
    .with_data(data)
    .with_next_steps(steps)
}

/// Human-mode end of a blocked run (#547): after the diagnostics, one line
/// naming what stopped it. `errors` is the count the blocking decision used.
fn report_blocked_run(command: &str, errors: usize) {
    eprintln!("{command} blocked: {errors} error(s); nothing was executed");
}

/// Shared blocked-program response: diagnostics on stderr in human mode (plus
/// the blocked line when the command prints one), or the blocked-run envelope
/// in JSON mode. `data` carries only the command-specific keys; the shared
/// `file`, `blocked` and `diagnostics` are filled in here, and `warnings`
/// lists only diagnostics of kind Warning.
fn blocked_program(
    command: &str,
    file: &Path,
    source: &str,
    diagnostics: &[forge::diagnostic::Diagnostic],
    mut data: serde_json::Value,
    human_blocked_line: bool,
    out: &forge::cli_output::OutputMode,
) -> ! {
    if !out.json {
        forge::diagnostic::render_diagnostics(source, diagnostics);
        if human_blocked_line {
            report_blocked_run(command, error_count(diagnostics));
        }
    }
    data["file"] = serde_json::json!(file.display().to_string());
    data["blocked"] = serde_json::json!(true);
    data["diagnostics"] = serde_json::json!(diagnostics
        .iter()
        .map(|d| forge::cli_output::diagnostic_json(d, Some(source)))
        .collect::<Vec<_>>());
    let hint = format!("forge check --json {}", file.display());
    out.done(
        &blocked_run_envelope(command, &hint, diagnostics, data)
            .with_warnings(warning_messages(diagnostics)),
    );
}

/// The static plan `forge cost --json` and `forge run --dry-run --json` both
/// report: LLM operations, effect sites, and the token/cost totals (#477).
fn plan_json(file: &Path, estimate: &forge::cost_estimator::CostEstimate) -> serde_json::Value {
    serde_json::json!({
        "file": file.display().to_string(),
        "operations": estimate
            .operations
            .iter()
            .map(|op| {
                serde_json::json!({
                    "kind": op.kind,
                    "location": op.location,
                    "estimated_tokens_in": op.estimated_tokens_in,
                    "estimated_tokens_out": op.estimated_tokens_out,
                    "estimated_cost_usd": op.estimated_cost_usd,
                })
            })
            .collect::<Vec<_>>(),
        "effects": estimate
            .effects
            .iter()
            .map(|e| serde_json::json!({"kind": e.kind, "location": e.location}))
            .collect::<Vec<_>>(),
        "total_tokens_in": estimate.total_tokens_in,
        "total_tokens_out": estimate.total_tokens_out,
        "estimated_cost_usd": estimate.total_cost_usd,
    })
}

/// `forge run --dry-run`: parse, check, print the static plan, execute nothing.
/// No provider is built, no executor starts, and no process is spawned (#477).
fn dry_run_program(file: &Path, out: &forge::cli_output::OutputMode) -> anyhow::Result<()> {
    let source = read_source(file)?;
    let program = parse_or_exit(&source, file, "run", out);
    let fname = file.display().to_string();

    // The same single-file check `forge run` blocks on. The dry run resolves
    // skills from the configuration as `run` does, but leaves out the
    // `forge.project.toml` beside the file: `run` itself does not accept those
    // skills, so a dry run must not either.
    let config = forge::config::ForgeConfig::load_or_default()?;
    let scope = match load_program_scope(file, &config, false) {
        Ok(scope) => scope,
        Err(e) => report_skill_load_error("run", e, out),
    };
    let diagnostics = check_single_program(&program, &fname, &scope.signatures());

    if error_count(&diagnostics) > 0 {
        blocked_program(
            "run",
            file,
            &source,
            &diagnostics,
            serde_json::json!({"dry_run": true}),
            false,
            out,
        );
    }

    if !diagnostics.is_empty() && !out.json {
        forge::diagnostic::render_diagnostics(&source, &diagnostics);
    }

    let estimate = forge::cost_estimator::estimate(&program, &config);
    let mut data = plan_json(file, &estimate);
    data["dry_run"] = serde_json::Value::Bool(true);

    if !out.json {
        print!("{estimate}");
        if estimate.effects.is_empty() {
            println!("Effects: none");
        } else {
            println!("Effects:");
            for effect in &estimate.effects {
                println!("{}  {}", effect.kind, effect.location);
            }
        }
        println!("nothing was executed");
    }

    let context = format!(
        "dry run of {}: {} LLM operation(s), {} effect(s); nothing was executed",
        file.display(),
        estimate.operations.len(),
        estimate.effects.len()
    );
    // Warnings do not block the plan, but they keep `forge check`'s exit code 2.
    // Nothing is executed, so nothing is spent: the envelope keeps its default
    // `cost: 0.0` (#528) and the estimate stays in `data.estimated_cost_usd`.
    let env = if diagnostics.is_empty() {
        forge::cli_output::Envelope::success("run", data, context)
    } else {
        forge::cli_output::Envelope::new("run", forge::cli_output::Status::Warning, data, context)
            .with_warnings(warning_messages(&diagnostics))
    };
    out.done(&env)
}

/// The run's end-of-run summary (#479/#683): every counter — totals, per-agent
/// rows and `outside_agent` — comes from one trace snapshot (spawned children
/// and pool workers included). The cost tracker still enforces the budget; the
/// summary no longer reads its separate totals.
fn run_summary(tracer: &forge::tracer::Tracer) -> forge::cli_output::RunSummary {
    forge::cli_output::RunSummary::collect(&tracer.stats().snapshot())
}

/// Terminal envelope for a completed `run`/`trace`.
fn run_envelope(
    command: &str,
    file: &str,
    output: Vec<String>,
    result: serde_json::Value,
    summary: &forge::cli_output::RunSummary,
) -> forge::cli_output::Envelope {
    forge::cli_output::Envelope::success(
        command,
        serde_json::json!({
            "file": file,
            "output": output,
            "result": result,
            "summary": summary,
        }),
        format!("{command} completed ({} output line(s))", output.len()),
    )
    .with_cost(summary.cost_usd)
}

/// Terminal envelope for a `run`/`trace` that failed at runtime.
fn run_error_envelope(
    command: &str,
    file: &str,
    output: Vec<String>,
    message: String,
    summary: &forge::cli_output::RunSummary,
) -> forge::cli_output::Envelope {
    forge::cli_output::Envelope::error(
        command,
        forge::cli_output::ErrorInfo::new("runtime", message),
        format!("{command} failed at runtime"),
    )
    .with_data(serde_json::json!({
        "file": file,
        "output": output,
        "result": serde_json::Value::Null,
        "summary": summary,
    }))
    .with_cost(summary.cost_usd)
    .with_next_steps(vec![format!("forge trace {file}")])
}

/// End a `run`/`trace`/`test` that called `proc.exit(code)` (#747).
fn end_run_with_exit(
    out: &forge::cli_output::OutputMode,
    command: &str,
    file: &str,
    output: Vec<String>,
    summary: &forge::cli_output::RunSummary,
    warnings: Vec<String>,
    code: i32,
) -> ! {
    summary.report(out);
    let env = if code == 0 {
        run_envelope(command, file, output, serde_json::Value::Null, summary)
    } else {
        let message = RuntimeError::Exit(code).to_string();
        run_error_envelope(command, file, output, message, summary)
    };
    out.done_with_code(&env.with_warnings(warnings), code)
}

type DispatchSlot = Arc<Mutex<Option<Result<Option<ConfidentValue>, RuntimeError>>>>;

/// Race `work` against the first signal (#643 slice 2). On the signal,
/// `stop_program_work` ends the work within `STOP_LIMIT` (dropped for
/// `fn main`, awaited for a system) and the signal kind is returned with
/// `result` empty; on completion the result is in `result`.
async fn guarded<'a, T: Send + 'a>(
    work: impl std::future::Future<Output = T> + Send + 'a,
    stop: &forge::runtime::executor::ProgramStop,
    result: Arc<Mutex<Option<T>>>,
) -> Result<(), forge::cli_signal::SignalKind> {
    // A signal that arrived during setup, before this work started, wins
    // over the work even if the work would finish at once.
    if let Some(kind) = forge::cli_signal::first_signal() {
        let mut no_run: Option<forge::runtime::executor::RunFuture<'a>> = None;
        let _ = forge::runtime::executor::stop_program_work(
            stop,
            forge::cli_signal::STOP_LIMIT,
            &mut no_run,
        )
        .await;
        return Err(kind);
    }
    let slot = result.clone();
    let mut run: Option<forge::runtime::executor::RunFuture<'a>> = Some(Box::pin(async move {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(work.await);
        Ok(())
    }));
    tokio::select! {
        biased;
        _ = run.as_mut().unwrap() => Ok(()),
        kind = forge::cli_signal::wait_first() => {
            let _ = forge::runtime::executor::stop_program_work(
                stop,
                forge::cli_signal::STOP_LIMIT,
                &mut run,
            )
            .await;
            Err(kind)
        }
    }
}

/// The common stop for a prepared run, at a normal or error end: owners,
/// command managers and sessions, within `STOP_LIMIT`.
async fn stop_run_for_exit(stop: &forge::runtime::executor::ProgramStop) {
    let mut no_run: Option<forge::runtime::executor::RunFuture<'_>> = None;
    let _ = forge::runtime::executor::stop_program_work(
        stop,
        forge::cli_signal::STOP_LIMIT,
        &mut no_run,
    )
    .await;
}

/// Restore the fixture file snapshot taken at the start of a `--record`
/// run, so an interrupted recording leaves no partial file behind.
fn restore_record_snapshot(snapshot: &Option<(PathBuf, Option<Vec<u8>>)>) {
    if let Some((path, prior)) = snapshot {
        match prior {
            Some(bytes) => {
                let _ = std::fs::write(path, bytes);
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// One interrupted `run`/`trace`/`test` report: exactly one `--json`
/// document (`error.type` `interrupted`, output and cost so far) or one
/// stderr line, then exit 130 or 143.
fn report_run_interrupted(
    out: &forge::cli_output::OutputMode,
    command: &str,
    file: &str,
    output: Vec<String>,
    summary: &forge::cli_output::RunSummary,
    kind: forge::cli_signal::SignalKind,
) -> ! {
    let env = forge::cli_output::Envelope::error(
        command,
        forge::cli_output::ErrorInfo::new("interrupted", format!("interrupted by {}", kind.name())),
        format!("{command} interrupted by {}", kind.name()),
    )
    .with_data(serde_json::json!({
        "file": file,
        "output": output,
        "result": serde_json::Value::Null,
        "summary": summary,
    }))
    .with_cost(summary.cost_usd);
    if out.json {
        out.done_with_code(&env, kind.code())
    } else {
        eprintln!("interrupted by {}: {command} stopped", kind.name());
        std::process::exit(kind.code())
    }
}

/// Build a [`SkillExecutor`] and return skill capability signatures for compile-time validation.
///
/// When a manifest with `[skills]` is provided, only declared skills are loaded (project-level).
/// Otherwise falls back to scanning `skill_dirs` from config (global-level).
fn build_skill_executor(
    config: &forge::config::ForgeConfig,
    providers: &Arc<forge::llm::registry::ProviderRegistry>,
    tracer: Option<&forge::tracer::Tracer>,
    cost_tracker: Option<&forge::llm::cost_tracker::CostTracker>,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> (
    Option<Arc<forge::runtime::skill_executor::SkillExecutor>>,
    HashMap<String, forge::types::CapabilitySignature>,
) {
    match skills_config_for(config, manifest, base_dir) {
        Some(skills_cfg) => {
            let registry = load_skill_registry_or_exit(&skills_cfg, manifest, base_dir);
            let signatures = registry.capability_signatures();
            (
                build_skill_executor_from_registry(
                    &skills_cfg,
                    registry,
                    providers,
                    tracer,
                    cost_tracker,
                ),
                signatures,
            )
        }
        None => (None, HashMap::new()),
    }
}

/// Skills configuration in effect for a scope: config `[skills]` when present,
/// otherwise defaults when the manifest declares skills, otherwise none.
fn skills_config_for(
    config: &forge::config::ForgeConfig,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> Option<forge::config::SkillsConfig> {
    if let Some(cfg) = config.skills.as_ref() {
        return Some(cfg.clone());
    }
    // No [skills] in config — try the project manifest alone. Manifest declares
    // skills but no config [skills] section; use defaults for runtime params.
    match (manifest, base_dir) {
        (Some(m), Some(_)) if m.skills.is_some() => Some(forge::config::SkillsConfig {
            skill_dirs: None,
            timeout_secs: None,
            max_turns: None,
        }),
        _ => None,
    }
}

fn build_skill_executor_from_registry(
    skills_cfg: &forge::config::SkillsConfig,
    registry: forge::runtime::skill_registry::SkillRegistry,
    providers: &Arc<forge::llm::registry::ProviderRegistry>,
    tracer: Option<&forge::tracer::Tracer>,
    cost_tracker: Option<&forge::llm::cost_tracker::CostTracker>,
) -> Option<Arc<forge::runtime::skill_executor::SkillExecutor>> {
    let shared = Arc::new(Mutex::new(registry));
    let mut executor =
        forge::runtime::skill_executor::SkillExecutor::new(Arc::clone(providers), shared);
    executor.max_turns = skills_cfg.max_turns_or_default();
    executor.default_timeout = std::time::Duration::from_secs(skills_cfg.timeout_or_default());
    if let Some(t) = tracer {
        executor = executor.with_tracer(Arc::new(t.clone()));
    }
    if let Some(cost_tracker) = cost_tracker {
        // Skill LLM calls are billed like any other call (#479 review).
        executor = executor.with_cost_tracker(cost_tracker.clone());
    }
    Some(Arc::new(executor))
}

/// Skill registry a scope resolves to: a manifest's declared skills when
/// present, else the config `skill_dirs` scan. Builds no executor, spawns
/// nothing — suitable for static checking (#495). A manifest whose declared
/// skill folder is missing returns the error instead of exiting, so JSON
/// commands can report it in their envelope.
fn load_skill_registry(
    skills_cfg: &forge::config::SkillsConfig,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> anyhow::Result<forge::runtime::skill_registry::SkillRegistry> {
    let mut registry = forge::runtime::skill_registry::SkillRegistry::new();

    // Project-level skill resolution (authoritative when present)
    let has_project_skills = if let (Some(m), Some(bd)) = (manifest, base_dir) {
        if m.skills.is_some() {
            let global_dirs = skills_cfg.skill_dirs_or_default();
            let resolved = m.resolve_skills(bd, &global_dirs)?;
            // Verify against lock file
            let lock_path = bd.join("skills-lock.json");
            if let Ok(Some(lock)) = forge::skill_lock::SkillLockFile::load(&lock_path) {
                let mismatched = lock.verify(&resolved);
                for name in &mismatched {
                    eprintln!(
                        "warning: skill '{}' has changed since lock. Run `npx skills add` to update skills-lock.json.",
                        name
                    );
                }
            }

            // Load each resolved skill
            for (_, skill_path) in &resolved {
                match forge::runtime::skill_loader::SkillLoader::parse_skill_md(skill_path) {
                    Ok(skill) => registry.register(skill),
                    Err(e) => {
                        eprintln!("warning: failed to load {}: {}", skill_path.display(), e)
                    }
                }
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    // Fallback: scan skill_dirs (global-level, only when no project skills)
    if !has_project_skills {
        let dirs = skills_cfg.skill_dirs_or_default();
        let loaded = forge::runtime::skill_loader::SkillLoader::load_from_dirs(&dirs);
        for skill in loaded {
            registry.register(skill);
        }
    }

    Ok(registry)
}

/// Human-mode behavior for a skill registry that cannot be loaded, unchanged
/// from before the JSON envelope existed: one `error:` line and exit 1.
fn fail_skill_load_human(e: anyhow::Error) -> ! {
    eprintln!("error: {e}");
    forge::cli_output::exit(forge::cli_output::ExitCode::Error);
}

/// Load a skill registry for commands without a JSON envelope, preserving the
/// existing human output and exit code.
fn load_skill_registry_or_exit(
    skills_cfg: &forge::config::SkillsConfig,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> forge::runtime::skill_registry::SkillRegistry {
    load_skill_registry(skills_cfg, manifest, base_dir).unwrap_or_else(|e| fail_skill_load_human(e))
}

/// Report a skill-load failure from a command that may be in JSON mode: the
/// envelope carries the error, while human mode keeps the existing text and
/// exit code 1.
fn report_skill_load_error(
    command: &str,
    e: anyhow::Error,
    out: &forge::cli_output::OutputMode,
) -> ! {
    if out.json {
        let info = forge::cli_output::classify_error(&e);
        let env =
            forge::cli_output::Envelope::error(command, info, format!("{command} failed: {e}"));
        out.done(&env);
    }
    fail_skill_load_human(e)
}

/// Resolver diagnostics for one program, with the project's skills registered.
fn resolve_diagnostics(
    program: &forge::ast::Program,
    file: &str,
    skill_sigs: &HashMap<String, forge::types::CapabilitySignature>,
) -> Vec<forge::diagnostic::Diagnostic> {
    let ctx = if skill_sigs.is_empty() {
        forge::resolver::CheckContext::new(file)
    } else {
        forge::resolver::CheckContext::with_skills(file, skill_sigs.clone())
    };
    match ctx.check(program) {
        Ok(()) => Vec::new(),
        Err(errors) => {
            let registry = if skill_sigs.is_empty() {
                forge::resolver::CapabilityRegistry::builtin()
            } else {
                forge::resolver::CapabilityRegistry::with_skills(skill_sigs.clone())
            };
            errors
                .iter()
                .map(|e| e.to_diagnostic(file, &registry))
                .collect()
        }
    }
}

/// Diagnostics for one parsed file: the resolver with the given skill
/// signatures, every checker, and the boundary check. The single-file check
/// `run`, `trace`, `test`, `serve`, `send`, `agent` and `cost` block on;
/// multi-file paths check per file plus a composed pass instead.
fn check_single_program(
    program: &forge::ast::Program,
    file: &str,
    skill_sigs: &HashMap<String, forge::types::CapabilitySignature>,
) -> Vec<forge::diagnostic::Diagnostic> {
    let mut diagnostics = resolve_diagnostics(program, file, skill_sigs);
    diagnostics.extend(forge::checker::check_all(program, file));
    diagnostics.extend(forge::checker::boundary_checker::check(&[(program, file)]));
    diagnostics
}

/// Skill capability signatures for a scope, without building a provider or a
/// skill executor: a manifest's declared skills when present, else the
/// config `skill_dirs` scan. The check-only half of `build_skill_executor`.
fn skill_signatures(
    config: &forge::config::ForgeConfig,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> HashMap<String, forge::types::CapabilitySignature> {
    match skills_config_for(config, manifest, base_dir) {
        Some(skills_cfg) => {
            load_skill_registry_or_exit(&skills_cfg, manifest, base_dir).capability_signatures()
        }
        None => HashMap::new(),
    }
}

/// Skills in effect for a single-file command: the configuration found as
/// usual, plus the `forge.project.toml` beside the program when that command
/// uses it. Loaded before any storage, provider or agent starts.
struct ProgramScope {
    skills_cfg: Option<forge::config::SkillsConfig>,
    registry: Option<forge::runtime::skill_registry::SkillRegistry>,
}

impl ProgramScope {
    fn signatures(&self) -> HashMap<String, forge::types::CapabilitySignature> {
        self.registry
            .as_ref()
            .map(|registry| registry.capability_signatures())
            .unwrap_or_default()
    }

    fn into_executor(
        self,
        providers: &Arc<forge::llm::registry::ProviderRegistry>,
        tracer: Option<&forge::tracer::Tracer>,
        cost_tracker: Option<&forge::llm::cost_tracker::CostTracker>,
    ) -> Option<Arc<forge::runtime::skill_executor::SkillExecutor>> {
        match (self.skills_cfg, self.registry) {
            (Some(skills_cfg), Some(registry)) => build_skill_executor_from_registry(
                &skills_cfg,
                registry,
                providers,
                tracer,
                cost_tracker,
            ),
            _ => None,
        }
    }
}

/// Resolve the skills for one file from `config` and, when the command uses
/// it, the `forge.project.toml` beside `file`. The config itself is loaded by
/// each command as before: a `forge.config.toml` beside the program is not
/// used to select it.
fn load_program_scope(
    file: &Path,
    config: &forge::config::ForgeConfig,
    include_project_manifest: bool,
) -> anyhow::Result<ProgramScope> {
    let (manifest, base_dir) = if include_project_manifest {
        match file.parent() {
            Some(parent) => {
                let candidate = parent.join("forge.project.toml");
                if candidate.exists() {
                    (
                        Some(forge::manifest::ProjectManifest::load(&candidate)?),
                        Some(parent.to_path_buf()),
                    )
                } else {
                    (None, None)
                }
            }
            None => (None, None),
        }
    } else {
        (None, None)
    };
    let skills_cfg = skills_config_for(config, manifest.as_ref(), base_dir.as_deref());
    let registry = match &skills_cfg {
        Some(cfg) => Some(load_skill_registry(
            cfg,
            manifest.as_ref(),
            base_dir.as_deref(),
        )?),
        None => None,
    };
    Ok(ProgramScope {
        skills_cfg,
        registry,
    })
}

/// Cross-file boundary diagnostics for parsed sources.
fn boundary_diagnostics(
    source_files: &[forge::compose::SourceFile],
) -> Vec<forge::diagnostic::Diagnostic> {
    let boundary_refs: Vec<_> = source_files
        .iter()
        .map(|sf| (&sf.program, sf.path.as_str()))
        .collect();
    forge::checker::boundary_checker::check(&boundary_refs)
}

/// A compose failure is not a diagnostic — it carries no code — so it fails the
/// command with the conflicts spelled out, one per line.
fn compose_failure(errs: &[forge::compose::ComposeError]) -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        errs.iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// Diagnostics for a multi-file project checked as one composed program: the
/// resolver (project skills registered) and the cross-file boundary check
/// per file, every checker once on the merged program. This is exactly the set
/// `run --manifest` blocks on before it executes, so `check --manifest` reports
/// it too (#495, #516). A compose failure is returned — it has no diagnostic
/// code, so callers fail the command the way they already fail a merge.
fn check_source_files(
    source_files: &[forge::compose::SourceFile],
    skill_sigs: &HashMap<String, forge::types::CapabilitySignature>,
) -> Result<Vec<forge::diagnostic::Diagnostic>, Vec<forge::compose::ComposeError>> {
    let mut diagnostics = Vec::new();
    for sf in source_files {
        diagnostics.extend(resolve_diagnostics(&sf.program, &sf.path, skill_sigs));
    }
    diagnostics.extend(forge::compose::check_composed(source_files)?);
    diagnostics.extend(boundary_diagnostics(source_files));
    Ok(diagnostics)
}

/// Diagnostics for explicit files checked independently — the resolver (project
/// skills registered), every checker and the boundary check per file. This is
/// what `forge check a.forge b.forge` does without `--merge`: many unrelated
/// programs are one file each, so two `fn main` blocks are not a merge error.
fn check_files_individually(
    source_files: &[forge::compose::SourceFile],
    skill_sigs: &HashMap<String, forge::types::CapabilitySignature>,
) -> Vec<forge::diagnostic::Diagnostic> {
    let mut diagnostics = Vec::new();
    for sf in source_files {
        diagnostics.extend(resolve_diagnostics(&sf.program, &sf.path, skill_sigs));
        diagnostics.extend(forge::checker::check_all(&sf.program, &sf.path));
    }
    diagnostics.extend(boundary_diagnostics(source_files));
    diagnostics
}

/// `forge test --expect <file>`: replay in a child process so the program's
/// own stdout can be captured, then require it to match `<file>`.
/// Trailing whitespace and line endings are ignored on both sides.
///
/// The child always runs in human mode: its stdout *is* the program output, so
/// `FORGE_OUTPUT` is cleared for the child and JSON mode reports the comparison
/// in the parent's envelope (#475).
async fn check_expected_output(
    file: &Path,
    fixtures: &Path,
    expect: &Path,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    // Deferred second signal: this function forwards each signal to the
    // child and gives it 1 s after the second before killing its group,
    // instead of the signal thread exiting at once (#643 slice 2).
    forge::cli_signal::install_deferred();
    let mut cmd = tokio::process::Command::new(std::env::current_exe()?);
    cmd.arg("test")
        .arg(file)
        .arg("--fixtures")
        .arg(fixtures)
        .env_remove("FORGE_OUTPUT")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    unsafe {
        // Own process group, so one Ctrl-C reaches the child once, via the
        // forwarding below, and not through the parent's group.
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to run forge test: {e}"))?;
    let pid = child.id().unwrap_or(0);
    let stdout_lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let stderr_text = Arc::new(Mutex::new(String::new()));
    let stdout_task = {
        let lines = stdout_lines.clone();
        let mut stdout = child.stdout.take().expect("child stdout piped");
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut reader = BufReader::new(&mut stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => lines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(line.trim_end_matches(['\n', '\r']).to_string()),
                }
            }
        })
    };
    let stderr_task = {
        let text = stderr_text.clone();
        let mut stderr = child.stderr.take().expect("child stderr piped");
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf).await;
            *text.lock().unwrap_or_else(|e| e.into_inner()) = buf;
        })
    };

    // Forward each signal to the child's group (Unix). Windows has no
    // process groups or signal forwarding here; the child is killed by
    // the 1 s deadline path below through the same loop.
    fn forward_signal(kind: forge::cli_signal::SignalKind, pid: u32) {
        #[cfg(unix)]
        unsafe {
            let signo = match kind {
                forge::cli_signal::SignalKind::Interrupt => libc::SIGINT,
                forge::cli_signal::SignalKind::Terminate => libc::SIGTERM,
            };
            libc::kill(-(pid as libc::pid_t), signo);
        }
        #[cfg(windows)]
        let _ = (kind, pid);
    }
    fn kill_child_group(pid: u32) {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
        #[cfg(windows)]
        let _ = pid;
    }

    let mut signal_wait: std::pin::Pin<
        Box<dyn std::future::Future<Output = forge::cli_signal::SignalKind> + Send>,
    > = Box::pin(forge::cli_signal::wait_first());
    let mut first: Option<forge::cli_signal::SignalKind> = None;
    let mut second: Option<forge::cli_signal::SignalKind> = None;
    let mut kill_deadline: Option<tokio::time::Instant> = None;
    let mut status = None;
    while status.is_none() {
        if let Some(code) = child.try_wait()? {
            status = Some(code);
            break;
        }
        if let Some(deadline) = kill_deadline {
            if tokio::time::Instant::now() >= deadline {
                kill_child_group(pid);
                // Reap after the kill; SIGKILL ends the group at once.
                while status.is_none() {
                    status = child.try_wait()?;
                    if status.is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                }
                break;
            }
        }
        tokio::select! {
            biased;
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
            kind = &mut signal_wait => {
                if first.is_none() {
                    first = Some(kind);
                    forward_signal(kind, pid);
                    signal_wait = Box::pin(forge::cli_signal::wait_for_next(1));
                } else if second.is_none() {
                    second = Some(kind);
                    forward_signal(kind, pid);
                    kill_deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(1));
                    // Never poll the completed future again.
                    signal_wait = Box::pin(std::future::pending::<forge::cli_signal::SignalKind>());
                }
            }
        }
    }
    let status = status.unwrap();
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    if let Some(first_kind) = first {
        let output: Vec<String> = stdout_lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let code = second.unwrap_or(first_kind).code();
        if out.json {
            let env = forge::cli_output::Envelope::error(
                "test",
                forge::cli_output::ErrorInfo::new(
                    "interrupted",
                    format!("interrupted by {}", first_kind.name()),
                ),
                format!("test interrupted by {}", first_kind.name()),
            )
            .with_data(serde_json::json!({
                "file": file.display().to_string(),
                "fixtures": fixtures.display().to_string(),
                "expect": expect.display().to_string(),
                "matched": false,
                "output": output,
            }))
            .with_unknown_cost();
            out.done_with_code(&env, code);
        } else {
            eprintln!("interrupted by {}: test stopped", first_kind.name());
            std::process::exit(code);
        }
    }
    if !status.success() {
        let reason = match status.code() {
            Some(code) => format!("replay exited with code {code}"),
            None => "replay terminated by a signal".to_string(),
        };
        let stderr = stderr_text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string();
        let message = if stderr.is_empty() {
            reason
        } else {
            format!("{reason}: {stderr}")
        };
        if out.json {
            let env = forge::cli_output::Envelope::error(
                "test",
                forge::cli_output::ErrorInfo::new("runtime", message.clone()),
                "replay failed before comparison",
            );
            out.done(&env);
        }
        anyhow::bail!("forge test failed: {message}");
    }
    let stdout_lines = stdout_lines
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut actual = stdout_lines.join("\n");
    if !stdout_lines.is_empty() {
        actual.push('\n');
    }
    if !out.json {
        print!("{actual}");
    }
    let expected = std::fs::read_to_string(expect)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", expect.display()))?;
    let matched = output_matches(&actual, &expected);
    if !matched && !out.json {
        eprintln!(
            "output mismatch: {} does not match {}",
            file.display(),
            expect.display()
        );
        print_output_diff(expected.trim_end(), actual.trim_end());
    }
    let data = serde_json::json!({
        "file": file.display().to_string(),
        "fixtures": fixtures.display().to_string(),
        "expect": expect.display().to_string(),
        "matched": matched,
        "output": stdout_lines,
    });
    let env = if matched {
        forge::cli_output::Envelope::success(
            "test",
            data,
            format!("replay matches {}", expect.display()),
        )
    } else {
        forge::cli_output::Envelope::error(
            "test",
            forge::cli_output::ErrorInfo::new(
                "runtime",
                format!(
                    "output mismatch: {} does not match {}",
                    file.display(),
                    expect.display()
                ),
            ),
            "replay output did not match the expected file",
        )
        .with_data(data)
    };
    out.done(&env);
}

/// `--expect` equality: trailing whitespace is ignored, and so is the line
/// ending — Windows stdout is CRLF while a committed `expected.txt` is LF, and
/// either side may have been written on either platform.
fn output_matches(actual: &str, expected: &str) -> bool {
    actual.replace("\r\n", "\n").trim_end() == expected.replace("\r\n", "\n").trim_end()
}

/// Line-by-line diff, capped so a large mismatch stays readable.
fn print_output_diff(expected: &str, actual: &str) {
    let expected: Vec<&str> = expected.lines().collect();
    let actual: Vec<&str> = actual.lines().collect();
    eprintln!("--- expected");
    eprintln!("+++ actual");
    let mut differing = 0;
    for i in 0..expected.len().max(actual.len()) {
        let (want, got) = (expected.get(i), actual.get(i));
        if want == got {
            continue;
        }
        if let Some(line) = want {
            eprintln!("-{line}");
        }
        if let Some(line) = got {
            eprintln!("+{line}");
        }
        differing += 1;
        if differing == 20 {
            eprintln!("… diff truncated at 20 differing lines");
            break;
        }
    }
}

async fn run_program(
    file: &Path,
    command: &str,
    trace: bool,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    forge::cli_signal::install();
    // Recording writes the fixture file after each provider call, so an
    // interrupted `--record` run would leave a partial recording behind.
    // Snapshot it (or its absence) so the interrupted report restores
    // what was there before this run wrote nothing new.
    let record_snapshot = match forge::llm::fixtures::mode() {
        Some(forge::llm::fixtures::FixtureMode::Record(path)) => {
            Some((path.clone(), std::fs::read(path).ok()))
        }
        _ => None,
    };
    let source = read_source(file)?;
    let program = parse_or_exit(&source, file, command, out);
    let fname = file.display().to_string();

    // Load config and skills early — needed for compile-time skill validation
    let config = match forge::config::ForgeConfig::try_load_or_default() {
        Ok(config) => config,
        Err(e) => {
            // #606 — an all-mock recording replays from the fixture alone, so
            // "no configuration found" must not refuse it. A pinned config that
            // is missing or broken stays the hard #447 error.
            let no_config_found =
                matches!(e, forge::config::ConfigError::NoConfigurationFound { .. });
            if no_config_found && forge::llm::fixtures::replay_is_all_mock()? {
                // The same overrides every other load path applies: a stale
                // FORGE_STATIC_ROOT or invalid FORGE_BUDGET still fails.
                forge::config::ForgeConfig::apply_env_overrides(
                    forge::config::ForgeConfig::default_mock_config(),
                )?
            } else {
                return Err(anyhow::anyhow!("{e}"));
            }
        }
    };
    let config_clone = config.clone();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);

    let tracer = if trace
        || std::env::var("FORGE_TRACE")
            .map(|v| v == "1")
            .unwrap_or(false)
    {
        forge::tracer::Tracer::new()
    } else {
        // Every run needs the trace-event counters behind the end-of-run
        // summary (#479); only trace mode prints the events.
        forge::tracer::Tracer::counting()
    };

    // The run's LLM cost lands in the envelope's `cost` and `data.summary`
    // (#475/#479) and its configured budget stops dispatch and crosses once
    // spent (#602). Built before the skill executor so skill LLM calls share
    // the same tracker.
    let cost_tracker = config_clone.cost_tracker();

    // Build skill executor to get capability signatures for compile-time validation
    let (skill_exec, skill_sigs) = build_skill_executor(
        &config_clone,
        &providers,
        Some(&tracer),
        Some(&cost_tracker),
        None,
        None,
    );

    // Validate before execution (with skill-aware capability registry)
    // Boundary checker (single-file only — catches endpoint placement and per-file rules;
    // cross-file checks require `forge check` with multiple files)
    let diagnostics = check_single_program(&program, &fname, &skill_sigs);

    // Only errors block a run (#547): a warning is not an error with the wrong
    // label (Principle I). Warnings are printed in human mode and listed in the
    // final envelope's `warnings` in JSON mode, and the run proceeds.
    let errors = error_count(&diagnostics);
    if !diagnostics.is_empty() && !out.json {
        forge::diagnostic::render_diagnostics(&source, &diagnostics);
    }
    let warnings = warning_messages(&diagnostics);
    if errors > 0 {
        let data = serde_json::json!({
            "file": fname,
            "blocked": true,
            "output": [],
            "result": serde_json::Value::Null,
            "diagnostics": diagnostics
                .iter()
                .map(|d| forge::cli_output::diagnostic_json(d, Some(&source)))
                .collect::<Vec<_>>(),
        });
        let hint = format!("forge check --json {}", file.display());
        let blocked = blocked_run_envelope(command, &hint, &diagnostics, data);
        if !out.json {
            report_blocked_run(command, errors);
        }
        out.done(&blocked);
    }

    let run_storage = match open_forge_run_storage(&config_clone) {
        Ok(storage) => storage,
        Err(e) => {
            if !out.json {
                eprintln!("runtime error: {}", e);
            }
            let summary = run_summary(&tracer);
            summary.report(out);
            let env = run_error_envelope(command, &fname, Vec::new(), e.to_string(), &summary)
                .with_warnings(warnings.clone());
            out.done(&env);
        }
    };
    let run_owner = forge::runtime::task_owner::RunOwner::new();
    let session_mgr =
        forge::runtime::executor::open_default_sessions_if_present(Some(tracer.clone()));
    if let Some(session_mgr) = session_mgr.as_ref() {
        let resume_stop = forge::runtime::executor::ProgramStop {
            sessions: true,
            ..Default::default()
        };
        let resume_slot: Arc<Mutex<Option<()>>> = Arc::new(Mutex::new(None));
        if let Err(kind) = guarded(
            forge::runtime::executor::resume_default_sessions(
                session_mgr,
                forge::runtime::session_manager::SessionRunContext::new(
                    None,
                    Some(cost_tracker.clone()),
                    Some(tracer.clone()),
                    Some(run_owner.clone()),
                ),
            ),
            &resume_stop,
            resume_slot,
        )
        .await
        {
            restore_record_snapshot(&record_snapshot);
            report_run_interrupted(
                out,
                command,
                &fname,
                Vec::new(),
                &run_summary(&tracer),
                kind,
            );
        }
    }
    let cmd_mgr = Arc::new(Mutex::new(CommandManager::new()));
    let mut executor = forge::runtime::executor::TaskExecutor::new(
        program,
        Arc::clone(&providers),
        Some(tracer.clone()),
    )
    .with_config(config_clone)
    .with_command_manager(cmd_mgr)
    .with_stdout_echo(!out.json)
    .with_cost_tracker(cost_tracker.clone())
    .with_run_owner(run_owner);
    if let Some(storage) = run_storage {
        executor = executor.with_storage(storage);
    }
    if let Some(session_mgr) = session_mgr {
        executor = executor.with_session_manager(session_mgr);
    }
    if let Some(se) = skill_exec {
        executor = executor.with_skill_executor(se);
    }

    let (executor, mut stop) = executor.prepare_run();
    stop.sessions = true;
    let run_slot: Arc<
        Mutex<Option<Result<forge::runtime::confidence::ConfidentValue, RuntimeError>>>,
    > = Arc::new(Mutex::new(None));
    if let Err(kind) = guarded(executor.run(), &stop, run_slot.clone()).await {
        restore_record_snapshot(&record_snapshot);
        report_run_interrupted(
            out,
            command,
            &fname,
            executor.outputs(),
            &run_summary(&tracer),
            kind,
        );
    }
    let run_result = run_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("guarded run completed without a result");
    let mut cached_result = serde_json::Value::Null;
    match run_result {
        Ok(value) => {
            if !matches!(value.value, Value::Unit) {
                cached_result = forge::cli_output::value_json(&value.value);
            }
        }
        Err(RuntimeError::Exit(code)) => {
            let summary = run_summary(&tracer);
            let output = executor.outputs();
            stop_run_for_exit(&stop).await;
            end_run_with_exit(out, command, &fname, output, &summary, warnings, code);
        }
        Err(e) => {
            if !out.json {
                eprintln!("runtime error: {}", e);
            }
            let summary = run_summary(&tracer);
            summary.report(out);
            let env =
                run_error_envelope(command, &fname, executor.outputs(), e.to_string(), &summary)
                    .with_warnings(warnings.clone());
            stop_run_for_exit(&stop).await;
            out.done(&env);
        }
    }

    // #437: a `forge run` that produced nothing observable is a footgun —
    // the user can't tell whether the agent ran, failed, or was a no-op.
    // The shared output buffer (fn main + spawned children) is the
    // observable-output record; `say` prints unconditionally, so an empty
    // buffer means the user saw nothing on stdout either.
    // Background-spawned agents may still be mid-flight when fn main
    // returns — allow a short grace window for their first `say` to land
    // before declaring the run output-less.
    if executor.outputs().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    if executor.outputs().is_empty() {
        eprintln!(
            "warning: program completed without any observable output (no `say` in fn main or any spawned agent)"
        );
    }

    let output = executor.outputs();
    let summary = run_summary(&tracer);
    summary.report(out);
    let env = run_envelope(command, &fname, output, cached_result, &summary)
        .with_warnings(warnings.clone());
    stop_run_for_exit(&stop).await;
    out.done(&env);
}

async fn run_manifest(
    manifest_path: &Path,
    trace: bool,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    forge::cli_signal::install();
    let command = if trace { "trace" } else { "run" };
    let fname = manifest_path.display().to_string();
    let manifest = forge::manifest::ProjectManifest::load(manifest_path)?;
    let base_dir = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let source_paths = manifest.resolve_sources(base_dir)?;

    // Load config and skills early — needed for compile-time skill validation
    let config =
        forge::config::ForgeConfig::try_load_or_default().map_err(|e| anyhow::anyhow!("{e}"))?;
    let config_clone = config.clone();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);

    let tracer = if trace
        || std::env::var("FORGE_TRACE")
            .map(|v| v == "1")
            .unwrap_or(false)
    {
        forge::tracer::Tracer::new()
    } else {
        // Every run needs the trace-event counters behind the end-of-run
        // summary (#479); only trace mode prints the events.
        forge::tracer::Tracer::counting()
    };

    // Built before the skill executor so skill LLM calls share the run's
    // tracker and budget (#479/#602).
    let cost_tracker = config_clone.cost_tracker();

    // Build skill executor with project-level declarations
    let (skill_exec, skill_sigs) = build_skill_executor(
        &config_clone,
        &providers,
        Some(&tracer),
        Some(&cost_tracker),
        Some(&manifest),
        Some(base_dir),
    );

    // Parse all source files
    let mut source_files = Vec::new();

    for path in &source_paths {
        let source = read_source(&path.to_path_buf())?;
        let fname = path.display().to_string();
        let program = parse_or_exit(&source, path, command, out);

        source_files.push(forge::compose::SourceFile {
            path: fname,
            source,
            program,
        });
    }

    // What `run --manifest` blocks on: the resolver and the cross-file boundary
    // check per source file, and the checker once on the composed program
    // (#495, #516) — errors only (#547).
    let diagnostics =
        check_source_files(&source_files, &skill_sigs).map_err(|errs| compose_failure(&errs))?;

    let errors = error_count(&diagnostics);
    if !diagnostics.is_empty() && !out.json {
        for diag in &diagnostics {
            if let Some(sf) = source_files.iter().find(|sf| sf.path == diag.file) {
                diag.render(&sf.source);
            }
        }
    }
    let warnings = warning_messages(&diagnostics);
    if errors > 0 {
        let data = serde_json::json!({
            "file": fname,
            "blocked": true,
            "output": [],
            "result": serde_json::Value::Null,
            "diagnostics": diagnostics
                .iter()
                .map(|d| {
                    let source = source_files
                        .iter()
                        .find(|sf| sf.path == d.file)
                        .map(|sf| sf.source.as_str());
                    forge::cli_output::diagnostic_json(d, source)
                })
                .collect::<Vec<_>>(),
        });
        let blocked = blocked_run_envelope(
            command,
            "forge check --json <entry file>",
            &diagnostics,
            data,
        );
        if !out.json {
            report_blocked_run(command, errors);
        }
        out.done(&blocked);
    }

    // Merge and execute
    let composed =
        forge::compose::merge_programs(&source_files).map_err(|errs| compose_failure(&errs))?;

    let run_storage = match open_forge_run_storage(&config_clone) {
        Ok(storage) => storage,
        Err(e) => {
            if !out.json {
                eprintln!("runtime error: {}", e);
            }
            let summary = run_summary(&tracer);
            summary.report(out);
            let env = run_error_envelope(command, &fname, Vec::new(), e.to_string(), &summary)
                .with_warnings(warnings.clone());
            out.done(&env);
        }
    };
    let run_owner = forge::runtime::task_owner::RunOwner::new();
    let session_mgr =
        forge::runtime::executor::open_default_sessions_if_present(Some(tracer.clone()));
    if let Some(session_mgr) = session_mgr.as_ref() {
        let resume_stop = forge::runtime::executor::ProgramStop {
            sessions: true,
            ..Default::default()
        };
        let resume_slot: Arc<Mutex<Option<()>>> = Arc::new(Mutex::new(None));
        if let Err(kind) = guarded(
            forge::runtime::executor::resume_default_sessions(
                session_mgr,
                forge::runtime::session_manager::SessionRunContext::new(
                    None,
                    Some(cost_tracker.clone()),
                    Some(tracer.clone()),
                    Some(run_owner.clone()),
                ),
            ),
            &resume_stop,
            resume_slot,
        )
        .await
        {
            report_run_interrupted(
                out,
                command,
                &fname,
                Vec::new(),
                &run_summary(&tracer),
                kind,
            );
        }
    }
    let cmd_mgr = Arc::new(Mutex::new(CommandManager::new()));
    let mut executor = forge::runtime::executor::TaskExecutor::new(
        composed.program,
        Arc::clone(&providers),
        Some(tracer.clone()),
    )
    .with_config(config_clone)
    .with_command_manager(cmd_mgr)
    .with_stdout_echo(!out.json)
    .with_cost_tracker(cost_tracker.clone())
    .with_run_owner(run_owner);
    if let Some(storage) = run_storage {
        executor = executor.with_storage(storage);
    }
    if let Some(session_mgr) = session_mgr {
        executor = executor.with_session_manager(session_mgr);
    }
    if let Some(se) = skill_exec {
        executor = executor.with_skill_executor(se);
    }

    let (executor, mut stop) = executor.prepare_run();
    stop.sessions = true;
    let run_slot: Arc<
        Mutex<Option<Result<forge::runtime::confidence::ConfidentValue, RuntimeError>>>,
    > = Arc::new(Mutex::new(None));
    if let Err(kind) = guarded(executor.run(), &stop, run_slot.clone()).await {
        report_run_interrupted(
            out,
            command,
            &fname,
            executor.outputs(),
            &run_summary(&tracer),
            kind,
        );
    }
    let run_result = run_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("guarded run completed without a result");
    let mut cached_result = serde_json::Value::Null;
    match run_result {
        Ok(value) => {
            if !matches!(value.value, Value::Unit) {
                cached_result = forge::cli_output::value_json(&value.value);
            }
        }
        Err(RuntimeError::Exit(code)) => {
            let summary = run_summary(&tracer);
            let output = executor.outputs();
            stop_run_for_exit(&stop).await;
            end_run_with_exit(out, command, &fname, output, &summary, warnings, code);
        }
        Err(e) => {
            if !out.json {
                eprintln!("runtime error: {}", e);
            }
            let summary = run_summary(&tracer);
            summary.report(out);
            let env =
                run_error_envelope(command, &fname, executor.outputs(), e.to_string(), &summary)
                    .with_warnings(warnings.clone());
            stop_run_for_exit(&stop).await;
            out.done(&env);
        }
    }

    let summary = run_summary(&tracer);
    summary.report(out);
    let env = run_envelope(command, &fname, executor.outputs(), cached_result, &summary)
        .with_warnings(warnings.clone());
    stop_run_for_exit(&stop).await;
    out.done(&env);
}

struct BuildProgramOptions<'a> {
    entry: Option<&'a Path>,
    sources: &'a [PathBuf],
    output: Option<&'a str>,
    manifest_path: Option<&'a Path>,
    release: bool,
    embed_config: Option<PathBuf>,
    dry_run: bool,
}

async fn build_program(
    path: &Path,
    options: BuildProgramOptions<'_>,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    // Resolve manifest: explicit path, directory with forge.project.toml, or single file
    let (mut manifest, base_dir) = if let Some(mp) = options.manifest_path {
        let manifest = forge::manifest::ProjectManifest::load(mp)?;
        let base = mp.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        (manifest, base)
    } else if path.is_file() && path.extension().map(|e| e == "forge").unwrap_or(false) {
        // Single-file shortcut — use file stem for crate name, not the output path
        let manifest = forge::manifest::ProjectManifest::from_single_file(path, None);
        let base = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        (manifest, base)
    } else if path.is_dir() {
        let manifest_file = path.join("forge.project.toml");
        if !manifest_file.exists() {
            anyhow::bail!("no forge.project.toml found in {}", path.display());
        }
        let manifest = forge::manifest::ProjectManifest::load(&manifest_file)?;
        (manifest, path.to_path_buf())
    } else {
        anyhow::bail!(
            "expected a .forge file, directory with forge.project.toml, or --manifest flag"
        );
    };

    if options.entry.is_some() || !options.sources.is_empty() {
        let entry = options.entry.ok_or_else(|| {
            anyhow::anyhow!("--entry is required when overriding build sources with --source")
        })?;
        let build = manifest.build.get_or_insert(forge::manifest::BuildConfig {
            entry: None,
            output: None,
            sources: None,
        });
        build.entry = Some(entry.to_string_lossy().to_string());
        build.sources = Some(
            options
                .sources
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
        );
    }

    // Resolve output: if -o is a path with dir, split into dir + name
    let (output_dir, output_name_override) = if let Some(out) = options.output {
        let out_path = Path::new(out);
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                (
                    Some(parent.to_path_buf()),
                    out_path
                        .file_name()
                        .map(|f| f.to_string_lossy().to_string()),
                )
            } else {
                (None, Some(out.to_string()))
            }
        } else {
            (None, Some(out.to_string()))
        }
    } else {
        (None, None)
    };

    // Override the manifest output name if -o was given
    if let Some(name) = &output_name_override {
        if let Some(ref mut build) = manifest.build {
            build.output = Some(name.clone());
        } else {
            manifest.build = Some(forge::manifest::BuildConfig {
                entry: None,
                output: Some(name.clone()),
                sources: None,
            });
        }
    }

    let output_display = manifest.output_name().to_string();
    if !out.json {
        eprintln!("building {} ...", output_display);
    }

    let pipeline = forge::build::BuildPipeline::new(manifest, base_dir)
        .dry_run(options.dry_run)
        .release(options.release)
        .embed_config(options.embed_config)
        .output_dir(output_dir);

    let result = pipeline.build()?;

    if options.dry_run {
        if !out.json {
            eprintln!(
                "dry run complete — validation passed ({:?})",
                result.program_kind
            );
        }
    } else if !out.json {
        eprintln!("done: {}", result.binary_path.display());
    }

    let env = forge::cli_output::Envelope::success(
        "build",
        serde_json::json!({
            "path": path.display().to_string(),
            "output_name": output_display,
            "binary_path": result.binary_path.display().to_string(),
            "program_kind": format!("{:?}", result.program_kind),
            "release": options.release,
            "dry_run": options.dry_run,
            "built": !options.dry_run,
        }),
        if options.dry_run {
            format!("build dry run validated {output_display}")
        } else {
            format!("built {}", result.binary_path.display())
        },
    );
    out.done(&env);
}

/// Try to build executor from entry file + optional additional sources.
/// When sources are provided, merges them before building (multi-file project support).
/// Returns executor, config, skill signatures, and skill executor (#276).
fn try_build_executor_multi(
    file: &Path,
    sources: &[PathBuf],
    events_tx: Option<tokio::sync::broadcast::Sender<String>>,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> Result<BuildResult, anyhow::Error> {
    if sources.is_empty() {
        return try_build_executor(file, events_tx, manifest, base_dir);
    }

    // Multi-file: parse all, merge, then build
    let mut all_paths = vec![file.to_path_buf()];
    all_paths.extend(sources.iter().cloned());

    let mut source_files = Vec::new();

    for path in &all_paths {
        let source = read_source(path)?;
        let fname = path.display().to_string();
        let program = match forge::parser::parse(&source) {
            Ok(p) => p,
            Err(e) => {
                e.to_diagnostic(&fname).render(&source);
                return Err(anyhow::anyhow!("parse error in {}", fname));
            }
        };
        source_files.push(forge::compose::SourceFile {
            path: fname,
            source,
            program,
        });
    }

    // Load config, providers, and skills early — needed for skill-aware validation (#276)
    let config =
        forge::config::ForgeConfig::try_load_or_default().map_err(|e| anyhow::anyhow!("{e}"))?;
    let trace_env = std::env::var("FORGE_TRACE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let tracer = match (&events_tx, trace_env) {
        (Some(tx), _) => Some(forge::tracer::Tracer::with_live(tx.clone())),
        (None, true) => Some(forge::tracer::Tracer::new()),
        (None, false) => None,
    };

    let registry = forge::llm::registry::ProviderRegistry::from_config(config.clone())
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);

    // One tracker for the serving process (#602): shared by the HTTP executor
    // and the system runtime's agents for the process lifetime.
    let cost_tracker = config.cost_tracker();
    let (skill_exec, skill_sigs) = build_skill_executor(
        &config,
        &providers,
        tracer.as_ref(),
        Some(&cost_tracker),
        manifest,
        base_dir,
    );

    // Per-file resolver validation with skill-aware checker (#276)
    let mut diagnostics = Vec::new();
    for sf in &source_files {
        diagnostics.extend(resolve_diagnostics(&sf.program, &sf.path, &skill_sigs));
    }

    // Cross-file boundary check (pre-merge, per-file)
    let boundary_refs: Vec<_> = source_files
        .iter()
        .map(|sf| (&sf.program, sf.path.as_str()))
        .collect();
    diagnostics.extend(forge::checker::boundary_checker::check(&boundary_refs));

    // Merge programs before semantic checks so cross-file references
    // (e.g. lifecycle states declared in one file, used in another) resolve (#313)
    let composed =
        forge::compose::merge_programs(&source_files).map_err(|errs| compose_failure(&errs))?;

    // Semantic checkers on the composed program (states, requires, spawn, etc.),
    // each diagnostic naming the source file its span belongs to (#516, #519).
    diagnostics.extend(
        forge::compose::check_composed(&source_files).map_err(|errs| compose_failure(&errs))?,
    );

    // Render all diagnostics, but only fail on errors (not warnings)
    if !diagnostics.is_empty() {
        for diag in &diagnostics {
            if let Some(sf) = source_files.iter().find(|sf| sf.path == diag.file) {
                diag.render(&sf.source);
            } else if let Some(sf) = source_files.first() {
                diag.render(&sf.source);
            }
        }
        let errors = error_count(&diagnostics);
        if errors > 0 {
            return Err(anyhow::anyhow!("{} diagnostic error(s)", errors));
        }
    }

    let cmd_mgr = Arc::new(Mutex::new(CommandManager::new()));
    let session_mgr =
        forge::runtime::session_manager::new_shared_default_session_manager(tracer.clone());
    let mut executor = forge::runtime::executor::TaskExecutor::new(
        composed.program,
        Arc::clone(&providers),
        tracer,
    )
    .with_config(config.clone())
    .with_command_manager(cmd_mgr)
    .with_session_manager(session_mgr)
    .with_cost_tracker(cost_tracker);
    if let Some(ref se) = skill_exec {
        executor = executor.with_skill_executor(se.clone());
    }

    Ok((executor, config, skill_sigs, skill_exec))
}

/// Try to parse, validate, and build an executor from a single .forge file.
/// Returns the executor, config, skill signatures, and skill executor on success,
/// or renders diagnostics and returns an error.
fn try_build_executor(
    file: &Path,
    events_tx: Option<tokio::sync::broadcast::Sender<String>>,
    manifest: Option<&forge::manifest::ProjectManifest>,
    base_dir: Option<&Path>,
) -> Result<BuildResult, anyhow::Error> {
    let source = read_source(file)?;
    let fname = file.display().to_string();

    let program = match forge::parser::parse(&source) {
        Ok(p) => p,
        Err(e) => {
            e.to_diagnostic(&fname).render(&source);
            return Err(anyhow::anyhow!("parse error in {}", fname));
        }
    };

    // Load config, providers, and skills early — needed for skill-aware validation (#276)
    let config =
        forge::config::ForgeConfig::try_load_or_default().map_err(|e| anyhow::anyhow!("{e}"))?;

    let trace_env = std::env::var("FORGE_TRACE")
        .map(|v| v == "1")
        .unwrap_or(false);
    let tracer = match (&events_tx, trace_env) {
        (Some(tx), _) => Some(forge::tracer::Tracer::with_live(tx.clone())),
        (None, true) => Some(forge::tracer::Tracer::new()),
        (None, false) => None,
    };

    let registry = forge::llm::registry::ProviderRegistry::from_config(config.clone())
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);

    // One tracker for the serving process (#602): shared by the HTTP executor
    // and the system runtime's agents for the process lifetime.
    let cost_tracker = config.cost_tracker();
    let (skill_exec, skill_sigs) = build_skill_executor(
        &config,
        &providers,
        tracer.as_ref(),
        Some(&cost_tracker),
        manifest,
        base_dir,
    );

    // Validate with skill-aware capability registry (#276)
    let diagnostics = check_single_program(&program, &fname, &skill_sigs);

    // Render all diagnostics, but only fail on errors (not warnings).
    // Matches try_build_executor_multi behavior — warnings should never
    // block `forge serve` from starting.
    if !diagnostics.is_empty() {
        forge::diagnostic::render_diagnostics(&source, &diagnostics);
        let errors = error_count(&diagnostics);
        if errors > 0 {
            return Err(anyhow::anyhow!("{} diagnostic error(s)", errors));
        }
    }

    let cmd_mgr = Arc::new(Mutex::new(CommandManager::new()));
    let session_mgr =
        forge::runtime::session_manager::new_shared_default_session_manager(tracer.clone());
    let mut executor =
        forge::runtime::executor::TaskExecutor::new(program, Arc::clone(&providers), tracer)
            .with_config(config.clone())
            .with_command_manager(cmd_mgr)
            .with_session_manager(session_mgr)
            .with_cost_tracker(cost_tracker);
    if let Some(ref se) = skill_exec {
        executor = executor.with_skill_executor(se.clone());
    }

    Ok((executor, config, skill_sigs, skill_exec))
}

async fn serve_program(
    file: &Path,
    sources: &[PathBuf],
    cli_host: Option<String>,
    cli_port: Option<u16>,
    manifest_path: Option<&Path>,
) -> anyhow::Result<()> {
    // Auto-discover forge.config.toml next to the served file when FORGE_CONFIG is not set.
    if std::env::var_os("FORGE_CONFIG").is_none() {
        if let Some(parent) = file.parent() {
            let local_config = parent.join("forge.config.toml");
            if local_config.exists() {
                std::env::set_var("FORGE_CONFIG", &local_config);
            }
        }
    }

    // Resolve project manifest: explicit --manifest flag, or auto-discover next to the served file.
    let (manifest, base_dir) = if let Some(mp) = manifest_path {
        let m = forge::manifest::ProjectManifest::load(mp)?;
        let bd = mp.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
        (Some(m), Some(bd))
    } else if let Some(parent) = file.parent() {
        let candidate = parent.join("forge.project.toml");
        if candidate.exists() {
            let m = forge::manifest::ProjectManifest::load(&candidate)?;
            (Some(m), Some(parent.to_path_buf()))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    // Build once and serve.
    let (events_tx, _) = tokio::sync::broadcast::channel::<String>(256);
    let (executor, config, _skill_sigs, _skill_exec) = try_build_executor_multi(
        file,
        sources,
        Some(events_tx.clone()),
        manifest.as_ref(),
        base_dir.as_deref(),
    )?;

    // Open every declared knowledge store before anything else at startup can
    // change state (#721). The first is the endpoint and mastery store (#309).
    let declared_stores = open_server_stores(executor.program())?;

    // Build embedding provider and open the vector index before storage is
    // opened or content seeded, so a damaged index stops startup (#708).
    let executor = if let Some(ref embed_config) = config.embeddings {
        match config.providers.get(&embed_config.provider) {
            Some(provider_config) => {
                match forge::llm::providers::build_embedding_provider(provider_config, embed_config)
                {
                    Ok(embed_provider) => {
                        let dimensions = embed_provider.embedding_dimensions();
                        let vectors_path = file
                            .parent()
                            .unwrap_or(std::path::Path::new("."))
                            .join(".forge-data/vectors.json");
                        let vector_index = std::sync::Arc::new(tokio::sync::Mutex::new(
                            forge::runtime::vector_index::VectorIndex::new(
                                dimensions,
                                Some(&vectors_path),
                            )?,
                        ));
                        executor.with_embeddings(embed_provider, vector_index)
                    }
                    Err(e) => {
                        eprintln!("Warning: could not build embedding provider: {e}");
                        executor
                    }
                }
            }
            None => {
                eprintln!(
                    "Warning: [embeddings] references unknown provider '{}'",
                    embed_config.provider
                );
                executor
            }
        }
    } else {
        executor
    };

    // Create shared infrastructure for both HTTP server and system runtime (#140).
    // Inject the executor's tracer so agent-originated emits reach SSE (#325):
    // without this, EventBus::publish has no tracer and the agent-handler emit
    // path never produces event_emit/event_delivered frames.
    let event_bus = forge::runtime::event_bus::EventBus::new_shared_with_capacity(
        executor.tracer().cloned(),
        config.inbox_capacity(),
    );
    let instance_registry: forge::runtime::instance_registry::SharedInstanceRegistry = Arc::new(
        tokio::sync::RwLock::new(forge::runtime::instance_registry::InstanceRegistry::new()),
    );
    let warden_snapshots: forge::runtime::warded::SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::new()));

    // Create storage for data.store/data.get/data.list/data.delete (#59)
    // Unified root via [storage] in forge.config.toml (#253).
    let mut inspect_storage: Option<forge::runtime::storage::SharedStorage> = None;
    let executor = match forge::runtime::storage::ForgeStorage::open_from_config(
        config.storage.as_ref(),
        None,
        "server.redb",
    ) {
        Ok(storage) => {
            seed_content_dir(file, &storage);
            let shared = std::sync::Arc::new(storage);
            inspect_storage = Some(shared.clone());
            executor.with_storage(shared)
        }
        Err(e) => {
            eprintln!("Warning: could not open storage: {e}");
            executor
        }
    };
    let wake_storage = match forge::runtime::storage::ForgeStorage::open_wake_from_config(
        config.storage.as_ref(),
        None,
    ) {
        Ok(storage) => Some(std::sync::Arc::new(storage)),
        Err(e) => {
            eprintln!("Warning: could not open wake storage: {e}");
            None
        }
    };

    // Attach the first declared store as the endpoint and mastery store (#309).
    let executor = if let Some(first_store) = declared_stores.first() {
        executor.with_shared_knowledge_store_arc(first_store.clone())
    } else {
        executor
    };

    let server = forge::runtime::server_wiring::wire_server(
        executor,
        &config,
        event_bus,
        events_tx,
        instance_registry,
        warden_snapshots,
        inspect_storage,
        wake_storage,
        cli_host,
        cli_port,
    )
    .await;

    let result = server.run().await;
    forge::runtime::executor::stop_sessions_for_exit().await;
    drop(declared_stores);
    result
}

/// Seed markdown files from `content/` directory into storage.
/// Files are stored as `page:<slug>` keys (e.g., `content/getting-started.md` → `page:getting-started`).
/// Subdirectories use the filename only (e.g., `content/reference/task.md` → `page:task`).
fn seed_content_dir(file: &Path, storage: &forge::runtime::storage::ForgeStorage) {
    let content_dir = file
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join("content");
    if !content_dir.is_dir() {
        return;
    }
    let mut count = 0;
    seed_content_recursive(&content_dir, storage, &mut count);
    if count > 0 {
        eprintln!(
            "  Seeded {count} content pages from {}",
            content_dir.display()
        );
    }
}

fn seed_content_recursive(
    dir: &Path,
    storage: &forge::runtime::storage::ForgeStorage,
    count: &mut usize,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            seed_content_recursive(&path, storage, count);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
            let slug = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if slug.is_empty() {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(&path) {
                let key = format!("page:{slug}");
                if storage.store(&key, &content).is_ok() {
                    *count += 1;
                }
            }
        }
    }
}

/// The common stop for an `AgentProcess`, at a normal or error end: its
/// command manager, its owners and the sessions, within `STOP_LIMIT`.
async fn stop_agent_for_exit(agent: &forge::runtime::agent::AgentProcess) {
    let mut stop = agent.stop_handle();
    stop.sessions = true;
    stop_run_for_exit(&stop).await;
}

/// One interrupted `send` report: exactly one `--json` document
/// (`error.type` `interrupted`, output and cost so far) or one stderr
/// line, then exit 130 or 143.
fn report_send_interrupted(
    out: &forge::cli_output::OutputMode,
    file: &Path,
    agent_name: &str,
    event: &str,
    output: Vec<String>,
    cost: f64,
    kind: forge::cli_signal::SignalKind,
) -> ! {
    let env = forge::cli_output::Envelope::error(
        "send",
        forge::cli_output::ErrorInfo::new("interrupted", format!("interrupted by {}", kind.name())),
        format!("send interrupted by {}", kind.name()),
    )
    .with_data(serde_json::json!({
        "file": file.display().to_string(),
        "agent": agent_name,
        "event": event,
        "result": serde_json::Value::Null,
        "output": output,
    }))
    .with_cost(cost);
    if out.json {
        out.done_with_code(&env, kind.code())
    } else {
        eprintln!("interrupted by {}: send stopped", kind.name());
        std::process::exit(kind.code())
    }
}

async fn run_agent(file: &Path) -> anyhow::Result<()> {
    forge::cli_signal::install();
    let source = read_source(file)?;
    let program = parse_or_exit(
        &source,
        file,
        "agent",
        &forge::cli_output::OutputMode::human(),
    );

    // Find the agent declaration and optional states
    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("no agent declaration found in {}", file.display()))?;

    let states_decl = program.items.iter().find_map(|item| match &item.node {
        TopLevel::States(s) => Some(s.clone()),
        _ => None,
    });

    // Check before storage, providers or anything starts, with the skills from
    // the usual configuration plus the `forge.project.toml` beside the file.
    let config =
        forge::config::ForgeConfig::try_load_or_default().map_err(|e| anyhow::anyhow!("{e}"))?;
    let scope = match load_program_scope(file, &config, true) {
        Ok(scope) => scope,
        Err(e) => report_skill_load_error("agent", e, &forge::cli_output::OutputMode::human()),
    };
    let diagnostics =
        check_single_program(&program, &file.display().to_string(), &scope.signatures());
    if error_count(&diagnostics) > 0 {
        blocked_program(
            "agent",
            file,
            &source,
            &diagnostics,
            serde_json::json!({"output": [], "result": serde_json::Value::Null}),
            true,
            &forge::cli_output::OutputMode::human(),
        );
    }
    if !diagnostics.is_empty() {
        forge::diagnostic::render_diagnostics(&source, &diagnostics);
    }

    let inbox_capacity = config.inbox_capacity();
    let storage = if agent_decl.memory_persistent {
        Some(open_forge_storage(&config)?)
    } else {
        None
    };
    let cost_tracker = config.cost_tracker();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);
    let skill_exec = scope.into_executor(&providers, None, Some(&cost_tracker));

    let mut agent = AgentProcess::new(
        agent_decl.clone(),
        states_decl.as_ref(),
        providers,
        None,
        program,
        storage,
        None,
        None,
    )
    .with_inbox_capacity(inbox_capacity)
    .with_cost_tracker_opt(Some(cost_tracker));
    if let Some(se) = skill_exec {
        agent = agent.with_skill_executor(se);
    }

    // Print banner
    let handler_names: Vec<&str> = agent_decl
        .handlers
        .iter()
        .map(|h| h.node.event.node.as_str())
        .collect();
    let memory_fields: Vec<&str> = agent_decl
        .memory
        .iter()
        .map(|f| f.node.name.as_str())
        .collect();

    println!("FORGE Agent: {}", agent_decl.name.node);
    if !memory_fields.is_empty() {
        println!("  memory: {}", memory_fields.join(", "));
    }
    println!("  handlers: {}", handler_names.join(", "));
    println!();
    println!("Type an event name with optional arguments. Examples:");
    println!("  start");
    println!("  answer \"the pure keyword\"");
    println!("  quit");
    println!();

    // REPL loop. Input is read on its own thread so the wait for a line
    // can race the first signal (#643); end of input closes the channel
    // and the loop ends as before.
    let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(line) => {
                    if line_tx.send(line).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });

    loop {
        print!("> ");
        if let Err(e) = io::stdout().flush() {
            stop_agent_for_exit(&agent).await;
            return Err(e.into());
        }

        let mut recv_stop = agent.stop_handle();
        recv_stop.sessions = true;
        let recv_slot: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
        if let Err(kind) = guarded(line_rx.recv(), &recv_stop, recv_slot.clone()).await {
            eprintln!("interrupted by {}: agent stopped", kind.name());
            std::process::exit(kind.code());
        }
        let Some(line) = recv_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .flatten()
        else {
            break;
        };

        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed == "quit" || trimmed == "exit" {
            break;
        }

        // Parse input: event_name [arg1] ["quoted arg"] ...
        let (event_name, raw_args) = match trimmed.split_once(char::is_whitespace) {
            Some((name, rest)) => (name.trim(), parse_args(rest.trim())),
            None => (trimmed, vec![]),
        };

        // Match positional args to handler param names
        let handler = agent_decl
            .handlers
            .iter()
            .find(|h| h.node.event.node == event_name);
        let mut params = HashMap::new();
        if let Some(h) = handler {
            for (i, param) in h.node.params.iter().enumerate() {
                if let Some(arg) = raw_args.get(i) {
                    params.insert(
                        param.node.name.clone(),
                        ConfidentValue::deterministic(Value::Text(arg.clone())),
                    );
                }
            }
        }

        let mut dispatch_stop = agent.stop_handle();
        dispatch_stop.sessions = true;
        let dispatch_slot: DispatchSlot = Arc::new(Mutex::new(None));
        if let Err(kind) = guarded(
            agent.dispatch(event_name, params),
            &dispatch_stop,
            dispatch_slot.clone(),
        )
        .await
        {
            eprintln!("interrupted by {}: agent stopped", kind.name());
            std::process::exit(kind.code());
        }
        let dispatch_result = dispatch_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("guarded dispatch completed without a result");
        match dispatch_result {
            Ok(Some(val)) => println!("→ {}", val.value),
            Ok(None) => {}
            // A retiring handler finishes the agent; leave the REPL like `exit`.
            Err(RuntimeError::RetireSignal) => break,
            Err(RuntimeError::Exit(code)) => {
                stop_agent_for_exit(&agent).await;
                std::process::exit(code);
            }
            Err(e) => eprintln!("error: {}", e),
        }
        println!();
    }

    stop_agent_for_exit(&agent).await;
    println!("bye!");
    Ok(())
}

/// Parse arguments from input, respecting quoted strings.
fn parse_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let chars = input.chars().peekable();

    for ch in chars {
        match ch {
            '"' => {
                if in_quotes {
                    // End of quoted string
                    args.push(current.clone());
                    current.clear();
                    in_quotes = false;
                } else {
                    // Start of quoted string
                    in_quotes = true;
                }
            }
            ' ' | '\t' if !in_quotes => {
                if !current.is_empty() {
                    args.push(current.clone());
                    current.clear();
                }
            }
            _ => {
                current.push(ch);
            }
        }
    }

    if !current.is_empty() {
        args.push(current);
    }

    args
}

/// Print an agent's declared wake surface — schedules, correlations, and the
/// file-level webhook endpoints — without starting a runtime. Issue #336.
///
/// This is the static-declaration view; live state (next fire times, claim
/// holder, consecutive errors) is available via `GET /__forge/inspect/schedules`
/// while `forge serve` is running.
fn run_agent_inspect(file: &Path, agent: Option<&str>) -> anyhow::Result<()> {
    use forge::ast::{Precision, ScheduleMode, WhenExpr};

    let source = read_source(file)?;
    let program = parse_or_exit(
        &source,
        file,
        "agent-inspect",
        &forge::cli_output::OutputMode::human(),
    );

    let agent_decls: Vec<&forge::ast::AgentDecl> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref()),
            _ => None,
        })
        .collect();

    if agent_decls.is_empty() {
        anyhow::bail!("no agent declarations found in {}", file.display());
    }

    let targets: Vec<&forge::ast::AgentDecl> = match agent {
        Some(name) => {
            let matched: Vec<_> = agent_decls
                .iter()
                .copied()
                .filter(|a| a.name.node == name)
                .collect();
            if matched.is_empty() {
                anyhow::bail!("no agent named '{}' in {}", name, file.display());
            }
            matched
        }
        None => agent_decls.clone(),
    };

    let endpoint_names: Vec<&str> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Endpoint(e) => Some(e.name.node.as_str()),
            _ => None,
        })
        .collect();

    for (idx, decl) in targets.iter().enumerate() {
        if idx > 0 {
            println!();
        }
        println!("FORGE Agent: {}", decl.name.node);

        let memory_fields: Vec<&str> = decl.memory.iter().map(|f| f.node.name.as_str()).collect();
        if !memory_fields.is_empty() {
            let marker = if decl.memory_persistent {
                "persistent"
            } else {
                "transient"
            };
            println!("  memory ({}): {}", marker, memory_fields.join(", "));
        }

        let handler_names: Vec<&str> = decl
            .handlers
            .iter()
            .map(|h| h.node.event.node.as_str())
            .collect();
        if !handler_names.is_empty() {
            println!("  handlers: {}", handler_names.join(", "));
        }

        if decl.schedules.is_empty() {
            println!("  schedules: (none)");
        } else {
            println!("  schedules:");
            for sched in &decl.schedules {
                let f = &sched.node;
                let when = f
                    .when
                    .as_ref()
                    .map(|w| match &w.node {
                        WhenExpr::DailyAt(t) => format!("daily {:02}:{:02}", t.hour, t.minute),
                        WhenExpr::Every(d) => format!("every {} {:?}", d.value, d.unit),
                        WhenExpr::Cron(s) => format!("cron \"{s}\""),
                    })
                    .unwrap_or_else(|| "(no when)".to_string());
                let mode = f
                    .mode
                    .as_ref()
                    .map(|m| match m.node {
                        ScheduleMode::Spawn => "spawn",
                        ScheduleMode::Wake => "wake",
                    })
                    .unwrap_or("?");
                let mut extras = String::new();
                if let Some(e) = &f.emit {
                    extras.push_str(&format!("  emit: {}", e.node));
                }
                if let Some(p) = &f.precision {
                    let label = match p.node {
                        Precision::High => "high",
                    };
                    extras.push_str(&format!("  precision: {label}"));
                }
                println!(
                    "    {}  when: {}  mode: {}{}",
                    f.name.node, when, mode, extras
                );
            }
        }

        if decl.correlates.is_empty() {
            println!("  correlations: (none)");
        } else {
            println!("  correlations:");
            for corr in &decl.correlates {
                let c = &corr.node;
                let mode = c
                    .mode
                    .as_ref()
                    .map(|m| match m.node {
                        ScheduleMode::Spawn => "spawn",
                        ScheduleMode::Wake => "wake",
                    })
                    .unwrap_or("?");
                let emit = c
                    .emit
                    .as_ref()
                    .map(|e| format!("  emit: {}", e.node))
                    .unwrap_or_default();
                println!(
                    "    {}.{}  mode: {}{}",
                    c.event_type.node, c.field_name.node, mode, emit
                );
            }
        }
    }

    // File-level webhooks (endpoints are currently file-scoped, not agent-scoped).
    println!();
    if endpoint_names.is_empty() {
        println!("Webhooks / endpoints: (none in this file)");
    } else {
        println!("Webhooks / endpoints:");
        for name in &endpoint_names {
            println!("    /webhook/{name}");
        }
    }
    Ok(())
}

/// Send a single event to an agent non-interactively, print the result, and exit.
async fn send_to_agent(
    file: &Path,
    event: &str,
    args: Vec<String>,
    out: &forge::cli_output::OutputMode,
) -> anyhow::Result<()> {
    forge::cli_signal::install();
    let source = read_source(file)?;
    let program = parse_or_exit(&source, file, "send", out);

    let agent_decl = program
        .items
        .iter()
        .find_map(|item| match &item.node {
            TopLevel::Agent(a) => Some(a.as_ref().clone()),
            _ => None,
        })
        .ok_or_else(|| anyhow::anyhow!("no agent declaration found in {}", file.display()))?;

    let states_decl = program.items.iter().find_map(|item| match &item.node {
        TopLevel::States(s) => Some(s.clone()),
        _ => None,
    });

    // Check before storage, providers or anything starts, with the skills from
    // the usual configuration plus the `forge.project.toml` beside the file.
    let config =
        forge::config::ForgeConfig::try_load_or_default().map_err(|e| anyhow::anyhow!("{e}"))?;
    let scope = match load_program_scope(file, &config, true) {
        Ok(scope) => scope,
        Err(e) => report_skill_load_error("send", e, out),
    };
    let diagnostics =
        check_single_program(&program, &file.display().to_string(), &scope.signatures());
    if error_count(&diagnostics) > 0 {
        blocked_program(
            "send",
            file,
            &source,
            &diagnostics,
            serde_json::json!({"output": [], "result": serde_json::Value::Null}),
            true,
            out,
        );
    }
    if !diagnostics.is_empty() && !out.json {
        forge::diagnostic::render_diagnostics(&source, &diagnostics);
    }
    let warnings = warning_messages(&diagnostics);

    let inbox_capacity = config.inbox_capacity();
    // Always open storage in CLI mode — even non-persistent agents need
    // memory to survive across forge-send invocations
    let storage = Some(open_forge_storage(&config)?);
    let cost_tracker = config.cost_tracker();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {}", e))?;
    let providers = Arc::new(registry);
    let skill_exec = scope.into_executor(&providers, None, Some(&cost_tracker));

    // Create instance registry for find/spawn support
    let instance_registry: forge::runtime::instance_registry::SharedInstanceRegistry = Arc::new(
        tokio::sync::RwLock::new(forge::runtime::instance_registry::InstanceRegistry::new()),
    );

    let mut agent = AgentProcess::new(
        agent_decl.clone(),
        states_decl.as_ref(),
        providers,
        None,
        program,
        storage,
        Some(instance_registry),
        None,
    )
    .with_inbox_capacity(inbox_capacity)
    // `forge send --json` must not let a handler `say` reach stdout; the lines
    // go into the envelope's `data.output` instead (#475).
    .with_stdout_echo(!out.json)
    .with_cost_tracker_opt(Some(cost_tracker.clone()));
    if let Some(se) = skill_exec {
        agent = agent.with_skill_executor(se);
    }

    // Build params from positional args matching handler param names
    let handler = agent_decl
        .handlers
        .iter()
        .find(|h| h.node.event.node == event);
    let mut params = HashMap::new();
    if let Some(h) = handler {
        for (i, param) in h.node.params.iter().enumerate() {
            if let Some(arg) = args.get(i) {
                // Coerce CLI string args to declared parameter types
                use forge::ast::TypeName;
                let value = match &param.node.type_name.node {
                    TypeName::Number => {
                        if let Ok(n) = arg.parse::<f64>() {
                            Value::Number(n)
                        } else {
                            Value::Text(arg.clone())
                        }
                    }
                    TypeName::Bool => Value::Bool(arg == "true" || arg == "1"),
                    _ => Value::Text(arg.clone()),
                };
                params.insert(
                    param.node.name.clone(),
                    ConfidentValue::deterministic(value),
                );
            }
        }
    }

    let mut stop = agent.stop_handle();
    stop.sessions = true;
    let dispatch_slot: DispatchSlot = Arc::new(Mutex::new(None));
    if let Err(kind) = guarded(agent.dispatch(event, params), &stop, dispatch_slot.clone()).await {
        report_send_interrupted(
            out,
            file,
            &agent_decl.name.node,
            event,
            agent.outputs(),
            cost_tracker.summary().total_cost_usd as f64,
            kind,
        );
    }
    let dispatch_result = dispatch_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .expect("guarded dispatch completed without a result");
    let result = match dispatch_result {
        Err(RuntimeError::RetireSignal) => Ok(None),
        Err(RuntimeError::Exit(0)) => Ok(None),
        result => result,
    };
    match result {
        Ok(result) => {
            if !out.json {
                if let Some(v) = &result {
                    println!("{}", v.value);
                }
            }
            let value = result
                .as_ref()
                .map(|v| forge::cli_output::value_json(&v.value));
            let env = forge::cli_output::Envelope::success(
                "send",
                serde_json::json!({
                    "file": file.display().to_string(),
                    "agent": agent_decl.name.node,
                    "event": event,
                    "result": value,
                    "output": agent.outputs(),
                }),
                format!("dispatched {event} to {}", agent_decl.name.node),
            )
            .with_cost(cost_tracker.summary().total_cost_usd as f64);
            let env = env.with_warnings(warnings.clone());
            stop_run_for_exit(&stop).await;
            out.done(&env);
        }
        Err(e) => {
            let exit_code = match e {
                RuntimeError::Exit(code) => Some(code),
                _ => None,
            };
            if !out.json && exit_code.is_none() {
                eprintln!("error: {}", e);
            }
            let env = forge::cli_output::Envelope::error(
                "send",
                forge::cli_output::ErrorInfo::new("runtime", e.to_string()),
                format!("{event} failed for {}", agent_decl.name.node),
            )
            .with_data(serde_json::json!({
                "file": file.display().to_string(),
                "agent": agent_decl.name.node,
                "event": event,
                "result": serde_json::Value::Null,
                "output": agent.outputs(),
            }))
            // A failed dispatch may still have spent LLM tokens before it
            // failed; the tracker holds whatever it spent.
            .with_cost(cost_tracker.summary().total_cost_usd as f64)
            .with_next_steps(vec![format!("forge agent-inspect {}", file.display())])
            .with_warnings(warnings);
            stop_run_for_exit(&stop).await;
            match exit_code {
                Some(code) => out.done_with_code(&env, code),
                None => out.done(&env),
            }
        }
    }
}
