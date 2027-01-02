// FORGE build pipeline — package .forge programs as standalone CLI binaries
// See issue #74 for specification

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::compose::{self, ProgramKind, SourceFile};
use crate::manifest::ProjectManifest;

// ── Build pipeline ────────────────────────────────────────────

pub struct BuildPipeline {
    manifest: ProjectManifest,
    base_dir: PathBuf,
    dry_run: bool,
    output_dir: Option<PathBuf>,
    embed_config: Option<PathBuf>,
    release: bool,
}

/// Result of a successful build.
pub struct BuildResult {
    pub binary_path: PathBuf,
    pub program_kind: ProgramKind,
}

/// Result of a dry run (validation only).
pub struct DryRunResult {
    pub program_kind: ProgramKind,
    pub source_count: usize,
    pub symbol_count: usize,
}

impl BuildPipeline {
    pub fn new(manifest: ProjectManifest, base_dir: PathBuf) -> Self {
        Self {
            manifest,
            base_dir,
            dry_run: false,
            output_dir: None,
            embed_config: None,
            release: true,
        }
    }

    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn output_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.output_dir = dir;
        self
    }

    pub fn embed_config(mut self, path: Option<PathBuf>) -> Self {
        self.embed_config = path;
        self
    }

    pub fn release(mut self, release: bool) -> Self {
        self.release = release;
        self
    }

    /// Run the full build pipeline.
    pub fn build(&self) -> anyhow::Result<BuildResult> {
        // Step 1: Resolve source files
        let source_paths = self.manifest.resolve_sources(&self.base_dir)?;
        eprintln!("  sources: {} file(s)", source_paths.len());

        // Step 2: Parse all source files
        let mut source_files = Vec::new();
        let mut source_texts = Vec::new();
        for path in &source_paths {
            let source = std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {}", path.display(), e))?;
            let fname = path.display().to_string();
            let program = crate::parser::parse(&source).map_err(|e| {
                let diag = e.to_diagnostic(&fname);
                diag.render(&source);
                anyhow::anyhow!("parse error in {}", fname)
            })?;
            source_texts.push((fname.clone(), source.clone()));
            source_files.push(SourceFile {
                path: fname,
                source,
                program,
            });
        }

        // Built programs do not carry skills (#795): report E172 with the other
        // diagnostics, so every error in the program is shown before cargo runs.
        let mut diagnostics = Vec::new();
        for sf in &source_files {
            diagnostics.extend(crate::checker::resolution_checker::check_build_skills(
                &sf.program,
                &sf.path,
            ));
        }

        // Step 3: Cross-file boundary check (on pre-merge programs)
        let boundary_refs: Vec<_> = source_files
            .iter()
            .map(|sf| (&sf.program, sf.path.as_str()))
            .collect();
        diagnostics.extend(crate::checker::boundary_checker::check(&boundary_refs));

        // Step 4: Merge programs (before full validation, so cross-file
        // references like lifecycle states resolve correctly)
        let composed = compose::merge_programs(&source_files).map_err(|errs| {
            anyhow::anyhow!(
                "composition failed:\n{}",
                errs.iter()
                    .map(|e| format!("  {}", e))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })?;

        // Step 5: Validate. The resolver runs per source file; the checkers run
        // composed, each diagnostic naming the source file its span belongs to
        // (#516, #519).
        let registry = crate::resolver::CapabilityRegistry::builtin();
        for sf in &source_files {
            let ctx = crate::resolver::CheckContext::new(&sf.path);
            if let Err(errors) = ctx.check(&sf.program) {
                diagnostics.extend(
                    errors
                        .iter()
                        .filter(|e| {
                            !matches!(
                                e,
                                crate::resolver::ResolveError::UnknownCapability { name, .. }
                                    if name == "skill" || name.starts_with("skill.")
                            )
                        })
                        .map(|e| e.to_diagnostic(&sf.path, &registry)),
                );
            }
        }
        diagnostics.extend(
            crate::compose::check_composed(&source_files).map_err(|errs| {
                anyhow::anyhow!(
                    "composition failed:\n{}",
                    errs.iter()
                        .map(|e| format!("  {}", e))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            })?,
        );
        let file_order: Vec<&str> = source_files.iter().map(|sf| sf.path.as_str()).collect();
        crate::diagnostic::sort_diagnostics(&mut diagnostics, &file_order);

        // Render all diagnostics, but only fail on errors
        if !diagnostics.is_empty() {
            for diag in &diagnostics {
                if let Some(sf) = source_files.iter().find(|sf| sf.path == diag.file) {
                    diag.render(&sf.source);
                } else if let Some(sf) = source_files.first() {
                    diag.render(&sf.source);
                }
            }
            let error_count = diagnostics
                .iter()
                .filter(|d| d.kind == crate::diagnostic::DiagnosticKind::Error)
                .count();
            if error_count > 0 {
                anyhow::bail!("validation failed with {} error(s)", error_count);
            }
        }

        // Step 6: Detect program kind
        let kind = compose::detect_kind(&composed.program).ok_or_else(|| {
            anyhow::anyhow!("no entry point found (fn main, agent, endpoint, or system)")
        })?;

        eprintln!("  kind: {:?}", kind);

        if kind == ProgramKind::System {
            anyhow::bail!(
                "system binaries are not yet supported — use `forge run` to execute system programs"
            );
        }

        // Dry run: stop here
        if self.dry_run {
            let symbol_count = composed
                .program
                .items
                .iter()
                .filter(|i| compose::top_level_has_name(&i.node))
                .count();
            eprintln!("  dry run: validation passed");
            eprintln!("  symbols: {}", symbol_count);
            // Return a dummy result — caller checks dry_run flag
            return Ok(BuildResult {
                binary_path: PathBuf::from("<dry-run>"),
                program_kind: kind,
            });
        }

        // Step 7: Resolve embedded config
        let embed_config_content = self.resolve_embed_config()?;

        // Step 8: Generate temporary Rust crate
        let crate_dir =
            self.generate_crate(&source_paths, kind, embed_config_content.as_deref())?;
        eprintln!("  crate: {}", crate_dir.display());

        // Step 9: cargo build
        let binary_path = self.cargo_build(&crate_dir, kind)?;
        eprintln!("  binary: {}", binary_path.display());

        // Step 10: Clean up temp crate
        let _ = std::fs::remove_dir_all(&crate_dir);

        Ok(BuildResult {
            binary_path,
            program_kind: kind,
        })
    }

    fn resolve_embed_config(&self) -> anyhow::Result<Option<String>> {
        // CLI flag takes precedence over manifest
        let config_path = self.embed_config.clone().or_else(|| {
            self.manifest
                .resolve_embedded_config(&self.base_dir)
                .ok()
                .flatten()
        });

        if let Some(path) = config_path {
            let content = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("cannot read config {}: {}", path.display(), e))?;
            // Same parser/validator as `ForgeConfig::load`, so a config the
            // runtime would reject (or silently ignore) fails the build (#485).
            crate::config::ForgeConfig::from_toml_str(&content).map_err(|e| {
                anyhow::anyhow!("invalid embedded config {}: {}", path.display(), e)
            })?;
            Ok(Some(content))
        } else {
            Ok(None)
        }
    }

    fn generate_crate(
        &self,
        source_paths: &[PathBuf],
        kind: ProgramKind,
        embed_config: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        // Create temp directory
        let crate_dir = std::env::temp_dir().join(format!("forge_build_{}", std::process::id()));
        let src_dir = crate_dir.join("src");
        let sources_dir = crate_dir.join("sources");
        std::fs::create_dir_all(&src_dir)?;
        std::fs::create_dir_all(&sources_dir)?;

        // Copy .forge source files into sources/
        let mut source_entries = Vec::new();
        for path in source_paths {
            let filename = path
                .file_name()
                .ok_or_else(|| anyhow::anyhow!("invalid source path: {}", path.display()))?
                .to_string_lossy()
                .to_string();
            std::fs::copy(path, sources_dir.join(&filename))?;
            source_entries.push(format!(
                "    (\"{}\", include_str!(\"../sources/{}\"))",
                filename, filename
            ));
        }

        // Generate Cargo.toml
        let forge_dep = forge_dependency_spec(env!("CARGO_MANIFEST_DIR"));
        let cargo_toml = format!(
            r#"[package]
name = "{name}"
version = "{version}"
edition = "2021"

[dependencies]
forge = {forge_dep}
tokio = {{ version = "1", features = ["full"] }}
clap = {{ version = "4", features = ["derive"] }}
anyhow = "1"
dirs = "7"
reqwest = {{ version = "0.12", features = ["json"] }}
serde_json = "1"
"#,
            name = self.manifest.project.name,
            version = self.manifest.project.version.as_deref().unwrap_or("0.1.0"),
            forge_dep = forge_dep,
        );
        std::fs::write(crate_dir.join("Cargo.toml"), cargo_toml)?;

        let content_entries = if kind == ProgramKind::Server {
            let content_dir = source_paths
                .first()
                .and_then(|p| p.parent())
                .unwrap_or_else(|| Path::new("."))
                .join("content");
            crate::runtime::server_wiring::content_pages(&content_dir)
                .into_iter()
                .map(|(slug, content)| format!("    ({slug:?}, {content:?})"))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };

        // Generate src/main.rs based on program kind
        let main_rs = match kind {
            ProgramKind::Executable => generate_executable_main(&source_entries, embed_config),
            ProgramKind::AgentCli => {
                // Need to read the agent info for codegen
                let agent_info = self.extract_agent_info(source_paths)?;
                generate_agent_cli_main(&source_entries, embed_config, &agent_info)
            }
            ProgramKind::Server => {
                generate_server_main(&source_entries, embed_config, &content_entries)
            }
            ProgramKind::System => unreachable!("system kind rejected earlier"),
        };
        std::fs::write(src_dir.join("main.rs"), main_rs)?;

        Ok(crate_dir)
    }

    fn extract_agent_info(&self, source_paths: &[PathBuf]) -> anyhow::Result<AgentInfo> {
        // Parse all files and find the agent declaration
        for path in source_paths {
            let source = std::fs::read_to_string(path)?;
            let program = crate::parser::parse(&source).map_err(|e| {
                anyhow::anyhow!(
                    "parse error: {}",
                    e.to_diagnostic(&path.display().to_string()).message
                )
            })?;
            if let Some(agent) = compose::find_agent(&program, None) {
                let handlers: Vec<HandlerInfo> = agent
                    .handlers
                    .iter()
                    .map(|h| {
                        let params: Vec<(String, String)> = h
                            .node
                            .params
                            .iter()
                            .map(|p| (p.node.name.clone(), format!("{:?}", p.node.type_name.node)))
                            .collect();
                        HandlerInfo {
                            event: h.node.event.node.clone(),
                            params,
                        }
                    })
                    .collect();

                return Ok(AgentInfo {
                    name: agent.name.node.clone(),
                    version: self
                        .manifest
                        .project
                        .version
                        .clone()
                        .unwrap_or_else(|| "0.1.0".to_string()),
                    handlers,
                    client_boundary: program
                        .boundary
                        .as_ref()
                        .is_some_and(|b| b.node.kind.node == crate::ast::BoundaryKind::Client),
                });
            }
        }
        anyhow::bail!("no agent declaration found in source files")
    }

    fn cargo_build(&self, crate_dir: &Path, _kind: ProgramKind) -> anyhow::Result<PathBuf> {
        let crate_dir = crate_dir.canonicalize().map_err(|e| {
            anyhow::anyhow!(
                "cannot resolve crate directory {}: {e}",
                crate_dir.display()
            )
        })?;
        let mut cmd = Command::new("cargo");
        cmd.arg("build");
        if self.release {
            cmd.arg("--release");
        }
        cmd.arg("--message-format=json-render-diagnostics");
        cmd.current_dir(&crate_dir);
        cmd.stdout(Stdio::piped()).stderr(Stdio::inherit());

        eprintln!("  compiling...");
        let child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to run cargo: {}", e))?;
        let output = child
            .wait_with_output()
            .map_err(|e| anyhow::anyhow!("failed to wait for cargo: {}", e))?;

        if !output.status.success() {
            anyhow::bail!("cargo build failed: {}", output.status);
        }

        let executable = cargo_executable(
            &String::from_utf8_lossy(&output.stdout),
            &self.manifest.project.name,
        )?;
        let built_binary = if executable.is_absolute() {
            executable
        } else {
            crate_dir.join(executable)
        };

        // Copy to output location (using manifest output name, which may differ from crate name)
        let output_name = self.manifest.output_name();
        let mut output_path = self
            .output_dir
            .as_ref()
            .map(|d| d.join(output_name))
            .unwrap_or_else(|| PathBuf::from(output_name));
        if output_path.extension().is_none() && !std::env::consts::EXE_SUFFIX.is_empty() {
            let mut name = output_path.into_os_string();
            name.push(std::env::consts::EXE_SUFFIX);
            output_path = PathBuf::from(name);
        }

        // Create output directory if it doesn't exist
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        std::fs::copy(&built_binary, &output_path)?;

        // Make executable on Unix
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&output_path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&output_path, perms)?;
        }

        Ok(output_path)
    }
}

