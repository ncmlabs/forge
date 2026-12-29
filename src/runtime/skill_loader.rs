// FORGE SKILL.md loader — issue #40
// Parses SKILL.md files from directories and registers them as skills.

use std::path::{Path, PathBuf};

use crate::runtime::skill::{
    LoadedSkill, SkillCapability, SkillCapabilityExecutor, SkillExecutorKind, SkillExecutorResult,
    SkillManifest,
};
use crate::types::{CapabilitySignature, ForgeType};
use serde::Deserialize;

/// Loads SKILL.md files from configured directories.
pub struct SkillLoader;

impl SkillLoader {
    /// Scan directories for SKILL.md files, parse frontmatter, return loaded skills.
    pub fn load_from_dirs(dirs: &[PathBuf]) -> Vec<LoadedSkill> {
        let mut skills = Vec::new();
        for dir in dirs {
            if !dir.exists() {
                continue;
            }
            Self::scan_dir(dir, &mut skills);
        }
        skills
    }

    fn scan_dir(dir: &Path, skills: &mut Vec<LoadedSkill>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                // Check for SKILL.md inside subdirectory
                let skill_path = path.join("SKILL.md");
                if skill_path.exists() {
                    if let Ok(skill) = Self::parse_skill_md(&skill_path) {
                        skills.push(skill);
                    }
                }
            } else if path.file_name().map(|f| f == "SKILL.md").unwrap_or(false) {
                if let Ok(skill) = Self::parse_skill_md(&path) {
                    skills.push(skill);
                }
            }
        }
    }

    /// Parse a SKILL.md file into a LoadedSkill.
    pub fn parse_skill_md(path: &Path) -> Result<LoadedSkill, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {}", path.display(), e))?;

        let (frontmatter, body) = split_frontmatter(&content)?;
        let capabilities = frontmatter.parse_capabilities()?;
        let legacy_signature = if frontmatter.capabilities.is_some() {
            None
        } else {
            Some(CapabilitySignature {
                inputs: vec![ForgeType::Text],
                output: ForgeType::Text,
            })
        };

        let manifest = SkillManifest {
            name: frontmatter.name,
            description: frontmatter.description.unwrap_or_default(),
            capabilities,
            legacy_signature,
            default_confidence: 0.85,
            timeout_secs: frontmatter.timeout.unwrap_or(30),
            allowed_tools: frontmatter.allowed_tools,
        };

        Ok(LoadedSkill {
            manifest,
            instructions: body,
            path: path.to_path_buf(),
        })
    }
}

/// Parsed SKILL.md YAML frontmatter.
#[derive(Debug, Deserialize)]
struct SkillFrontmatter {
    name: String,
    description: Option<String>,
    timeout: Option<u64>,
    #[serde(
        rename = "allowed-tools",
        default,
        deserialize_with = "deserialize_tools"
    )]
    allowed_tools: Vec<String>,
    capabilities: Option<Vec<SkillCapabilityFrontmatter>>,
}

#[derive(Debug, Deserialize)]
struct SkillCapabilityFrontmatter {
    name: String,
    inputs: Vec<String>,
    output: String,
    params: Option<Vec<String>>,
    executor: Option<SkillCapabilityExecutorFrontmatter>,
}

#[derive(Debug, Deserialize)]
struct SkillCapabilityExecutorFrontmatter {
    kind: String,
    argv: Vec<String>,
    result: Option<SkillExecutorResultFrontmatter>,
}

