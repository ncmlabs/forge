// FORGE boundary checker
// See issue #21 for full specification

use std::collections::{HashMap, HashSet};

use crate::ast::{
    BoundaryKind, Expr, FieldDef, FindKind, LearnSource, Program, Spanned, SpawnOption, Stmt,
    TaskBody, TemplatePart, TopLevel, TypeName,
};
use crate::diagnostic::Diagnostic;

/// Built-in capability namespaces that are always valid and should not be
/// treated as undefined variables or cross-boundary references.
const BUILTIN_NAMESPACES: &[&str] = &[
    "file", "web", "data", "llm", "env", "config", "text", "proc", "skill", "pool", "command",
    "timer", "clock",
];

fn is_builtin_namespace(name: &str) -> bool {
    BUILTIN_NAMESPACES.contains(&name)
}

// ── Public API ─────────────────────────────────────────────

pub fn check(programs: &[(&Program, &str)]) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Phase 1: per-file validation
    for (program, file) in programs {
        let boundary = effective_boundary(program);
        check_endpoint_placement(program, boundary, file, &mut diagnostics);
    }

    // Phase 2: cross-file symbol table + reference validation
    let registry = BoundaryRegistry::build(programs);

    // Phase 2a: shared type serializability
    check_shared_serializability(programs, &registry, &mut diagnostics);

    // Phase 2b: cross-boundary reference validation
    for (program, file) in programs {
        let boundary = effective_boundary(program);
        check_cross_boundary_refs(program, boundary, &registry, file, &mut diagnostics);
    }

    diagnostics
}

// ── Helpers ────────────────────────────────────────────────

/// Determine the effective boundary for a program.
/// Files without a directive default to Shared.
fn effective_boundary(program: &Program) -> BoundaryKind {
    program
        .boundary
        .as_ref()
        .map(|b| b.node.kind.node)
        .unwrap_or(BoundaryKind::Shared)
}

// ── Phase 1: Per-file checks ──────────────────────────────

fn check_endpoint_placement(
    program: &Program,
    boundary: BoundaryKind,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if boundary == BoundaryKind::Server {
        return; // endpoints are legal in server boundary
    }

    for item in &program.items {
        if let TopLevel::Endpoint(ep) = &item.node {
            let boundary_name = match boundary {
                BoundaryKind::Client => "client",
                BoundaryKind::Shared => "shared",
                BoundaryKind::Server => unreachable!(),
            };
            diagnostics.push(
                Diagnostic::error(
                    "E050",
                    file,
                    format!(
                        "endpoint `{}` is not allowed in {} boundary",
                        ep.name.node, boundary_name
                    ),
                    ep.name.span.start..ep.name.span.end,
                    "endpoints can only be declared in `server` boundary files",
                )
                .with_help("move this endpoint to a file with `#! boundary: server`"),
            );
        }
    }
}

// ── Phase 2: Cross-file symbol table ──────────────────────

#[derive(Debug, Clone, Copy)]
enum SymbolKind {
    Task,
    Pure,
    Flow,
    Agent,
    Pool,
    Event,
    States,
    TypeDef,
    Endpoint,
    Contract,
    System,
}

struct BoundaryRegistry {
    server_symbols: HashSet<String>,
    client_symbols: HashSet<String>,
    /// Maps symbol name to its kind (needed for serializability check)
    symbol_kinds: HashMap<String, SymbolKind>,
}

impl BoundaryRegistry {
    fn build(programs: &[(&Program, &str)]) -> Self {
        let mut server_symbols = HashSet::new();
        let mut client_symbols = HashSet::new();
        let mut symbol_kinds = HashMap::new();

        for (program, _file) in programs {
            let boundary = effective_boundary(program);
            for item in &program.items {
                let name_and_kind = top_level_name_and_kind(&item.node);
                if let Some((name, kind)) = name_and_kind {
                    symbol_kinds.insert(name.clone(), kind);
                    match boundary {
                        BoundaryKind::Server => {
                            server_symbols.insert(name);
                        }
                        BoundaryKind::Client => {
                            client_symbols.insert(name);
                        }
                        BoundaryKind::Shared => {
                            // shared symbols are accessible from all boundaries
                        }
                    }
                }
            }
        }

        BoundaryRegistry {
            server_symbols,
            client_symbols,
            symbol_kinds,
        }
    }
}