/// Read cargo's JSON message stream and return the generated package's
/// executable path. Library artifacts and other packages are skipped; a
/// missing executable is an error rather than a guessed target-dir path.
fn cargo_executable(stdout: &str, package_name: &str) -> anyhow::Result<PathBuf> {
    for line in stdout.lines() {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if message.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
            continue;
        }
        let Some(target) = message.get("target") else {
            continue;
        };
        let is_bin = target
            .get("kind")
            .and_then(|kind| kind.as_array())
            .is_some_and(|kind| kind.iter().any(|v| v.as_str() == Some("bin")));
        let is_package = target.get("name").and_then(|v| v.as_str()) == Some(package_name);
        if is_bin && is_package {
            if let Some(executable) = message.get("executable").and_then(|v| v.as_str()) {
                if !executable.is_empty() {
                    return Ok(PathBuf::from(executable));
                }
            }
        }
    }
    anyhow::bail!("cargo build produced no executable for package '{package_name}'")
}

// ── Agent codegen info ────────────────────────────────────────

struct AgentInfo {
    name: String,
    version: String,
    handlers: Vec<HandlerInfo>,
    client_boundary: bool,
}

struct HandlerInfo {
    event: String,
    params: Vec<(String, String)>, // (name, type_debug_string)
}

fn to_pascal_case(s: &str) -> String {
    s.split(['_', '.'])
        .map(|part| {
            let mut c = part.chars();
            match c.next() {
                None => String::new(),
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
            }
        })
        .collect()
}