#[derive(Debug, Deserialize)]
struct SkillExecutorResultFrontmatter {
    json_path: Option<String>,
    success_path: Option<String>,
    error_path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ToolList {
    One(String),
    Many(Vec<String>),
}

impl SkillFrontmatter {
    fn parse_capabilities(&self) -> Result<Vec<SkillCapability>, String> {
        self.capabilities
            .as_ref()
            .map(|caps| {
                caps.iter()
                    .map(|cap| {
                        Ok(SkillCapability {
                            name: cap.name.clone(),
                            signature: CapabilitySignature {
                                inputs: cap
                                    .inputs
                                    .iter()
                                    .map(|ty| parse_forge_type(ty))
                                    .collect::<Result<Vec<_>, _>>()?,
                                output: parse_forge_type(&cap.output)?,
                            },
                            executor: cap.parse_executor()?,
                        })
                    })
                    .collect()
            })
            .unwrap_or_else(|| Ok(Vec::new()))
    }
}

impl SkillCapabilityFrontmatter {
    fn parse_executor(&self) -> Result<Option<SkillCapabilityExecutor>, String> {
        let Some(executor) = &self.executor else {
            return Ok(None);
        };
        let kind = match executor.kind.as_str() {
            "command" => SkillExecutorKind::Command,
            other => {
                return Err(format!(
                    "unsupported executor kind '{}' for capability '{}'",
                    other, self.name
                ));
            }
        };
        if executor.argv.is_empty() {
            return Err(format!(
                "executor argv must not be empty for capability '{}'",
                self.name
            ));
        }

        Ok(Some(SkillCapabilityExecutor {
            params: self.params.clone().unwrap_or_default(),
            kind,
            argv: executor.argv.clone(),
            result: executor.result.as_ref().map(|result| SkillExecutorResult {
                json_path: result.json_path.clone(),
                success_path: result.success_path.clone(),
                error_path: result.error_path.clone(),
            }),
        }))
    }
}

/// Split a SKILL.md file into frontmatter and body.
fn split_frontmatter(content: &str) -> Result<(SkillFrontmatter, String), String> {
    let content = content.trim();
    if !content.starts_with("---") {
        return Err("SKILL.md must start with --- frontmatter".to_string());
    }

    let after_first = &content[3..];
    let end_idx = after_first
        .find("---")
        .ok_or_else(|| "SKILL.md frontmatter not closed with ---".to_string())?;

    let yaml_str = &after_first[..end_idx].trim();
    let body = after_first[end_idx + 3..].trim().to_string();

    let frontmatter = parse_frontmatter(yaml_str)?;
    Ok((frontmatter, body))
}

fn parse_frontmatter(yaml: &str) -> Result<SkillFrontmatter, String> {
    let options = serde_saphyr::options! { null_as_string: true };
    let frontmatter: Option<SkillFrontmatter> =
        serde_saphyr::from_str_with_options(yaml, options)
            .map_err(|e| format!("invalid SKILL.md frontmatter: {e}"))?;
    let Some(frontmatter) = frontmatter else {
        return Err("SKILL.md frontmatter must have a 'name' field".to_string());
    };
    if frontmatter.name.trim().is_empty() {
        return Err("SKILL.md frontmatter must have a 'name' field".to_string());
    }
    Ok(frontmatter)
}

fn deserialize_tools<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let tools = Option::<ToolList>::deserialize(deserializer)?;
    Ok(match tools {
        Some(ToolList::One(tool)) => tool.split_whitespace().map(|s| s.to_string()).collect(),
        Some(ToolList::Many(tools)) => tools,
        None => Vec::new(),
    })
}

