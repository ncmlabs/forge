// Shared HTTP server + system runtime wiring (#789).
//
// `forge serve` and generated server binaries differ in their CLI, storage
// paths and tracer setup, but from the point where the executor, config,
// event bus, registries and storages exist the rest of the wiring must be
// identical: system runtime build, correlation/webhook/lifecycle sharing,
// aggregators, introspection hooks, secret verification and starting the
// system runtime.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;

use crate::ast::{Program, TopLevel};
use crate::config::ForgeConfig;
use crate::runtime::cost_aggregator::CostAggregator;
use crate::runtime::event_bus::SharedEventBus;
use crate::runtime::executor::{ProgramOwner, ProgramStop, RunFuture, TaskExecutor};
use crate::runtime::http_server::ForgeServer;
use crate::runtime::instance_registry::SharedInstanceRegistry;
use crate::runtime::knowledge_store::SharedKnowledgeStore;
use crate::runtime::storage::{ForgeStorage, SharedStorage};
use crate::runtime::system::{SystemRuntime, SystemStart};
use crate::runtime::task_history_aggregator::TaskHistoryAggregator;
use crate::runtime::task_owner::RunOwner;
use crate::runtime::warded::SharedWardenSnapshots;

/// A wired server and the handles its common stop needs.
pub struct WiredServer {
    pub server: ForgeServer,
    pub stop: ProgramStop,
    pub system_run: Option<tokio::task::JoinHandle<()>>,
    start_status: Option<tokio::sync::watch::Receiver<SystemStart>>,
    system_panicked: Arc<AtomicBool>,
}

impl WiredServer {
    /// Take the running system's future as a `ProgramStop` run future.
    pub fn system_run_future(&mut self) -> Option<RunFuture<'static>> {
        let handle = self.system_run.take()?;
        let system_panicked = self.system_panicked.clone();
        Some(Box::pin(async move {
            let result = handle.await;
            if result.as_ref().is_err_and(|error| error.is_panic()) {
                system_panicked.store(true, Ordering::SeqCst);
            }
            result
        }))
    }
}

/// Everything a server has built before wiring and running (#643).
pub struct ServerSetup {
    pub config: ForgeConfig,
    pub executor: TaskExecutor,
    pub event_bus: SharedEventBus,
    pub events_tx: broadcast::Sender<String>,
    pub instance_registry: SharedInstanceRegistry,
    pub warden_snapshots: SharedWardenSnapshots,
    pub inspect_storage: Option<SharedStorage>,
    pub wake_storage: Option<SharedStorage>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub declared_stores: Vec<SharedKnowledgeStore>,
}

fn warn_unused_wake_blocks(program: &Program, system_runtime: Option<&SystemRuntime>) {
    for item in &program.items {
        let TopLevel::Agent(agent) = &item.node else {
            continue;
        };
        let name = &agent.name.node;
        if system_runtime
            .is_some_and(|sr| sr.bound_agent_declarations().any(|target| target == name))
        {
            continue;
        }
        for (kind, declared) in [
            ("webhook", !agent.webhooks.is_empty()),
            ("schedule", !agent.schedules.is_empty()),
            ("correlate", !agent.correlates.is_empty()),
        ] {
            if declared {
                eprintln!(
                    "warning: the `{kind}` block of agent '{name}' has no effect: no running system lists the agent under `use`"
                );
            }
        }
    }
}