// ── Forge dependency resolution ───────────────────────────────

/// The `forge` name on crates.io belongs to another project, so a binary
/// without its source tree (a release download) depends on its own git tag.
fn forge_dependency_spec(manifest_dir: &str) -> String {
    let cargo_toml = Path::new(manifest_dir).join("Cargo.toml");
    if cargo_toml.exists() {
        format!("{{ path = \"{}\" }}", manifest_dir.replace('\\', "/"))
    } else {
        concat!(
            "{ git = \"https://github.com/ncmlabs/forge.git\", tag = \"v",
            env!("CARGO_PKG_VERSION"),
            "\" }"
        )
        .to_string()
    }
}

/// Load and canonicalize the `--config` path for `install-service` (#625).
///
/// The service runs in the home directory, so a relative path is resolved
/// against the caller's working directory and stored as a canonical path.
/// The file is validated before anything is created.
pub fn canonical_service_config(path: Option<&str>) -> anyhow::Result<Option<PathBuf>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let path = PathBuf::from(path);
    crate::config::ForgeConfig::load(&path)?;
    let canonical = path
        .canonicalize()
        .map_err(|e| anyhow::anyhow!("cannot resolve config path '{}': {e}", path.display()))?;
    Ok(Some(canonical))
}

// ── Template: config resolution ───────────────────────────────

fn config_resolution_code(embed_config: Option<&str>) -> String {
    // For embedded config, we use r##"..."## (double-hash) to avoid conflicts
    // with TOML content that may contain `"#`
    let embedded_block = if let Some(config_toml) = embed_config {
        let mut s = String::from("const EMBEDDED_CONFIG: Option<&str> = Some(r##\"");
        s.push_str(config_toml);
        s.push_str("\"##);\n");
        s
    } else {
        "const EMBEDDED_CONFIG: Option<&str> = None;\n".to_string()
    };

    let mut code = embedded_block;
    code.push_str(
        r#"
fn resolve_config() -> anyhow::Result<forge::config::ForgeConfig> {
    forge::config::ForgeConfig::resolve_for_binary(EMBEDDED_CONFIG)
        .map_err(|e| anyhow::anyhow!("{}", e))
}
"#,
    );
    code
}

// ── Template: Executable ──────────────────────────────────────

fn generate_executable_main(source_entries: &[String], embed_config: Option<&str>) -> String {
    let sources_array = source_entries.join(",\n    ");
    let config_code = config_resolution_code(embed_config);

    format!(
        r#"use std::sync::Arc;

const SOURCES: &[(&str, &str)] = &[
{sources}
];

{config}

fn main() -> anyhow::Result<()> {{
    forge::run_on_big_stack(async {{
    forge::cli_signal::install();
    let program = forge::compose::parse_and_merge_sources(SOURCES)
        .map_err(|e| anyhow::anyhow!("{{}}", e))?;
    let config = resolve_config()?;
    let cost_tracker = config.cost_tracker();
    let storage = forge::runtime::storage::ForgeStorage::open_opt_in_from_config(
        config.storage.as_ref(),
        forge::runtime::storage::ForgeStorage::WAKE_SECRETS_DB,
    )
    .map_err(|e| match e {{
        forge::runtime::storage::StorageError::RootInUse {{ .. }} => anyhow::anyhow!("{{}}", e),
        other => anyhow::anyhow!("failed to open storage: {{}}", other),
    }})?;
    let run_owner = forge::runtime::task_owner::RunOwner::new();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {{}}", e))?;
    let cmd_mgr = Arc::new(std::sync::Mutex::new(forge::runtime::command_manager::CommandManager::new()));
    let session_mgr = forge::runtime::executor::open_default_sessions_if_present(None);
    if let Some(session_mgr) = session_mgr.as_ref() {{
        forge::cli_signal::guarded_or_exit(
            env!("CARGO_PKG_NAME"),
            forge::runtime::executor::resume_default_sessions(
                session_mgr,
                forge::runtime::session_manager::SessionRunContext::new(
                    None,
                    Some(cost_tracker.clone()),
                    None,
                    Some(run_owner.clone()),
                ),
            ),
            &forge::runtime::executor::ProgramStop {{
                sessions: true,
                ..Default::default()
            }},
        )
        .await;
    }}
    let mut executor = forge::runtime::executor::TaskExecutor::new(
        program, Arc::new(registry), None,
    ).with_sources(SOURCES)
    .with_command_manager(cmd_mgr).with_cost_tracker(cost_tracker).with_run_owner(run_owner);
    if let Some(storage) = storage {{
        executor = executor.with_storage(Arc::new(storage));
    }}
    if let Some(session_mgr) = session_mgr {{
        executor = executor.with_session_manager(session_mgr);
    }}
    let (executor, mut stop) = executor.prepare_run();
    stop.sessions = true;
    match forge::cli_signal::guarded_or_exit(env!("CARGO_PKG_NAME"), executor.run(), &stop)
        .await
    {{
        Ok(_) => {{
            forge::cli_signal::stop_run_for_exit(&stop).await;
            Ok(())
        }}
        Err(forge::runtime::executor::RuntimeError::Exit(code)) => {{
            forge::cli_signal::stop_run_for_exit(&stop).await;
            std::process::exit(code);
        }}
        Err(e) => {{
            eprintln!("runtime error: {{}}", e);
            forge::cli_signal::stop_run_for_exit(&stop).await;
            std::process::exit(1);
        }}
    }}
    }})?
}}
"#,
        sources = sources_array,
        config = config_code,
    )
}