/// Extract the name and kind of a top-level declaration, if it has one.
/// Returns None for Use and FnMain (which are skipped per the spec).
fn top_level_name_and_kind(item: &TopLevel) -> Option<(String, SymbolKind)> {
    match item {
        TopLevel::Task(d) => Some((d.name.node.clone(), SymbolKind::Task)),
        TopLevel::Pure(d) => Some((d.name.node.clone(), SymbolKind::Pure)),
        TopLevel::Flow(d) => Some((d.name.node.clone(), SymbolKind::Flow)),
        TopLevel::Agent(d) => Some((d.name.node.clone(), SymbolKind::Agent)),
        TopLevel::Pool(d) => Some((d.name.node.clone(), SymbolKind::Pool)),
        TopLevel::Event(d) => Some((d.name.node.clone(), SymbolKind::Event)),
        TopLevel::States(d) => Some((d.name.node.clone(), SymbolKind::States)),
        TopLevel::TypeDef(d) => Some((d.name.node.clone(), SymbolKind::TypeDef)),
        TopLevel::Endpoint(d) => Some((d.name.node.clone(), SymbolKind::Endpoint)),
        TopLevel::Contract(d) => Some((d.name.node.clone(), SymbolKind::Contract)),
        TopLevel::System(d) => Some((d.name.node.clone(), SymbolKind::System)),
        TopLevel::Warden(d) => Some((d.name.node.clone(), SymbolKind::System)),
        TopLevel::Use(_) | TopLevel::FnMain(_) | TopLevel::Import(_) => None,
    }
}

// ── Phase 2a: Shared type serializability ─────────────────

fn check_shared_serializability(
    programs: &[(&Program, &str)],
    registry: &BoundaryRegistry,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for (program, file) in programs {
        let boundary = effective_boundary(program);
        if boundary != BoundaryKind::Shared {
            continue;
        }

        for item in &program.items {
            let (decl_name, fields) = match &item.node {
                TopLevel::TypeDef(td) => (&td.name.node, &td.fields),
                TopLevel::Event(ev) => (&ev.name.node, &ev.fields),
                _ => continue,
            };
            check_fields_serializable(decl_name, fields, registry, file, diagnostics);
        }
    }
}

fn check_fields_serializable(
    decl_name: &str,
    fields: &[Spanned<FieldDef>],
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for field in fields {
        if let TypeName::Custom(ref_name) = &field.node.type_name.node {
            if let Some(kind) = registry.symbol_kinds.get(ref_name.as_str()) {
                let non_serializable = matches!(
                    kind,
                    SymbolKind::Agent | SymbolKind::Pool | SymbolKind::Flow
                );
                if non_serializable {
                    let kind_name = match kind {
                        SymbolKind::Agent => "agent",
                        SymbolKind::Pool => "pool",
                        SymbolKind::Flow => "flow",
                        _ => unreachable!(),
                    };
                    diagnostics.push(
                        Diagnostic::error(
                            "E051",
                            file,
                            format!(
                                "shared type `{}` contains non-serializable field `{}`",
                                decl_name, field.node.name
                            ),
                            field.node.type_name.span.start..field.node.type_name.span.end,
                            format!(
                                "`{}` is an {} reference, which cannot cross the wire",
                                ref_name, kind_name
                            ),
                        )
                        .with_help(
                            "use a shared type or primitive type for shared boundary fields",
                        ),
                    );
                }
            }
        }
    }
}

// ── Phase 2: Reference walker ──────────────────────────────