/// Finish wiring the HTTP server and system runtime from already-built parts.
///
/// Builds the system runtime (when declared), shares one lifecycle between the
/// serving executor and the HTTP wake/correlation handlers, attaches the cost
/// and task-history aggregators, wires storage/secrets/introspection, and
/// spawns the system runtime. `host` and `port` are the caller's CLI overrides,
/// if any; `None` keeps the value from `config.server`.
#[allow(clippy::too_many_arguments)]
pub async fn wire_server(
    executor: TaskExecutor,
    config: &ForgeConfig,
    event_bus: SharedEventBus,
    events_tx: broadcast::Sender<String>,
    instance_registry: SharedInstanceRegistry,
    warden_snapshots: SharedWardenSnapshots,
    inspect_storage: Option<SharedStorage>,
    wake_storage: Option<SharedStorage>,
    host: Option<String>,
    port: Option<u16>,
) -> WiredServer {
    // Build system runtime (if declared) and inject shared infrastructure (#140)
    let topology = executor.extract_topology();
    let mut system_runtime = match executor.build_system_runtime() {
        Ok(Some(sr)) => {
            let mut sr = sr
                .with_shared_infrastructure(event_bus.clone(), instance_registry.clone())
                .with_shared_warden_snapshots(warden_snapshots.clone())
                .with_serve_lifetime();
            if let Some(ref storage) = inspect_storage {
                sr = sr.with_shared_storage(storage.clone());
            }
            warn_unused_wake_blocks(executor.program(), Some(&sr));
            Some(sr)
        }
        Ok(None) => {
            warn_unused_wake_blocks(executor.program(), None);
            None
        }
        Err(e) => {
            eprintln!("Warning: failed to build system runtime: {e}");
            None
        }
    };
    let system_handle = system_runtime.as_ref().map(|sr| sr.shutdown_handle());
    let system_owner = system_runtime.as_ref().map(|sr| sr.run_owner().clone());
    let start_status = system_runtime.as_ref().map(|sr| sr.start_status());

    // Correlation + webhook routing (issues #334, #335): when agents declare
    // `correlate on Event.field` or `webhook TRIGGER`, share one lifecycle
    // with the serving executor and the HTTP wake handler so rehydrations
    // register in a single `InstanceRegistry`.
    let (executor, webhook_driver, agent_lifecycle) = if let Some(ref mut sr) = system_runtime {
        let correlation_driver = sr.build_correlation_driver();
        let webhook_driver = sr.build_webhook_driver().map(Arc::new);
        let needs_lifecycle = correlation_driver.is_some() || webhook_driver.is_some();
        let lifecycle = if needs_lifecycle {
            Some(sr.ensure_lifecycle())
        } else {
            None
        };
        let executor = match (correlation_driver, lifecycle.clone()) {
            (Some(driver), Some(lc)) => executor.with_correlation(driver, lc),
            _ => executor,
        };
        (executor, webhook_driver, lifecycle)
    } else {
        (executor, None, None)
    };

    // Collect signal senders before system runtime is consumed (issue #143)
    let signal_senders = system_runtime
        .as_ref()
        .map(|sr| sr.collect_signal_senders());

    // Cost aggregator (issue #142, #847): the live tracer records the counted
    // events directly, so take its shared totals; a server whose executor has
    // no live tracer still exposes an empty costs endpoint.
    let cost_aggregator = executor
        .tracer()
        .and_then(|tracer| tracer.cost_aggregator())
        .unwrap_or_else(|| Arc::new(Mutex::new(CostAggregator::new())));

    // Task-history aggregator (issue #304) — subscribe to `TaskCompleted`
    // on the event bus so the mastery tile has per-task `review_rounds`
    // data. Grab the knowledge-store handle here too, before the executor
    // is moved into the server, so the endpoint can read mastery snapshots.
    let mastery_knowledge_store = executor.knowledge_store_handle();
    let task_history_aggregator =
        Arc::new(tokio::sync::RwLock::new(TaskHistoryAggregator::default()));
    crate::runtime::task_history_aggregator::spawn_task_listener(
        event_bus.clone(),
        task_history_aggregator.clone(),
    )
    .await;

    let command_manager = executor.command_manager().cloned();
    let endpoint_owner: RunOwner = executor.run_owner().cloned().unwrap_or_default();
    let executor = if executor.run_owner().is_none() {
        executor.with_run_owner(endpoint_owner.clone())
    } else {
        executor
    };
    let stop_registry = instance_registry.clone();
    let stop_bus = event_bus.clone();

    let mut server = ForgeServer::new(executor, config.server.as_ref())
        .with_event_bus(event_bus)
        .with_events_tx(events_tx)
        .with_instance_registry(instance_registry)
        .with_warden_snapshots(warden_snapshots)
        .with_cost_aggregator(cost_aggregator)
        .with_task_history_aggregator(task_history_aggregator);

    if let Some(ks) = mastery_knowledge_store {
        server = server.with_mastery_knowledge_store(ks);
    }
    if let Some(senders) = signal_senders {
        server = server.with_signal_senders(senders);
    }
    if let Some(storage) = inspect_storage {
        server = server.with_inspect_storage(storage.clone());
    }
    if let Some(storage) = wake_storage {
        server = server.with_wake_storage(storage);
    }
    if let Some(topo) = topology {
        server = server.with_topology(topo);
    }
    if let Some(d) = webhook_driver {
        eprintln!("  webhook triggers registered: {}", d.len());
        server = server.with_webhook_driver(d);
    }
    if let Some(lc) = agent_lifecycle {
        server = server.with_agent_lifecycle(lc);
    }

    // Wire webhook secrets from config
    if let Some(ref srv_config) = config.server {
        if let Some(ref secrets) = srv_config.webhook_secrets {
            server = server.with_webhook_secrets(secrets.clone());
        }
    }

    if let Some(host) = host {
        server = server.with_host(host);
    }
    if let Some(port) = port {
        server = server.with_port(port);
    }

    let mut stop = ProgramStop {
        owners: vec![ProgramOwner {
            owner: endpoint_owner,
            registry: stop_registry.clone(),
            bus: Some(stop_bus.clone()),
        }],
        commands: command_manager.into_iter().collect(),
        system: system_handle,
        sessions: true,
    };
    if let Some(owner) = system_owner {
        stop.owners.push(ProgramOwner {
            owner,
            registry: stop_registry,
            bus: Some(stop_bus),
        });
    }

    // Spawn system runtime as background task (#140)
    let system_run = system_runtime.map(|sr| {
        let task_start_status = sr.start_status();
        tokio::spawn(async move {
            if let Err(e) = sr.start().await {
                // A fatal state error before start completed is returned by
                // `serve_server`, which prints it once (#615).
                if matches!(&*task_start_status.borrow(), SystemStart::Failed(_)) {
                    return;
                }
                match e {
                    crate::runtime::executor::RuntimeError::Exit(code) => {
                        eprintln!("system ended with proc.exit({code})");
                    }
                    e => eprintln!("System runtime error: {e}"),
                }
            }
        })
    });

    WiredServer {
        server,
        stop,
        system_run,
        start_status,
        system_panicked: Arc::new(AtomicBool::new(false)),
    }
}

