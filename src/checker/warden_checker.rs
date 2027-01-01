// FORGE warden checker
// Validates warden declarations: managed names exist, enums valid,
// escalation ladder ordering, coverage warnings.
// See issue #24 for specification.

use std::collections::{HashMap, HashSet};

use crate::ast::{
    AgentDecl, FailureType, Program, Spanned, SystemDecl, TopLevel, WardPolicy, WardResponse,
    WardenDecl,
};
use crate::diagnostic::Diagnostic;

/// Run all warden checks on a single program.
pub fn check(program: &Program, file: &str) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    // Collect all declared top-level names for existence checks
    let declared_names: HashSet<String> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Agent(d) => Some(d.name.node.clone()),
            TopLevel::Warden(d) => Some(d.name.node.clone()),
            TopLevel::Flow(d) => Some(d.name.node.clone()),
            TopLevel::Pool(d) => Some(d.name.node.clone()),
            _ => None,
        })
        .collect();

    let agents: HashMap<&str, &AgentDecl> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Agent(agent) => Some((agent.name.node.as_str(), agent.as_ref())),
            _ => None,
        })
        .collect();

    for item in &program.items {
        if let TopLevel::Warden(warden) = &item.node {
            check_manages_exist(warden, &declared_names, file, &mut diagnostics);
            check_escalation_ladder(warden, file, &mut diagnostics);
            check_failure_type_coverage(warden, file, &mut diagnostics);
            check_unbounded_restart(warden, &agents, file, &mut diagnostics);
        }
    }

    // Wardens are collected from the whole program, as in
    // `SystemRuntime::new_inner`, which applies every warden whose `manages`
    // names a binding target of the system.
    let wardens: Vec<&WardenDecl> = program
        .items
        .iter()
        .filter_map(|item| match &item.node {
            TopLevel::Warden(warden) => Some(warden),
            _ => None,
        })
        .collect();
    for item in &program.items {
        if let TopLevel::System(system) = &item.node {
            check_duplicate_supervised_bindings(system, &wardens, file, &mut diagnostics);
        }
    }

    diagnostics
}

/// E093 — a system binds a supervised agent more than once.
///
/// The runtime keeps one alias per binding target (`binding_targets` in
/// `SystemRuntime::new_inner`), so a warden supervises only one of the
/// instances; the rest start unsupervised. One error per agent and system,
/// anchored at the second binding, naming every binding of the agent.
fn check_duplicate_supervised_bindings(
    system: &SystemDecl,
    wardens: &[&WardenDecl],
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut targets: Vec<&str> = Vec::new();
    for binding in &system.bindings {
        if !targets.contains(&binding.node.target.as_str()) {
            targets.push(binding.node.target.as_str());
        }
    }
    for target in targets {
        let bindings: Vec<_> = system
            .bindings
            .iter()
            .filter(|b| b.node.target == target)
            .collect();
        if bindings.len() < 2 {
            continue;
        }
        let Some(warden) = wardens
            .iter()
            .find(|warden| warden.manages.iter().any(|m| m.node == target))
        else {
            continue;
        };
        let aliases: Vec<String> = bindings
            .iter()
            .map(|b| format!("`{}`", b.node.alias))
            .collect();
        let second = bindings[1];
        diagnostics.push(
            Diagnostic::error(
                "E093",
                file,
                format!(
                    "system `{}` binds agent `{target}` more than once ({}) but warden `{}` manages it; a warden supervises one instance per name",
                    system.name.node,
                    aliases.join(", "),
                    warden.name.node
                ),
                second.span.start..second.span.end,
                format!("second binding of `{target}`"),
            )
            .with_help(format!(
                "bind `{target}` once or declare a second agent for the second binding"
            )),
        );
    }
}

/// Check that all names in the `manages` list refer to declared agents or wardens.
fn check_manages_exist(
    warden: &WardenDecl,
    declared: &HashSet<String>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for managed in &warden.manages {
        if !declared.contains(&managed.node) {
            diagnostics.push(
                Diagnostic::error(
                    "E090",
                    file,
                    format!(
                        "warden `{}` manages `{}` which is not declared",
                        warden.name.node, managed.node
                    ),
                    managed.span.start..managed.span.end,
                    "not found in this file",
                )
                .with_help("declare an agent or warden with this name"),
            );
        }
    }
}