fn check_cross_boundary_refs(
    program: &Program,
    boundary: BoundaryKind,
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for item in &program.items {
        match &item.node {
            TopLevel::Task(d) => {
                match &d.body.node {
                    TaskBody::Do(stmts) => {
                        check_refs_in_stmts(stmts, boundary, registry, file, diagnostics);
                    }
                    TaskBody::Is(expr) => {
                        check_refs_in_expr(expr, boundary, registry, file, diagnostics);
                    }
                }
                if let Some(if_fails) = &d.if_fails {
                    check_refs_in_stmts(if_fails, boundary, registry, file, diagnostics);
                }
            }
            TopLevel::Pure(d) => {
                check_refs_in_stmts(&d.body, boundary, registry, file, diagnostics);
            }
            TopLevel::Flow(d) => {
                for stage in &d.stages {
                    check_refs_in_stmts(&stage.node.body, boundary, registry, file, diagnostics);
                }
            }
            TopLevel::Agent(d) => {
                for handler in &d.handlers {
                    check_refs_in_stmts(&handler.node.body, boundary, registry, file, diagnostics);
                }
            }
            TopLevel::Endpoint(d) => {
                check_refs_in_stmts(&d.body, boundary, registry, file, diagnostics);
            }
            TopLevel::FnMain(d) => {
                check_refs_in_stmts(&d.body, boundary, registry, file, diagnostics);
            }
            TopLevel::States(d) => {
                for transition in &d.transitions {
                    if let Some(condition) = &transition.node.condition {
                        check_refs_in_expr(condition, boundary, registry, file, diagnostics);
                    }
                }
            }
            // No walkable bodies for these declarations
            TopLevel::Use(_)
            | TopLevel::Pool(_)
            | TopLevel::Warden(_)
            | TopLevel::Event(_)
            | TopLevel::TypeDef(_)
            | TopLevel::Contract(_)
            | TopLevel::System(_)
            | TopLevel::Import(_) => {}
        }
    }
}

fn check_refs_in_stmts(
    stmts: &[Spanned<Stmt>],
    boundary: BoundaryKind,
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for stmt in stmts {
        check_refs_in_stmt(stmt, boundary, registry, file, diagnostics);
    }
}