enum StartWait {
    Ready,
    Signal,
    Failed(crate::runtime::executor::RuntimeError),
}

/// Wait until the system has taken over every initial agent's stored state, a
/// fatal state error ends the start, or a stop signal arrives (#615). A
/// declared system that ends before reporting (for example a panic) keeps the
/// old behaviour: the server runs and the stop reports the panic.
async fn wait_for_system_start(
    status: &mut Option<tokio::sync::watch::Receiver<SystemStart>>,
) -> StartWait {
    let Some(rx) = status.as_mut() else {
        return StartWait::Ready;
    };
    loop {
        match &*rx.borrow() {
            SystemStart::Starting => {}
            SystemStart::Ready => return StartWait::Ready,
            SystemStart::Failed(error) => return StartWait::Failed(error.clone()),
        }
        tokio::select! {
            biased;
            _ = crate::cli_signal::wait_first() => return StartWait::Signal,
            changed = rx.changed() => {
                if changed.is_err() {
                    return StartWait::Ready;
                }
            }
        }
    }
}

/// Run a prepared server to its stop (#643): check for a recorded signal before
/// and after the wiring, run, stop within `STOP_LIMIT`, print `Server stopped.`
/// and pick the exit code (0 clean, signal code over limit, 1 system panic).
pub async fn serve_server(setup: ServerSetup) -> anyhow::Result<()> {
    let ServerSetup {
        config,
        executor,
        event_bus,
        events_tx,
        instance_registry,
        warden_snapshots,
        inspect_storage,
        wake_storage,
        host,
        port,
        declared_stores,
    } = setup;

    let (stop, mut system_run, system_panicked, start_status, result) =
        if crate::cli_signal::recorded_signal().is_some() {
            let stop = ProgramStop {
                sessions: true,
                ..Default::default()
            };
            (stop, None, Arc::default(), None, Ok(()))
        } else {
            let mut wired = wire_server(
                executor,
                &config,
                event_bus,
                events_tx,
                instance_registry,
                warden_snapshots,
                inspect_storage,
                wake_storage,
                host,
                port,
            )
            .await;
            let panicked = wired.system_panicked.clone();
            let system_run = wired.system_run_future();
            let mut start_status = wired.start_status.take();
            let result = if crate::cli_signal::recorded_signal().is_some() {
                Ok(())
            } else {
                match wait_for_system_start(&mut start_status).await {
                    StartWait::Failed(error) => Err(anyhow::Error::new(error)),
                    StartWait::Signal => Ok(()),
                    StartWait::Ready => {
                        wired
                            .server
                            .run(async {
                                let _ = crate::cli_signal::wait_first().await;
                            })
                            .await
                    }
                }
            };
            (wired.stop, system_run, panicked, start_status, result)
        };
    let clean = crate::runtime::executor::stop_program_work(
        &stop,
        crate::cli_signal::STOP_LIMIT,
        &mut system_run,
    )
    .await;
    let panicked = system_panicked.load(Ordering::SeqCst);
    drop(declared_stores);
    let mut result = result;
    if result.is_ok() {
        // A signal that raced the stop can win the start wait; a fatal start
        // error recorded meanwhile still ends with exit code 1 (#615).
        if let Some(error) = start_status
            .as_ref()
            .and_then(|status| match &*status.borrow() {
                SystemStart::Failed(error) => Some(error.clone()),
                _ => None,
            })
        {
            result = Err(anyhow::Error::new(error));
        }
    }
    match result {
        Ok(()) if panicked => Err(anyhow::anyhow!("system task panicked")),
        Ok(()) if clean => {
            let _ = writeln!(std::io::stdout().lock(), "\nServer stopped.");
            Ok(())
        }
        Ok(()) => {
            let kind = crate::cli_signal::recorded_signal()
                .unwrap_or(crate::cli_signal::SignalKind::Interrupt);
            std::process::exit(kind.code());
        }
        Err(error) => Err(error),
    }
}