// ── Template: Agent CLI ───────────────────────────────────────

fn generate_agent_cli_main(
    source_entries: &[String],
    embed_config: Option<&str>,
    agent: &AgentInfo,
) -> String {
    let sources_array = source_entries.join(",\n    ");
    let config_code = config_resolution_code(embed_config);
    let server_url_code = if agent.client_boundary {
        "let server_url = None;".to_string()
    } else {
        r#"let server_url = cli
        .server
        .or_else(|| std::env::var("FORGE_SENSEI_SERVER").ok());"#
            .to_string()
    };

    // Client-boundary agents never use data.store/data.get (boundary checker
    // forbids them), so skip storage entirely — avoids the misleading
    // "no [storage] root configured" warning on client binaries. Every
    // other agent opens it as `forge send` does, also without
    // `memory persistent`: state survives between calls, and a file that
    // cannot be opened stops the command (#854).
    let storage_code = if agent.client_boundary {
        "let storage = None;".to_string()
    } else {
        r#"let storage = if server_url.is_some() && !matches!(cli.command, Command::Repl) {
        None // the server keeps the state
    } else {
        let knowledge_store_path: Option<String> = agent_decl.knowledge.as_ref().and_then(|kd| {
            match &kd.node.store_path.node {
                forge::ast::Expr::Template(parts) => Some(parts
                    .iter()
                    .filter_map(|p| match &p.node {
                        forge::ast::TemplatePart::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<String>()),
                _ => None,
            }
        });
        Some(std::sync::Arc::new(
            forge::runtime::storage::ForgeStorage::open_from_config(
                storage_config.as_ref(),
                knowledge_store_path.as_deref(),
                "store.redb",
            )
            .map_err(|e| anyhow::anyhow!("failed to open storage: {}", e))?,
        ))
    };"#
        .to_string()
    };

    // Generate subcommand variants
    let mut variants = Vec::new();
    let mut match_arms = Vec::new();

    for handler in &agent.handlers {
        let variant = to_pascal_case(&handler.event);

        if handler.params.is_empty() {
            variants.push(format!(
                "    /// Handler: {event}\n    {variant},",
                event = handler.event,
                variant = variant,
            ));
            match_arms.push(format!(
                r#"        Command::{variant} => {{
            let params = std::collections::HashMap::new();
            dispatch_selected(&server_url, &agent, "{event}", params).await?;
        }}"#,
                variant = variant,
                event = handler.event,
            ));
        } else {
            let fields: Vec<String> = handler
                .params
                .iter()
                .map(|(name, _)| format!("        {}: String,", name))
                .collect();
            variants.push(format!(
                "    /// Handler: {event}\n    {variant} {{\n{fields}\n    }},",
                event = handler.event,
                variant = variant,
                fields = fields.join("\n"),
            ));

            let param_inserts: Vec<String> = handler
                .params
                .iter()
                .map(|(name, type_dbg)| {
                    // Coerce CLI string args to declared parameter types
                    if type_dbg.contains("Number") {
                        format!(
                            r#"            params.insert("{name}".to_string(), forge::runtime::confidence::ConfidentValue::deterministic(if let Ok(n) = {name}.parse::<f64>() {{ forge::runtime::confidence::Value::Number(n) }} else {{ forge::runtime::confidence::Value::Text({name}) }}));"#,
                            name = name,
                        )
                    } else if type_dbg.contains("Bool") {
                        format!(
                            r#"            params.insert("{name}".to_string(), forge::runtime::confidence::ConfidentValue::deterministic(forge::runtime::confidence::Value::Bool({name} == "true" || {name} == "1")));"#,
                            name = name,
                        )
                    } else {
                        format!(
                            r#"            params.insert("{name}".to_string(), forge::runtime::confidence::ConfidentValue::deterministic(forge::runtime::confidence::Value::Text({name})));"#,
                            name = name,
                        )
                    }
                })
                .collect();

            let destructure_fields: Vec<String> = handler
                .params
                .iter()
                .map(|(name, _)| name.clone())
                .collect();

            match_arms.push(format!(
                r#"        Command::{variant} {{ {destructure} }} => {{
            let mut params = std::collections::HashMap::new();
{inserts}
            dispatch_selected(&server_url, &agent, "{event}", params).await?;
        }}"#,
                variant = variant,
                event = handler.event,
                destructure = destructure_fields.join(", "),
                inserts = param_inserts.join("\n"),
            ));
        }
    }

    // Add Repl variant
    variants.push("    /// Start interactive REPL session\n    Repl,".to_string());
    match_arms.push(
        r#"        Command::Repl => {
            let result = run_repl(&agent, &agent_decl).await;
            forge::cli_signal::stop_agent_for_exit(&agent).await;
            result?;
        }"#
        .to_string(),
    );

    format!(
        r#"use clap::{{Parser, Subcommand}};
use std::sync::Arc;
use std::collections::HashMap;

const SOURCES: &[(&str, &str)] = &[
{sources}
];

{config}

#[derive(Parser)]
#[command(name = "{agent_name}", about = "FORGE agent: {agent_name}", version = "{agent_version}")]
struct Cli {{
    /// Route commands to a long-running FORGE server instead of local dispatch
    #[arg(long)]
    server: Option<String>,

    #[command(subcommand)]
    command: Command,
}}

#[derive(Subcommand)]
enum Command {{
{variants}
}}

async fn dispatch_selected(
    server_url: &Option<String>,
    agent: &forge::runtime::agent::AgentProcess,
    event: &str,
    params: HashMap<String, forge::runtime::confidence::ConfidentValue>,
) -> anyhow::Result<()> {{
    if let Some(base_url) = server_url {{
        forge::cli_signal::guarded_or_exit(
            env!("CARGO_PKG_NAME"),
            dispatch_server(base_url, event, params),
            &forge::runtime::executor::ProgramStop::default(),
        )
        .await
    }} else {{
        dispatch(agent, event, params).await
    }}
}}

async fn dispatch(
    agent: &forge::runtime::agent::AgentProcess,
    event: &str,
    params: HashMap<String, forge::runtime::confidence::ConfidentValue>,
) -> anyhow::Result<()> {{
    let stop = forge::cli_signal::agent_stop(agent);
    let result = forge::cli_signal::guarded_or_exit(
        env!("CARGO_PKG_NAME"),
        agent.dispatch(event, params),
        &stop,
    )
    .await;
    match result {{
        Ok(Some(val)) => println!("{{}}", val.value),
        Ok(None) => {{}},
        // `retire` is the handler's normal end; state is already persisted (#618).
        Err(forge::runtime::executor::RuntimeError::RetireSignal) => {{}},
        // Raised by the `exit(code)` capability (issue #258). Bypass the
        // error-formatting path — the handler has already emitted any
        // user-facing message via `say`.
        Err(forge::runtime::executor::RuntimeError::Exit(code)) => {{
            forge::cli_signal::stop_run_for_exit(&stop).await;
            std::process::exit(code);
        }}
        Err(e) => {{
            eprintln!("error: {{}}", e);
            forge::cli_signal::stop_run_for_exit(&stop).await;
            std::process::exit(1);
        }}
    }}
    forge::cli_signal::stop_run_for_exit(&stop).await;
    Ok(())
}}

async fn dispatch_server(
    base_url: &str,
    event: &str,
    params: HashMap<String, forge::runtime::confidence::ConfidentValue>,
) -> anyhow::Result<()> {{
    let client = reqwest::Client::new();
    let base = base_url.trim_end_matches('/');
    let (method, path) = server_route(event);
    let url = format!("{{}}{{}}", base, path);
    let response = if method == "GET" {{
        client.get(url).send().await?
    }} else {{
        let body = params
            .iter()
            .map(|(k, v)| (k.clone(), value_to_json(v)))
            .collect::<serde_json::Map<String, serde_json::Value>>();
        client.post(url).json(&serde_json::Value::Object(body)).send().await?
    }};

    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {{
        eprintln!("server error {{}}: {{}}", status, text);
        std::process::exit(1);
    }}
    println!("{{}}", text);
    Ok(())
}}

fn server_route(event: &str) -> (&'static str, String) {{
    match event {{
        "status" => ("GET", "/api/status".to_string()),
        "query" => ("POST", "/api/ask".to_string()),
        "review" => ("POST", "/api/review".to_string()),
        "learn_from_session" => ("POST", "/webhook/webhook_learn".to_string()),
        "ingest_fact" => ("POST", "/webhook/webhook_ingest".to_string()),
        other => ("POST", format!("/api/{{}}", other.replace('_', "-"))),
    }}
}}