fn check_refs_in_stmt(
    stmt: &Spanned<Stmt>,
    boundary: BoundaryKind,
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match &stmt.node {
        Stmt::Bind(_, expr) | Stmt::Say(expr) | Stmt::ExprStmt(expr) => {
            check_refs_in_expr(expr, boundary, registry, file, diagnostics);
        }
        Stmt::Give(expr, metas) => {
            check_refs_in_expr(expr, boundary, registry, file, diagnostics);
            for meta in metas {
                check_refs_in_expr(&meta.node.value, boundary, registry, file, diagnostics);
            }
        }
        Stmt::Emit(name, args) => {
            if boundary == BoundaryKind::Client {
                diagnostics.push(
                    Diagnostic::error(
                        "E052",
                        file,
                        format!("emit `{}` is not allowed in client boundary", name.node),
                        name.span.start..name.span.end,
                        "the event bus is a server-runtime construct; a one-shot client has no bus to emit onto",
                    )
                    .with_help("call a server endpoint (via web.post) that emits the event server-side"),
                );
            }
            check_name_ref(
                &name.node,
                name.span.start,
                name.span.end,
                boundary,
                registry,
                file,
                diagnostics,
            );
            for arg in args {
                check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
            }
        }
        Stmt::Escalate(name) => {
            check_name_ref(
                &name.node,
                name.span.start,
                name.span.end,
                boundary,
                registry,
                file,
                diagnostics,
            );
        }
        Stmt::Forward(a, b) => {
            check_refs_in_expr(a, boundary, registry, file, diagnostics);
            check_refs_in_expr(b, boundary, registry, file, diagnostics);
        }
        Stmt::IfElse(ie) => {
            check_refs_in_expr(&ie.condition, boundary, registry, file, diagnostics);
            check_refs_in_stmts(&ie.then_body, boundary, registry, file, diagnostics);
            for (cond, body) in &ie.else_ifs {
                check_refs_in_expr(cond, boundary, registry, file, diagnostics);
                check_refs_in_stmts(body, boundary, registry, file, diagnostics);
            }
            if let Some(body) = &ie.else_body {
                check_refs_in_stmts(body, boundary, registry, file, diagnostics);
            }
        }
        Stmt::When(when) => {
            for clause in &when.clauses {
                check_refs_in_stmt(&clause.node.body, boundary, registry, file, diagnostics);
            }
            if let Some(else_clause) = &when.else_body {
                check_refs_in_stmt(
                    &else_clause.node.body,
                    boundary,
                    registry,
                    file,
                    diagnostics,
                );
            }
        }
        Stmt::Match(m) => {
            check_refs_in_expr(&m.subject, boundary, registry, file, diagnostics);
            for arm in &m.arms {
                check_refs_in_stmt(&arm.node.body, boundary, registry, file, diagnostics);
            }
        }
        Stmt::For(f) => {
            check_refs_in_expr(&f.iterable, boundary, registry, file, diagnostics);
            check_refs_in_stmts(&f.body, boundary, registry, file, diagnostics);
        }
        Stmt::MemoryUpdate(_, idx, expr) => {
            if let Some(i) = idx {
                check_refs_in_expr(i, boundary, registry, file, diagnostics);
            }
            check_refs_in_expr(expr, boundary, registry, file, diagnostics);
        }
        Stmt::Learn(source, category) => {
            match &source.node {
                LearnSource::Direct(expr) | LearnSource::FromDocument(expr) => {
                    check_refs_in_expr(expr, boundary, registry, file, diagnostics);
                }
                LearnSource::FromInteraction(args) => {
                    for arg in args {
                        check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
                    }
                }
            }
            if let Some(cat_expr) = category {
                check_refs_in_expr(cat_expr, boundary, registry, file, diagnostics);
            }
        }
        Stmt::Spawn(s) => {
            if boundary == BoundaryKind::Client {
                diagnostics.push(
                    Diagnostic::error(
                        "E053",
                        file,
                        format!("spawn `{}` is not allowed in client boundary", s.template.node),
                        s.template.span.start..s.template.span.end,
                        "spawn requires a supervising runtime that outlives a single request; a client is a one-shot process",
                    )
                    .with_help("call a server endpoint that performs the spawn, or move this code to `#! boundary: server`"),
                );
            }
            if let Some(ref alias) = s.alias {
                check_refs_in_expr(alias, boundary, registry, file, diagnostics);
            }
            for opt in &s.options {
                match &opt.node {
                    SpawnOption::ConfidenceCap(expr)
                    | SpawnOption::MemoryInit(_, expr)
                    | SpawnOption::KnowledgeFilter(expr) => {
                        check_refs_in_expr(expr, boundary, registry, file, diagnostics);
                    }
                    SpawnOption::Isolate(iso) => {
                        check_refs_in_expr(&iso.branch, boundary, registry, file, diagnostics);
                    }
                }
            }
        }
        Stmt::Retire(r) => {
            if let Some(ref target) = r.target {
                check_refs_in_expr(target, boundary, registry, file, diagnostics);
            }
            if let Some(ref export_path) = r.knowledge_export {
                check_refs_in_expr(export_path, boundary, registry, file, diagnostics);
            }
        }
        // No expressions to walk
        Stmt::TransitionTo(_)
        | Stmt::StartTimer { .. }
        | Stmt::CancelTimer { .. }
        | Stmt::ResetTimer(_) => {}
    }
}