/// Check that `after` clauses escalate (response levels must increase).
fn check_escalation_ladder(warden: &WardenDecl, file: &str, diagnostics: &mut Vec<Diagnostic>) {
    for policy in &warden.policies {
        let mut prev_response = policy.node.response.node;
        let mut prev_count = 0u64;

        for after in &policy.node.after_clauses {
            // Count must increase
            if after.node.count <= prev_count {
                diagnostics.push(Diagnostic::error(
                    "E091",
                    file,
                    format!(
                        "warden `{}`: `after` count must increase (got {} after {})",
                        warden.name.node, after.node.count, prev_count
                    ),
                    after.span.start..after.span.end,
                    "count must be greater than previous",
                ));
            }

            // Response must escalate (Nudge < Restart < Replace < Escalate)
            if after.node.response.node <= prev_response {
                diagnostics.push(
                    Diagnostic::error(
                        "E092",
                        file,
                        format!(
                            "warden `{}`: escalation ladder must increase severity (got {:?} after {:?})",
                            warden.name.node, after.node.response.node, prev_response
                        ),
                        after.node.response.span.start..after.node.response.span.end,
                        "must be more severe than previous response",
                    )
                    .with_help("responses must escalate: nudge → downgrade → restart → replace → escalate"),
                );
            }

            prev_response = after.node.response.node;
            prev_count = after.node.count;
        }
    }
}

/// Warn if a warden doesn't cover all five failure types.
fn check_failure_type_coverage(warden: &WardenDecl, file: &str, diagnostics: &mut Vec<Diagnostic>) {
    let all_types = [
        FailureType::Stuck,
        FailureType::Crash,
        FailureType::Hallucination,
        FailureType::Contradiction,
        FailureType::Budget,
        FailureType::Timeout,
    ];

    let covered: HashSet<FailureType> = warden
        .policies
        .iter()
        .map(|p| p.node.failure_type.node)
        .collect();

    let missing: Vec<&str> = all_types
        .iter()
        .filter(|t| !covered.contains(t))
        .map(|t| t.as_str())
        .collect();

    if !missing.is_empty() {
        diagnostics.push(
            Diagnostic::warning(
                "W090",
                file,
                format!(
                    "warden `{}` does not cover failure types: {}",
                    warden.name.node,
                    missing.join(", ")
                ),
                warden.name.span.start..warden.name.span.end,
                "incomplete failure coverage",
            )
            .with_help("consider adding policies for all failure types"),
        );
    }
}

/// W091 — a policy answers with `restart` or `replace` (as its response or
/// in an `after` step) and nothing ends the repetition: no `after N:
/// escalate` step on that policy and no `max_retries` on the warden. A
/// warden policy overridden by every managed agent for its failure type is
/// not warned; each managed agent's `warden_override` policy is checked in
/// the same way. `max_retries` covers the overrides at run time too.
/// One warning per policy, anchored at the first `restart`/`replace`.
/// A warning, not an error: a server may want to restart forever.
fn check_unbounded_restart(
    warden: &WardenDecl,
    agents: &HashMap<&str, &AgentDecl>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if warden.max_retries.is_some() {
        return;
    }
    for policy in &warden.policies {
        let failure_type = policy.node.failure_type.node;
        let overridden_by_all = !warden.manages.is_empty()
            && warden.manages.iter().all(|managed| {
                agents.get(managed.node.as_str()).is_some_and(|agent| {
                    agent.warden_override.iter().any(|override_policy| {
                        override_policy.node.failure_type.node == failure_type
                    })
                })
            });
        if overridden_by_all {
            continue;
        }
        check_policy_unbounded_restart(
            &format!("warden `{}`", warden.name.node),
            policy,
            file,
            diagnostics,
        );
    }
    for managed in &warden.manages {
        let Some(agent) = agents.get(managed.node.as_str()) else {
            continue;
        };
        for policy in &agent.warden_override {
            check_policy_unbounded_restart(
                &format!("warden `{}`: agent `{}`", warden.name.node, agent.name.node),
                policy,
                file,
                diagnostics,
            );
        }
    }
}