fn value_to_json(value: &forge::runtime::confidence::ConfidentValue) -> serde_json::Value {{
    use forge::runtime::confidence::Value;
    match &value.value {{
        Value::Text(s) => serde_json::Value::String(s.clone()),
        Value::Number(n) => serde_json::json!(n),
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Unit => serde_json::Value::Null,
        Value::List(items) | Value::Array(items) => {{
            serde_json::Value::Array(items.iter().map(value_to_json).collect())
        }}
        Value::Record(fields) => {{
            serde_json::Value::Object(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), value_to_json(v)))
                    .collect(),
            )
        }}
    }}
}}

async fn run_repl(
    agent: &forge::runtime::agent::AgentProcess,
    agent_decl: &forge::ast::AgentDecl,
) -> anyhow::Result<()> {{
    use std::io::Write;

    let handler_names: Vec<String> = agent_decl
        .handlers
        .iter()
        .map(|h| h.node.event.node.clone())
        .collect();
    println!("handlers: {{}}", handler_names.join(", "));
    println!("type 'quit' to exit\n");

    let stop = forge::cli_signal::agent_stop(agent);
    let mut line_rx = forge::cli_signal::stdin_lines();
    loop {{
        print!("> ");
        std::io::stdout().flush()?;

        let line = forge::cli_signal::guarded_or_exit(
            env!("CARGO_PKG_NAME"),
            line_rx.next_line(),
            &stop,
        )
        .await;
        let line = match line {{
            Some(Ok(line)) => line,
            Some(Err(e)) => return Err(e.into()),
            None => break,
        }};
        let line = line.trim();
        if line.is_empty() {{
            continue;
        }}
        if line == "quit" || line == "exit" {{
            break;
        }}

        let parts: Vec<&str> = line.splitn(2, ' ').collect();
        let event = parts[0];
        let args_str = parts.get(1).unwrap_or(&"");

        // Simple arg parsing: split on spaces, respecting quotes
        let args = parse_args(args_str);
        let handler = agent_decl.handlers.iter().find(|h| h.node.event.node == event);
        let mut params = HashMap::new();
        if let Some(handler) = handler {{
            for (i, param) in handler.node.params.iter().enumerate() {{
                if let Some(arg) = args.get(i) {{
                    params.insert(
                        param.node.name.clone(),
                        forge::runtime::confidence::ConfidentValue::deterministic(
                            forge::runtime::confidence::Value::Text(arg.clone()),
                        ),
                    );
                }}
            }}
        }}

        let dispatch_result = forge::cli_signal::guarded_or_exit(
            env!("CARGO_PKG_NAME"),
            agent.dispatch(event, params),
            &stop,
        )
        .await;
        match dispatch_result {{
            Ok(Some(val)) => println!("{{}}", val.value),
            Ok(None) => {{}},
            // The agent retired: leave the REPL and end normally (#618).
            Err(forge::runtime::executor::RuntimeError::RetireSignal) => break,
            Err(forge::runtime::executor::RuntimeError::Exit(code)) => {{
                forge::cli_signal::stop_run_for_exit(&stop).await;
                std::process::exit(code);
            }}
            Err(e) => eprintln!("error: {{}}", e),
        }}
    }}
    Ok(())
}}

fn parse_args(s: &str) -> Vec<String> {{
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in s.chars() {{
        match ch {{
            '"' => in_quotes = !in_quotes,
            ' ' if !in_quotes => {{
                if !current.is_empty() {{
                    args.push(std::mem::take(&mut current));
                }}
            }}
            _ => current.push(ch),
        }}
    }}
    if !current.is_empty() {{
        args.push(current);
    }}
    args
}}