fn check_refs_in_expr(
    expr: &Spanned<Expr>,
    boundary: BoundaryKind,
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    match &expr.node {
        Expr::Ident(name) => {
            check_name_ref(
                name,
                expr.span.start,
                expr.span.end,
                boundary,
                registry,
                file,
                diagnostics,
            );
        }
        Expr::Call(c) => {
            check_name_ref(
                &c.name.node,
                c.name.span.start,
                c.name.span.end,
                boundary,
                registry,
                file,
                diagnostics,
            );
            for arg in &c.args {
                check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
            }
        }
        Expr::Constructor(c) => {
            if let TypeName::Custom(name) = &c.type_name.node {
                check_name_ref(
                    name,
                    c.type_name.span.start,
                    c.type_name.span.end,
                    boundary,
                    registry,
                    file,
                    diagnostics,
                );
            }
            for arg in &c.args {
                check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
            }
        }
        Expr::Reason(reason) => {
            check_refs_in_expr(&reason.prompt, boundary, registry, file, diagnostics);
        }
        Expr::Recall(inner) | Expr::Exec(inner) => {
            check_refs_in_expr(inner, boundary, registry, file, diagnostics);
        }
        Expr::Command(cmd_expr) => {
            check_refs_in_expr(&cmd_expr.cmd, boundary, registry, file, diagnostics);
            if let Some(ref dir) = cmd_expr.working_dir {
                check_refs_in_expr(dir, boundary, registry, file, diagnostics);
            }
            if let Some(ref entries) = cmd_expr.env {
                for entry in entries {
                    check_refs_in_expr(&entry.node.value, boundary, registry, file, diagnostics);
                }
            }
        }
        Expr::CommandMethod(_, args) | Expr::SessionMethod(_, args) => {
            for arg in args {
                check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
            }
        }
        Expr::Session(session_expr) => {
            check_refs_in_expr(&session_expr.name, boundary, registry, file, diagnostics);
            if let Some(ref agent) = session_expr.agent {
                check_refs_in_expr(agent, boundary, registry, file, diagnostics);
            }
            if let Some(ref prompt) = session_expr.prompt {
                check_refs_in_expr(prompt, boundary, registry, file, diagnostics);
            }
            if let Some(ref tools) = session_expr.tools {
                check_refs_in_expr(tools, boundary, registry, file, diagnostics);
            }
            if let Some(ref budget) = session_expr.budget {
                check_refs_in_expr(budget, boundary, registry, file, diagnostics);
            }
            if let Some(ref hook) = session_expr.on_progress {
                for arg in &hook.node.args {
                    check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
                }
            }
            if let Some(ref hook) = session_expr.on_complete {
                for arg in &hook.node.args {
                    check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
                }
            }
        }
        Expr::Search(inner) => {
            if boundary != BoundaryKind::Server {
                let boundary_name = match boundary {
                    BoundaryKind::Client => "client",
                    BoundaryKind::Shared => "shared",
                    _ => unreachable!(),
                };
                diagnostics.push(
                    Diagnostic::error(
                        "E054",
                        file,
                        format!("search is not allowed in {} boundary", boundary_name),
                        expr.span.start..expr.span.end,
                        "search makes network requests and can only be used in server boundary files",
                    )
                    .with_help("move this code to a file with `#! boundary: server`"),
                );
            }
            check_refs_in_expr(inner, boundary, registry, file, diagnostics);
        }
        Expr::Classify(c) => {
            check_refs_in_expr(&c.input, boundary, registry, file, diagnostics);
        }
        Expr::TryOr(a, b) => {
            check_refs_in_expr(a, boundary, registry, file, diagnostics);
            check_refs_in_expr(b, boundary, registry, file, diagnostics);
        }
        Expr::Compose(parts) | Expr::FanOut(parts) => {
            for p in parts {
                check_refs_in_expr(p, boundary, registry, file, diagnostics);
            }
        }
        Expr::BinOp(..) => {
            crate::ast::walk_binop_operands(expr, &mut |child| {
                check_refs_in_expr(child, boundary, registry, file, diagnostics);
            });
        }
        Expr::Index(a, b) => {
            check_refs_in_expr(a, boundary, registry, file, diagnostics);
            check_refs_in_expr(b, boundary, registry, file, diagnostics);
        }
        Expr::UnaryOp(_, a) | Expr::Paren(a) | Expr::FieldAccess(a, _) | Expr::GlobAccess(a) => {
            check_refs_in_expr(a, boundary, registry, file, diagnostics);
        }
        Expr::MethodCall(inner, method, args) => {
            if let Expr::Ident(ref ns) = inner.node {
                // web.fetch / web.post: allowed in server AND client (HTTP egress is a
                // legitimate client capability); rejected in shared (shared is types/pure).
                if ns == "web"
                    && (method.node == "fetch" || method.node == "post")
                    && boundary == BoundaryKind::Shared
                {
                    diagnostics.push(
                        Diagnostic::error(
                            "E055",
                            file,
                            format!("web.{}() is not allowed in shared boundary", method.node),
                            inner.span.start..method.span.end,
                            format!(
                                "web.{}() makes HTTP requests and must live in server or client boundary files",
                                method.node
                            ),
                        )
                        .with_help("move this code to a file with `#! boundary: server` or `#! boundary: client`"),
                    );
                }
                // data.store / data.get: durable storage is a server-lifecycle concept
                // and is not available in a one-shot client process.
                if ns == "data"
                    && (method.node == "store"
                        || method.node == "get"
                        || method.node == "list"
                        || method.node == "delete")
                    && boundary == BoundaryKind::Client
                {
                    diagnostics.push(
                        Diagnostic::error(
                            "E056",
                            file,
                            format!("data.{}() is not allowed in client boundary", method.node),
                            inner.span.start..method.span.end,
                            "durable storage is a server capability; a client has no storage runtime",
                        )
                        .with_help("call a server endpoint that reads or writes the data, or move this code to `#! boundary: server`"),
                    );
                }
                // file.read / file.write: filesystem access is server-only.
                // Clients and shared-boundary code touching arbitrary paths
                // is a footgun (data exfiltration, ambient capability
                // escape). #380 (read), #438 (write).
                if ns == "file"
                    && (method.node == "read" || method.node == "write")
                    && boundary != BoundaryKind::Server
                {
                    let boundary_name = match boundary {
                        BoundaryKind::Client => "client",
                        BoundaryKind::Shared => "shared",
                        _ => unreachable!(),
                    };
                    diagnostics.push(
                        Diagnostic::error(
                            "E057",
                            file,
                            format!(
                                "file.{}() is not allowed in {} boundary",
                                method.node, boundary_name
                            ),
                            inner.span.start..method.span.end,
                            "file I/O touches the host filesystem and must live in server boundary files",
                        )
                        .with_help("move this code to a file with `#! boundary: server`, or surface the file contents via a server endpoint"),
                    );
                }
            }
            // The `knowledge` receiver of a knowledge capability call
            // (including `knowledge.supersede`) is a capability namespace, not
            // a symbol reference; its arguments are still walked below.
            if expr.node.knowledge_call().is_none() {
                check_refs_in_expr(inner, boundary, registry, file, diagnostics);
            }
            for arg in args {
                check_refs_in_expr(&arg.node.value, boundary, registry, file, diagnostics);
            }
        }
        Expr::ArrayLit(elems) => {
            for e in elems {
                check_refs_in_expr(e, boundary, registry, file, diagnostics);
            }
        }
        Expr::Template(parts) => {
            for part in parts {
                match &part.node {
                    TemplatePart::Interp(inner) | TemplatePart::RawInterp(inner) => {
                        check_refs_in_expr(inner, boundary, registry, file, diagnostics);
                    }
                    _ => {}
                }
            }
        }
        Expr::Find(f) => {
            if let FindKind::ByAlias(inner) = &f.kind {
                check_refs_in_expr(inner, boundary, registry, file, diagnostics);
            }
        }
        // Leaves: literals, type access — no symbol references
        Expr::NumberLit(_) | Expr::BoolLit(_) | Expr::TypeAccess(_, _) => {}
    }
}