/// Build the configured embedding provider and open the vector index (#795).
/// A provider failure warns as in `forge serve`; a damaged index is an error.
pub fn configure_embeddings(
    executor: TaskExecutor,
    config: &ForgeConfig,
    vectors_path: &Path,
) -> anyhow::Result<TaskExecutor> {
    let Some(embed_config) = config.embeddings.as_ref() else {
        return Ok(executor);
    };
    let Some(provider_config) = config.providers.get(&embed_config.provider) else {
        eprintln!(
            "Warning: [embeddings] references unknown provider '{}'",
            embed_config.provider
        );
        return Ok(executor);
    };
    let embed_provider =
        match crate::llm::providers::build_embedding_provider(provider_config, embed_config) {
            Ok(provider) => provider,
            Err(e) => {
                eprintln!("Warning: could not build embedding provider: {e}");
                return Ok(executor);
            }
        };
    let dimensions = embed_provider.embedding_dimensions();
    let vector_index = Arc::new(tokio::sync::Mutex::new(
        crate::runtime::vector_index::VectorIndex::new(dimensions, Some(vectors_path))?,
    ));
    Ok(executor.with_embeddings(embed_provider, vector_index))
}

/// Read every `*.md` under `dir` in deterministic path order as `(slug,
/// content)`. Duplicate slugs resolve identically for `forge serve` and built
/// servers because both use this order (#795).
pub fn content_pages(dir: &Path) -> Vec<(String, String)> {
    fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, files);
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                files.push(path);
            }
        }
    }
    let mut files = Vec::new();
    collect(dir, &mut files);
    files.sort();
    files
        .into_iter()
        .filter_map(|path| {
            let slug = path.file_stem()?.to_str()?.to_string();
            if slug.is_empty() {
                return None;
            }
            let content = std::fs::read_to_string(&path).ok()?;
            Some((slug, content))
        })
        .collect()
}

/// Seed `page:<slug>` keys from `(slug, content)` pages, returning how many
/// writes succeeded. Shared by `forge serve` and built servers (#795).
pub fn seed_content_pages(storage: &ForgeStorage, pages: &[(&str, &str)]) -> usize {
    pages
        .iter()
        .filter(|(slug, content)| {
            !slug.is_empty() && storage.store(&format!("page:{slug}"), content).is_ok()
        })
        .count()
}

/// Seed every `*.md` page under `dir`.
pub fn seed_content_dir(storage: &ForgeStorage, dir: &Path) -> usize {
    let pages = content_pages(dir);
    let refs: Vec<(&str, &str)> = pages
        .iter()
        .map(|(slug, content)| (slug.as_str(), content.as_str()))
        .collect();
    seed_content_pages(storage, &refs)
}