fn main() -> anyhow::Result<()> {{
    forge::run_on_big_stack(async {{
    forge::cli_signal::install();
    let cli = Cli::parse();
    {server_url_code}
    let program = forge::compose::parse_and_merge_sources(SOURCES)
        .map_err(|e| anyhow::anyhow!("{{}}", e))?;
    let config = resolve_config()?;
    let inbox_capacity = config.inbox_capacity();
    let storage_config = config.storage.clone();
    let cost_tracker = config.cost_tracker();
    let registry = forge::llm::registry::ProviderRegistry::from_config(config)
        .map_err(|e| anyhow::anyhow!("provider setup failed: {{}}", e))?;

    let agent_decl = forge::compose::find_agent(&program, Some("{agent_name}"))
        .ok_or_else(|| anyhow::anyhow!("agent '{agent_name}' not found in program"))?;
    let lifecycle_name = agent_decl.lifecycle.as_ref().map(|l| l.node.as_str());
    let states_decl = forge::compose::find_states(&program, lifecycle_name);

    // Create instance registry for find/spawn support
    let instance_registry: forge::runtime::instance_registry::SharedInstanceRegistry =
        std::sync::Arc::new(tokio::sync::RwLock::new(
            forge::runtime::instance_registry::InstanceRegistry::new(),
        ));

    // Open persistent storage for memory across invocations.
    // Skipped for client-boundary agents (they never use data.store/data.get).
    {storage_code}

    let agent = forge::runtime::agent::AgentProcess::new(
        agent_decl.clone(),
        states_decl.as_ref(),
        Arc::new(registry),
        None,
        program,
        storage,
        Some(instance_registry),
        None,
    )
    .with_sources(SOURCES)
    .with_inbox_capacity(inbox_capacity)
    .with_cost_tracker_opt(Some(cost_tracker));

    match cli.command {{
{match_arms}
    }}
    Ok(())
    }})?
}}
"#,
        sources = sources_array,
        config = config_code,
        server_url_code = server_url_code,
        storage_code = storage_code,
        agent_name = agent.name,
        agent_version = agent.version,
        variants = variants.join("\n"),
        match_arms = match_arms.join("\n"),
    )
}

// ── Template: Server ──────────────────────────────────────────

fn generate_server_main(
    source_entries: &[String],
    embed_config: Option<&str>,
    content_entries: &[String],
) -> String {
    let sources_array = source_entries.join(",\n    ");
    let content_array = content_entries.join(",\n    ");
    let config_code = config_resolution_code(embed_config);

    format!(
        r#"use clap::{{Parser, Subcommand}};
use std::sync::Arc;

const SOURCES: &[(&str, &str)] = &[
{sources}
];

const CONTENT: &[(&str, &str)] = &[
{content}
];

{config}

#[derive(Parser)]
#[command(name = "{name}", about = "FORGE server")]
struct Cli {{
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value = "3000")]
    port: u16,
    /// Path to forge.config.toml (overrides FORGE_CONFIG env and auto-discovery).
    #[arg(long)]
    config: Option<String>,
    /// Validate config and test provider connectivity, then exit.
    #[arg(long)]
    check: bool,
    /// Clear persisted state (storage, lifecycle, wake secrets) before starting.
    #[arg(long)]
    reset: bool,

    #[command(subcommand)]
    command: Option<Command>,
}}

#[derive(Subcommand)]
enum Command {{
    /// Install this binary as a user service (launchctl/systemd/schtasks).
    InstallService {{
        #[arg(long, default_value = "com.ncmlabs.forge-server")]
        label: String,
    }},
    /// Manage an installed service.
    Service {{
        #[command(subcommand)]
        action: ServiceAction,
    }},
}}