fn check_policy_unbounded_restart(
    owner: &str,
    policy: &Spanned<WardPolicy>,
    file: &str,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if policy
        .node
        .after_clauses
        .iter()
        .any(|after| after.node.response.node == WardResponse::Escalate)
    {
        return;
    }
    let Some(first) = is_restart_like(policy.node.response.node)
        .then_some(policy.node.response.span)
        .or_else(|| {
            policy.node.after_clauses.iter().find_map(|after| {
                is_restart_like(after.node.response.node).then_some(after.node.response.span)
            })
        })
    else {
        return;
    };
    diagnostics.push(
        Diagnostic::warning(
            "W091",
            file,
            format!(
                "{owner}: policy for `{}` restarts or replaces without a limit",
                policy.node.failure_type.node.as_str()
            ),
            first.start..first.end,
            "unbounded restart",
        )
        .with_help(
            "add `after N: escalate` to this policy or `max_retries ... then escalate` to the warden",
        ),
    );
}

fn is_restart_like(response: WardResponse) -> bool {
    matches!(response, WardResponse::Restart | WardResponse::Replace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn warnings(src: &str) -> Vec<Diagnostic> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
            .into_iter()
            .filter(|d| d.code == "W091")
            .collect()
    }

    const WARDEN_HEAD: &str =
        "agent bot\n  on start\n    say \"hi\"\n\nwarden supervisor\n  manages [bot]\n";

    #[test]
    fn restart_without_limit_is_w091() {
        let ds = warnings(&format!("{WARDEN_HEAD}  on crash: restart, self\n"));
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(ds[0].message.contains("`supervisor`"), "{}", ds[0].message);
        assert!(ds[0].message.contains("`crash`"), "{}", ds[0].message);
        assert_eq!(
            &format!("{WARDEN_HEAD}  on crash: restart, self\n")[ds[0].span.start..ds[0].span.end],
            "restart"
        );
        let help = ds[0].help.as_deref().unwrap();
        assert!(help.contains("after N: escalate"), "{help}");
        assert!(help.contains("max_retries"), "{help}");
    }

    #[test]
    fn replace_without_limit_is_w091() {
        let ds = warnings(&format!(
            "{WARDEN_HEAD}  on hallucination: replace, downstream\n"
        ));
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(
            ds[0].message.contains("`hallucination`"),
            "{}",
            ds[0].message
        );
    }

    #[test]
    fn restart_in_after_step_without_escalate_is_w091() {
        let ds = warnings(&format!(
            "{WARDEN_HEAD}  on stuck: nudge, self\n    after 3: restart\n"
        ));
        assert_eq!(ds.len(), 1, "{ds:?}");
    }

    #[test]
    fn restart_with_after_escalate_is_clean() {
        let ds = warnings(&format!(
            "{WARDEN_HEAD}  on crash: restart, self\n    after 2: escalate\n"
        ));
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn restart_with_max_retries_is_clean() {
        let ds = warnings(&format!(
            "{WARDEN_HEAD}  on crash: restart, self\n  max_retries 3 per 1h then escalate\n"
        ));
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn nudge_without_limit_is_clean() {
        let ds = warnings(&format!("{WARDEN_HEAD}  on crash: nudge, self\n"));
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn one_w091_per_unbounded_policy() {
        let ds = warnings(&format!(
            "{WARDEN_HEAD}  on crash: restart, self\n  on timeout: restart, self\n  on stuck: nudge, self\n    after 3: restart\n"
        ));
        assert_eq!(ds.len(), 3, "{ds:?}");
    }

    const OVERRIDE_HEAD: &str = "agent bot\n";

    #[test]
    fn override_restart_without_limit_is_w091_at_the_override() {
        let src = format!(
            "{OVERRIDE_HEAD}  warden_override\n    on crash: restart, self\n  on start\n    say \"hi\"\n\nwarden supervisor\n  manages [bot]\n  on crash: restart, self\n    after 2: escalate\n"
        );
        // The warden's bounded crash policy does not bound the override.
        let ds = warnings(&src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(ds[0].message.contains("`bot`"), "{}", ds[0].message);
        assert!(ds[0].message.contains("`crash`"), "{}", ds[0].message);
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "restart");
    }

    #[test]
    fn override_replace_without_limit_is_w091() {
        let src = format!(
            "{OVERRIDE_HEAD}  warden_override\n    on hallucination: replace, self\n  on start\n    say \"hi\"\n\nwarden supervisor\n  manages [bot]\n"
        );
        let ds = warnings(&src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(
            ds[0].message.contains("`hallucination`"),
            "{}",
            ds[0].message
        );
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "replace");
    }

    #[test]
    fn override_with_after_escalate_is_clean() {
        let src = format!(
            "{OVERRIDE_HEAD}  warden_override\n    on crash: restart, self\n    after 2: escalate\n  on start\n    say \"hi\"\n\nwarden supervisor\n  manages [bot]\n  on crash: restart, self\n"
        );
        let ds = warnings(&src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn override_restart_with_max_retries_is_clean() {
        let src = format!(
            "{OVERRIDE_HEAD}  warden_override\n    on crash: restart, self\n  on start\n    say \"hi\"\n\nwarden supervisor\n  manages [bot]\n  max_retries 3 per 1h then escalate\n"
        );
        let ds = warnings(&src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn warden_policy_overridden_by_every_managed_agent_is_clean() {
        let src = r#"agent bot
  warden_override
    on crash: restart, self
    after 2: escalate
  on start
    say "hi"

agent other
  warden_override
    on crash: nudge, self
  on start
    say "hi"

warden supervisor
  manages [bot, other]
  on crash: restart, self
"#;
        let ds = warnings(src);
        assert!(ds.is_empty(), "{ds:?}");
    }

    #[test]
    fn warden_policy_not_overridden_by_every_managed_agent_still_warns() {
        let src = r#"agent bot
  warden_override
    on crash: restart, self
    after 2: escalate
  on start
    say "hi"

agent other
  on start
    say "hi"

warden supervisor
  manages [bot, other]
  on crash: restart, self
"#;
        let ds = warnings(src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(ds[0].message.contains("`supervisor`"), "{}", ds[0].message);
        assert!(!ds[0].message.contains("`bot`"), "{}", ds[0].message);
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "restart");
    }

    fn errors(src: &str) -> Vec<Diagnostic> {
        let program = parse(src).expect("parse failed");
        check(&program, "test.forge")
            .into_iter()
            .filter(|d| d.code == "E093")
            .collect()
    }

    const AGENT: &str = "agent worker\n  on start\n    say \"working\"\n\n";

    #[test]
    fn duplicate_supervised_binding_is_e093_at_second_binding() {
        let src = format!(
            "warden supervisor\n  manages [worker]\n\n{AGENT}system s\n  use\n    a: worker\n    b: worker\n"
        );
        let ds = errors(&src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(
            ds[0].message.contains("`worker`")
                && ds[0].message.contains("`a`")
                && ds[0].message.contains("`b`"),
            "{}",
            ds[0].message
        );
        assert!(ds[0].message.contains("`supervisor`"), "{}", ds[0].message);
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "b");
        assert!(
            ds[0]
                .help
                .as_deref()
                .unwrap()
                .contains("bind `worker` once"),
            "{:?}",
            ds[0].help
        );
        assert!(
            ds[0]
                .help
                .as_deref()
                .unwrap()
                .contains("declare a second agent"),
            "{:?}",
            ds[0].help
        );
    }

    #[test]
    fn duplicate_supervised_binding_names_all_bindings_once() {
        let src = format!(
            "warden supervisor\n  manages [worker]\n\n{AGENT}system s\n  use\n    a: worker\n    b: worker\n    c: worker\n"
        );
        let ds = errors(&src);
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert_eq!(&src[ds[0].span.start..ds[0].span.end], "b");
        for alias in ["`a`", "`b`", "`c`"] {
            assert!(ds[0].message.contains(alias), "{}", ds[0].message);
        }
    }

    #[test]
    fn duplicate_binding_without_warden_passes() {
        let src = format!("{AGENT}system s\n  use\n    a: worker\n    b: worker\n");
        assert!(errors(&src).is_empty());
    }

    #[test]
    fn duplicate_binding_of_unmanaged_agent_passes() {
        let src = format!(
            "warden supervisor\n  manages [other]\n\nagent other\n  on start\n    say \"other\"\n\n{AGENT}system s\n  use\n    a: worker\n    b: worker\n"
        );
        assert!(errors(&src).is_empty());
    }

    #[test]
    fn single_supervised_binding_passes() {
        let src = format!(
            "warden supervisor\n  manages [worker]\n\n{AGENT}system s\n  use\n    a: worker\n"
        );
        assert!(errors(&src).is_empty());
    }

    #[test]
    fn one_binding_per_system_passes() {
        let src = format!(
            "warden supervisor\n  manages [worker]\n\n{AGENT}system s\n  use\n    a: worker\n\nsystem t\n  use\n    b: worker\n"
        );
        assert!(errors(&src).is_empty());
    }
}