fn check_name_ref(
    name: &str,
    span_start: usize,
    span_end: usize,
    file_boundary: BoundaryKind,
    registry: &BoundaryRegistry,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    // Skip check for built-in capability namespaces - they are always valid
    // and should not be treated as undefined variables or cross-boundary refs.
    if is_builtin_namespace(name) {
        return;
    }

    match file_boundary {
        BoundaryKind::Client => {
            if registry.server_symbols.contains(name) {
                diagnostics.push(Diagnostic::error(
                    "E058",
                    file,
                    format!("client code references server-only symbol `{}`", name),
                    span_start..span_end,
                    "this symbol is declared in a server boundary and cannot be used in client code",
                ));
            }
        }
        BoundaryKind::Server => {
            if registry.client_symbols.contains(name) {
                diagnostics.push(Diagnostic::error(
                    "E059",
                    file,
                    format!("server code references client-only symbol `{}`", name),
                    span_start..span_end,
                    "this symbol is declared in a client boundary and cannot be used in server code",
                ));
            }
        }
        BoundaryKind::Shared => {
            if registry.server_symbols.contains(name) {
                diagnostics.push(Diagnostic::error(
                    "E060",
                    file,
                    format!("shared code references server-only symbol `{}`", name),
                    span_start..span_end,
                    "this symbol is declared in a server boundary and cannot be used in shared code",
                ));
            } else if registry.client_symbols.contains(name) {
                diagnostics.push(Diagnostic::error(
                    "E061",
                    file,
                    format!("shared code references client-only symbol `{}`", name),
                    span_start..span_end,
                    "this symbol is declared in a client boundary and cannot be used in shared code",
                ));
            }
        }
    }
}