#[derive(Subcommand)]
enum ServiceAction {{
    Start {{ #[arg(long)] label: String }},
    Stop {{ #[arg(long)] label: String }},
    Status {{ #[arg(long)] label: String }},
    Uninstall {{ #[arg(long)] label: String }},
}}

fn run_service_subcommand(cli: &Cli) -> anyhow::Result<()> {{
    use forge::runtime::startup::{{self, ServiceConfig}};
    let mgr = startup::current();
    match cli.command.as_ref().expect("caller checked is_some") {{
        Command::InstallService {{ label }} => {{
            let config_path = forge::build::canonical_service_config(cli.config.as_deref())?;
            let binary = std::env::current_exe()?;
            let home = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("cannot resolve home directory"))?;
            let log_dir = home.join(".forge/logs");
            std::fs::create_dir_all(&log_dir).ok();
            let mut cfg = ServiceConfig::new(label.clone(), binary);
            cfg.args = vec![
                "--host".into(), cli.host.clone(),
                "--port".into(), cli.port.to_string(),
            ];
            if let Some(ref c) = config_path {{
                cfg.env.push(("FORGE_CONFIG".into(), c.display().to_string()));
            }}
            cfg.working_dir = Some(home.clone());
            cfg.stdout_log = Some(log_dir.join(format!("{{}}.out.log", label)));
            cfg.stderr_log = Some(log_dir.join(format!("{{}}.err.log", label)));
            cfg.keep_alive = true;
            mgr.install(&cfg)?;
            println!("{{{{\"status\":\"installed\",\"label\":\"{{}}\"}}}}", label);
            Ok(())
        }}
        Command::Service {{ action }} => {{
            match action {{
                ServiceAction::Start {{ label }} => {{
                    mgr.start(label)?;
                    println!("{{{{\"status\":\"started\",\"label\":\"{{}}\"}}}}", label);
                }}
                ServiceAction::Stop {{ label }} => {{
                    mgr.stop(label)?;
                    println!("{{{{\"status\":\"stopped\",\"label\":\"{{}}\"}}}}", label);
                }}
                ServiceAction::Status {{ label }} => {{
                    let status = mgr.status(label)?;
                    let pid = match &status {{
                        forge::runtime::startup::ServiceStatus::Running {{ pid }} => {{
                            pid.map(|n| n.to_string()).unwrap_or_else(|| "null".to_string())
                        }}
                        _ => "null".to_string(),
                    }};
                    println!(
                        "{{{{\"label\":\"{{}}\",\"state\":\"{{}}\",\"pid\":{{}}}}}}",
                        label, status.as_str(), pid,
                    );
                }}
                ServiceAction::Uninstall {{ label }} => {{
                    mgr.uninstall(label)?;
                    println!("{{{{\"status\":\"uninstalled\",\"label\":\"{{}}\"}}}}", label);
                }}
            }}
            Ok(())
        }}
    }}
}}

fn main() -> anyhow::Result<()> {{
    forge::run_on_big_stack(async {{
    let cli = Cli::parse();

    // Service management subcommands short-circuit the server boot.
    if cli.command.is_some() {{
        return run_service_subcommand(&cli);
    }}

    forge::cli_signal::install();

    // --config flag overrides all other config resolution
    if let Some(ref config_path) = cli.config {{
        std::env::set_var("FORGE_CONFIG", config_path);
    }}

    let program = forge::compose::parse_and_merge_sources(SOURCES)
        .map_err(|e| anyhow::anyhow!("{{}}", e))?;
    let config = resolve_config()?;

    // Print which config was loaded
    if let Some(ref path) = cli.config {{
        eprintln!("  Config: {{}} (--config)", path);
    }} else if let Ok(env_path) = std::env::var("FORGE_CONFIG") {{
        eprintln!("  Config: {{}} (FORGE_CONFIG env)", env_path);
    }} else {{
        eprintln!("  Config: auto-discovered");
    }}

    let registry = forge::llm::registry::ProviderRegistry::from_config(config.clone())
        .map_err(|e| anyhow::anyhow!("provider setup failed: {{}}", e))?;
    let cost_tracker = config.cost_tracker();

    // Startup health check: test all provider connectivity
    let health_results = registry.health_check_all().await;
    let mut any_unhealthy = false;
    for (name, result) in &health_results {{
        match result {{
            Ok(()) => eprintln!("  Provider '{{}}': reachable", name),
            Err(e) => {{
                eprintln!("  Provider '{{}}': unreachable — {{}}", name, e);
                any_unhealthy = true;
            }}
        }}
    }}
    if any_unhealthy {{
        eprintln!("  -> Starting in degraded mode (deterministic endpoints only)");
    }}

    // --check: validate and exit
    if cli.check {{
        std::process::exit(if any_unhealthy {{ 1 }} else {{ 0 }});
    }}

    // Open every declared knowledge store before anything else at startup can
    // change state (#721). The first is the endpoint and mastery store (#309).
    let declared_stores = forge::runtime::knowledge_store::open_server_stores(&program)?;
    let first_declared_knowledge = program
        .items
        .iter()
        .find_map(|item| match &item.node {{
            forge::ast::TopLevel::Agent(agent) => agent.knowledge.as_ref(),
            _ => None,
        }})
        .map(|knowledge| {{
            forge::runtime::knowledge_store::resolve_store_config(&knowledge.node)
        }});

    let (events_tx, _) = tokio::sync::broadcast::channel::<String>(256);
    let tracer = Some(forge::tracer::Tracer::with_live(events_tx.clone()));
    let cmd_mgr = Arc::new(std::sync::Mutex::new(forge::runtime::command_manager::CommandManager::new()));
    let session_mgr = forge::runtime::session_manager::new_shared_default_session_manager(tracer.clone());
    let _ = session_mgr
        .resume_all_with_context(
            forge::runtime::session_manager::SessionRunContext::with_tracker(Some(cost_tracker.clone())),
        )
        .await;
    let executor = forge::runtime::executor::TaskExecutor::new(
        program, Arc::new(registry), tracer.clone(),
    ).with_sources(SOURCES)
    .with_config(config.clone()).with_command_manager(cmd_mgr).with_session_manager(session_mgr)
    .with_cost_tracker(cost_tracker);

    let event_bus = forge::runtime::event_bus::EventBus::new_shared_with_capacity(
        tracer,
        config.inbox_capacity(),
    );
    let instance_registry: forge::runtime::instance_registry::SharedInstanceRegistry =
        Arc::new(tokio::sync::RwLock::new(
            forge::runtime::instance_registry::InstanceRegistry::new(),
        ));
    let warden_snapshots: forge::runtime::warded::SharedWardenSnapshots =
        Arc::new(tokio::sync::RwLock::new(Vec::new()));
    let knowledge_store_path = first_declared_knowledge
        .as_ref()
        .map(|(store_path, _)| store_path.as_str());
    // Unified storage root via [storage] in forge.config.toml (#253);
    // knowledge.store_path preserved as backward-compat fallback.
    let storage_root = forge::runtime::storage::ForgeStorage::resolve_root(
        config.storage.as_ref(),
        knowledge_store_path.as_deref(),
    );
    std::fs::create_dir_all(&storage_root).ok();
    let storage_path = storage_root.join("store.redb");
    // Wake secrets live where `forge wake rotate` writes them (#795): the
    // configured storage root, independent of a declared knowledge store path.
    let wake_root = forge::runtime::storage::ForgeStorage::resolve_root(
        config.storage.as_ref(),
        None,
    );
    std::fs::create_dir_all(&wake_root).ok();
    let wake_path =
        wake_root.join(forge::runtime::storage::ForgeStorage::WAKE_SECRETS_DB);
    let same_wake_storage =
        std::fs::canonicalize(&storage_root).ok() == std::fs::canonicalize(&wake_root).ok();

    let vectors_path = storage_root.join("vectors.json");

    // --reset: clear persisted state before opening storage or the vector index
    // (including wake secrets and the index).
    if cli.reset {{
        for path in [&storage_path, &wake_path, &vectors_path] {{
            if path.exists() {{
                std::fs::remove_file(path).ok();
                eprintln!("  Reset: cleared persisted state at {{}} (including wake secrets; run forge wake rotate again)", path.display());
            }}
        }}
    }}

    // Wire embeddings like `forge serve`, with the index in the storage root.
    let mut executor = forge::runtime::server_wiring::configure_embeddings(
        executor,
        &config,
        &vectors_path,
    )?;

    let inspect_storage = match forge::runtime::storage::ForgeStorage::open_server_from_config(
        config.storage.as_ref(),
        knowledge_store_path.as_deref(),
        "store.redb",
        "storage",
    )? {{
        Some(storage) => {{
            let seeded = forge::runtime::server_wiring::seed_content_pages(&storage, CONTENT);
            if seeded > 0 {{
                eprintln!("  Seeded {{seeded}} content pages");
            }}
            let shared = Arc::new(storage);
            executor = executor.with_storage(shared.clone());
            Some(shared)
        }}
        None => None,
    }};
    let wake_storage = if same_wake_storage {{
        inspect_storage.clone()
    }} else {{
        forge::runtime::storage::ForgeStorage::open_server_from_config(
            config.storage.as_ref(),
            None,
            forge::runtime::storage::ForgeStorage::WAKE_SECRETS_DB,
            "wake storage",
        )?
        .map(Arc::new)
    }};
    // Attach the first declared store as the endpoint and mastery store (#309).
    let executor = if let Some(first_store) = declared_stores.first() {{
        executor.with_shared_knowledge_store_arc(first_store.clone())
    }} else {{
        executor
    }};

    let setup = forge::runtime::server_wiring::ServerSetup {{
        config,
        executor,
        event_bus,
        events_tx,
        instance_registry,
        warden_snapshots,
        inspect_storage,
        wake_storage,
        host: Some(cli.host),
        port: Some(cli.port),
        declared_stores,
    }};
    forge::runtime::server_wiring::serve_server(setup).await
    }})?
}}
"#,
        sources = sources_array,
        content = content_array,
        config = config_code,
        name = "forge-server",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binary_without_its_source_tree_depends_on_the_release_tag() {
        let missing = tempfile::tempdir().unwrap().path().join("gone");
        let spec = forge_dependency_spec(missing.to_str().unwrap());
        let parsed: toml::Table = toml::from_str(&format!("forge = {spec}")).unwrap();
        assert_eq!(
            parsed["forge"]["git"].as_str(),
            Some("https://github.com/ncmlabs/forge.git")
        );
        assert_eq!(
            parsed["forge"]["tag"].as_str(),
            Some(concat!("v", env!("CARGO_PKG_VERSION")))
        );
    }

    #[test]
    fn cargo_executable_reads_bin_artifact_after_library() {
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","package_id":"path+file:///dep#serde@1.0.0","target":{"kind":["lib"],"name":"serde"},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"path+file:///tmp/build#wiredserver@0.1.0","target":{"kind":["bin"],"name":"wiredserver"},"executable":"C:/temp/wiredserver.exe"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );

        let executable = cargo_executable(stdout, "wiredserver").expect("bin executable");
        assert_eq!(executable, PathBuf::from("C:/temp/wiredserver.exe"));
    }

    #[test]
    fn cargo_executable_reports_missing_executable() {
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","package_id":"path+file:///dep#serde@1.0.0","target":{"kind":["lib"],"name":"serde"},"executable":null}"#,
            "\n",
        );

        let err = cargo_executable(stdout, "wiredserver")
            .expect_err("missing executable must be an error")
            .to_string();
        assert!(
            err.contains("no executable") && err.contains("wiredserver"),
            "error should name the missing executable and package: {err}"
        );
    }

    #[test]
    fn generated_server_wires_agent_knowledge_store_for_endpoints() {
        let source_entries = vec![
            r#"    ("web.forge", include_str!("../sources/web.forge"))"#.to_string(),
            r#"    ("agent.forge", include_str!("../sources/agent.forge"))"#.to_string(),
        ];

        let main_rs = generate_server_main(&source_entries, None, &[]);

        let open_pos = main_rs
            .find("forge::runtime::knowledge_store::open_server_stores(")
            .expect("generated server must open declared stores");
        let check_pos = main_rs
            .find("if cli.check")
            .expect("generated server must keep --check");
        assert!(check_pos < open_pos, "stores must open after --check");
        for marker in [
            "resume_all",
            "if cli.reset",
            "forge::runtime::server_wiring::ServerSetup {",
            "forge::runtime::server_wiring::serve_server(",
            "ForgeStorage::open_server_from_config(",
        ] {
            let pos = main_rs
                .find(marker)
                .unwrap_or_else(|| panic!("missing {marker} in generated server"));
            assert!(
                open_pos < pos,
                "stores must open before {marker} in generated server"
            );
        }
        assert!(main_rs.contains("forge::runtime::knowledge_store::resolve_store_config("));
        assert!(main_rs.contains("executor.with_shared_knowledge_store_arc(first_store.clone())"));
        assert!(main_rs.contains("ForgeStorage::resolve_root"));
        assert!(main_rs.contains("knowledge_store_path.as_deref()"));
        assert!(main_rs.contains("forge::cli_signal::install()"));
        assert!(main_rs.contains("forge::runtime::server_wiring::serve_server("));
        assert!(
            main_rs.contains("Tracer::with_live(events_tx.clone())"),
            "generated server must wire a live tracer from its events channel"
        );
        assert!(main_rs.contains("let wake_storage = if same_wake_storage {"));
        assert!(main_rs.contains("configure_embeddings("));
        assert!(main_rs.contains("seed_content_pages(&storage, CONTENT)"));
        assert!(
            main_rs.contains("including wake secrets; run forge wake rotate again"),
            "generated server --reset message must mention wake secrets"
        );
        let executable = generate_executable_main(&[], None);
        assert!(
            executable.contains("open_default_sessions_if_present(")
                && executable.contains("resume_default_sessions(")
                && executable.contains("run_owner.clone()")
                && executable.contains(".with_run_owner(run_owner)")
        );
        let exit = "RuntimeError::Exit(code)) => {";
        assert!(executable.contains(exit));
        assert!(executable.find(exit) < executable.find("Err(e) => {"));
        assert!(
            main_rs.contains("SessionRunContext::with_tracker(") && !main_rs.contains("run_owner")
        );
    }

    #[test]
    fn generated_install_service_validates_config_before_creating_logs() {
        let main_rs = generate_server_main(&[], None, &[]);
        let validate = main_rs
            .find("canonical_service_config(cli.config.as_deref())")
            .expect("install-service must validate --config");
        let create_logs = main_rs
            .find("create_dir_all(&log_dir)")
            .expect("install-service keeps its log directory setup");
        assert!(
            validate < create_logs,
            "--config must be loaded before the log directory is created"
        );
        assert!(
            main_rs.contains(r#"cfg.env.push(("FORGE_CONFIG".into(), c.display().to_string()));"#),
            "the service unit must store the canonical config path"
        );
    }

    #[test]
    fn generated_agent_cli_treats_retire_signal_as_a_normal_end() {
        let source_entries =
            vec![r#"    ("agent.forge", include_str!("../sources/agent.forge"))"#.to_string()];
        let agent = AgentInfo {
            name: "retirer".to_string(),
            version: "0.1.0".to_string(),
            handlers: vec![HandlerInfo {
                event: "start".to_string(),
                params: vec![],
            }],
            client_boundary: false,
        };

        let main_rs = generate_agent_cli_main(&source_entries, None, &agent);

        assert!(
            main_rs.contains("Err(forge::runtime::executor::RuntimeError::RetireSignal) => {},"),
            "generated one-shot dispatch must treat a retire as Ok(None)"
        );
        assert!(
            main_rs.contains("Err(forge::runtime::executor::RuntimeError::RetireSignal) => break,"),
            "generated REPL must leave the loop when the agent retires"
        );
    }

    #[test]
    fn generated_mains_run_on_the_big_stack_helper() {
        let agent = AgentInfo {
            name: "a".to_string(),
            version: "0.1.0".to_string(),
            handlers: vec![],
            client_boundary: false,
        };
        for main_rs in [
            generate_executable_main(&[], None),
            generate_agent_cli_main(&[], None, &agent),
            generate_server_main(&[], None, &[]),
        ] {
            assert!(
                main_rs.contains("forge::run_on_big_stack(async"),
                "generated main must use the big-stack runner"
            );
            assert!(
                !main_rs.contains("#[tokio::main]"),
                "generated main must not use #[tokio::main]"
            );
        }
    }
}