fn parse_forge_type(name: &str) -> Result<ForgeType, String> {
    let name = name.trim();
    if let Some(inner) = name.strip_suffix("[]") {
        return Ok(ForgeType::Array(Box::new(parse_forge_type(inner)?), None));
    }
    match name {
        "Text" => Ok(ForgeType::Text),
        "Number" => Ok(ForgeType::Number),
        "Bool" => Ok(ForgeType::Bool),
        "Unit" => Ok(ForgeType::Unit),
        "Results" => Ok(ForgeType::Results),
        "Report" => Ok(ForgeType::Report),
        "Intent" => Ok(ForgeType::Intent),
        "Classification" => Ok(ForgeType::Classification),
        "Summary" => Ok(ForgeType::Summary),
        "Failure" => Ok(ForgeType::Failure),
        "Conversation" => Ok(ForgeType::Conversation),
        "Profile" => Ok(ForgeType::Profile),
        "SearchResults" => Ok(ForgeType::SearchResults),
        "Request" => Ok(ForgeType::Request),
        "Response" => Ok(ForgeType::Response),
        "Headers" => Ok(ForgeType::Headers),
        "Embedding" => Ok(ForgeType::Embedding),
        "Duration" => Ok(ForgeType::Duration),
        "Html" => Err(
            "the `Html` type was removed in v0.3: skill signatures use `Text` (see CHANGELOG, #485)"
                .to_string(),
        ),
        other => Ok(ForgeType::Named(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_skill_md_frontmatter() {
        let content = r#"---
name: slack-post
description: Post messages to Slack channels
timeout: 15
allowed-tools:
  - Bash
  - WebFetch
---

Follow these instructions to post a message to Slack.

Use curl to call the Slack API.
"#;
        let (fm, body) = split_frontmatter(content).unwrap();
        assert_eq!(fm.name, "slack-post");
        assert_eq!(
            fm.description.as_deref(),
            Some("Post messages to Slack channels")
        );
        assert_eq!(fm.timeout, Some(15));
        assert_eq!(fm.allowed_tools, vec!["Bash", "WebFetch"]);
        assert!(body.contains("Follow these instructions"));
    }

    #[test]
    fn parse_minimal_frontmatter() {
        let content = "---\nname: test-skill\n---\nBody here.";
        let (fm, body) = split_frontmatter(content).unwrap();
        assert_eq!(fm.name, "test-skill");
        assert!(fm.description.is_none());
        assert_eq!(fm.timeout, None);
        assert!(fm.allowed_tools.is_empty());
        assert_eq!(body, "Body here.");
    }

    #[test]
    fn reject_missing_name() {
        let content = "---\ndescription: no name\n---\nBody.";
        assert!(split_frontmatter(content).is_err());
    }

    #[test]
    fn reject_missing_frontmatter() {
        let content = "No frontmatter here.";
        assert!(split_frontmatter(content).is_err());
    }

    #[test]
    fn parse_typed_capabilities() {
        let content = r#"---
name: github
capabilities:
  - name: create_issue
    inputs: [Text, Text, Text]
    output: Text
  - name: list_issues
    inputs: [Text]
    output: Text
---
Body.
"#;
        let (fm, _) = split_frontmatter(content).unwrap();
        let caps = fm.parse_capabilities().unwrap();
        assert_eq!(caps.len(), 2);
        assert_eq!(caps[0].name, "create_issue");
        assert_eq!(caps[0].signature.inputs.len(), 3);
        assert_eq!(caps[1].signature.output, ForgeType::Text);
    }

    #[test]
    fn parse_typed_capability_executor() {
        let content = r#"---
name: demo
capabilities:
  - name: echo
    inputs: [Text]
    output: Text
    params: [text]
    executor:
      kind: command
      argv: [printf, "%s", "{text}"]
      result:
        json_path: output
---
Body.
"#;
        let (fm, _) = split_frontmatter(content).unwrap();
        let caps = fm.parse_capabilities().unwrap();
        let executor = caps[0].executor.as_ref().unwrap();
        assert_eq!(executor.params, vec!["text"]);
        assert_eq!(executor.kind, SkillExecutorKind::Command);
        assert_eq!(executor.argv, vec!["printf", "%s", "{text}"]);
        assert_eq!(
            executor.result.as_ref().unwrap().json_path.as_deref(),
            Some("output")
        );
    }

    // Characterization tests for #524: expected values recorded from
    // serde_yaml before the switch to serde-saphyr.

    #[test]
    fn parse_all_repository_skill_md_files() {
        type Case = (
            &'static str,
            &'static str,
            u64,
            &'static [&'static str],
            &'static [&'static str],
        );
        let cases: &[Case] = &[
            (
                "skills/claude-code/SKILL.md",
                "claude",
                1800,
                &["Bash(claude:*)"],
                &["explore", "implement", "review", "resume_session"],
            ),
            (
                "skills/codex/SKILL.md",
                "codex",
                1800,
                &["Bash(codex:*)"],
                &["explore", "implement", "review", "resume_session"],
            ),
            (
                "skills/github/SKILL.md",
                "github",
                120,
                &["Bash(gh:*)"],
                &[
                    "create_issue",
                    "list_issues",
                    "create_branch",
                    "create_pr",
                    "update_pr",
                    "get_pr_for_branch",
                    "create_labeled_issue",
                    "check_ci",
                    "list_prs",
                    "get_pr",
                    "get_pr_reviews",
                    "get_pr_diff",
                    "merge_pr",
                    "delete_branch",
                    "close_issue",
                ],
            ),
            (
                "skills/ollama/SKILL.md",
                "ollama",
                120,
                &["Bash(ollama:*)"],
                &["generate", "classify", "analyze"],
            ),
            (
                "skills/slack/SKILL.md",
                "slack",
                120,
                &["Bash(curl:*)"],
                &[
                    "send_message",
                    "send_rich_message",
                    "reply_thread",
                    "add_reaction",
                    "list_channels",
                    "read_history",
                    "read_thread",
                    "detect_mentions",
                    "send_approval",
                    "edit_message",
                    "delete_message",
                    "pin_message",
                    "member_info",
                ],
            ),
            ("skills/write-forge/SKILL.md", "write-forge", 30, &[], &[]),
            (
                "tests/fixtures/sentinel/skills/git-analysis/SKILL.md",
                "git_analysis",
                60,
                &["Bash"],
                &[],
            ),
            (
                "tests/fixtures/skill-project/skills/greeter/SKILL.md",
                "greeter",
                30,
                &[],
                &["hello"],
            ),
        ];
        for (path, name, timeout_secs, allowed_tools, capabilities) in cases {
            let skill = SkillLoader::parse_skill_md(Path::new(path))
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert_eq!(skill.manifest.name, *name, "{path}");
            assert_eq!(skill.manifest.timeout_secs, *timeout_secs, "{path}");
            assert_eq!(
                skill.manifest.allowed_tools,
                allowed_tools
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
                "{path}"
            );
            let cap_names: Vec<&str> = skill
                .manifest
                .capabilities
                .iter()
                .map(|cap| cap.name.as_str())
                .collect();
            assert_eq!(cap_names, *capabilities, "{path}");
            assert!(!skill.instructions.is_empty(), "{path}");
        }
    }

    #[test]
    fn parse_allowed_tools_as_text() {
        for (yaml, expected) in [
            ("allowed-tools: Bash", vec!["Bash".to_string()]),
            (
                "allowed-tools: Bash WebFetch",
                vec!["Bash".to_string(), "WebFetch".to_string()],
            ),
            (
                "allowed-tools: \"Bash  WebFetch\"",
                vec!["Bash".to_string(), "WebFetch".to_string()],
            ),
        ] {
            let content = format!("---\nname: demo\n{yaml}\n---\nBody.\n");
            let (fm, _) = split_frontmatter(&content).unwrap();
            assert_eq!(fm.allowed_tools, expected, "{yaml}");
        }
    }

    #[test]
    fn parse_block_scalar_descriptions() {
        let literal = "---\nname: demo\ndescription: |\n  first line\n  second line\n---\nBody.\n";
        // Trailing newline kept: serde-saphyr clips block scalars at
        // end of input, unlike serde_yaml (which dropped it); no
        // repository SKILL.md uses block scalars.
        let (fm, _) = split_frontmatter(literal).unwrap();
        assert_eq!(fm.description.as_deref(), Some("first line\nsecond line\n"));

        let folded = "---\nname: demo\ndescription: >\n  first line\n  second line\n---\nBody.\n";
        let (fm, _) = split_frontmatter(folded).unwrap();
        assert_eq!(fm.description.as_deref(), Some("first line second line\n"));
    }

    #[test]
    fn parse_numbers_and_booleans_in_text_fields() {
        // Unquoted scalars keep their spelling in String fields.
        for (yaml, field, expected) in [
            ("name: 123", "name", "123"),
            ("name: true", "name", "true"),
            ("description: 42", "description", "42"),
            ("description: false", "description", "false"),
            ("description: 1.5", "description", "1.5"),
            ("name: '123'", "name", "123"),
            ("name: \"true\"", "name", "true"),
            ("description: '42'", "description", "42"),
            ("description: \"false\"", "description", "false"),
        ] {
            let mut content = "---\nname: demo\n".to_string();
            if !yaml.starts_with("name:") {
                content.push_str(&format!("{yaml}\n"));
            } else {
                content = format!("---\n{yaml}\n");
            }
            content.push_str("---\nBody.\n");
            let (fm, _) = split_frontmatter(&content).unwrap();
            let actual = if field == "name" {
                fm.name.clone()
            } else {
                fm.description.clone().unwrap_or_default()
            };
            assert_eq!(actual, expected, "{yaml}");
        }
    }

    #[test]
    fn parse_comments_and_unknown_keys() {
        let content = r#"---
# leading comment
name: demo # trailing comment
description: Has a comment # after the value
unknown_key: ignored
another: [1, 2, 3]
# final comment
---
Body.
"#;
        let (fm, _) = split_frontmatter(content).unwrap();
        assert_eq!(fm.name, "demo");
        assert_eq!(fm.description.as_deref(), Some("Has a comment"));
    }

    #[test]
    fn reject_empty_frontmatter_with_prefix() {
        for content in ["---\n---\nBody.\n", "---\n# only a comment\n---\nBody.\n"] {
            let err = split_frontmatter(content).unwrap_err();
            assert_eq!(
                err, "SKILL.md frontmatter must have a 'name' field",
                "unexpected error for {content:?}"
            );
        }
    }

    #[test]
    fn reject_empty_name_value() {
        let err = split_frontmatter("---\nname:\n---\nBody.\n").unwrap_err();
        assert_eq!(err, "SKILL.md frontmatter must have a 'name' field");
    }

    #[test]
    fn parse_null_like_names_as_text() {
        for (yaml, expected) in [("name: ~", "~"), ("name: null", "null")] {
            let (fm, _) = split_frontmatter(&format!("---\n{yaml}\n---\nBody.\n")).unwrap();
            assert_eq!(fm.name, expected, "{yaml}");
        }
    }

    #[test]
    fn parse_valueless_optional_fields_as_unset() {
        let content =
            "---\nname: demo\ndescription:\ntimeout:\nallowed-tools:\ncapabilities:\n---\nBody.\n";
        let (fm, _) = split_frontmatter(content).unwrap();
        assert_eq!(fm.name, "demo");
        assert!(fm.description.is_none());
        assert_eq!(fm.timeout, None);
        assert!(fm.allowed_tools.is_empty());
        assert!(fm.capabilities.is_none());
    }

    #[test]
    fn parse_unknown_capability_type_as_named() {
        let content = r#"---
name: demo
capabilities:
  - name: frobnicate
    inputs: [Frobnicate]
    output: Frobnicate
---
Body.
"#;
        let (fm, _) = split_frontmatter(content).unwrap();
        let caps = fm.parse_capabilities().unwrap();
        assert_eq!(
            caps[0].signature.inputs,
            vec![ForgeType::Named("Frobnicate".to_string())]
        );
        assert_eq!(
            caps[0].signature.output,
            ForgeType::Named("Frobnicate".to_string())
        );
    }

    #[test]
    fn reject_malformed_frontmatter_with_prefix() {
        for content in [
            "---\nname: [unclosed\n---\nBody.\n",
            "---\nname: demo\ntimeout: not-a-number\n---\nBody.\n",
            "---\nname: demo\ncapabilities: not-a-list\n---\nBody.\n",
            "---\n- just\n- a\n- list\n---\nBody.\n",
        ] {
            let err = split_frontmatter(content).unwrap_err();
            assert!(
                err.starts_with("invalid SKILL.md frontmatter: "),
                "unexpected error for {content:?}: {err}"
            );
        }
    }

    #[test]
    fn reject_deeply_nested_frontmatter() {
        // 100 nested mappings under an unknown key: beyond serde-saphyr's
        // default max_depth of 64, and must be an error, never a panic.
        let mut content = String::from("---\nname: demo\n");
        for i in 0..100 {
            content.push_str(&format!("{}key{i}:\n", "  ".repeat(i)));
        }
        content.push_str(&format!("{}leaf: value\n---\nBody.\n", "  ".repeat(100)));
        let err = split_frontmatter(&content).unwrap_err();
        assert!(
            err.starts_with("invalid SKILL.md frontmatter: "),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reject_self_referencing_alias_frontmatter() {
        let content = "---\nname: demo\nunknown: &node\n  child: *node\n---\nBody.\n";
        let err = split_frontmatter(content).unwrap_err();
        assert!(
            err.starts_with("invalid SKILL.md frontmatter: "),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn reject_removed_html_type_in_capability_signature() {
        // #485: `Html` is gone, so a skill signature must not smuggle it back
        // in as a custom type name.
        for signature in [
            "inputs: [Text, Html]\n    output: Text",
            "inputs: [Text]\n    output: Html",
        ] {
            let content = format!(
                "---\nname: demo\ncapabilities:\n  - name: render\n    {signature}\n---\nBody.\n"
            );
            let (fm, _) = split_frontmatter(&content).unwrap();
            let err = fm.parse_capabilities().unwrap_err();
            assert_eq!(
                err,
                "the `Html` type was removed in v0.3: skill signatures use `Text` (see CHANGELOG, #485)",
                "{content}"
            );
        }
    }
}
